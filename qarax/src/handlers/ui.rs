//! The UI (`ui/`) at `/ui`: its build for the browser, from the configured
//! `ui_dir`.

use std::path::Path;

use axum::Router;
use http::{HeaderValue, header::CACHE_CONTROL};
use tower::ServiceBuilder;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

pub fn router(dir: &Path) -> Router {
    // The files keep their names from one release to the next, so a browser
    // asks for each on every load: it gets a 304 for those that didn't change.
    let files = ServiceBuilder::new()
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
        .service(ServeDir::new(dir).precompressed_gzip());
    Router::new().nest_service("/ui", files)
}
