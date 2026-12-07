//! The API client. Every request goes through [`Call::call`], which turns an
//! error status into the API's message, and the collections the CLI manages
//! share one set of operations: [`list`], [`get`], [`create`], [`delete`]
//! and [`resolve`].

use anyhow::Context;
use qarax_api::{
    backups::Backup,
    boot_sources::{BootSource, NewBootSource},
    hosts::{Host, NewHost},
    instance_types::{InstanceType, NewInstanceType},
    lifecycle_hooks::{LifecycleHook, NewLifecycleHook},
    networks::{Network, NewNetwork},
    sandboxes::Sandbox,
    security_groups::{NewSecurityGroup, SecurityGroup},
    snapshots::Snapshot,
    storage_objects::{NewStorageObject, StorageObject},
    storage_pools::{NewStoragePool, StoragePool},
    vm_templates::{NewVmTemplate, VmTemplate},
    vms::Vm,
};
use reqwest::{Method, RequestBuilder, Response};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

/// Items per request when following a list's pages: the most the API serves.
const PAGE_LIMIT: usize = 1000;

/// The query of a request that filters nothing.
pub const NO_QUERY: [(&str, &str); 0] = [];

pub struct Client {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl Client {
    pub fn new(base_url: &str, token: Option<&str>) -> anyhow::Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(token) = token {
            let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .context("the API token is not a valid header value")?;
            auth.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, auth);
        }
        Ok(Self {
            http: reqwest::Client::builder()
                .default_headers(headers)
                .build()?,
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.map(str::to_owned),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The API token, for connections made outside this HTTP client (the
    /// console WebSocket).
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// A request to `path` on the API, which the server serves under `/v1`.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/v1{path}", self.base_url))
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.request(Method::GET, path)
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.request(Method::POST, path)
    }

    pub fn put(&self, path: &str) -> RequestBuilder {
        self.request(Method::PUT, path)
    }

    pub fn patch(&self, path: &str) -> RequestBuilder {
        self.request(Method::PATCH, path)
    }

    pub fn delete(&self, path: &str) -> RequestBuilder {
        self.request(Method::DELETE, path)
    }

    /// The first `max` items of the paginated list at `path`, filtered by
    /// `query`, following `next_cursor` from page to page.
    pub async fn list<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &impl Serialize,
        max: usize,
    ) -> anyhow::Result<Vec<T>> {
        #[derive(Deserialize)]
        struct Page<T> {
            items: Vec<T>,
            next_cursor: Option<String>,
        }

        let mut items = Vec::new();
        let mut cursor = None;
        while items.len() < max {
            let limit = PAGE_LIMIT.min(max - items.len()).to_string();
            let page: Page<T> = self
                .get(path)
                .query(query)
                .query(&[("limit", Some(limit)), ("cursor", cursor.take())])
                .fetch()
                .await?;
            items.extend(page.items);
            let Some(next) = page.next_cursor else { break };
            cursor = Some(next);
        }
        Ok(items)
    }
}

/// Sending a request: the one path every request takes.
pub trait Call {
    /// The response, once its status says the request succeeded; the API's
    /// message otherwise.
    async fn call(self) -> anyhow::Result<Response>;

    /// The response's JSON body.
    async fn fetch<T: DeserializeOwned>(self) -> anyhow::Result<T>;

    /// The ID a create answers with, as plain text.
    async fn id(self) -> anyhow::Result<Uuid>;
}

impl Call for RequestBuilder {
    async fn call(self) -> anyhow::Result<Response> {
        #[derive(Deserialize)]
        struct ApiError {
            message: String,
        }

        let response = self.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await?;
        // The API answers an error with its message as JSON; what stands in
        // front of it (a proxy, say) may answer with text.
        let message = serde_json::from_str::<ApiError>(&body).map_or(body, |error| error.message);
        anyhow::bail!("{status}: {}", message.trim())
    }

    async fn fetch<T: DeserializeOwned>(self) -> anyhow::Result<T> {
        self.call()
            .await?
            .json()
            .await
            .context("reading the response")
    }

    async fn id(self) -> anyhow::Result<Uuid> {
        let body = self
            .call()
            .await?
            .text()
            .await
            .context("reading the response")?;
        body.parse()
            .with_context(|| format!("the API answered {body:?}, not an ID"))
    }
}

/// What the API names: each item has an ID and a name.
pub trait Named: DeserializeOwned {
    /// What one is called in messages.
    const KIND: &'static str;
    fn id(&self) -> Uuid;
    fn name(&self) -> &str;
}

/// One of the API's collections: a paginated list at `PATH`, and each item
/// at `PATH/{id}`.
pub trait Resource: Named {
    const PATH: &'static str;
}

/// A collection that makes an item of a `New` POSTed to `PATH`, and answers
/// with its ID.
pub trait Create: Resource {
    type New: Serialize;
}

macro_rules! named {
    ($($type:ty => $kind:literal $(at $path:literal)?),* $(,)?) => {$(
        impl Named for $type {
            const KIND: &'static str = $kind;
            fn id(&self) -> Uuid {
                self.id
            }
            fn name(&self) -> &str {
                &self.name
            }
        }
        $(impl Resource for $type {
            const PATH: &'static str = $path;
        })?
    )*};
}

named! {
    Backup => "backup" at "/backups",
    BootSource => "boot source" at "/boot-sources",
    Host => "host" at "/hosts",
    InstanceType => "instance type" at "/instance-types",
    LifecycleHook => "hook" at "/hooks",
    Network => "network" at "/networks",
    Sandbox => "sandbox" at "/sandboxes",
    SecurityGroup => "security group" at "/security-groups",
    StorageObject => "storage object" at "/storage-objects",
    StoragePool => "storage pool" at "/storage-pools",
    Vm => "VM" at "/vms",
    VmTemplate => "VM template" at "/vm-templates",
    Snapshot => "snapshot",
}

impl Create for BootSource {
    type New = NewBootSource;
}
impl Create for Host {
    type New = NewHost;
}
impl Create for InstanceType {
    type New = NewInstanceType;
}
impl Create for LifecycleHook {
    type New = NewLifecycleHook;
}
impl Create for Network {
    type New = NewNetwork;
}
impl Create for SecurityGroup {
    type New = NewSecurityGroup;
}
impl Create for StorageObject {
    type New = NewStorageObject;
}
impl Create for StoragePool {
    type New = NewStoragePool;
}
impl Create for VmTemplate {
    type New = NewVmTemplate;
}

pub async fn list<R: Resource>(client: &Client, query: &impl Serialize) -> anyhow::Result<Vec<R>> {
    client.list(R::PATH, query, usize::MAX).await
}

pub async fn get<R: Resource>(client: &Client, id: Uuid) -> anyhow::Result<R> {
    client.get(&format!("{}/{id}", R::PATH)).fetch().await
}

pub async fn create<R: Create>(client: &Client, new: &R::New) -> anyhow::Result<Uuid> {
    client.post(R::PATH).json(new).id().await
}

pub async fn delete<R: Resource>(client: &Client, id: Uuid) -> anyhow::Result<Response> {
    client.delete(&format!("{}/{id}", R::PATH)).call().await
}

/// The ID of the `R` that `name_or_id` names: an ID as it is, a name looked
/// up.
pub async fn resolve<R: Resource>(client: &Client, name_or_id: &str) -> anyhow::Result<Uuid> {
    if let Ok(id) = name_or_id.parse() {
        return Ok(id);
    }
    let named = list::<R>(client, &[("name", name_or_id)]).await?;
    Ok(pick(named, name_or_id)?.id())
}

pub async fn resolve_opt<R: Resource>(
    client: &Client,
    name_or_id: Option<&str>,
) -> anyhow::Result<Option<Uuid>> {
    match name_or_id {
        Some(name_or_id) => resolve::<R>(client, name_or_id).await.map(Some),
        None => Ok(None),
    }
}

/// The item of `items` that `name_or_id` names. Lists filter by name on the
/// server where they can (the sandboxes list can't), so the match is made
/// here.
pub fn pick<T: Named>(items: impl IntoIterator<Item = T>, name_or_id: &str) -> anyhow::Result<T> {
    let id = name_or_id.parse::<Uuid>().ok();
    items
        .into_iter()
        .find(|item| Some(item.id()) == id || item.name() == name_or_id)
        .with_context(|| format!("no {} named {name_or_id:?}", T::KIND))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Accepts a single connection, captures the raw request, and replies
    /// with an empty 200 response.
    async fn capture_request(listener: TcpListener) -> String {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
        String::from_utf8_lossy(&buf[..n]).to_lowercase()
    }

    #[tokio::test]
    async fn sets_authorization_header_when_token_provided() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request(listener));

        let client = Client::new(&format!("http://{addr}"), Some("my-token")).unwrap();
        let _ = client.get("/").call().await;

        let request = server.await.unwrap();
        assert!(request.starts_with("get /v1/ "), "{request}");
        assert!(request.contains("authorization: bearer my-token"));
    }

    #[tokio::test]
    async fn list_follows_next_cursor_to_the_last_page() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut request_lines = Vec::new();
            for body in [
                r#"{"items":[1,2],"next_cursor":"abc"}"#,
                r#"{"items":[3],"next_cursor":null}"#,
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                request_lines.push(request.lines().next().unwrap().to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            request_lines
        });

        let client = Client::new(&format!("http://{addr}"), None).unwrap();
        let items: Vec<u32> = client
            .list("/vms", &[("name", "x")], usize::MAX)
            .await
            .unwrap();

        assert_eq!(items, [1, 2, 3]);
        assert_eq!(
            server.await.unwrap(),
            [
                "GET /v1/vms?name=x&limit=1000 HTTP/1.1",
                "GET /v1/vms?name=x&limit=1000&cursor=abc HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn id_reads_the_plain_text_id_a_create_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let id = Uuid::new_v4();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let response = format!(
                "HTTP/1.1 201 Created\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: 36\r\nconnection: close\r\n\r\n{id}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = Client::new(&format!("http://{addr}"), None).unwrap();
        assert_eq!(client.post("/networks").id().await.unwrap(), id);
    }

    #[tokio::test]
    async fn no_authorization_header_when_token_absent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request(listener));

        let client = Client::new(&format!("http://{addr}"), None).unwrap();
        let _ = client.get("/").call().await;

        let request = server.await.unwrap();
        assert!(!request.contains("authorization:"));
    }
}
