//! The HTTP client every request goes through (`cx.http_client()`): the
//! browser's fetch on the web, reqwest natively.

use gpui::Application;
use std::sync::Arc;

#[cfg(target_family = "wasm")]
pub fn with_client(app: Application) -> Application {
    let client = gpui_platform_web::FetchHttpClient::new(app.foreground_executor().to_send());
    app.with_http_client(Arc::new(client))
}

#[cfg(not(target_family = "wasm"))]
pub fn with_client(app: Application) -> Application {
    match native::ReqwestClient::new() {
        Ok(client) => app.with_http_client(Arc::new(client)),
        Err(error) => panic!("the HTTP client didn't start: {error:#}"),
    }
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use futures::{AsyncReadExt as _, StreamExt as _, TryStreamExt as _, future::BoxFuture};
    use gpui::http_client::{self, AsyncBody, HttpClient, RequestTimeout, Url, http::HeaderValue};
    use std::io;

    /// reqwest on a Tokio runtime of its own: GPUI's executors aren't Tokio,
    /// and reqwest's connections and timers need one. Response bodies stream
    /// back over a channel, so they're read on GPUI's side as they arrive.
    pub struct ReqwestClient {
        client: reqwest::Client,
        runtime: tokio::runtime::Runtime,
    }

    impl ReqwestClient {
        pub fn new() -> anyhow::Result<Self> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("qarax-http")
                .enable_all()
                .build()?;
            let client = reqwest::Client::builder().build()?;
            Ok(Self { client, runtime })
        }
    }

    impl HttpClient for ReqwestClient {
        fn user_agent(&self) -> Option<&HeaderValue> {
            None
        }

        fn proxy(&self) -> Option<&Url> {
            None
        }

        fn send(
            &self,
            request: http_client::Request<AsyncBody>,
        ) -> BoxFuture<'static, anyhow::Result<http_client::Response<AsyncBody>>> {
            let client = self.client.clone();
            let runtime = self.runtime.handle().clone();
            Box::pin(async move {
                let (parts, mut body) = request.into_parts();
                let mut bytes = Vec::new();
                body.read_to_end(&mut bytes).await?;
                let mut builder = client
                    .request(parts.method, parts.uri.to_string())
                    .headers(parts.headers)
                    .body(bytes);
                if let Some(RequestTimeout(timeout)) = parts.extensions.get::<RequestTimeout>() {
                    builder = builder.timeout(*timeout);
                }

                let (head_tx, head_rx) = futures::channel::oneshot::channel();
                let (chunk_tx, chunk_rx) = async_channel::bounded::<io::Result<Vec<u8>>>(16);
                runtime.spawn(async move {
                    let response = match builder.send().await {
                        Ok(response) => response,
                        Err(error) => {
                            let _ = head_tx.send(Err(error));
                            return;
                        }
                    };
                    if head_tx
                        .send(Ok((response.status(), response.headers().clone())))
                        .is_err()
                    {
                        return;
                    }
                    let mut chunks = response.bytes_stream();
                    while let Some(chunk) = chunks.next().await {
                        let chunk = chunk.map(|bytes| bytes.to_vec()).map_err(io::Error::other);
                        let failed = chunk.is_err();
                        // A send fails once the body is dropped: stop reading.
                        if chunk_tx.send(chunk).await.is_err() || failed {
                            return;
                        }
                    }
                });

                let (status, headers) = head_rx.await??;
                let mut response = http_client::Response::builder().status(status);
                if let Some(map) = response.headers_mut() {
                    *map = headers;
                }
                Ok(response.body(AsyncBody::from_reader(Box::pin(chunk_rx).into_async_read()))?)
            })
        }
    }
}
