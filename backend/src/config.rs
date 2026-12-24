//! Configuration management.

use crate::paths::{DataPaths, PathConfig};
use crate::turn_credentials::{self, TurnAuth};
use figment::{
    providers::{Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Configuration structure that matches the TOML file format.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    server: ServerConfig,
    #[serde(default)]
    storage: StorageConfig,
    #[serde(default)]
    logging: LoggingConfig,
    #[serde(default)]
    discovery: DiscoveryConfig,
    #[serde(default)]
    ports: PortsConfig,
    #[serde(default)]
    cef: CefConfig,
    #[serde(default)]
    media: MediaConfig,
    #[serde(default)]
    relays: crate::relay::RelaysSection,
    #[serde(default)]
    network: NetworkConfig,
    #[serde(default)]
    debug: DebugConfig,
}

/// `[debug]` section: switches for testing aids. Everything here is off by
/// default and meant for test instances only.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DebugConfig {
    /// Let `POST /api/flows/{id}/debug/fault` make a named element fail.
    /// Default false. Never set it on a production instance.
    fault_injection: Option<bool>,
}

/// `[network]` section: the host and network Strom runs on.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct NetworkConfig {
    /// Whether a port Strom binds locally can be reached from outside. Default
    /// true. False in Kubernetes or behind NAT (a container on a bridge
    /// network), where listener modes cannot work.
    inbound_reachable: Option<bool>,
}

/// `[media]` section: downloading files from URLs into the media library.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct MediaConfig {
    /// Let URL downloads connect to loopback, private (RFC 1918, ULA),
    /// link-local and carrier-grade NAT addresses. For local and lab use: on
    /// a shared Strom it lets anyone who can call the API make the server
    /// fetch from its own network. Cloud metadata and unroutable addresses
    /// stay refused either way.
    #[serde(default)]
    download_allow_private_addresses: bool,
    /// Largest file a URL download may write, in bytes. Default 2 GiB.
    download_max_bytes: Option<u64>,
    /// Time allowed for one whole URL download, in seconds. Default 7200.
    download_timeout_seconds: Option<u64>,
}

/// `[ports]` section: the port numbers Strom administers and hands out.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PortsConfig {
    /// Each entry is a range (`"47100-47199"`) or a single port (`47250`), in
    /// either case expanded into the pool. Empty switches the pool off: a
    /// Strom nobody shares has no ports to administer, and a pool picked for
    /// it by default would only narrow which ports its own flows may bind.
    #[serde(default)]
    ports: Vec<PortConfigEntry>,
    /// Lifetime a reservation gets when the caller does not say.
    lease_ttl_seconds: Option<u64>,
    /// Whether to bind-probe a candidate port before handing it out.
    probe_before_handout: Option<bool>,
}

/// One entry in the configured port pool. TOML keeps quoted ranges as strings
/// and bare single ports as integers, so both forms must deserialize.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum PortConfigEntry {
    Port(u16),
    Spec(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ServerConfig {
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "default_ice_servers")]
    ice_servers: Vec<String>,
    #[serde(default = "default_ice_transport_policy")]
    ice_transport_policy: String,
    /// Secret shared with the TURN server, for time-limited credentials.
    /// Several may be given, separated by whitespace; the first one is used.
    #[serde(default)]
    turn_auth_secret: Option<String>,
    /// Lifetime of a credential handed to API clients.
    #[serde(default)]
    turn_credential_ttl_seconds: Option<u64>,
    /// Lifetime of a credential used by Strom's own pipelines.
    #[serde(default)]
    turn_server_credential_ttl_seconds: Option<u64>,
    /// CORS allowed origins. If empty, allows any origin.
    #[serde(default)]
    cors_allowed_origins: Vec<String>,
    /// Path to TLS certificate file (PEM format).
    #[serde(default)]
    tls_cert: Option<PathBuf>,
    /// Path to TLS private key file (PEM format).
    #[serde(default)]
    tls_key: Option<PathBuf>,
}

fn default_ice_servers() -> Vec<String> {
    vec!["stun:stun.l.google.com:19302".to_string()]
}

fn default_ice_transport_policy() -> String {
    "all".to_string()
}

/// Normalize an ICE server URL to RFC 7064/7065 format.
/// Converts GStreamer-style URLs (stun://, turn://) to standard format (stun:, turn:).
fn normalize_ice_server_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("stun://") {
        format!("stun:{}", rest)
    } else if let Some(rest) = url.strip_prefix("turn://") {
        format!("turn:{}", rest)
    } else if let Some(rest) = url.strip_prefix("turns://") {
        format!("turns:{}", rest)
    } else {
        url.to_string()
    }
}

/// Normalize a list of ICE server URLs to RFC format.
fn normalize_ice_servers(servers: Vec<String>) -> Vec<String> {
    servers
        .into_iter()
        .map(|s| normalize_ice_server_url(&s))
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StorageConfig {
    database_url: Option<String>,
    data_dir: Option<PathBuf>,
    flows_path: Option<PathBuf>,
    blocks_path: Option<PathBuf>,
    media_path: Option<PathBuf>,
    cef_cache_path: Option<PathBuf>,
}

/// CEF/Chromium settings for the `cefsrc` browsers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CefConfig {
    /// Chromium remote debugging port. Unset means Strom picks a free one.
    ///
    /// Strom opens the port with or without authentication: it guards
    /// every page through it. Remote control links go through it too, but are
    /// only handed out when authentication is configured. Nothing outside
    /// Strom connects to it, so this only pins the number.
    ///
    /// The port carries the Chrome DevTools Protocol, which is full control of
    /// the browser process: arbitrary JavaScript, arbitrary navigation
    /// including `file://`, and every cookie. Chromium binds it to loopback;
    /// keep it there and reach it through the authenticated API instead.
    #[serde(default)]
    debug_port: Option<u16>,
    /// Serve the Chromium DevTools application instead of the remote control
    /// page, and stop filtering the protocol.
    ///
    /// The remote control page needs a picture, clicks and keystrokes, and the
    /// proxy allows nothing else. DevTools needs the whole protocol, which is
    /// arbitrary JavaScript, arbitrary navigation including `file://`, and
    /// every cookie in the profile - so turning this on makes a link full
    /// control of the browser and of what it can read on this host.
    #[serde(default)]
    full_devtools: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LoggingConfig {
    /// Path to log file (if set, logs will be written to file in addition to stdout)
    log_file: Option<PathBuf>,
    /// Log level (trace, debug, info, warn, error)
    /// If not set, uses RUST_LOG environment variable or defaults to "info"
    log_level: Option<String>,
    /// Stdout log format ("compact" or "json"). Raw string so blank values fall back to the
    /// default instead of a deserialize error (same pattern as `log_file` / `log_level`).
    stdout_log_format: Option<String>,
    /// Emit selected StromEvent lifecycle/error events as structured tracing logs.
    #[serde(default)]
    structured_events: bool,
    /// Include high-frequency events (meters, stats, ...) in structured event logs.
    #[serde(default)]
    include_high_frequency_events: bool,
}

/// Stdout log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable, single-line-per-event output (current default behavior).
    #[default]
    Compact,
    /// Structured JSON output, one object per line, suitable for log collectors.
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiscoveryConfig {
    /// SAP multicast addresses to listen on and announce to.
    /// Default: ["239.255.255.255", "224.2.127.254"] (AES67 + global scope)
    #[serde(default = "default_sap_multicast_addresses")]
    sap_multicast_addresses: Vec<String>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            sap_multicast_addresses: default_sap_multicast_addresses(),
        }
    }
}

fn default_sap_multicast_addresses() -> Vec<String> {
    vec![
        "239.255.255.255".to_string(), // AES67/Dante (admin-scoped)
        "224.2.127.254".to_string(),   // Global scope (broadcast)
    ]
}

/// Environment variables that map to a scalar config key.
///
/// These have to be listed explicitly. A generic `Env::prefixed("STROM_")`
/// provider splits the variable name on every underscore, which only produces
/// the right key for single-word fields: `STROM_SERVER_ICE_TRANSPORT_POLICY`
/// becomes `server.ice.transport.policy`, which no field matches, so the
/// variable is silently ignored.
const SCALAR_ENV_VARS: &[(&str, &str)] = &[
    (
        "STROM_SERVER_ICE_TRANSPORT_POLICY",
        "server.ice_transport_policy",
    ),
    ("STROM_TURN_AUTH_SECRET", "server.turn_auth_secret"),
    ("STROM_TLS_CERT", "server.tls_cert"),
    ("STROM_TLS_KEY", "server.tls_key"),
    ("STROM_STORAGE_DATABASE_URL", "storage.database_url"),
    ("STROM_STORAGE_DATA_DIR", "storage.data_dir"),
    ("STROM_STORAGE_FLOWS_PATH", "storage.flows_path"),
    ("STROM_STORAGE_BLOCKS_PATH", "storage.blocks_path"),
    ("STROM_STORAGE_MEDIA_PATH", "storage.media_path"),
    ("STROM_STORAGE_CEF_CACHE_PATH", "storage.cef_cache_path"),
    ("STROM_LOGGING_LOG_FILE", "logging.log_file"),
    ("STROM_LOGGING_LOG_LEVEL", "logging.log_level"),
];

/// Environment variables that map to a list config key, comma-separated.
const LIST_ENV_VARS: &[(&str, &str)] = &[
    ("STROM_SERVER_ICE_SERVERS", "server.ice_servers"),
    (
        "STROM_SERVER_CORS_ALLOWED_ORIGINS",
        "server.cors_allowed_origins",
    ),
    (
        "STROM_DISCOVERY_SAP_MULTICAST_ADDRESSES",
        "discovery.sap_multicast_addresses",
    ),
];

/// Splits a comma-separated environment variable into non-empty entries.
fn split_list_env(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn default_port() -> u16 {
    strom_types::DEFAULT_PORT
}

/// Application configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Port to listen on
    pub port: u16,
    /// Data directory the storage paths default to
    pub data_dir: PathBuf,
    /// Path to flows storage file (used if database_url is None)
    pub flows_path: PathBuf,
    /// Path to blocks storage file
    pub blocks_path: PathBuf,
    /// Path to media files directory
    pub media_path: PathBuf,
    /// Directory holding the CEF/Chromium profile used by `cefsrc`
    pub cef_cache_path: PathBuf,
    /// Chromium remote debugging port for `cefsrc`, or `None` when disabled
    pub cef_debug_port: Option<u16>,
    /// Hand out the Chromium DevTools application rather than the restricted
    /// remote control page. See `CefConfig::full_devtools`.
    pub cef_full_devtools: bool,
    /// PostgreSQL database URL (if set, PostgreSQL is used instead of JSON files)
    /// Format: postgresql://user:password@host/database_name
    pub database_url: Option<String>,
    /// Path to log file (if set, logs will be written to file in addition to stdout)
    pub log_file: Option<PathBuf>,
    /// Log level (if set, overrides RUST_LOG environment variable)
    pub log_level: Option<String>,
    /// Stdout log format: compact (human-readable) or JSON (structured)
    pub stdout_log_format: LogFormat,
    /// Emit selected StromEvent lifecycle/error events as structured tracing logs
    pub structured_events: bool,
    /// Include high-frequency events (meters, stats, ...) in structured event logs
    pub include_high_frequency_events: bool,
    /// ICE servers for WebRTC NAT traversal (STUN/TURN)
    /// Format: stun:host:port or turn:user:pass@host:port
    pub ice_servers: Vec<String>,
    /// ICE transport policy for WebRTC connections
    /// "all" (default) = use all candidate types (host, srflx, relay)
    /// "relay" = only use TURN relay candidates
    pub ice_transport_policy: String,
    /// Mints credentials for TURN URLs that have none. `None` without a secret.
    pub turn_auth: Option<TurnAuth>,
    /// SAP multicast addresses to listen on and announce to.
    /// Default: ["239.255.255.255", "224.2.127.254"] (AES67 + global scope)
    pub sap_multicast_addresses: Vec<String>,
    /// CORS allowed origins. If empty, allows any origin.
    pub cors_allowed_origins: Vec<String>,
    /// Path to TLS certificate file (PEM format). Enables HTTPS when paired with tls_key.
    pub tls_cert: Option<PathBuf>,
    /// Path to TLS private key file (PEM format). Enables HTTPS when paired with tls_cert.
    pub tls_key: Option<PathBuf>,
    /// Port numbers the pool may hand out. Empty switches the pool off.
    pub pool_ports: std::collections::BTreeSet<u16>,
    /// Lifetime a reservation gets when the caller does not say.
    pub port_lease_ttl_seconds: u64,
    /// Whether to bind-probe a candidate port before handing it out.
    pub probe_before_handout: bool,
    /// Let URL downloads into the media library reach private and local addresses.
    pub media_download_allow_private_addresses: bool,
    /// Largest file a URL download may write, in bytes.
    pub media_download_max_bytes: u64,
    /// Time allowed for one whole URL download, in seconds.
    pub media_download_timeout_seconds: u64,
    /// Named relays per protocol for `<proto>+relay://` URIs (`[relays]`,
    /// `STROM_<PROTO>_RELAY_*`).
    pub relays: crate::relay::Relays,
    /// Whether a port Strom binds locally can be reached from outside.
    pub inbound_reachable: bool,
    /// Whether the fault injection route is on (`[debug] fault_injection`,
    /// `STROM_DEBUG_FAULT_INJECTION`). Testing only.
    pub debug_fault_injection: bool,
}

/// Expand the `[ports] ports` entries into the pool.
///
/// A range is notation: `"47100-47199"` and `47250` both land in the same set,
/// which is what lets an operator punch a hole in a range by listing the
/// pieces around it. An empty list means no pool at all — never a silent
/// default range.
fn pool_ports(entries: &[PortConfigEntry]) -> anyhow::Result<std::collections::BTreeSet<u16>> {
    let mut ports = std::collections::BTreeSet::new();
    for entry in entries {
        let spec = match entry {
            PortConfigEntry::Port(port) => port.to_string(),
            PortConfigEntry::Spec(spec) => spec.trim().to_string(),
        };
        if spec.is_empty() {
            continue;
        }
        let expanded = strom_types::ports::parse_port_spec(&spec)
            .map_err(|e| anyhow::anyhow!("invalid ports.ports entry '{spec}': {e}"))?;
        ports.extend(expanded);
    }
    Ok(ports)
}

/// A configured value that must be above zero, or the default when unset.
fn positive(key: &str, configured: Option<u64>, default: u64) -> anyhow::Result<u64> {
    match configured {
        Some(0) => anyhow::bail!("{key} must be greater than 0"),
        Some(value) => Ok(value),
        None => Ok(default),
    }
}

fn port_lease_ttl(configured: Option<u64>) -> anyhow::Result<u64> {
    let ttl = configured.unwrap_or(strom_types::ports::DEFAULT_PORT_LEASE_TTL_SECS);
    if ttl == 0 || ttl > strom_types::ports::MAX_PORT_LEASE_TTL_SECS {
        anyhow::bail!(
            "ports.lease_ttl_seconds / STROM_PORT_LEASE_TTL must be between 1 and {}, got {ttl}",
            strom_types::ports::MAX_PORT_LEASE_TTL_SECS
        );
    }
    Ok(ttl)
}

/// A blank path is not a path. Blank environment variables are gone before
/// this runs (see `strom_types::env`), but a config file can carry
/// `tls_cert = ""` just as easily.
fn non_blank_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|p| !p.to_string_lossy().trim().is_empty())
}

/// Parse the raw `logging.stdout_log_format` config value. A blank or absent value falls back to
/// the default (`compact`) rather than a deserialize error — matching the blank-value
/// handling already applied to `log_file` and `log_level`. Anything other than `"compact"`
/// or `"json"` (case-insensitive) is rejected with a clear error instead of silently
/// defaulting, so a typo doesn't go unnoticed.
fn parse_stdout_log_format(value: Option<String>) -> anyhow::Result<LogFormat> {
    let normalized = strom_types::env::non_blank(value).map(|s| s.to_lowercase());
    match normalized.as_deref() {
        None => Ok(LogFormat::default()),
        Some("compact") => Ok(LogFormat::Compact),
        Some("json") => Ok(LogFormat::Json),
        Some(other) => {
            anyhow::bail!(
                "invalid logging.stdout_log_format '{other}': expected \"compact\" or \"json\""
            )
        }
    }
}

impl Config {
    /// Load configuration with full priority chain: CLI args > env vars > config files > defaults.
    ///
    /// This is the recommended way to load configuration, as it supports config files.
    /// Config files are searched in this order:
    /// 1. `.strom.toml` in current directory
    /// 2. `config.toml` in user config directory (~/.config/strom/ on Linux)
    #[allow(clippy::too_many_arguments)]
    pub fn from_figment(
        port: Option<u16>,
        data_dir: Option<PathBuf>,
        flows_path: Option<PathBuf>,
        blocks_path: Option<PathBuf>,
        media_path: Option<PathBuf>,
        cef_cache_path: Option<PathBuf>,
        database_url: Option<String>,
        tls_cert: Option<PathBuf>,
        tls_key: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        // Find config file paths
        let local_config = std::env::current_dir().ok().map(|d| d.join(".strom.toml"));
        let user_config = directories::ProjectDirs::from("", "", "strom")
            .map(|dirs| dirs.config_dir().join("config.toml"));

        // Build figment with priority: defaults < user config < local config < env vars < CLI args
        let mut figment = Figment::new();

        // 1. Start with defaults
        figment = figment.merge(Serialized::defaults(ConfigFile {
            server: ServerConfig {
                port: strom_types::DEFAULT_PORT,
                ice_servers: default_ice_servers(),
                ice_transport_policy: default_ice_transport_policy(),
                turn_auth_secret: None,
                turn_credential_ttl_seconds: None,
                turn_server_credential_ttl_seconds: None,
                cors_allowed_origins: Vec::new(),
                tls_cert: None,
                tls_key: None,
            },
            storage: StorageConfig::default(),
            logging: LoggingConfig::default(),
            discovery: DiscoveryConfig::default(),
            ports: PortsConfig::default(),
            cef: CefConfig::default(),
            media: MediaConfig::default(),
            relays: Default::default(),
            network: NetworkConfig::default(),
            debug: DebugConfig::default(),
        }));

        // 2. Merge user config file if it exists
        if let Some(ref path) = user_config {
            if path.exists() {
                figment = figment.merge(Toml::file(path));
            }
        }

        // 3. Merge local config file if it exists
        if let Some(ref path) = local_config {
            if path.exists() {
                figment = figment.merge(Toml::file(path));
            }
        }

        // 4. Merge environment variables (STROM_* prefix).
        //
        // Every key is mapped explicitly. A generic provider that splits the
        // variable name on underscores cannot express a field name that itself
        // contains one, and figment does not parse comma-separated lists.
        if let Some(port) = strom_types::env::var_opt("STROM_SERVER_PORT") {
            let port: u16 = port
                .parse()
                .map_err(|_| anyhow::anyhow!("STROM_SERVER_PORT is not a valid port: {}", port))?;
            figment = figment.merge(Serialized::default("server.port", port));
        }
        if let Some(port) = strom_types::env::var_opt("STROM_CEF_DEBUG_PORT") {
            let port: u16 = port.parse().map_err(|_| {
                anyhow::anyhow!("STROM_CEF_DEBUG_PORT is not a valid port: {}", port)
            })?;
            figment = figment.merge(Serialized::default("cef.debug_port", port));
        }
        if let Some(value) = strom_types::env::var_opt("STROM_CEF_FULL_DEVTOOLS") {
            let on = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
            figment = figment.merge(Serialized::default("cef.full_devtools", on));
        }
        for (var, key) in SCALAR_ENV_VARS {
            if let Some(value) = strom_types::env::var_opt(var) {
                figment = figment.merge(Serialized::default(key, value));
            }
        }
        for (var, key) in LIST_ENV_VARS {
            if let Some(raw) = strom_types::env::var_opt(var) {
                let values = split_list_env(&raw);
                if !values.is_empty() {
                    figment = figment.merge(Serialized::default(key, values));
                }
            }
        }

        // 4d. Handle STROM_LOGGING_STDOUT_LOG_FORMAT / STROM_LOGGING_STRUCTURED_EVENTS /
        // STROM_LOGGING_INCLUDE_HIGH_FREQUENCY_EVENTS specially, for the same
        // reason as 4c: underscores in the field names break the split("_")
        // env mapping above.
        if let Some(format) = strom_types::env::var_opt("STROM_LOGGING_STDOUT_LOG_FORMAT") {
            figment = figment.merge(Serialized::default(
                "logging.stdout_log_format",
                format.to_lowercase(),
            ));
        }
        if let Some(val) = strom_types::env::var_opt("STROM_LOGGING_STRUCTURED_EVENTS") {
            if let Ok(enabled) = val.parse::<bool>() {
                figment = figment.merge(Serialized::default("logging.structured_events", enabled));
            }
        }
        if let Some(val) = strom_types::env::var_opt("STROM_LOGGING_INCLUDE_HIGH_FREQUENCY_EVENTS")
        {
            if let Ok(enabled) = val.parse::<bool>() {
                figment = figment.merge(Serialized::default(
                    "logging.include_high_frequency_events",
                    enabled,
                ));
            }
        }

        // 4e. Port pool settings, each named explicitly for the same reason.
        if let Some(raw) = strom_types::env::var_opt("STROM_PORTS") {
            let entries = split_list_env(&raw);
            if !entries.is_empty() {
                figment = figment.merge(Serialized::default("ports.ports", entries));
            }
        }
        if let Some(ttl) = strom_types::env::var_opt("STROM_PORT_LEASE_TTL") {
            let ttl: u64 = ttl
                .parse()
                .map_err(|_| anyhow::anyhow!("STROM_PORT_LEASE_TTL is not a number: {ttl}"))?;
            figment = figment.merge(Serialized::default("ports.lease_ttl_seconds", ttl));
        }
        if let Some(probe) = strom_types::env::var_opt("STROM_PORT_PROBE_BEFORE_HANDOUT") {
            let probe = match probe.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => anyhow::bail!(
                    "STROM_PORT_PROBE_BEFORE_HANDOUT must be true or false, got {probe}"
                ),
            };
            figment = figment.merge(Serialized::default("ports.probe_before_handout", probe));
        }

        // 4f. URL download settings, each named explicitly for the same reason.
        if let Some(value) =
            strom_types::env::var_opt("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES")
        {
            let allow = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => anyhow::bail!(
                    "STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES must be true or false, got {value}"
                ),
            };
            figment = figment.merge(Serialized::default(
                "media.download_allow_private_addresses",
                allow,
            ));
        }
        if let Some(value) = strom_types::env::var_opt("STROM_MEDIA_DOWNLOAD_MAX_BYTES") {
            let max: u64 = value.trim().parse().map_err(|_| {
                anyhow::anyhow!("STROM_MEDIA_DOWNLOAD_MAX_BYTES is not a number: {value}")
            })?;
            figment = figment.merge(Serialized::default("media.download_max_bytes", max));
        }
        if let Some(value) = strom_types::env::var_opt("STROM_MEDIA_DOWNLOAD_TIMEOUT_SECONDS") {
            let secs: u64 = value.trim().parse().map_err(|_| {
                anyhow::anyhow!("STROM_MEDIA_DOWNLOAD_TIMEOUT_SECONDS is not a number: {value}")
            })?;
            figment = figment.merge(Serialized::default("media.download_timeout_seconds", secs));
        }

        // 4g. Network settings, named explicitly for the same reason.
        if let Some(value) = strom_types::env::var_opt("STROM_INBOUND_REACHABLE") {
            let reachable = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => anyhow::bail!("STROM_INBOUND_REACHABLE must be true or false, got {value}"),
            };
            figment = figment.merge(Serialized::default("network.inbound_reachable", reachable));
        }

        // 4h. Testing aids, named explicitly for the same reason.
        if let Some(value) = strom_types::env::var_opt("STROM_DEBUG_FAULT_INJECTION") {
            let enabled = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    anyhow::bail!("STROM_DEBUG_FAULT_INJECTION must be true or false, got {value}")
                }
            };
            figment = figment.merge(Serialized::default("debug.fault_injection", enabled));
        }

        // 4i. TURN credential lifetimes, named explicitly for the same reason.
        for (var, key) in [
            (
                "STROM_TURN_CREDENTIAL_TTL",
                "server.turn_credential_ttl_seconds",
            ),
            (
                "STROM_TURN_SERVER_CREDENTIAL_TTL",
                "server.turn_server_credential_ttl_seconds",
            ),
        ] {
            if let Some(value) = strom_types::env::var_opt(var) {
                let secs: u64 = value
                    .trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("{var} is not a number: {value}"))?;
                figment = figment.merge(Serialized::default(key, secs));
            }
        }

        // 5. Merge CLI arguments (highest priority)
        if let Some(ref cert) = tls_cert {
            figment = figment.merge(Serialized::default("server.tls_cert", cert));
        }
        if let Some(ref key) = tls_key {
            figment = figment.merge(Serialized::default("server.tls_key", key));
        }
        if let Some(p) = port {
            figment = figment.merge(Serialized::default("server.port", p));
        }
        if let Some(ref dd) = data_dir {
            figment = figment.merge(Serialized::default("storage.data_dir", dd));
        }
        if let Some(ref fp) = flows_path {
            figment = figment.merge(Serialized::default("storage.flows_path", fp));
        }
        if let Some(ref bp) = blocks_path {
            figment = figment.merge(Serialized::default("storage.blocks_path", bp));
        }
        if let Some(ref mp) = media_path {
            figment = figment.merge(Serialized::default("storage.media_path", mp));
        }
        if let Some(ref cp) = cef_cache_path {
            figment = figment.merge(Serialized::default("storage.cef_cache_path", cp));
        }
        if let Some(ref db) = database_url {
            figment = figment.merge(Serialized::default("storage.database_url", db));
        }

        // Extract the configuration
        let config_file: ConfigFile = figment.extract()?;

        // Resolve data paths
        let path_config = PathConfig {
            data_dir: non_blank_path(config_file.storage.data_dir),
            flows_path: non_blank_path(config_file.storage.flows_path),
            blocks_path: non_blank_path(config_file.storage.blocks_path),
            media_path: non_blank_path(config_file.storage.media_path),
            cef_cache_path: non_blank_path(config_file.storage.cef_cache_path),
        };
        let data_paths = DataPaths::resolve(path_config)?;

        Ok(Self {
            port: config_file.server.port,
            data_dir: data_paths.data_dir,
            flows_path: data_paths.flows_path,
            blocks_path: data_paths.blocks_path,
            media_path: data_paths.media_path,
            cef_cache_path: data_paths.cef_cache_path,
            cef_debug_port: config_file.cef.debug_port,
            cef_full_devtools: config_file.cef.full_devtools,
            database_url: strom_types::env::non_blank(config_file.storage.database_url),
            log_file: non_blank_path(config_file.logging.log_file),
            log_level: strom_types::env::non_blank(config_file.logging.log_level),
            stdout_log_format: parse_stdout_log_format(config_file.logging.stdout_log_format)?,
            structured_events: config_file.logging.structured_events,
            include_high_frequency_events: config_file.logging.include_high_frequency_events,
            ice_servers: normalize_ice_servers(config_file.server.ice_servers),
            ice_transport_policy: config_file.server.ice_transport_policy,
            turn_auth: TurnAuth::from_settings(
                config_file.server.turn_auth_secret.as_deref(),
                positive(
                    "server.turn_credential_ttl_seconds",
                    config_file.server.turn_credential_ttl_seconds,
                    turn_credentials::DEFAULT_CLIENT_TTL_SECS,
                )?,
                positive(
                    "server.turn_server_credential_ttl_seconds",
                    config_file.server.turn_server_credential_ttl_seconds,
                    turn_credentials::DEFAULT_SERVER_TTL_SECS,
                )?,
            ),
            sap_multicast_addresses: config_file.discovery.sap_multicast_addresses,
            cors_allowed_origins: config_file.server.cors_allowed_origins,
            tls_cert: non_blank_path(config_file.server.tls_cert),
            tls_key: non_blank_path(config_file.server.tls_key),
            pool_ports: pool_ports(&config_file.ports.ports)?,
            port_lease_ttl_seconds: port_lease_ttl(config_file.ports.lease_ttl_seconds)?,
            probe_before_handout: config_file.ports.probe_before_handout.unwrap_or(true),
            media_download_allow_private_addresses: config_file
                .media
                .download_allow_private_addresses,
            media_download_max_bytes: positive(
                "media.download_max_bytes",
                config_file.media.download_max_bytes,
                strom_types::media_download::DEFAULT_MEDIA_DOWNLOAD_MAX_BYTES,
            )?,
            media_download_timeout_seconds: positive(
                "media.download_timeout_seconds",
                config_file.media.download_timeout_seconds,
                crate::media_download::DEFAULT_TOTAL_TIMEOUT_SECS,
            )?,
            // The relay variables are read here rather than merged into the
            // figment: relay names are map keys, and the SRT variables merge
            // into the file's relays field by field with their own rules.
            relays: crate::relay::Relays::from_settings(
                &config_file.relays,
                strom_types::env::var_opt,
            )?,
            inbound_reachable: config_file.network.inbound_reachable.unwrap_or(true),
            debug_fault_injection: config_file.debug.fault_injection.unwrap_or(false),
        })
    }

    /// The URL download settings this configuration asks for.
    pub fn media_download_settings(&self) -> crate::media_download::MediaDownloadSettings {
        crate::media_download::MediaDownloadSettings {
            allow_private_addresses: self.media_download_allow_private_addresses,
            max_bytes: self.media_download_max_bytes,
            total_timeout: std::time::Duration::from_secs(self.media_download_timeout_seconds),
            ..Default::default()
        }
    }

    /// Returns TLS config paths if both cert and key are provided.
    /// Returns error if only one of cert/key is set.
    pub fn tls_paths(&self) -> anyhow::Result<Option<(&PathBuf, &PathBuf)>> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => Ok(Some((cert, key))),
            (None, None) => Ok(None),
            (Some(_), None) => anyhow::bail!("--tls-cert provided but --tls-key is missing"),
            (None, Some(_)) => anyhow::bail!("--tls-key provided but --tls-cert is missing"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::fs;
    use tempfile::TempDir;

    /// Kubernetes sets `<SERVICE>_SERVICE_HOST`, `<SERVICE>_SERVICE_PORT` and
    /// `<SERVICE>_PORT_<n>_TCP*` for every Service in the namespace. No
    /// `STROM_` name in the backend or the shared types may have that form, or
    /// a Service named `strom` would configure Strom (#1266). Every
    /// `STROM_..._PORT` name must be one that the startup sweep checks, or a
    /// Service named after it stops Strom. Scans the source for string
    /// literals, so names built at runtime are not covered.
    #[test]
    fn no_strom_env_name_is_a_kubernetes_service_link_name() {
        fn scan(dir: &std::path::Path, offenders: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    scan(&path, offenders);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    // The env module names these forms in its own tests.
                    if path.ends_with("types/src/env.rs") {
                        continue;
                    }
                    let text = fs::read_to_string(&path).unwrap();
                    for (i, _) in text.match_indices("\"STROM_") {
                        let name: String = text[i + 1..]
                            .chars()
                            .take_while(|c| {
                                c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_'
                            })
                            .collect();
                        if strom_types::env::is_service_link_name(&name) {
                            offenders.push(format!("{} in {}", name, path.display()));
                        }
                        if name.ends_with("_PORT") && !strom_types::env::is_port_var(&name) {
                            offenders.push(format!(
                                "{} in {} is not checked for a service link value",
                                name,
                                path.display()
                            ));
                        }
                    }
                }
            }
        }

        for (key, _) in SCALAR_ENV_VARS.iter().chain(LIST_ENV_VARS) {
            assert!(!strom_types::env::is_service_link_name(key), "{key}");
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = Vec::new();
        scan(&root.join("src"), &mut offenders);
        scan(&root.join("..").join("types").join("src"), &mut offenders);
        assert!(offenders.is_empty(), "{offenders:#?}");
    }

    #[test]
    #[serial]
    fn test_from_figment_defaults() {
        // Clear any env vars that might have been set by other tests
        std::env::remove_var("STROM_SERVER_PORT");
        std::env::remove_var("STROM_PORT");
        std::env::remove_var("STROM_STORAGE_DATABASE_URL");
        std::env::remove_var("STROM_STORAGE_DATA_DIR");

        // Run in a temp directory to avoid picking up project .strom.toml
        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // Restore (ignore errors)
        let _ = std::env::set_current_dir(original_dir);

        assert_eq!(config.port, strom_types::DEFAULT_PORT);
        assert!(config.database_url.is_none());
        assert_eq!(config.stdout_log_format, LogFormat::Compact);
        assert!(!config.structured_events);
        assert!(!config.include_high_frequency_events);
    }

    #[test]
    #[serial]
    fn test_from_figment_parses_json_stdout_log_format() {
        std::env::remove_var("STROM_LOGGING_STDOUT_LOG_FORMAT");

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");
        fs::write(&config_file, "[logging]\nstdout_log_format = \"json\"\n").unwrap();

        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        let _ = std::env::set_current_dir(original_dir);

        assert_eq!(config.stdout_log_format, LogFormat::Json);
    }

    #[test]
    #[serial]
    fn test_from_figment_stdout_log_format_env_var() {
        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        std::env::set_var("STROM_LOGGING_STDOUT_LOG_FORMAT", "json");

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        let _ = std::env::set_current_dir(&original_dir);
        std::env::remove_var("STROM_LOGGING_STDOUT_LOG_FORMAT");

        assert_eq!(config.stdout_log_format, LogFormat::Json);
    }

    #[test]
    #[serial]
    fn test_from_figment_rejects_invalid_stdout_log_format() {
        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");
        fs::write(&config_file, "[logging]\nstdout_log_format = \"yaml\"\n").unwrap();

        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);

        let _ = std::env::set_current_dir(&original_dir);

        assert!(
            result.is_err(),
            "an unrecognized stdout_log_format must be a clear error, not a silent fallback"
        );
    }

    #[test]
    #[serial]
    fn test_from_figment_parses_structured_events() {
        std::env::remove_var("STROM_LOGGING_STRUCTURED_EVENTS");

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");
        fs::write(&config_file, "[logging]\nstructured_events = true\n").unwrap();

        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        let _ = std::env::set_current_dir(original_dir);

        assert!(config.structured_events);
        assert!(
            !config.include_high_frequency_events,
            "include_high_frequency_events must default to false independently"
        );
    }

    // Serialized with its neighbours: from_figment reads `.strom.toml` from the
    // process working directory, which those tests move into a TempDir and then
    // delete. Without the lock this test can pick up their config file and try to
    // create a data directory that is being torn down.
    #[test]
    #[serial]
    fn test_from_figment_cli_args_override() {
        let temp_dir = TempDir::new().unwrap();
        let flows = temp_dir.path().join("flows.json");
        let blocks = temp_dir.path().join("blocks.json");

        let config = Config::from_figment(
            Some(9000),
            None,
            Some(flows.clone()),
            Some(blocks.clone()),
            None,
            None,
            Some("postgresql://test".to_string()),
            None,
            None,
        )
        .unwrap();

        assert_eq!(config.port, 9000);
        assert_eq!(config.flows_path, flows);
        assert_eq!(config.blocks_path, blocks);
        assert_eq!(config.database_url, Some("postgresql://test".to_string()));
    }

    #[test]
    #[serial]
    fn test_from_figment_config_file() {
        // Clear any env vars that might interfere
        std::env::remove_var("STROM_SERVER_PORT");
        std::env::remove_var("STROM_STORAGE_DATABASE_URL");

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");

        // Create a test config file
        let config_content = r#"
[server]
port = 7777

[storage]
database_url = "postgresql://localhost/test"
"#;
        fs::write(&config_file, config_content).unwrap();

        // Change to temp directory to make config file discoverable
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // Restore original directory (ignore errors if it fails)
        let _ = std::env::set_current_dir(original_dir);

        assert_eq!(config.port, 7777);
        assert_eq!(
            config.database_url,
            Some("postgresql://localhost/test".to_string())
        );
    }

    /// A blank value must not look configured. `Some("")` for the database URL
    /// selected PostgreSQL storage and then failed to connect; blank TLS paths
    /// turned on HTTPS with nothing to serve it with. The environment is
    /// scrubbed in main, but a config file reaches the same fields.
    #[test]
    #[serial]
    fn test_from_figment_ignores_blank_values() {
        std::env::remove_var("STROM_SERVER_PORT");
        std::env::remove_var("STROM_STORAGE_DATABASE_URL");

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");

        let config_content = r#"
[server]
tls_cert = ""
tls_key = "   "

[storage]
database_url = ""
data_dir = ""

[logging]
log_file = ""
log_level = "   "
stdout_log_format = ""
"#;
        fs::write(&config_file, config_content).unwrap();

        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // The default with no config file at all. It depends on the
        // environment: inside a container it is ./data, elsewhere the
        // platform's data directory.
        let empty_dir = TempDir::new().unwrap();
        std::env::set_current_dir(&empty_dir).unwrap();
        let default =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        let _ = std::env::set_current_dir(original_dir);

        assert_eq!(
            config.database_url, None,
            "a blank database URL must leave JSON file storage in place"
        );
        assert_eq!(config.tls_cert, None);
        assert_eq!(config.tls_key, None);
        assert!(
            config.tls_paths().unwrap().is_none(),
            "blank TLS paths must not enable HTTPS"
        );
        assert_eq!(
            config.log_level, None,
            "a blank log level would build an EnvFilter with no directives, silencing the process"
        );
        assert_eq!(config.log_file, None);
        assert_eq!(
            config.stdout_log_format,
            LogFormat::Compact,
            "a blank stdout_log_format must fall back to the default instead of failing to parse"
        );
        assert_eq!(
            config.flows_path, default.flows_path,
            "a blank data dir must fall back to the default location"
        );
    }

    /// The same guard on the CLI layer. This is the shape the OSC failure
    /// actually took: clap reads a set-but-empty `STROM_DATABASE_URL` as a real
    /// value and hands `Some("")` straight to `from_figment`.
    #[test]
    #[serial]
    fn test_from_figment_ignores_blank_cli_database_url() {
        std::env::remove_var("STROM_STORAGE_DATABASE_URL");

        let config = Config::from_figment(
            None,
            None,
            None,
            None,
            None,
            None,
            Some(String::new()),
            Some(PathBuf::new()),
            Some(PathBuf::new()),
        )
        .unwrap();

        assert_eq!(config.database_url, None);
        assert_eq!(config.tls_cert, None);
        assert_eq!(config.tls_key, None);
    }

    #[test]
    #[serial]
    fn test_from_figment_env_vars_override_config_file() {
        // Save and clear any existing env vars
        let original_server_port = std::env::var("STROM_SERVER_PORT").ok();

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");

        // Create a test config file with port 7777
        fs::write(&config_file, "[server]\nport = 7777").unwrap();

        // Set environment variable to override (STROM_SERVER_PORT -> server.port)
        std::env::set_var("STROM_SERVER_PORT", "8888");

        // Change to temp directory
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // Restore (restore dir before temp_dir is dropped, ignore errors)
        let _ = std::env::set_current_dir(&original_dir);

        // Restore env vars
        if let Some(port) = original_server_port {
            std::env::set_var("STROM_SERVER_PORT", port);
        } else {
            std::env::remove_var("STROM_SERVER_PORT");
        }

        // Env var should override config file
        assert_eq!(config.port, 8888);
    }

    #[test]
    #[serial]
    fn test_from_figment_cli_overrides_env_and_config() {
        // Save any existing env vars
        let original_server_port = std::env::var("STROM_SERVER_PORT").ok();

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");

        // Create config file with port 7777
        fs::write(&config_file, "[server]\nport = 7777").unwrap();

        // Set env var to 8888
        std::env::set_var("STROM_SERVER_PORT", "8888");

        // Change to temp directory
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        // Pass CLI arg 9999
        let config =
            Config::from_figment(Some(9999), None, None, None, None, None, None, None, None)
                .unwrap();

        // Restore (restore dir before temp_dir is dropped, ignore errors)
        let _ = std::env::set_current_dir(&original_dir);

        // Restore env vars
        if let Some(port) = original_server_port {
            std::env::set_var("STROM_SERVER_PORT", port);
        } else {
            std::env::remove_var("STROM_SERVER_PORT");
        }

        // CLI should have highest priority
        assert_eq!(config.port, 9999);
    }

    #[test]
    #[serial]
    fn test_config_file_with_data_dir() {
        // Clear any env vars that might interfere
        std::env::remove_var("STROM_SERVER_PORT");
        std::env::remove_var("STROM_STORAGE_DATA_DIR");

        let temp_dir = TempDir::new().unwrap();
        let config_file = temp_dir.path().join(".strom.toml");
        let data_dir = temp_dir.path().join("custom_data");

        // Use forward slashes for TOML (works on all platforms)
        let data_dir_str = data_dir.display().to_string().replace('\\', "/");

        let config_content = format!(
            r#"
[server]
port = 8080

[storage]
data_dir = "{}"
"#,
            data_dir_str
        );
        fs::write(&config_file, config_content).unwrap();

        // Change to temp directory
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // Restore (ignore errors)
        let _ = std::env::set_current_dir(original_dir);

        assert!(config.flows_path.starts_with(&data_dir));
        assert!(config.blocks_path.starts_with(&data_dir));
    }

    #[test]
    #[serial]
    fn test_ice_servers_env_var() {
        // Save any existing env vars
        let original_ice_servers = std::env::var("STROM_SERVER_ICE_SERVERS").ok();

        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        // Set ICE servers env var (comma-separated)
        std::env::set_var(
            "STROM_SERVER_ICE_SERVERS",
            "stun:stun.example.com:3478,turn:user:pass@turn.example.com:3478",
        );

        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();

        // Restore
        let _ = std::env::set_current_dir(&original_dir);
        if let Some(ice) = original_ice_servers {
            std::env::set_var("STROM_SERVER_ICE_SERVERS", ice);
        } else {
            std::env::remove_var("STROM_SERVER_ICE_SERVERS");
        }

        assert_eq!(config.ice_servers.len(), 2);
        assert_eq!(config.ice_servers[0], "stun:stun.example.com:3478");
        assert_eq!(
            config.ice_servers[1],
            "turn:user:pass@turn.example.com:3478"
        );
    }

    /// Clears the TURN credential variables for the duration of a test.
    fn clear_turn_env() -> [EnvGuard; 3] {
        [
            EnvGuard::remove("STROM_TURN_AUTH_SECRET"),
            EnvGuard::remove("STROM_TURN_CREDENTIAL_TTL"),
            EnvGuard::remove("STROM_TURN_SERVER_CREDENTIAL_TTL"),
        ]
    }

    /// The expiry, in seconds from now, of what `auth` hands to a client and
    /// to a pipeline.
    fn turn_lifetimes(auth: &TurnAuth) -> (u64, u64) {
        let epoch = std::time::UNIX_EPOCH;
        let client = auth
            .client_ice_server("turn:turn.example.com:3478", epoch)
            .and_then(|s| s.username)
            .expect("minted");
        let server = auth
            .pipeline_ice_servers(&["turn:turn.example.com:3478".to_string()], epoch)
            .remove(0);
        let client = client.split_once(':').expect("expiry:id").0;
        let server = server
            .strip_prefix("turn:")
            .and_then(|s| s.split_once("%3A"))
            .expect("expiry%3Aid")
            .0;
        (client.parse().unwrap(), server.parse().unwrap())
    }

    #[test]
    #[serial]
    fn test_turn_auth_env_vars() {
        let _clear = clear_turn_env();
        assert!(config_from_env().turn_auth.is_none());

        let _secret = EnvGuard::set("STROM_TURN_AUTH_SECRET", "north south");
        let auth = config_from_env().turn_auth.expect("secret is set");
        assert_eq!(turn_lifetimes(&auth), (3600, 30 * 24 * 3600));

        let _client = EnvGuard::set("STROM_TURN_CREDENTIAL_TTL", "120");
        let _server = EnvGuard::set("STROM_TURN_SERVER_CREDENTIAL_TTL", "240");
        let auth = config_from_env().turn_auth.expect("secret is set");
        assert_eq!(turn_lifetimes(&auth), (120, 240));
    }

    #[test]
    #[serial]
    fn test_turn_credential_ttl_zero_is_rejected() {
        let _clear = clear_turn_env();
        let _ttl = EnvGuard::set("STROM_TURN_CREDENTIAL_TTL", "0");
        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let config = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(original_dir);
        assert!(config.is_err());
    }

    /// Restores an environment variable on drop so a failing assertion cannot
    /// leak it into the next test.
    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, original }
        }

        fn remove(key: &'static str) -> Self {
            let original = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.original.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// Loads a config from a temp directory, so a `.strom.toml` in the working
    /// directory cannot influence the result.
    fn config_from_env() -> Config {
        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let config = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(original_dir);
        config.unwrap()
    }

    /// Clears every relay variable for the duration of a test.
    fn clear_relay_env() -> [EnvGuard; 3] {
        [
            EnvGuard::remove("STROM_SRT_RELAY_PUBLIC"),
            EnvGuard::remove("STROM_SRT_RELAY_INTERNAL"),
            EnvGuard::remove("STROM_SRT_RELAYS"),
        ]
    }

    /// Loads a config with this `.strom.toml` from a temp directory.
    fn config_with_file(toml: &str) -> anyhow::Result<Config> {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join(".strom.toml"), toml).unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(original_dir);
        result
    }

    fn srt_relays(config: &Config) -> Vec<(String, String, Option<String>)> {
        config
            .relays
            .for_protocol(strom_types::relay::RelayProtocol::Srt)
            .iter()
            .map(|r| (r.name.clone(), r.public.clone(), r.internal.clone()))
            .collect()
    }

    fn relay(name: &str, public: &str, internal: Option<&str>) -> (String, String, Option<String>) {
        (name.into(), public.into(), internal.map(str::to_string))
    }

    #[test]
    #[serial]
    fn relays_are_off_by_default() {
        let _env = clear_relay_env();
        assert!(srt_relays(&config_from_env()).is_empty());
    }

    #[test]
    #[serial]
    fn env_vars_configure_the_default_relay() {
        let _env = clear_relay_env();
        let _public = EnvGuard::set("STROM_SRT_RELAY_PUBLIC", "srt.example.com:9000");
        assert_eq!(
            srt_relays(&config_from_env()),
            [relay("default", "srt.example.com:9000", None)]
        );

        let _internal = EnvGuard::set("STROM_SRT_RELAY_INTERNAL", "srt-splice:9000");
        assert_eq!(
            srt_relays(&config_from_env()),
            [relay(
                "default",
                "srt.example.com:9000",
                Some("srt-splice:9000")
            )]
        );
    }

    #[test]
    #[serial]
    fn env_var_configures_named_relays() {
        let _env = clear_relay_env();
        let _relays = EnvGuard::set(
            "STROM_SRT_RELAYS",
            "eu-north=srt-eu.example.com:9000,us=srt-us.example.com:9000|srt-splice-us:9000",
        );
        assert_eq!(
            srt_relays(&config_from_env()),
            [
                relay("eu-north", "srt-eu.example.com:9000", None),
                relay("us", "srt-us.example.com:9000", Some("srt-splice-us:9000")),
            ]
        );
    }

    #[test]
    #[serial]
    fn relays_from_the_file_and_env_overriding_it() {
        let _env = clear_relay_env();
        let toml = "[relays.srt.default]\n\
                    public = \"srt.example.com:9000\"\n\
                    internal = \"srt-splice:9000\"\n\
                    [relays.srt.eu-north]\n\
                    public = \"srt-eu.example.com:9000\"\n";
        assert_eq!(
            srt_relays(&config_with_file(toml).unwrap()),
            [
                relay("default", "srt.example.com:9000", Some("srt-splice:9000")),
                relay("eu-north", "srt-eu.example.com:9000", None),
            ]
        );

        let _relays = EnvGuard::set("STROM_SRT_RELAYS", "eu-north=srt-eu2.example.com:9000");
        assert_eq!(
            srt_relays(&config_with_file(toml).unwrap()),
            [
                relay("default", "srt.example.com:9000", Some("srt-splice:9000")),
                relay("eu-north", "srt-eu2.example.com:9000", None),
            ]
        );
    }

    #[test]
    #[serial]
    fn bad_relay_settings_fail_config_loading() {
        let _env = clear_relay_env();
        let err = config_with_file("[relays.srt.EU]\npublic = \"h:9000\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid relay name"), "{err}");

        let err = config_with_file("[relays.srt.eu]\ninternal = \"h:9000\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no public"), "{err}");

        let _public = EnvGuard::set("STROM_SRT_RELAY_PUBLIC", "srt-splice");
        let err = config_with_file("").unwrap_err().to_string();
        assert!(err.contains("STROM_SRT_RELAY_PUBLIC"), "{err}");
    }

    #[test]
    #[serial]
    fn test_ice_transport_policy_env_var() {
        let _guard = EnvGuard::set("STROM_SERVER_ICE_TRANSPORT_POLICY", "relay");

        assert_eq!(config_from_env().ice_transport_policy, "relay");
    }

    #[test]
    #[serial]
    fn test_cors_allowed_origins_env_var() {
        let _guard = EnvGuard::set(
            "STROM_SERVER_CORS_ALLOWED_ORIGINS",
            "https://a.example.com, https://b.example.com",
        );

        assert_eq!(
            config_from_env().cors_allowed_origins,
            vec![
                "https://a.example.com".to_string(),
                "https://b.example.com".to_string()
            ]
        );
    }

    #[test]
    #[serial]
    fn test_sap_multicast_addresses_env_var() {
        let _guard = EnvGuard::set(
            "STROM_DISCOVERY_SAP_MULTICAST_ADDRESSES",
            "239.0.0.1,239.0.0.2",
        );

        assert_eq!(
            config_from_env().sap_multicast_addresses,
            vec!["239.0.0.1".to_string(), "239.0.0.2".to_string()]
        );
    }

    #[test]
    #[serial]
    fn test_logging_env_vars() {
        let _level = EnvGuard::set("STROM_LOGGING_LOG_LEVEL", "debug");
        let _file = EnvGuard::set("STROM_LOGGING_LOG_FILE", "/tmp/strom-env-test.log");

        let config = config_from_env();

        assert_eq!(config.log_level.as_deref(), Some("debug"));
        assert_eq!(
            config.log_file,
            Some(PathBuf::from("/tmp/strom-env-test.log"))
        );
    }

    #[test]
    #[serial]
    fn test_storage_env_vars() {
        let temp_dir = TempDir::new().unwrap();
        let flows = temp_dir.path().join("custom-flows.json");
        let _db = EnvGuard::set(
            "STROM_STORAGE_DATABASE_URL",
            "postgresql://user:pass@db.example.com/strom",
        );
        let _flows = EnvGuard::set("STROM_STORAGE_FLOWS_PATH", flows.to_str().unwrap());

        let config = config_from_env();

        assert_eq!(
            config.database_url.as_deref(),
            Some("postgresql://user:pass@db.example.com/strom")
        );
        assert_eq!(config.flows_path, flows);
    }

    #[test]
    #[serial]
    fn test_tls_env_vars() {
        let _cert = EnvGuard::set("STROM_TLS_CERT", "/etc/strom/cert.pem");
        let _key = EnvGuard::set("STROM_TLS_KEY", "/etc/strom/key.pem");

        let config = config_from_env();

        assert_eq!(config.tls_cert, Some(PathBuf::from("/etc/strom/cert.pem")));
        assert_eq!(config.tls_key, Some(PathBuf::from("/etc/strom/key.pem")));
    }

    #[test]
    #[serial]
    fn test_invalid_port_env_var_is_an_error() {
        let _guard = EnvGuard::set("STROM_SERVER_PORT", "not-a-port");

        let temp_dir = TempDir::new().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(original_dir);

        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn documented_mixed_port_pool_config_loads() {
        let _ports = EnvGuard::remove("STROM_PORTS");
        let _ttl = EnvGuard::remove("STROM_PORT_LEASE_TTL");
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join(".strom.toml"),
            r#"
[ports]
ports = ["47100-47199", 47250, "47300-47399"]
lease_ttl_seconds = 600
"#,
        )
        .unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();

        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);

        let _ = std::env::set_current_dir(original_dir);
        let config = result.unwrap();
        assert_eq!(config.pool_ports.len(), 201);
        assert!(config.pool_ports.contains(&47100));
        assert!(config.pool_ports.contains(&47250));
        assert!(config.pool_ports.contains(&47399));
    }

    #[test]
    #[serial]
    fn an_unrecognised_probe_setting_fails_config_loading() {
        let _ports = EnvGuard::remove("STROM_PORTS");
        let _ttl = EnvGuard::remove("STROM_PORT_LEASE_TTL");
        let _probe = EnvGuard::set("STROM_PORT_PROBE_BEFORE_HANDOUT", "maybe");
        let err =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap_err();
        assert!(err.to_string().contains("STROM_PORT_PROBE_BEFORE_HANDOUT"));

        let _probe = EnvGuard::set("STROM_PORT_PROBE_BEFORE_HANDOUT", "off");
        let config =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap();
        assert!(!config.probe_before_handout);
    }

    #[test]
    #[serial]
    fn debug_fault_injection_is_off_by_default_and_the_env_var_turns_it_on() {
        let _flag = EnvGuard::remove("STROM_DEBUG_FAULT_INJECTION");
        assert!(!config_from_env().debug_fault_injection);
        let _flag = EnvGuard::set("STROM_DEBUG_FAULT_INJECTION", "true");
        assert!(config_from_env().debug_fault_injection);
        let _flag = EnvGuard::set("STROM_DEBUG_FAULT_INJECTION", "maybe");
        let err =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap_err();
        assert!(err.to_string().contains("STROM_DEBUG_FAULT_INJECTION"));
    }

    #[test]
    #[serial]
    fn inbound_reachable_defaults_to_true() {
        let _reachable = EnvGuard::remove("STROM_INBOUND_REACHABLE");
        assert!(config_from_env().inbound_reachable);
    }

    #[test]
    #[serial]
    fn inbound_reachable_env_var_turns_it_off() {
        let _reachable = EnvGuard::set("STROM_INBOUND_REACHABLE", "false");
        assert!(!config_from_env().inbound_reachable);
        let _reachable = EnvGuard::set("STROM_INBOUND_REACHABLE", "0");
        assert!(!config_from_env().inbound_reachable);
        let _reachable = EnvGuard::set("STROM_INBOUND_REACHABLE", "maybe");
        let err =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap_err();
        assert!(err.to_string().contains("STROM_INBOUND_REACHABLE"));
    }

    #[test]
    #[serial]
    fn inbound_reachable_from_config_file() {
        let _reachable = EnvGuard::remove("STROM_INBOUND_REACHABLE");
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join(".strom.toml"),
            "[network]\ninbound_reachable = false\n",
        )
        .unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(&original_dir);
        assert!(!result.unwrap().inbound_reachable);

        // The environment wins over the file.
        let _reachable = EnvGuard::set("STROM_INBOUND_REACHABLE", "true");
        std::env::set_current_dir(&temp_dir).unwrap();
        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(&original_dir);
        assert!(result.unwrap().inbound_reachable);
    }

    #[test]
    #[serial]
    fn media_download_settings_default_to_safe_values() {
        let _allow = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES");
        let _max = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_MAX_BYTES");
        let _timeout = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_TIMEOUT_SECONDS");
        let settings = config_from_env().media_download_settings();
        assert!(!settings.allow_private_addresses);
        assert_eq!(
            settings.max_bytes,
            strom_types::media_download::DEFAULT_MEDIA_DOWNLOAD_MAX_BYTES
        );
    }

    #[test]
    #[serial]
    fn media_download_settings_from_env_and_file() {
        let _allow = EnvGuard::set("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES", "true");
        let _max = EnvGuard::set("STROM_MEDIA_DOWNLOAD_MAX_BYTES", "1000");
        let _timeout = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_TIMEOUT_SECONDS");
        let settings = config_from_env().media_download_settings();
        assert!(settings.allow_private_addresses);
        assert_eq!(settings.max_bytes, 1000);

        let _allow = EnvGuard::set("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES", "perhaps");
        let err =
            Config::from_figment(None, None, None, None, None, None, None, None, None).unwrap_err();
        assert!(err
            .to_string()
            .contains("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES"));

        let _allow = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_ALLOW_PRIVATE_ADDRESSES");
        let _max = EnvGuard::remove("STROM_MEDIA_DOWNLOAD_MAX_BYTES");
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join(".strom.toml"),
            "[media]\ndownload_allow_private_addresses = true\ndownload_timeout_seconds = 60\n",
        )
        .unwrap();
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        let result = Config::from_figment(None, None, None, None, None, None, None, None, None);
        let _ = std::env::set_current_dir(original_dir);
        let settings = result.unwrap().media_download_settings();
        assert!(settings.allow_private_addresses);
        assert_eq!(settings.total_timeout, std::time::Duration::from_secs(60));
    }

    #[test]
    fn port_lease_ttl_is_validated_during_config_loading() {
        assert_eq!(
            port_lease_ttl(None).unwrap(),
            strom_types::ports::DEFAULT_PORT_LEASE_TTL_SECS
        );
        assert!(port_lease_ttl(Some(0)).is_err());
        assert!(port_lease_ttl(Some(strom_types::ports::MAX_PORT_LEASE_TTL_SECS + 1)).is_err());
    }

    #[test]
    fn test_ice_servers_normalization() {
        // Test that URLs with :// are normalized to RFC format (without //)
        assert_eq!(
            normalize_ice_server_url("stun://stun.example.com:3478"),
            "stun:stun.example.com:3478"
        );
        assert_eq!(
            normalize_ice_server_url("turn://user:pass@turn.example.com:3478"),
            "turn:user:pass@turn.example.com:3478"
        );
        assert_eq!(
            normalize_ice_server_url("turns://user:pass@turn.example.com:5349"),
            "turns:user:pass@turn.example.com:5349"
        );
        // Already RFC format should remain unchanged
        assert_eq!(
            normalize_ice_server_url("stun:stun.example.com:3478"),
            "stun:stun.example.com:3478"
        );
        assert_eq!(
            normalize_ice_server_url("turn:user:pass@turn.example.com:3478"),
            "turn:user:pass@turn.example.com:3478"
        );
    }
}
