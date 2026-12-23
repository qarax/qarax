/// Which control plane the UI talks to, and how it signs in.
#[derive(Clone, Debug)]
pub struct Connection {
    /// The control plane's address, without a trailing slash.
    pub server: String,
    pub token: Option<String>,
    pub sign_in: SignIn,
}

/// Where the UI gets a token from when the server doesn't accept the one it
/// has.
#[derive(Clone, Copy, Debug)]
pub enum SignIn {
    /// The CLI's configuration, which the UI reads as it opens.
    Cli,
    /// The user, whom it asks. `keep` saves the token for the next time.
    Ask { keep: fn(&str) },
}

#[cfg(not(target_family = "wasm"))]
impl Connection {
    /// The CLI's connection, so the UI signs in wherever `qarax` does:
    /// `QARAX_SERVER` and `QARAX_TOKEN` over `~/.config/qarax/config.toml`,
    /// and the CLI's default server without either.
    pub fn from_cli_config() -> anyhow::Result<Self> {
        use etcetera::BaseStrategy;

        #[derive(serde::Deserialize, Default)]
        struct Config {
            server: Option<String>,
            token: Option<String>,
        }

        let path = etcetera::choose_base_strategy()
            .ok()
            .map(|base| base.config_dir().join("qarax").join("config.toml"));
        let config = match path {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(&path)?;
                toml::from_str(&text)
                    .map_err(|error| anyhow::anyhow!("{} isn't valid: {error}", path.display()))?
            }
            _ => Config::default(),
        };
        let server = std::env::var("QARAX_SERVER")
            .ok()
            .or(config.server)
            .unwrap_or_else(|| "http://localhost:8000".into());
        Ok(Self {
            server: server.trim_end_matches('/').to_string(),
            token: std::env::var("QARAX_TOKEN").ok().or(config.token),
            sign_in: SignIn::Cli,
        })
    }
}

#[cfg(target_family = "wasm")]
impl Connection {
    /// The server that serves the page, signed in with the token this browser
    /// keeps.
    pub fn from_page() -> Self {
        let location = web_sys::window().expect("a browser window").location();
        Self {
            server: location.origin().expect("the page's origin"),
            token: browser::token(),
            sign_in: SignIn::Ask {
                keep: browser::keep_token,
            },
        }
    }
}

/// The token in the browser's local storage. A browser can deny a page its
/// storage: the token then lasts as long as the page.
#[cfg(target_family = "wasm")]
mod browser {
    use wasm_bindgen::JsValue;

    const TOKEN_KEY: &str = "qarax.token";

    pub fn token() -> Option<String> {
        storage()
            .and_then(|storage| storage.get_item(TOKEN_KEY))
            .unwrap_or_else(|error| {
                log::warn!("can't read the token this browser keeps: {error:?}");
                None
            })
    }

    pub fn keep_token(token: &str) {
        if let Err(error) = storage().and_then(|storage| storage.set_item(TOKEN_KEY, token)) {
            log::warn!("this browser can't keep the token: {error:?}");
        }
    }

    fn storage() -> Result<web_sys::Storage, JsValue> {
        web_sys::window()
            .expect("a browser window")
            .local_storage()?
            .ok_or_else(|| JsValue::from_str("it has no local storage"))
    }
}
