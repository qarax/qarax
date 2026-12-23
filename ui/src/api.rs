//! The control plane's REST API, as the UI calls it.

use crate::connection::{Connection, SignIn};
use futures::AsyncReadExt as _;
use gpui::http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, Method, Request, Response, StatusCode, Url,
    http::HeaderValue,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{fmt, sync::Arc, time::Duration};

/// Items per request when following a list's pages: the most the API serves.
const PAGE_LIMIT: usize = 1000;

/// How long a call may take before the UI gives up on it.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Why a call failed, as the UI tells the cases apart.
#[derive(Debug, Clone)]
pub enum ApiError {
    /// The server didn't accept the token.
    Unauthorized,
    /// No answer from the server.
    Unreachable(String),
    /// The server refused; `message` is its own explanation.
    Rejected { status: u16, message: String },
    /// The answer isn't what this UI expects, most likely because the server
    /// runs another version of qarax.
    Unreadable(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Unauthorized => f.write_str("The server didn't accept the token."),
            ApiError::Unreachable(error) => write!(f, "No answer from the server: {error}"),
            ApiError::Rejected { message, .. } => f.write_str(message),
            ApiError::Unreadable(error) => write!(
                f,
                "The server's answer isn't what this UI expects ({error}). Does it run the same version of qarax?"
            ),
        }
    }
}

#[derive(Clone)]
pub struct Api {
    server: Arc<str>,
    token: Option<Arc<str>>,
    sign_in: SignIn,
    http: Arc<dyn HttpClient>,
}

impl Api {
    pub fn new(connection: Connection, http: Arc<dyn HttpClient>) -> Self {
        Self {
            server: connection.server.into(),
            token: connection.token.map(Into::into),
            sign_in: connection.sign_in,
            http,
        }
    }

    /// The same control plane, called with another token.
    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: Some(token.into()),
            ..self.clone()
        }
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    pub fn token_from(&self) -> SignIn {
        self.sign_in
    }

    /// The control plane's address.
    pub fn server(&self) -> &str {
        &self.server
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let response = self
            .send(Method::GET, self.url(path)?, None, Some(TIMEOUT))
            .await?;
        decode(response).await
    }

    /// Every item of the paginated list at `path`, following `next_cursor`.
    pub async fn list<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, ApiError> {
        #[derive(Deserialize)]
        struct Page<T> {
            items: Vec<T>,
            next_cursor: Option<String>,
        }

        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut url = self.url(path)?;
            url.query_pairs_mut()
                .append_pair("limit", &PAGE_LIMIT.to_string());
            if let Some(cursor) = &cursor {
                url.query_pairs_mut().append_pair("cursor", cursor);
            }
            let page: Page<T> =
                decode(self.send(Method::GET, url, None, Some(TIMEOUT)).await?).await?;
            items.extend(page.items);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(items),
            }
        }
    }

    /// A call whose answer the UI doesn't need, only whether it succeeded.
    pub async fn call(&self, method: Method, path: &str) -> Result<(), ApiError> {
        self.send(method, self.url(path)?, None, Some(TIMEOUT))
            .await?;
        Ok(())
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        decode(
            self.send(Method::POST, self.url(path)?, None, Some(TIMEOUT))
                .await?,
        )
        .await
    }

    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let json = serde_json::to_vec(body).expect("the UI's request bodies serialize");
        decode(
            self.send(Method::POST, self.url(path)?, Some(json), Some(TIMEOUT))
                .await?,
        )
        .await
    }

    /// The stream of VM status changes (`/v1/events`), open until either
    /// side drops it.
    pub async fn events(&self) -> Result<AsyncBody, ApiError> {
        let response = self
            .send(Method::GET, self.url("/events")?, None, None)
            .await?;
        Ok(response.into_body())
    }

    fn url(&self, path: &str) -> Result<Url, ApiError> {
        Url::parse(&format!("{}/v1{path}", self.server)).map_err(|error| {
            ApiError::Unreachable(format!("{} isn't a valid address: {error}", self.server))
        })
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        json: Option<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<Response<AsyncBody>, ApiError> {
        let mut request = Request::builder().method(method).uri(url.as_str());
        if json.is_some() {
            request = request.header("Content-Type", "application/json");
        }
        if let Some(token) = &self.token {
            // What a header can't carry isn't a token any server accepts.
            let bearer = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| ApiError::Unauthorized)?;
            request = request.header("Authorization", bearer);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let request = request
            .body(json.map_or_else(AsyncBody::empty, AsyncBody::from))
            .map_err(|error| ApiError::Unreachable(error.to_string()))?;
        let mut response = self
            .http
            .send(request)
            .await
            .map_err(|error| ApiError::Unreachable(format!("{error:#}")))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(ApiError::Unauthorized);
        }
        #[derive(Deserialize)]
        struct Message {
            message: String,
        }
        let body = read_all(response.body_mut()).await.unwrap_or_default();
        let message = match serde_json::from_slice::<Message>(&body) {
            Ok(Message { message }) => message,
            Err(_) => {
                let text = String::from_utf8_lossy(&body).trim().to_string();
                if text.is_empty() {
                    format!("The server answered {status}.")
                } else {
                    text
                }
            }
        };
        Err(ApiError::Rejected {
            status: status.as_u16(),
            message,
        })
    }
}

async fn decode<T: DeserializeOwned>(mut response: Response<AsyncBody>) -> Result<T, ApiError> {
    let body = read_all(response.body_mut())
        .await
        .map_err(|error| ApiError::Unreachable(error.to_string()))?;
    serde_json::from_slice(&body).map_err(|error| ApiError::Unreadable(error.to_string()))
}

async fn read_all(body: &mut AsyncBody) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await?;
    Ok(bytes)
}
