use std::path::Path;
use std::sync::Arc;

use common::architecture::current_architecture;
use secrecy::{ExposeSecret, SecretString};
use sqlx::postgres::{PgConnectOptions, PgSslMode};

#[derive(serde::Deserialize, Debug)]
pub struct ApplicationSettings {
    pub port: u16,
    pub host: String,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, utoipa::ToSchema)]
pub struct SchedulingSettings {
    #[serde(default = "default_memory_oversubscription_ratio")]
    pub memory_oversubscription_ratio: f64,
    #[serde(default = "default_cpu_oversubscription_ratio")]
    pub cpu_oversubscription_ratio: f64,
    #[serde(default = "default_disk_headroom_bytes")]
    pub disk_headroom_bytes: i64,
    /// No VM is placed on a host whose available memory is at or below this
    /// fraction of its memory: the reserve that covers what the VMs charged
    /// by use grow by between measurements.
    #[serde(default = "default_memory_health_floor_ratio")]
    pub memory_health_floor_ratio: f64,
    /// A VM charged by use (a fork that shares its source's memory, or a VM
    /// with an idle timeout) is charged the memory its node measures it to
    /// hold, every `probe_interval_seconds`. Until its node has, it is charged
    /// this fraction of its memory size.
    #[serde(default = "default_unmeasured_memory_ratio")]
    pub unmeasured_memory_ratio: f64,
    /// A VM charged by use counts none of its host's vCPUs: it is placed on a
    /// host while the host's load average is under its CPU count times this.
    #[serde(default = "default_cpu_load_ratio")]
    pub cpu_load_ratio: f64,
    /// How often each host's node is asked whether it is there, what the host
    /// has free and how its VMs are. A host whose node doesn't answer is down
    /// from then on.
    #[serde(default = "default_probe_interval_seconds")]
    pub probe_interval_seconds: u64,
}

impl Default for SchedulingSettings {
    fn default() -> Self {
        Self {
            memory_oversubscription_ratio: default_memory_oversubscription_ratio(),
            cpu_oversubscription_ratio: default_cpu_oversubscription_ratio(),
            disk_headroom_bytes: default_disk_headroom_bytes(),
            memory_health_floor_ratio: default_memory_health_floor_ratio(),
            unmeasured_memory_ratio: default_unmeasured_memory_ratio(),
            cpu_load_ratio: default_cpu_load_ratio(),
            probe_interval_seconds: default_probe_interval_seconds(),
        }
    }
}

fn default_memory_oversubscription_ratio() -> f64 {
    1.0
}

fn default_cpu_oversubscription_ratio() -> f64 {
    4.0
}

fn default_disk_headroom_bytes() -> i64 {
    10 * 1024 * 1024 * 1024
}

fn default_memory_health_floor_ratio() -> f64 {
    0.1
}

fn default_unmeasured_memory_ratio() -> f64 {
    0.25
}

fn default_probe_interval_seconds() -> u64 {
    30
}

fn default_cpu_load_ratio() -> f64 {
    1.0
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, utoipa::ToSchema)]
pub struct HaSettings {
    /// Master switch for the HA failover monitor.
    #[serde(default = "default_ha_enabled")]
    pub enabled: bool,
    /// How long a host that is down, and not confirmed fenced, must stay
    /// unreachable before it is powered off, if qarax was told how, or before
    /// the HA VMs its storage lease fences (on Cloud Hypervisor, with a
    /// writable disk on an NFS pool) fail over. Keep it comfortably above a
    /// transient network blip and a reboot: powering the host off stops all
    /// that it runs.
    #[serde(default = "default_ha_failover_grace_seconds")]
    pub failover_grace_seconds: u64,
    /// How often the HA monitor re-probes down hosts.
    #[serde(default = "default_ha_check_interval_seconds")]
    pub check_interval_seconds: u64,
    /// Minimum delay between failover attempts for the same VM (e.g. while
    /// waiting for capacity to free up).
    #[serde(default = "default_ha_retry_cooldown_seconds")]
    pub retry_cooldown_seconds: u64,
}

impl Default for HaSettings {
    fn default() -> Self {
        Self {
            enabled: default_ha_enabled(),
            failover_grace_seconds: default_ha_failover_grace_seconds(),
            check_interval_seconds: default_ha_check_interval_seconds(),
            retry_cooldown_seconds: default_ha_retry_cooldown_seconds(),
        }
    }
}

fn default_ha_enabled() -> bool {
    true
}

fn default_ha_failover_grace_seconds() -> u64 {
    60
}

fn default_ha_check_interval_seconds() -> u64 {
    15
}

fn default_ha_retry_cooldown_seconds() -> u64 {
    120
}

/// Where hosts share the images they make of OCI images.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ImageSettings {
    /// A registry that keeps the EROFS images hosts build, as
    /// `http://host[:port]` or `https://host[:port]`: a host downloads an
    /// image another host built instead of building it again. Unset, every
    /// host builds its own. Overridden by IMAGES_REGISTRY_URL.
    #[serde(default)]
    pub registry_url: Option<String>,
}

/// Where suspended VMs are kept besides their hosts' disks.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct SuspendSettings {
    /// The name of an NFS storage pool that hosts copy the VMs they suspended
    /// to, for another host that has the pool to wake one whose own is down or
    /// full. Only VMs whose disks are all on shared storage are copied, each
    /// about the size of the memory its guest uses. Unset, a suspended VM
    /// wakes only where it was suspended. Overridden by SUSPEND_COPY_POOL.
    #[serde(default)]
    pub copy_pool: Option<String>,
}

/// HTTP from outside to the servers in VMs' guests
/// ([`crate::handlers::ingress`]).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct IngressSettings {
    /// The domain whose hostnames name VMs' ports: `<port>-<VM>.<domain>`.
    /// Unset, there is no ingress. Overridden by INGRESS_DOMAIN.
    #[serde(default)]
    pub domain: Option<String>,
    /// The port the ingress listens on, on the API's address. Overridden by
    /// INGRESS_PORT.
    #[serde(default = "default_ingress_port")]
    pub port: u16,
}

impl Default for IngressSettings {
    fn default() -> Self {
        Self {
            domain: None,
            port: default_ingress_port(),
        }
    }
}

fn default_ingress_port() -> u16 {
    8001
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, utoipa::ToSchema)]
pub struct VmRunSettings {
    #[serde(default = "default_reaper_interval_secs")]
    pub reaper_interval_secs: u64,
    #[serde(default = "default_pool_manager_interval_secs")]
    pub pool_manager_interval_secs: u64,
    #[serde(default = "default_ready_watcher_interval_secs")]
    pub ready_watcher_interval_secs: u64,
    #[serde(default = "default_ready_watcher_max_attempts")]
    pub ready_watcher_max_attempts: u32,
}

impl Default for VmRunSettings {
    fn default() -> Self {
        Self {
            reaper_interval_secs: default_reaper_interval_secs(),
            pool_manager_interval_secs: default_pool_manager_interval_secs(),
            ready_watcher_interval_secs: default_ready_watcher_interval_secs(),
            ready_watcher_max_attempts: default_ready_watcher_max_attempts(),
        }
    }
}

fn default_reaper_interval_secs() -> u64 {
    10
}

fn default_pool_manager_interval_secs() -> u64 {
    10
}

fn default_ready_watcher_interval_secs() -> u64 {
    2
}

fn default_ready_watcher_max_attempts() -> u32 {
    150
}

#[derive(serde::Deserialize, Debug)]
struct VmDefaultsSettingsRaw {
    pub kernel: String,
    pub firmware: Option<String>,
    pub initramfs: Option<String>,
    pub cmdline: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(from = "VmDefaultsSettingsRaw")]
pub struct VmDefaultsSettings {
    pub kernel: Arc<str>,
    pub firmware: Option<Arc<str>>,
    pub initramfs: Option<Arc<str>>,
    pub cmdline: Arc<str>,
}

impl From<VmDefaultsSettingsRaw> for VmDefaultsSettings {
    fn from(raw: VmDefaultsSettingsRaw) -> Self {
        Self {
            kernel: Arc::from(raw.kernel),
            firmware: raw.firmware.map(Arc::from),
            initramfs: raw.initramfs.map(Arc::from),
            cmdline: Arc::from(raw.cmdline),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, utoipa::ToSchema)]
pub struct AuthSettings {
    /// Master switch for API token authentication.
    #[serde(default)]
    pub enabled: bool,
    /// Static bearer tokens accepted by the API.
    #[serde(default)]
    pub tokens: Vec<String>,
}

#[derive(serde::Deserialize, Debug, Default)]
pub struct TelemetrySettings {
    /// Enable OpenTelemetry export (requires the `otel` feature at compile time)
    #[serde(default)]
    pub otel_enabled: bool,
    /// OTLP HTTP endpoint (default: http://localhost:4318).
    /// Overridden by OTEL_EXPORTER_OTLP_ENDPOINT env var.
    #[serde(default = "default_otlp_endpoint")]
    pub otlp_endpoint: String,
}

fn default_otlp_endpoint() -> String {
    "http://localhost:4318".to_string()
}

#[derive(serde::Deserialize, Debug)]
pub struct Settings {
    pub database: DatabaseSettings,
    pub application: ApplicationSettings,
    pub vm_defaults: VmDefaultsSettings,
    #[serde(default)]
    pub scheduling: SchedulingSettings,
    #[serde(default)]
    pub vm_run: VmRunSettings,
    #[serde(default)]
    pub images: ImageSettings,
    #[serde(default)]
    pub suspend: SuspendSettings,
    #[serde(default)]
    pub ingress: IngressSettings,
    #[serde(default)]
    pub ha: HaSettings,
    #[serde(default)]
    pub telemetry: TelemetrySettings,
    #[serde(default)]
    pub auth: AuthSettings,
    /// Directory with the control plane's TLS files for qarax-node's gRPC API
    /// (see [`crate::grpc_client::NodeTls::load`]). Overridden by NODE_TLS_DIR.
    pub node_tls_dir: std::path::PathBuf,
    /// Directory with the UI's build for the browser (`make ui-web`), served
    /// at `/ui`. Overridden by UI_DIR.
    pub ui_dir: std::path::PathBuf,
}

#[derive(serde::Deserialize, Debug, Clone)]
pub struct DatabaseSettings {
    pub username: String,
    pub password: SecretString,
    pub port: u16,
    pub host: String,

    #[serde(rename = "database_name")]
    pub name: String,

    pub max_connections: u32,
}

impl DatabaseSettings {
    pub fn without_db(&self) -> PgConnectOptions {
        PgConnectOptions::new()
            .host(&self.host)
            .username(&self.username)
            .password(self.password.expose_secret())
            .port(self.port)
            // TODO change at some point
            .ssl_mode(PgSslMode::Prefer)
    }

    pub fn with_db(&self) -> PgConnectOptions {
        self.without_db().database(&self.name)
    }

    pub fn connection_string(&self) -> String {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            self.username,
            self.password.expose_secret(),
            self.host,
            self.port,
            self.name
        )
    }

    pub fn connection_string_without_db(&self) -> String {
        format!(
            "postgres://{}:{}@{}:{}",
            self.username,
            self.password.expose_secret(),
            self.host,
            self.port
        )
    }
}

pub fn get_configuration() -> Result<Settings, config::ConfigError> {
    // Prefer QARAX_CONFIG_DIR for runtime override (e.g. Docker where CARGO_MANIFEST_DIR is build-path)
    let configuration_directory = if let Ok(dir) = std::env::var("QARAX_CONFIG_DIR") {
        Path::new(&dir).to_path_buf()
    } else {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/..")).join("configuration")
    };
    let environment: Environment = std::env::var("APP_ENVIRONMENT")
        .unwrap_or_else(|_| "local".into())
        .try_into()
        .expect("Failed to parse APP_ENVIRONMENT.");
    let environment_filename = format!("{}.yaml", environment.as_str());
    let settings = config::Config::builder()
        .add_source(config::File::from(
            configuration_directory.join("base.yaml"),
        ))
        .add_source(config::File::from(
            configuration_directory.join(environment_filename),
        ))
        // Override database settings from environment variables if set
        .set_override_option("database.host", std::env::var("DATABASE_HOST").ok())?
        .set_override_option("database.port", std::env::var("DATABASE_PORT").ok())?
        .set_override_option("database.username", std::env::var("DATABASE_USERNAME").ok())?
        .set_override_option("database.password", std::env::var("DATABASE_PASSWORD").ok())?
        .set_override_option(
            "database.database_name",
            std::env::var("DATABASE_NAME").ok(),
        )?
        // Override vm_defaults from environment variables if set and non-empty
        // (empty string means "not set" — fall back to yaml defaults)
        .set_override_option(
            "vm_defaults.kernel",
            std::env::var("VM_KERNEL").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "vm_defaults.initramfs",
            std::env::var("VM_INITRAMFS").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "vm_defaults.cmdline",
            std::env::var("VM_CMDLINE").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "vm_defaults.firmware",
            std::env::var("VM_FIRMWARE").ok().filter(|s| !s.is_empty()),
        )?
        // Override scheduling settings from environment variables if set and non-empty
        .set_override_option(
            "scheduling.disk_headroom_bytes",
            std::env::var("SCHEDULING_DISK_HEADROOM_BYTES")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "scheduling.memory_health_floor_ratio",
            std::env::var("SCHEDULING_MEMORY_HEALTH_FLOOR_RATIO")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "scheduling.cpu_load_ratio",
            std::env::var("SCHEDULING_CPU_LOAD_RATIO")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "images.registry_url",
            std::env::var("IMAGES_REGISTRY_URL")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "suspend.copy_pool",
            std::env::var("SUSPEND_COPY_POOL")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ingress.domain",
            std::env::var("INGRESS_DOMAIN")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ingress.port",
            std::env::var("INGRESS_PORT").ok().filter(|s| !s.is_empty()),
        )?
        // Override HA settings from environment variables if set and non-empty
        .set_override_option(
            "ha.enabled",
            std::env::var("HA_ENABLED").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ha.failover_grace_seconds",
            std::env::var("HA_FAILOVER_GRACE_SECONDS")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ha.check_interval_seconds",
            std::env::var("HA_CHECK_INTERVAL_SECONDS")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ha.retry_cooldown_seconds",
            std::env::var("HA_RETRY_COOLDOWN_SECONDS")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        // Override telemetry settings from environment variables
        .set_override_option(
            "telemetry.otel_enabled",
            std::env::var("OTEL_ENABLED").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "telemetry.otlp_endpoint",
            std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .ok()
                .filter(|s| !s.is_empty()),
        )?
        // Override auth settings from environment variables if set and non-empty
        .set_override_option(
            "auth.enabled",
            std::env::var("AUTH_ENABLED").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "auth.tokens",
            std::env::var("AUTH_TOKENS")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                }),
        )?
        .set_override_option(
            "node_tls_dir",
            std::env::var("NODE_TLS_DIR").ok().filter(|s| !s.is_empty()),
        )?
        .set_override_option(
            "ui_dir",
            std::env::var("UI_DIR").ok().filter(|s| !s.is_empty()),
        )?
        .build()?;
    let settings = settings.try_deserialize::<Settings>()?;
    for (key, ratio) in [
        (
            "memory_health_floor_ratio",
            settings.scheduling.memory_health_floor_ratio,
        ),
        (
            "unmeasured_memory_ratio",
            settings.scheduling.unmeasured_memory_ratio,
        ),
    ] {
        if !(0.0..=1.0).contains(&ratio) {
            return Err(config::ConfigError::Message(format!(
                "scheduling.{key} must be between 0 and 1, not {ratio}"
            )));
        }
    }
    if let Some(url) = &settings.images.registry_url {
        let host = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
            .map(|host| host.trim_end_matches('/'));
        if !host.is_some_and(|host| !host.is_empty() && !host.contains('/')) {
            return Err(config::ConfigError::Message(format!(
                "images.registry_url must be http://host[:port] or https://host[:port], not {url}"
            )));
        }
    }
    Ok(settings)
}

pub fn default_control_plane_architecture() -> String {
    current_architecture()
}
pub enum Environment {
    Local,
    Production,
}

impl Environment {
    pub fn as_str(&self) -> &'static str {
        match self {
            Environment::Local => "local",
            Environment::Production => "production",
        }
    }
}

impl TryFrom<String> for Environment {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.to_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "production" => Ok(Self::Production),
            other => Err(format!(
                "{} is not a supported environment. Use either `local` or `production`.",
                other
            )),
        }
    }
}
