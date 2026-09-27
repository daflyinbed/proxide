use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub database: DatabaseConfig,
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub log: LogConfig,
    pub worker: WorkerConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub search: SearchConfig,
    #[serde(default)]
    pub cdn: CdnConfig,
    #[serde(default)]
    pub storage_gc: StorageGcConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseConfig {
    pub uri: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    20
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    #[serde(default = "default_binding")]
    pub binding: String,
    pub port: u16,
    pub root_url: String,
    #[serde(default = "default_tarball_cache_dir")]
    pub tarball_cache_dir: String,
}

impl ServerConfig {
    pub fn full_url(&self) -> String {
        format!("{}:{}", self.binding, self.port)
    }
}

fn default_binding() -> String {
    "localhost".to_string()
}

fn default_tarball_cache_dir() -> String {
    "/tmp/proxide-tarballs".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub enum StorageConfig {
    Local(LocalConfig),
    S3(S3Config),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalConfig {
    pub directory: String,
    #[serde(default = "default_true")]
    pub compress_json: bool,
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3Config {
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub bucket_name: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub with_virtual_hosted_style_request: bool,
    #[serde(default = "default_true")]
    pub compress_json: bool,
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
}

fn default_true() -> bool {
    true
}

fn default_zstd_level() -> i32 {
    3
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogConfig {
    pub level: LogLevel,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<LogLevel> for logforth::record::Level {
    fn from(val: LogLevel) -> Self {
        match val {
            LogLevel::Error => logforth::record::Level::Error,
            LogLevel::Warn => logforth::record::Level::Warn,
            LogLevel::Info => logforth::record::Level::Info,
            LogLevel::Debug => logforth::record::Level::Debug,
            LogLevel::Trace => logforth::record::Level::Trace,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerConfig {
    #[serde(default = "default_upstream_registry")]
    pub upstream_registry: String,
    #[serde(default)]
    pub upstream_auth_token: String,
    #[serde(default = "default_changes_stream_url")]
    pub changes_stream_url: String,
    #[serde(default = "default_update_seq_url")]
    pub update_seq_url: String,
    #[serde(default = "default_poller_enabled")]
    pub poller_enabled: bool,
    #[serde(default = "default_cron_interval")]
    pub cron_interval_secs: u64,
    #[serde(default = "default_max_concurrent_syncs")]
    pub max_concurrent_syncs: usize,
    #[serde(default = "default_consumer_count")]
    pub consumer_count: usize,
    #[serde(default = "default_consumer_poll_interval_ms")]
    pub consumer_poll_interval_ms: u64,
    #[serde(default = "default_task_timeout_secs")]
    pub task_timeout_secs: u64,
    #[serde(default = "default_task_retention_days")]
    pub task_retention_days: u32,
    #[serde(default = "default_upstream_name")]
    pub upstream_name: String,
}

fn default_upstream_registry() -> String {
    "https://registry.npmjs.org".to_string()
}

fn default_changes_stream_url() -> String {
    "https://replicate.npmjs.com/_changes".to_string()
}

fn default_poller_enabled() -> bool {
    true
}

fn default_update_seq_url() -> String {
    "https://replicate.npmjs.com/".to_string()
}

fn default_cron_interval() -> u64 {
    60
}

fn default_max_concurrent_syncs() -> usize {
    10
}

fn default_consumer_count() -> usize {
    5
}

fn default_consumer_poll_interval_ms() -> u64 {
    500
}

fn default_task_timeout_secs() -> u64 {
    600
}

fn default_task_retention_days() -> u32 {
    7
}

fn default_upstream_name() -> String {
    "npmjs".to_string()
}

pub fn load_config(path: &str) -> Result<Config> {
    let content = std::fs::read_to_string(path)?;
    let config: Config = toml::from_str(&content)?;
    config.auth.namespace_policy()?;
    anyhow::ensure!(
        !config.worker.upstream_name.trim().is_empty(),
        "worker.upstreamName must not be empty"
    );
    Ok(config)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfig {
    #[serde(default)]
    pub cas_url: String,
    #[serde(default)]
    pub allow_scopes: Vec<String>,
    #[serde(default)]
    pub allow_publish_non_scope_package: bool,
    #[serde(default)]
    pub admins: Vec<String>,
}

impl AuthConfig {
    pub fn namespace_policy(&self) -> Result<crate::namespace::NamespacePolicy> {
        anyhow::ensure!(
            !self.allow_publish_non_scope_package,
            "allowPublishNonScopePackage is no longer supported; unscoped packages belong to upstream"
        );
        crate::namespace::NamespacePolicy::new(&self.allow_scopes)
    }

    pub fn is_cas_enabled(&self) -> bool {
        !self.cas_url.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchConfig {
    pub meili_url: String,
    pub meili_key: String,
    pub index_name: String,
    pub max_inflight: u32,
    pub search_window: usize,
    pub request_timeout_secs: u64,
    pub poll_interval_secs: u64,
    pub rebuild_timeout_secs: u64,
    pub refresh_interval_secs: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            meili_url: String::new(),
            meili_key: String::new(),
            index_name: "packages".into(),
            max_inflight: 32,
            search_window: 1000,
            request_timeout_secs: 30,
            poll_interval_secs: 2,
            rebuild_timeout_secs: 600,
            refresh_interval_secs: 3600,
        }
    }
}

impl SearchConfig {
    pub fn is_enabled(&self) -> bool {
        !self.meili_url.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CdnConfig {
    pub enabled: bool,
    pub max_tarball_size: u64,
    pub max_unpacked_size: u64,
    pub unpacked_dir: String,
    pub unpacked_max_bytes: u64,
    pub unpacked_eviction_interval_secs: u64,
}

fn default_max_unpacked_size() -> u64 {
    209_715_200
}

fn default_unpacked_dir() -> String {
    "./unpacked".to_string()
}

fn default_unpacked_max_bytes() -> u64 {
    53_687_091_200
}

fn default_unpacked_eviction_interval_secs() -> u64 {
    30
}

impl CdnConfig {
    pub fn unpacked_low_watermark_bytes(&self) -> u64 {
        self.unpacked_max_bytes / 100 * 90
    }
}

impl Default for CdnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_tarball_size: 104_857_600,
            max_unpacked_size: default_max_unpacked_size(),
            unpacked_dir: default_unpacked_dir(),
            unpacked_max_bytes: default_unpacked_max_bytes(),
            unpacked_eviction_interval_secs: default_unpacked_eviction_interval_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StorageGcConfig {
    pub startup_enabled: bool,
    pub batch_size: u32,
    pub max_duration_secs: u64,
    pub min_age_secs: u64,
    pub full_scan_min_age_secs: u64,
}

impl Default for StorageGcConfig {
    fn default() -> Self {
        Self {
            startup_enabled: true,
            batch_size: 1000,
            max_duration_secs: 60,
            min_age_secs: 600,
            full_scan_min_age_secs: 86400,
        }
    }
}
