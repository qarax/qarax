/// Which control plane the UI talks to, and the token it signs in with.
#[derive(Clone, Debug)]
pub struct Connection {
    /// The control plane's address, without a trailing slash.
    pub server: String,
    pub token: Option<String>,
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
        })
    }
}

#[cfg(target_family = "wasm")]
impl Connection {
    /// The server that serves the page, signed in with the token the web UI
    /// keeps in local storage.
    pub fn from_page() -> Self {
        let window = web_sys::window().expect("a browser window");
        let server = window.location().origin().expect("the page's origin");
        let token = window
            .local_storage()
            .ok()
            .flatten()
            .and_then(|storage| storage.get_item(TOKEN_KEY).ok().flatten());
        Self { server, token }
    }
}

/// Where the web UI keeps its token (`webui/src/lib/session.svelte.ts`).
#[cfg(target_family = "wasm")]
const TOKEN_KEY: &str = "qarax.token";
