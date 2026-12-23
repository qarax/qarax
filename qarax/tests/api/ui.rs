use crate::support::spawn_app_with_auth;
use qarax::configuration::AuthSettings;
use reqwest::{
    StatusCode,
    header::{ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH},
};

/// A browser loads the UI before it has a token. It gets the compressed copy
/// of a file, and asks for each again on every load, since a new release's
/// files have the same names, but downloads only what changed.
#[tokio::test]
async fn test_the_ui_loads_without_a_token() {
    let app = spawn_app_with_auth(AuthSettings {
        enabled: true,
        tokens: vec!["test-token".to_string()],
    })
    .await;

    for path in ["/ui", "/ui/"] {
        let page = reqwest::get(format!("{}{path}", app.root)).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK, "{path}");
        assert_eq!(page.text().await.unwrap(), "the page", "{path}");
    }

    let client = reqwest::Client::new();
    let wasm = client
        .get(format!("{}/ui/app.wasm", app.root))
        .header(ACCEPT_ENCODING, "gzip");
    let first = wasm.try_clone().unwrap().send().await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()[CONTENT_ENCODING], "gzip");
    // What browsers compile it by as it downloads.
    assert_eq!(first.headers()[CONTENT_TYPE], "application/wasm");
    assert_eq!(first.headers()[CACHE_CONTROL], "no-cache");

    let again = wasm
        .header(IF_NONE_MATCH, &first.headers()[ETAG])
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
}
