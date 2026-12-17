//! Pulling from OCI registries: one client per set of plain-HTTP registries,
//! kept between imports, and waiting out a registry's rate limit.

use std::collections::HashMap;
use std::time::Duration;

use oci_client::Reference;
use oci_client::client::{Client, ClientConfig, ClientProtocol};
use oci_client::errors::{OciDistributionError, OciErrorCode};
use oci_client::manifest::OciDescriptor;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::warn;

/// How long an import waits out a source registry's rate limit, and its first
/// pause, which doubles each time the registry refuses again. Anonymous pulls
/// from public.ecr.aws are refused after a few a second.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);
const RATE_LIMIT_FIRST_PAUSE: Duration = Duration::from_millis(500);

/// Registry clients for imports, by the hosts they speak plain HTTP to. A
/// client is kept for the next import, which then reuses its connections and
/// registry tokens: a new client's TLS handshake and token request take about
/// 0.6 s of an import from public.ecr.aws. A client resolves a multi-platform
/// image to the image for this node's platform.
pub(crate) struct RegistryClients {
    /// The registries imports speak plain HTTP to besides those on localhost
    /// or 127.0.0.1: the node's `--insecure-registry`.
    insecure: Vec<String>,
    clients: Mutex<HashMap<Vec<String>, Client>>,
}

impl RegistryClients {
    pub(crate) fn new(insecure: Vec<String>) -> Self {
        Self {
            insecure,
            clients: Mutex::default(),
        }
    }

    /// The client for an import from `source` that also speaks plain HTTP to
    /// `plain_http`.
    pub(crate) async fn get(&self, source: &Reference, mut plain_http: Vec<String>) -> Client {
        plain_http.extend(self.plain_http(source));
        self.clients
            .lock()
            .await
            .entry(plain_http)
            .or_insert_with_key(|hosts| {
                Client::new(ClientConfig {
                    protocol: ClientProtocol::HttpsExcept(hosts.clone()),
                    ..Default::default()
                })
            })
            .clone()
    }

    /// The registry of `source` if imports speak plain HTTP to it.
    fn plain_http(&self, source: &Reference) -> Option<String> {
        let host = source.registry();
        (host.starts_with("localhost")
            || host.starts_with("127.0.0.1")
            || self.insecure.iter().any(|insecure| insecure == host))
        .then(|| host.to_string())
    }
}

pub(crate) async fn pull_blob(
    client: &Client,
    image: &Reference,
    descriptor: &OciDescriptor,
) -> Result<Vec<u8>, OciDistributionError> {
    let mut data = Vec::new();
    client.pull_blob(image, descriptor, &mut data).await?;
    Ok(data)
}

/// Make `request` to a registry, again after a pause while the registry
/// refuses it for its rate limit, for up to [`RATE_LIMIT_WAIT`]; any other
/// answer is the result.
pub(crate) async fn rate_limited<T, F, Fut>(request: F) -> Result<T, OciDistributionError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, OciDistributionError>>,
{
    let deadline = Instant::now() + RATE_LIMIT_WAIT;
    let mut pause = RATE_LIMIT_FIRST_PAUSE;
    loop {
        match request().await {
            Err(e) if is_rate_limit(&e) && Instant::now() + pause <= deadline => {
                warn!("Registry rate limit, trying again in {pause:?}: {e}");
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
            result => return result,
        }
    }
}

/// Whether a registry refused a request for its rate limit: 429, with the
/// distribution spec's error code or none.
fn is_rate_limit(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::RegistryError { envelope, .. } => envelope
            .errors
            .iter()
            .any(|e| e.code == OciErrorCode::Toomanyrequests),
        OciDistributionError::ServerError { code, .. } => *code == 429,
        _ => false,
    }
}

/// Whether a registry answered that it has no such tag or repository: the
/// distribution spec's error for one, or a bare 404, which a proxy in front of
/// a registry may send.
pub(crate) fn is_not_found(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::RegistryError { envelope, .. } => envelope.errors.iter().any(|e| {
            matches!(
                e.code,
                OciErrorCode::ManifestUnknown | OciErrorCode::NameUnknown
            )
        }),
        OciDistributionError::ServerError { code, .. } => *code == 404,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oci_client::errors::OciDistributionError;

    use super::{Reference, RegistryClients, rate_limited};

    #[test]
    fn imports_speak_plain_http_to_local_and_insecure_registries() {
        let clients = RegistryClients::new(vec!["registry:5000".to_string()]);
        for (image, plain_http) in [
            ("registry:5000/test/alpine:latest", Some("registry:5000")),
            ("localhost:5000/img:1", Some("localhost:5000")),
            ("127.0.0.1:5001/img:1", Some("127.0.0.1:5001")),
            ("registry:5001/img:1", None),
            ("docker.io/library/alpine:latest", None),
        ] {
            let source = Reference::try_from(image).unwrap();
            assert_eq!(
                clients.plain_http(&source).as_deref(),
                plain_http,
                "{image}"
            );
        }
    }

    #[tokio::test]
    async fn a_rate_limited_request_is_made_again() {
        let attempts = AtomicUsize::new(0);
        let result = rate_limited(|| async {
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(OciDistributionError::ServerError {
                    code: 429,
                    url: "https://registry.invalid/v2/".into(),
                    message: "Rate exceeded".into(),
                }),
                _ => Ok("manifest"),
            }
        })
        .await;
        assert_eq!(result.unwrap(), "manifest");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let attempts = AtomicUsize::new(0);
        let result: Result<(), _> = rate_limited(|| async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(OciDistributionError::ServerError {
                code: 500,
                url: "https://registry.invalid/v2/".into(),
                message: "internal error".into(),
            })
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
