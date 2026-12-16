//! The TOML configuration tree, its `MW_*` environment overrides, and the
//! cross-field validation that runs before a configuration is used.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Top-level configuration for Microwave Server.
///
/// Every section is optional in the TOML file: a missing table keeps the
/// section's [`Default`] value, so an empty file is a valid configuration.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Listener address, TLS settings, and public identity.
    pub server: ServerConfig,
    /// On-disk locations, currently only the data directory.
    pub paths: PathsConfig,
    /// Metadata database driver, URL, and pool size.
    pub database: DatabaseConfig,
    /// How metadata objects are serialized.
    pub storage: StorageConfig,
    /// Embedded or remote search backend.
    pub search: SearchConfig,
    /// Cookbook blob storage and the per-organization tenant map.
    pub object_store: ObjectStoreConfig,
    /// Signature tolerance, superuser name, and password-reset behavior.
    pub auth: AuthConfig,
    /// Outbound SMTP settings for password-reset mail.
    pub mail: MailConfig,
    /// Pre-generated RSA keypair cache.
    pub keygen: KeygenConfig,
    /// Dependency solver execution limits.
    pub depsolver: DepsolverConfig,
    /// Process-local admission and rate limits.
    pub limits: LimitsConfig,
    /// Optional hard ceilings on stored objects per organization.
    pub quotas: QuotasConfig,
    /// Advertised node count and upgrade URL.
    pub license: LicenseConfig,
    /// Optional HTTP Basic auth for `GET /_stats`.
    pub stats: StatsConfig,
    /// Optional OpenTelemetry OTLP metric export.
    pub otel: OtelConfig,
    /// Data Collector forwarding and local run storage.
    pub data_collector: DataCollectorConfig,
    /// Forwarding of the Automate compliance profile routes.
    pub compliance_proxy: ComplianceProxyConfig,
    /// Optional server-enforced recipe endpoint.
    pub required_recipe: RequiredRecipeConfig,
    /// Credential scanning of cookbook uploads.
    pub cookbook_scan: CookbookScanConfig,
    /// Chef compatibility telemetry stub; no sender is implemented.
    pub telemetry: TelemetryConfig,
    /// Experimental per-organization MCP endpoint.
    pub mcp: McpConfig,
    /// Live converge log streaming hub limits.
    pub converge_stream: ConvergeStreamConfig,
}

impl Config {
    /// Parse configuration from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Parse`] when the TOML does not match the schema,
    /// and [`ConfigError::InvalidValue`] when [`Config::validate`] rejects a
    /// value such as a malformed organization name or a zero timeout.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let config = Self::parse_toml(input)?;
        config.validate()?;
        Ok(config)
    }

    /// Parse without validating.
    ///
    /// [`Config::load`] uses this so an environment override can complete a
    /// file that is only valid once the override is applied; the merged result
    /// is validated once at the end.
    fn parse_toml(input: &str) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(input).map_err(ConfigError::Parse)?;
        config.mcp.clamp_bounds();
        Ok(config)
    }

    /// Replace every credential with a fixed marker, in place.
    ///
    /// Used before printing or logging a configuration. The output keeps the
    /// field names and the presence of a secret, never its value.
    pub fn redact_secrets(&mut self) {
        self.database.url = self.database.url.as_deref().map(redact_url_credentials);
        self.search.url = self.search.url.as_deref().map(redact_url_credentials);
        self.data_collector.token = masked(self.data_collector.token.as_deref());
        self.stats.password = masked(self.stats.password.as_deref());
        self.mail.password = masked(self.mail.password.as_deref());
        self.compliance_proxy.token = masked(self.compliance_proxy.token.as_deref());
        self.compliance_proxy.url = self
            .compliance_proxy
            .url
            .as_deref()
            .map(redact_url_credentials);
        self.object_store.secret = masked(self.object_store.secret.as_deref());
        self.object_store.access_key = masked(self.object_store.access_key.as_deref());
        self.object_store.secret_key = masked(self.object_store.secret_key.as_deref());
        for organization in self.mcp.organizations.values_mut() {
            organization.token = masked(organization.token.as_deref());
        }
        self.otel.headers = self
            .otel
            .headers
            .iter()
            .map(|header| match header.split_once(':') {
                Some((name, _)) => format!("{name}: ***"),
                None => header.clone(),
            })
            .collect();
    }

    /// Validate cross-field bounds that TOML types alone cannot express.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] naming the offending key when a
    /// nested block rejects its own values, for example an out-of-range
    /// `keygen.size`, a malformed organization name, a zero timeout, a
    /// non-origin `server.public_url`, or a `WebUI` key path that cannot be
    /// used.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_backends()?;
        self.validate_services()
    }

    /// Validate block-local settings: key generation, TLS, names, quotas, and
    /// the object store.
    fn validate_backends(&self) -> Result<(), ConfigError> {
        self.keygen
            .validate()
            .map_err(|message| ConfigError::InvalidValue {
                key: "keygen".into(),
                value: message,
            })?;
        self.server
            .tls
            .validate()
            .map_err(|message| ConfigError::InvalidValue {
                key: "server.tls".into(),
                value: message,
            })?;
        if let Some(orgname) = &self.server.default_orgname {
            if !valid_org_name(orgname) {
                return Err(ConfigError::InvalidValue {
                    key: "server.default_orgname".into(),
                    value: orgname.clone(),
                });
            }
        }
        for key in self.mcp.organizations.keys() {
            if !valid_org_name(key) {
                return Err(ConfigError::InvalidValue {
                    key: format!("mcp.organizations.{key}"),
                    value: key.clone(),
                });
            }
        }
        self.quotas
            .validate()
            .map_err(|(key, value)| ConfigError::InvalidValue { key, value })?;
        self.object_store.validate()?;
        Ok(())
    }

    /// Validate the outbound services and request-pipeline settings that
    /// depend on each other, such as `server.public_url` and mail.
    fn validate_services(&self) -> Result<(), ConfigError> {
        if self.search.timeout_ms == 0 {
            return Err(ConfigError::InvalidValue {
                key: "search.timeout_ms".into(),
                value: "0".into(),
            });
        }
        if self.data_collector.timeout == 0 {
            return Err(ConfigError::InvalidValue {
                key: "data_collector.timeout".into(),
                value: "0".into(),
            });
        }
        if self.data_collector.store == DataCollectorStore::Both
            && !self.data_collector.is_configured()
        {
            return Err(ConfigError::InvalidValue {
                key: "data_collector.root_url".into(),
                value: "required when data_collector.store is \"both\"".into(),
            });
        }
        if self.compliance_proxy.timeout == 0 {
            return Err(ConfigError::InvalidValue {
                key: "compliance_proxy.timeout".into(),
                value: "0".into(),
            });
        }
        if self.depsolver.timeout_ms == 0 {
            return Err(ConfigError::InvalidValue {
                key: "depsolver.timeout_ms".into(),
                value: "0".into(),
            });
        }
        if self.depsolver.max_concurrent == 0 {
            return Err(ConfigError::InvalidValue {
                key: "depsolver.max_concurrent".into(),
                value: "0".into(),
            });
        }
        if self.database.pool_size == 0 {
            return Err(ConfigError::InvalidValue {
                key: "database.pool_size".into(),
                value: "0".into(),
            });
        }
        self.converge_stream.validate()?;
        self.compliance_proxy
            .validate()
            .map_err(|message| ConfigError::InvalidValue {
                key: "compliance_proxy".into(),
                value: message,
            })?;
        self.mail
            .validate()
            .map_err(|message| ConfigError::InvalidValue {
                key: "mail".into(),
                value: message,
            })?;
        self.otel
            .validate()
            .map_err(|(key, message)| ConfigError::InvalidValue {
                key: key.into(),
                value: message,
            })?;
        let public_url = self
            .server
            .public_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        if public_url.is_none() && self.mail.enabled {
            return Err(ConfigError::InvalidValue {
                key: "server.public_url".into(),
                value: "required when mail is enabled".into(),
            });
        }
        if let Some(public_url) = public_url {
            validate_public_url(public_url).map_err(|message| ConfigError::InvalidValue {
                key: "server.public_url".into(),
                value: message,
            })?;
        }
        if self.auth.password_reset_ttl_seconds == 0 {
            return Err(ConfigError::InvalidValue {
                key: "auth.password_reset_ttl_seconds".into(),
                value: "0".into(),
            });
        }
        if self.auth.password_reset_ttl_seconds > AuthConfig::MAX_PASSWORD_RESET_TTL_SECONDS {
            return Err(ConfigError::InvalidValue {
                key: "auth.password_reset_ttl_seconds".into(),
                value: self.auth.password_reset_ttl_seconds.to_string(),
            });
        }
        self.validate_webui_key()?;
        self.limits
            .validate()
            .map_err(|(key, value)| ConfigError::InvalidValue { key, value })?;
        Ok(())
    }

    fn validate_webui_key(&self) -> Result<(), ConfigError> {
        let Some(path) = &self.auth.webui_key_path else {
            return Ok(());
        };
        if !path.is_absolute() {
            return Err(ConfigError::InvalidValue {
                key: "auth.webui_key_path".into(),
                value: path.display().to_string(),
            });
        }
        let Some(name) = path.file_name() else {
            return Err(ConfigError::InvalidValue {
                key: "auth.webui_key_path".into(),
                value: format!(
                    "{} has no file name; use a file path, not a directory",
                    path.display()
                ),
            });
        };
        if path.as_os_str().to_string_lossy().ends_with('/') {
            return Err(ConfigError::InvalidValue {
                key: "auth.webui_key_path".into(),
                value: format!(
                    "{} ends with a separator; name the key file instead",
                    path.display()
                ),
            });
        }
        if name == "webui_pub.pem" {
            return Err(ConfigError::InvalidValue {
                key: "auth.webui_key_path".into(),
                value: format!(
                    "{} is overwritten by the derived public key; use webui_priv.pem or another name",
                    path.display()
                ),
            });
        }
        if !self.auth.webui_key {
            return Err(ConfigError::InvalidValue {
                key: "auth.webui_key".into(),
                value: "auth.webui_key_path requires auth.webui_key = true".into(),
            });
        }
        Ok(())
    }

    /// Load configuration from an explicit path, `MW_CONFIG`, `./microwave.toml`,
    /// or built-in defaults, in that order. Environment overrides are applied last.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Read`] when the selected file cannot be read,
    /// [`ConfigError::Parse`] when it is not valid TOML for this schema, and
    /// [`ConfigError::InvalidValue`] when an `MW_*` override or the merged
    /// result fails validation.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let candidate = path
            .map(Path::to_path_buf)
            .or_else(|| std::env::var("MW_CONFIG").ok().map(PathBuf::from))
            .or_else(|| {
                let local = PathBuf::from("microwave.toml");
                local.exists().then_some(local)
            });

        let mut config = match candidate {
            Some(path) => {
                let input = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
                    path: path.display().to_string(),
                    source,
                })?;
                // Deliberately unvalidated: `MW_*` overrides below may supply
                // the values the file is missing (for example mail.host).
                Self::parse_toml(&input)?
            }
            None => Self::default(),
        };

        config.apply_env()?;
        // Environment overrides are applied after the TOML validation, so
        // validate the merged result again before anyone serves with it.
        config.validate()?;
        Ok(config)
    }

    /// Apply `MW_*` environment overrides.
    ///
    /// Supported keys:
    /// - `MW_SERVER__BIND`, `MW_SERVER__TLS__ENABLED`,
    ///   `MW_SERVER__TLS__CERT_PATH`, `MW_SERVER__TLS__KEY_PATH`,
    ///   `MW_SERVER__TLS__RELOAD_INTERVAL_SECONDS`,
    ///   `MW_SERVER__DEFAULT_ORGNAME`, `MW_SERVER__TRUSTED_PROXIES`
    ///   (comma-separated IPs/CIDRs), `MW_SERVER__PUBLIC_URL`
    /// - `MW_PATHS__DATA_DIR`
    /// - `MW_DATABASE__DRIVER`, `MW_DATABASE__URL`, `MW_DATABASE__POOL_SIZE`
    /// - `MW_STORAGE__COMPRESSION`
    /// - `MW_SEARCH__BACKEND`, `MW_SEARCH__URL`, `MW_SEARCH__TIMEOUT_MS`,
    ///   `MW_SEARCH__STRICT_RESULT_ACLS`
    /// - `MW_OBJECT_STORE__BACKEND`, `MW_OBJECT_STORE__BUCKET`, `MW_OBJECT_STORE__ENDPOINT`
    /// - `MW_OBJECT_STORE__REGION`, `MW_OBJECT_STORE__ACCESS_KEY`,
    ///   `MW_OBJECT_STORE__SECRET_KEY`, `MW_OBJECT_STORE__PATH_STYLE`
    /// - `MW_OBJECT_STORE__ORGANIZATIONS` (whole map as one JSON object),
    ///   `MW_OBJECT_STORE__REQUIRE_ORG_BUCKET`, `MW_OBJECT_STORE__HEALTH_BUCKET`,
    ///   `MW_OBJECT_STORE__RELOAD_INTERVAL_SECONDS`, `MW_OBJECT_STORE__VERIFY_BUCKETS`
    /// - `MW_OBJECT_STORE__SECRET` (local bookshelf token secret)
    /// - `MW_AUTH__SKEW_SECONDS`, `MW_AUTH__SUPERUSER_NAME`,
    ///   `MW_AUTH__PASSWORD_RESET_TOKEN_IN_RESPONSE`,
    ///   `MW_AUTH__PASSWORD_RESET_TTL_SECONDS`, `MW_AUTH__WEBUI_KEY`,
    ///   `MW_AUTH__WEBUI_KEY_PATH`
    /// - `MW_MAIL__ENABLED`, `MW_MAIL__HOST`, `MW_MAIL__PORT`,
    ///   `MW_MAIL__SECURITY`, `MW_MAIL__USERNAME`, `MW_MAIL__PASSWORD`,
    ///   `MW_MAIL__AUTH`, `MW_MAIL__FROM`, `MW_MAIL__REPLY_TO`,
    ///   `MW_MAIL__TIMEOUT_MS`, `MW_MAIL__HELLO_NAME`, `MW_MAIL__TLS_CA_PATH`
    /// - `MW_KEYGEN__SIZE`, `MW_KEYGEN__WORKERS`, `MW_KEYGEN__WARM_UP`
    /// - `MW_DEPSOLVER__TIMEOUT_MS`, `MW_DEPSOLVER__MAX_CONCURRENT`
    /// - `MW_LIMITS__ENABLED`, `MW_LIMITS__QUEUE_TIMEOUT_MS`,
    ///   `MW_LIMITS__MAX_ENTRIES`, `MW_LIMITS__GLOBAL__IN_FLIGHT`,
    ///   `MW_LIMITS__SOURCE__RATE_PER_SECOND`, `MW_LIMITS__SOURCE__BURST`,
    ///   `MW_LIMITS__ORG__RATE_PER_SECOND`, `MW_LIMITS__ORG__BURST`,
    ///   `MW_LIMITS__ORG__IN_FLIGHT`, `MW_LIMITS__PRINCIPAL__RATE_PER_SECOND`,
    ///   `MW_LIMITS__PRINCIPAL__BURST`, `MW_LIMITS__PRINCIPAL__IN_FLIGHT`
    /// - `MW_QUOTAS__ENABLED`, `MW_QUOTAS__ORGANIZATIONS`
    /// - `MW_LICENSE__NODE_LICENSE`, `MW_LICENSE__UPGRADE_URL`
    /// - `MW_STATS__USERNAME`, `MW_STATS__PASSWORD`
    /// - `MW_OTEL__ENABLED`, `MW_OTEL__ENDPOINT`, `MW_OTEL__PROTOCOL`,
    ///   `MW_OTEL__INTERVAL_SECONDS`, `MW_OTEL__TIMEOUT_MS`,
    ///   `MW_OTEL__GAUGE_REFRESH_SECONDS`, `MW_OTEL__SHUTDOWN_TIMEOUT_MS`,
    ///   `MW_OTEL__SERVICE_NAME`, `MW_OTEL__ENVIRONMENT`, `MW_OTEL__HEADERS`
    ///   (comma-separated), `MW_OTEL__TLS_CA_PATH`,
    ///   `MW_OTEL__INSECURE_SKIP_TLS_VERIFY`
    /// - `MW_DATA_COLLECTOR__ROOT_URL`, `MW_DATA_COLLECTOR__TOKEN`,
    ///   `MW_DATA_COLLECTOR__TIMEOUT` (alias `MW_DATA_COLLECTOR__TIMEOUT_MS`),
    ///   `MW_DATA_COLLECTOR__ACTIONS_ENABLED`, `MW_DATA_COLLECTOR__SERVICE_HOSTNAME`,
    ///   `MW_DATA_COLLECTOR__STORE`, `MW_DATA_COLLECTOR__KEEP_RUNS`
    /// - `MW_COMPLIANCE_PROXY__URL`, `MW_COMPLIANCE_PROXY__TOKEN`,
    ///   `MW_COMPLIANCE_PROXY__TOKEN_HEADER`, `MW_COMPLIANCE_PROXY__TIMEOUT`
    /// - `MW_REQUIRED_RECIPE__ENABLED` (alias `MW_REQUIRED_RECIPE__ENABLE`),
    ///   `MW_REQUIRED_RECIPE__PATH`
    /// - `MW_COOKBOOK_SCAN__MODE`
    /// - `MW_TELEMETRY__ENABLED`, `MW_TELEMETRY__REPORTING_URL`,
    ///   `MW_TELEMETRY__INTERVAL_SECONDS`
    /// - `MW_MCP__ENABLED`, `MW_MCP__MAX_RESULTS`, `MW_MCP__MAX_RESULT_BYTES`,
    ///   `MW_MCP__MAX_UPLOAD_BYTES`, `MW_MCP__ALLOWED_HOSTS`,
    ///   `MW_MCP__ALLOWED_ORIGINS`
    /// - `MW_CONVERGE_STREAM__ENABLED`,
    ///   `MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG`,
    ///   `MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG`,
    ///   `MW_CONVERGE_STREAM__HEARTBEAT_SECONDS`
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] naming the variable when a value
    /// cannot be parsed, does not name a known variant, or leaves the merged
    /// configuration invalid; for example `MW_AUTH__WEBUI_KEY_PATH` without
    /// `MW_AUTH__WEBUI_KEY=true`.
    pub fn apply_env(&mut self) -> Result<(), ConfigError> {
        self.apply_listener_env()?;
        self.apply_object_store_env()?;
        self.apply_auth_env()?;
        self.apply_mail_env()?;
        self.apply_runtime_env()?;
        self.apply_observability_env()?;
        self.apply_integration_env()?;
        self.apply_mcp_env()?;
        self.apply_converge_stream_env()?;
        self.mcp.clamp_bounds();
        self.validate()
    }

    /// Apply `MW_SERVER__*`, `MW_PATHS__*`, `MW_DATABASE__*`, `MW_STORAGE__*`
    /// and `MW_SEARCH__*` overrides.
    fn apply_listener_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_SERVER__BIND") {
            self.server.bind = value;
        }
        if let Ok(value) = std::env::var("MW_SERVER__DEFAULT_ORGNAME") {
            self.server.default_orgname = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_SERVER__WORKER_THREADS") {
            self.server.worker_threads = parse_value("MW_SERVER__WORKER_THREADS", value)?;
        }
        if let Ok(value) = std::env::var("MW_SERVER__TRUSTED_PROXIES") {
            self.server.trusted_proxies = value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(ToString::to_string)
                .collect();
        }
        if let Ok(value) = std::env::var("MW_SERVER__TLS__ENABLED") {
            self.server.tls.enabled = Some(parse_bool("MW_SERVER__TLS__ENABLED", &value)?);
        }
        if let Ok(value) = std::env::var("MW_SERVER__TLS__CERT_PATH") {
            self.server.tls.cert_path = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_SERVER__TLS__KEY_PATH") {
            self.server.tls.key_path = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_SERVER__TLS__RELOAD_INTERVAL_SECONDS") {
            self.server.tls.reload_interval_seconds =
                parse_value("MW_SERVER__TLS__RELOAD_INTERVAL_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_SERVER__PUBLIC_URL") {
            self.server.public_url = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_PATHS__DATA_DIR") {
            self.paths.data_dir = value;
        }
        if let Ok(value) = std::env::var("MW_DATABASE__DRIVER") {
            self.database.driver = match value.to_ascii_lowercase().as_str() {
                "sqlite" => DatabaseDriver::Sqlite,
                "postgres" | "postgresql" => DatabaseDriver::Postgres,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_DATABASE__DRIVER".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_DATABASE__URL") {
            self.database.url = Some(value);
        }
        if let Ok(value) = std::env::var("MW_DATABASE__POOL_SIZE") {
            self.database.pool_size = parse_value("MW_DATABASE__POOL_SIZE", value)?;
        }
        if let Ok(value) = std::env::var("MW_STORAGE__COMPRESSION") {
            self.storage.compression = match value.to_ascii_lowercase().as_str() {
                "zlib" => StorageCompression::Zlib,
                "none" => StorageCompression::None,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_STORAGE__COMPRESSION".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_SEARCH__BACKEND") {
            self.search.backend = match value.to_ascii_lowercase().as_str() {
                "embedded" => SearchBackend::Embedded,
                "opensearch" => SearchBackend::OpenSearch,
                "elasticsearch" => SearchBackend::Elasticsearch,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_SEARCH__BACKEND".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_SEARCH__URL") {
            self.search.url = Some(value);
        }
        if let Ok(value) = std::env::var("MW_SEARCH__STRICT_RESULT_ACLS") {
            self.search.strict_result_acls = parse_bool("MW_SEARCH__STRICT_RESULT_ACLS", &value)?;
        }
        if let Ok(value) = std::env::var("MW_SEARCH__TIMEOUT_MS") {
            self.search.timeout_ms = parse_value("MW_SEARCH__TIMEOUT_MS", value)?;
        }
        Ok(())
    }

    /// Apply `MW_OBJECT_STORE__*` overrides, including the whole tenant map as
    /// one JSON object.
    fn apply_object_store_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__BACKEND") {
            self.object_store.backend = match value.to_ascii_lowercase().as_str() {
                "local" => ObjectStoreBackend::Local,
                "s3" => ObjectStoreBackend::S3,
                "garage" => ObjectStoreBackend::Garage,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_OBJECT_STORE__BACKEND".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__BUCKET") {
            self.object_store.bucket = Some(value);
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__ENDPOINT") {
            self.object_store.endpoint = Some(value);
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__REGION") {
            self.object_store.region = value;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__ACCESS_KEY") {
            self.object_store.access_key = Some(value);
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__SECRET_KEY") {
            self.object_store.secret_key = Some(value);
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__PATH_STYLE") {
            self.object_store.path_style = parse_bool("MW_OBJECT_STORE__PATH_STYLE", &value)?;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__ORGANIZATIONS") {
            self.object_store.organizations =
                serde_json::from_str(&value).map_err(|error| ConfigError::InvalidValue {
                    key: "MW_OBJECT_STORE__ORGANIZATIONS".into(),
                    value: error.to_string(),
                })?;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__REQUIRE_ORG_BUCKET") {
            self.object_store.require_org_bucket =
                parse_bool("MW_OBJECT_STORE__REQUIRE_ORG_BUCKET", &value)?;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__HEALTH_BUCKET") {
            self.object_store.health_bucket = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__RELOAD_INTERVAL_SECONDS") {
            self.object_store.reload_interval_seconds =
                parse_value("MW_OBJECT_STORE__RELOAD_INTERVAL_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__VERIFY_BUCKETS") {
            self.object_store.verify_buckets =
                parse_bool("MW_OBJECT_STORE__VERIFY_BUCKETS", &value)?;
        }
        if let Ok(value) = std::env::var("MW_OBJECT_STORE__SECRET") {
            self.object_store.secret = Some(value);
        }
        Ok(())
    }

    /// Apply `MW_AUTH__*` overrides and re-check the `WebUI` key path, which
    /// depends on the switch applied just before it.
    fn apply_auth_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_AUTH__SKEW_SECONDS") {
            self.auth.skew_seconds = parse_value("MW_AUTH__SKEW_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_AUTH__SUPERUSER_NAME") {
            self.auth.superuser_name = value;
        }
        if let Ok(value) = std::env::var("MW_AUTH__PASSWORD_RESET_TOKEN_IN_RESPONSE") {
            self.auth.password_reset_token_in_response =
                parse_bool("MW_AUTH__PASSWORD_RESET_TOKEN_IN_RESPONSE", &value)?;
        }
        if let Ok(value) = std::env::var("MW_AUTH__PASSWORD_RESET_TTL_SECONDS") {
            self.auth.password_reset_ttl_seconds =
                parse_value("MW_AUTH__PASSWORD_RESET_TTL_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_AUTH__WEBUI_KEY") {
            self.auth.webui_key = parse_bool("MW_AUTH__WEBUI_KEY", &value)?;
        }
        if let Ok(value) = std::env::var("MW_AUTH__WEBUI_KEY_PATH") {
            self.auth.webui_key_path = non_empty(&value).map(PathBuf::from);
        }
        self.validate_webui_key()?;
        Ok(())
    }

    /// Apply `MW_MAIL__*` overrides.
    fn apply_mail_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_MAIL__ENABLED") {
            self.mail.enabled = parse_bool("MW_MAIL__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_MAIL__HOST") {
            self.mail.host = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__PORT") {
            self.mail.port = Some(parse_value("MW_MAIL__PORT", value)?);
        }
        if let Ok(value) = std::env::var("MW_MAIL__SECURITY") {
            self.mail.security = match value.to_ascii_lowercase().as_str() {
                "starttls" => MailSecurity::Starttls,
                "tls" => MailSecurity::Tls,
                "none" => MailSecurity::None,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_MAIL__SECURITY".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_MAIL__USERNAME") {
            self.mail.username = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__PASSWORD") {
            self.mail.password = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__AUTH") {
            self.mail.auth = match value.to_ascii_lowercase().as_str() {
                "auto" => MailAuth::Auto,
                "plain" => MailAuth::Plain,
                "login" => MailAuth::Login,
                "none" => MailAuth::None,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_MAIL__AUTH".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_MAIL__FROM") {
            self.mail.from = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__REPLY_TO") {
            self.mail.reply_to = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__TIMEOUT_MS") {
            self.mail.timeout_ms = parse_value("MW_MAIL__TIMEOUT_MS", value)?;
        }
        if let Ok(value) = std::env::var("MW_MAIL__HELLO_NAME") {
            self.mail.hello_name = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_MAIL__TLS_CA_PATH") {
            self.mail.tls_ca_path = non_empty(&value);
        }
        Ok(())
    }

    /// Apply the key-cache, solver, limit, quota, license and stats overrides.
    fn apply_runtime_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_KEYGEN__SIZE") {
            self.keygen.size = parse_value("MW_KEYGEN__SIZE", value)?;
        }
        if let Ok(value) = std::env::var("MW_KEYGEN__WORKERS") {
            self.keygen.workers = parse_value("MW_KEYGEN__WORKERS", value)?;
        }
        if let Ok(value) = std::env::var("MW_KEYGEN__WARM_UP") {
            self.keygen.warm_up = parse_bool("MW_KEYGEN__WARM_UP", &value)?;
        }
        if let Ok(value) = std::env::var("MW_DEPSOLVER__TIMEOUT_MS") {
            self.depsolver.timeout_ms = parse_value("MW_DEPSOLVER__TIMEOUT_MS", value)?;
        }
        if let Ok(value) = std::env::var("MW_DEPSOLVER__MAX_CONCURRENT") {
            self.depsolver.max_concurrent = parse_value("MW_DEPSOLVER__MAX_CONCURRENT", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__ENABLED") {
            self.limits.enabled = parse_bool("MW_LIMITS__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__QUEUE_TIMEOUT_MS") {
            self.limits.queue_timeout_ms = parse_value("MW_LIMITS__QUEUE_TIMEOUT_MS", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__MAX_ENTRIES") {
            self.limits.max_entries = parse_value("MW_LIMITS__MAX_ENTRIES", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__GLOBAL__IN_FLIGHT") {
            self.limits.global.in_flight = parse_value("MW_LIMITS__GLOBAL__IN_FLIGHT", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__SOURCE__RATE_PER_SECOND") {
            self.limits.source.rate_per_second =
                parse_value("MW_LIMITS__SOURCE__RATE_PER_SECOND", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__SOURCE__BURST") {
            self.limits.source.burst = parse_value("MW_LIMITS__SOURCE__BURST", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__ORG__RATE_PER_SECOND") {
            self.limits.org.rate_per_second =
                parse_value("MW_LIMITS__ORG__RATE_PER_SECOND", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__ORG__BURST") {
            self.limits.org.burst = parse_value("MW_LIMITS__ORG__BURST", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__ORG__IN_FLIGHT") {
            self.limits.org.in_flight = parse_value("MW_LIMITS__ORG__IN_FLIGHT", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__PRINCIPAL__RATE_PER_SECOND") {
            self.limits.principal.rate_per_second =
                parse_value("MW_LIMITS__PRINCIPAL__RATE_PER_SECOND", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__PRINCIPAL__BURST") {
            self.limits.principal.burst = parse_value("MW_LIMITS__PRINCIPAL__BURST", value)?;
        }
        if let Ok(value) = std::env::var("MW_LIMITS__PRINCIPAL__IN_FLIGHT") {
            self.limits.principal.in_flight =
                parse_value("MW_LIMITS__PRINCIPAL__IN_FLIGHT", value)?;
        }
        if let Ok(value) = std::env::var("MW_QUOTAS__ENABLED") {
            self.quotas.enabled = parse_bool("MW_QUOTAS__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_QUOTAS__ORGANIZATIONS") {
            self.quotas.organizations =
                serde_json::from_str(&value).map_err(|error| ConfigError::InvalidValue {
                    key: "MW_QUOTAS__ORGANIZATIONS".into(),
                    value: error.to_string(),
                })?;
        }
        if let Ok(value) = std::env::var("MW_LICENSE__NODE_LICENSE") {
            self.license.node_license = parse_value("MW_LICENSE__NODE_LICENSE", value)?;
        }
        if let Ok(value) = std::env::var("MW_LICENSE__UPGRADE_URL") {
            self.license.upgrade_url = value;
        }
        if let Ok(value) = std::env::var("MW_STATS__USERNAME") {
            self.stats.username = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_STATS__PASSWORD") {
            self.stats.password = non_empty(&value);
        }
        Ok(())
    }

    /// Apply `MW_OTEL__*` overrides.
    fn apply_observability_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_OTEL__ENABLED") {
            self.otel.enabled = parse_bool("MW_OTEL__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_OTEL__ENDPOINT") {
            self.otel.endpoint = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_OTEL__PROTOCOL") {
            self.otel.protocol = value;
        }
        if let Ok(value) = std::env::var("MW_OTEL__INTERVAL_SECONDS") {
            self.otel.interval_seconds = parse_value("MW_OTEL__INTERVAL_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_OTEL__TIMEOUT_MS") {
            self.otel.timeout_ms = parse_value("MW_OTEL__TIMEOUT_MS", value)?;
        }
        if let Ok(value) = std::env::var("MW_OTEL__GAUGE_REFRESH_SECONDS") {
            self.otel.gauge_refresh_seconds = parse_value("MW_OTEL__GAUGE_REFRESH_SECONDS", value)?;
        }
        if let Ok(value) = std::env::var("MW_OTEL__SHUTDOWN_TIMEOUT_MS") {
            self.otel.shutdown_timeout_ms = parse_value("MW_OTEL__SHUTDOWN_TIMEOUT_MS", value)?;
        }
        if let Ok(value) = std::env::var("MW_OTEL__SERVICE_NAME") {
            self.otel.service_name = value;
        }
        if let Ok(value) = std::env::var("MW_OTEL__ENVIRONMENT") {
            self.otel.environment = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_OTEL__HEADERS") {
            self.otel.headers = parse_string_list(&value);
        }
        if let Ok(value) = std::env::var("MW_OTEL__TLS_CA_PATH") {
            self.otel.tls_ca_path = non_empty(&value).map(PathBuf::from);
        }
        if let Ok(value) = std::env::var("MW_OTEL__INSECURE_SKIP_TLS_VERIFY") {
            self.otel.insecure_skip_tls_verify =
                parse_bool("MW_OTEL__INSECURE_SKIP_TLS_VERIFY", &value)?;
        }
        Ok(())
    }

    /// Apply the Data Collector, compliance proxy, required recipe and
    /// telemetry overrides.
    fn apply_integration_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__ROOT_URL") {
            self.data_collector.root_url = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__TOKEN") {
            self.data_collector.token = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__TIMEOUT")
            .or_else(|_| std::env::var("MW_DATA_COLLECTOR__TIMEOUT_MS"))
        {
            self.data_collector.timeout = parse_value("MW_DATA_COLLECTOR__TIMEOUT", value)?;
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__ACTIONS_ENABLED") {
            self.data_collector.actions_enabled =
                parse_bool("MW_DATA_COLLECTOR__ACTIONS_ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__SERVICE_HOSTNAME") {
            self.data_collector.service_hostname = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__STORE") {
            self.data_collector.store = match value.trim().to_ascii_lowercase().as_str() {
                "forward" => DataCollectorStore::Forward,
                "local" => DataCollectorStore::Local,
                "both" => DataCollectorStore::Both,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_DATA_COLLECTOR__STORE".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_DATA_COLLECTOR__KEEP_RUNS") {
            self.data_collector.keep_runs = parse_value("MW_DATA_COLLECTOR__KEEP_RUNS", value)?;
        }
        if let Ok(value) = std::env::var("MW_COMPLIANCE_PROXY__URL") {
            self.compliance_proxy.url = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_COMPLIANCE_PROXY__TOKEN") {
            self.compliance_proxy.token = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_COMPLIANCE_PROXY__TOKEN_HEADER") {
            self.compliance_proxy.token_header = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_COMPLIANCE_PROXY__TIMEOUT")
            .or_else(|_| std::env::var("MW_COMPLIANCE_PROXY__TIMEOUT_MS"))
        {
            self.compliance_proxy.timeout = parse_value("MW_COMPLIANCE_PROXY__TIMEOUT", value)?;
        }
        if let Ok(value) = std::env::var("MW_COMPLIANCE_PROXY__INSECURE_SKIP_TLS_VERIFY") {
            self.compliance_proxy.insecure_skip_tls_verify =
                parse_bool("MW_COMPLIANCE_PROXY__INSECURE_SKIP_TLS_VERIFY", &value)?;
        }
        if let Ok(value) = std::env::var("MW_REQUIRED_RECIPE__ENABLED")
            .or_else(|_| std::env::var("MW_REQUIRED_RECIPE__ENABLE"))
        {
            self.required_recipe.enabled = parse_bool("MW_REQUIRED_RECIPE__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_REQUIRED_RECIPE__PATH") {
            self.required_recipe.path = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_COOKBOOK_SCAN__MODE") {
            self.cookbook_scan.mode = match value.trim().to_ascii_lowercase().as_str() {
                "off" => CookbookScanMode::Off,
                "warning" => CookbookScanMode::Warning,
                "strict" => CookbookScanMode::Strict,
                _ => {
                    return Err(ConfigError::InvalidValue {
                        key: "MW_COOKBOOK_SCAN__MODE".into(),
                        value,
                    })
                }
            };
        }
        if let Ok(value) = std::env::var("MW_TELEMETRY__ENABLED") {
            self.telemetry.enabled = parse_bool("MW_TELEMETRY__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_TELEMETRY__REPORTING_URL") {
            self.telemetry.reporting_url = non_empty(&value);
        }
        if let Ok(value) = std::env::var("MW_TELEMETRY__INTERVAL_SECONDS") {
            self.telemetry.interval_seconds = parse_value("MW_TELEMETRY__INTERVAL_SECONDS", value)?;
        }
        Ok(())
    }

    /// Apply `MW_MCP__*` overrides, including both allowlists.
    fn apply_mcp_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_MCP__ENABLED") {
            self.mcp.enabled = parse_bool("MW_MCP__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_MCP__MAX_RESULTS") {
            self.mcp.max_results = parse_value("MW_MCP__MAX_RESULTS", value)?;
        }
        if let Ok(value) = std::env::var("MW_MCP__MAX_RESULT_BYTES") {
            self.mcp.max_result_bytes = parse_value("MW_MCP__MAX_RESULT_BYTES", value)?;
        }
        if let Ok(value) = std::env::var("MW_MCP__MAX_UPLOAD_BYTES") {
            self.mcp.max_upload_bytes = parse_value("MW_MCP__MAX_UPLOAD_BYTES", value)?;
        }
        if let Ok(value) = std::env::var("MW_MCP__ALLOWED_HOSTS") {
            self.mcp.allowed_hosts = parse_string_list(&value);
        }
        if let Ok(value) = std::env::var("MW_MCP__ALLOWED_ORIGINS") {
            self.mcp.allowed_origins = parse_string_list(&value);
        }
        Ok(())
    }

    /// Apply `MW_CONVERGE_STREAM__*` overrides.
    fn apply_converge_stream_env(&mut self) -> Result<(), ConfigError> {
        if let Ok(value) = std::env::var("MW_CONVERGE_STREAM__ENABLED") {
            self.converge_stream.enabled = parse_bool("MW_CONVERGE_STREAM__ENABLED", &value)?;
        }
        if let Ok(value) = std::env::var("MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG") {
            self.converge_stream.max_subscribers_per_org =
                parse_value("MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG", value)?;
        }
        if let Ok(value) = std::env::var("MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG") {
            self.converge_stream.buffered_events_per_org =
                parse_value("MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG", value)?;
        }
        if let Ok(value) = std::env::var("MW_CONVERGE_STREAM__HEARTBEAT_SECONDS") {
            self.converge_stream.heartbeat_seconds =
                parse_value("MW_CONVERGE_STREAM__HEARTBEAT_SECONDS", value)?;
        }
        Ok(())
    }

    /// Resolve the database URL. When no URL is configured, SQLite lives under the
    /// configured data directory.
    pub fn resolved_database_url(&self) -> String {
        if let Some(url) = &self.database.url {
            if !url.is_empty() {
                return url.clone();
            }
        }
        let data_dir = self.paths.data_dir.trim_end_matches('/');
        format!("sqlite://{data_dir}/microwave.db")
    }
}

fn parse_string_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_value<T>(key: &str, value: String) -> Result<T, ConfigError>
where
    T: std::str::FromStr,
{
    value.parse().map_err(|_| ConfigError::InvalidValue {
        key: key.into(),
        value,
    })
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

/// Chef organization names (and therefore `server.default_orgname`) must start
/// with a lowercase ASCII letter or digit and contain only lowercase letters,
/// digits, `_` and `-`, up to 255 bytes.
pub fn valid_org_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && name.len() <= 255
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '-'
        })
}

/// S3 bucket names: 3 to 63 lowercase ASCII letters, digits, `-` or `.`, with
/// neither `-` nor `.` at the start or the end.
pub fn valid_bucket_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-' || *byte == b'.'
        })
        && bytes
            .first()
            .is_some_and(|byte| *byte != b'-' && *byte != b'.')
        && bytes
            .last()
            .is_some_and(|byte| *byte != b'-' && *byte != b'.')
}

fn parse_bool(key: &str, value: &str) -> Result<bool, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            key: key.into(),
            value: value.to_string(),
        }),
    }
}

/// Loopback hosts that may use plaintext HTTP or plaintext SMTP AUTH in
/// development. Bracket-free IPv6 form is accepted for consistency with
/// `Url::host_str`, while SMTP configuration may also use `[::1]`.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// `server.public_url` must be an absolute origin: no credentials, path,
/// query, or fragment. Plain HTTP is only accepted for loopback development
/// addresses because reset links must not be sent over the network unencrypted.
fn validate_public_url(input: &str) -> Result<(), String> {
    let parsed = url::Url::parse(input).map_err(|error| format!("invalid URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("must use http or https (got {})", parsed.scheme()));
    }
    let Some(host) = parsed.host_str() else {
        return Err("must include a host".into());
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("must not include credentials".into());
    }
    if parsed.query().is_some() {
        return Err("must not include a query".into());
    }
    if parsed.fragment().is_some() {
        return Err("must not include a fragment".into());
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err("must be an origin without a path".into());
    }
    if parsed.scheme() == "http" && !is_loopback_host(host) {
        return Err("must use https outside loopback hosts".into());
    }
    Ok(())
}

/// Listener address, TLS settings, and the server's public identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServerConfig {
    /// Address the listener binds to, for example `0.0.0.0:8000`. The default
    /// serves plain HTTP on all interfaces.
    pub bind: String,
    /// Tokio worker threads. `0` (the default) sizes the pool from the
    /// available CPUs.
    pub worker_threads: usize,
    /// Organization that receives top-level compatibility paths such as
    /// `/nodes` and `/search`. These are routed as
    /// `/organizations/{default_orgname}/...` while the client-signed URI stays
    /// unchanged. The value must satisfy Chef's organization-name rules
    /// (lowercase letters, digits, `_` or `-`, starting with a letter or digit,
    /// at most 255 bytes); empty and whitespace-only values are rejected.
    pub default_orgname: Option<String>,
    /// Direct peers whose `X-Forwarded-Host` and `X-Forwarded-Proto` headers
    /// may override `Host` and the listener scheme. Entries are IP addresses
    /// (`127.0.0.1`, `::1`) or CIDR ranges (`10.0.0.0/8`, `fd00::/8`).
    /// Empty by default: forwarded headers are ignored, so only deploy with
    /// this populated when the listener is reachable solely through those
    /// proxies.
    pub trusted_proxies: Vec<String>,
    /// Emit the deprecated `X-Ops-API-Info` response header with the server
    /// flavor, API version and package version. Off by default; upstream only
    /// sends it when `include_x_ops_api_info` is enabled.
    pub include_x_ops_api_info: bool,
    /// Public origin clients use to reach this server, for example
    /// `https://chef.example.com`. Required when mail is enabled so
    /// password-reset links never depend on the unauthenticated `Host` header.
    /// Must be an `https` origin; loopback hosts may use `http`.
    pub public_url: Option<String>,
    /// The TLS listener block. Plain HTTP when unset.
    pub tls: TlsConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8000".into(),
            worker_threads: 0,
            default_orgname: None,
            trusted_proxies: Vec::new(),
            include_x_ops_api_info: false,
            public_url: None,
            tls: TlsConfig::default(),
        }
    }
}

/// Optional TLS listener configuration.
///
/// Plain HTTP remains the default. TLS is enabled automatically when a
/// certificate or key path is configured, or explicitly with
/// `server.tls.enabled = true` (which then requires both paths). Setting
/// `enabled = false` keeps the listener on plain HTTP and ignores the paths.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TlsConfig {
    /// `None` enables TLS automatically when either path is set.
    pub enabled: Option<bool>,
    /// PEM certificate chain served to clients.
    pub cert_path: Option<String>,
    /// PEM private key matching the certificate. Never printed or logged.
    pub key_path: Option<String>,
    /// Periodic certificate/key reload interval in seconds. `0` disables the
    /// timer; SIGHUP still reloads on Unix. Requires TLS to be enabled.
    pub reload_interval_seconds: u64,
}

impl TlsConfig {
    /// Maximum accepted `reload_interval_seconds` (seven days).
    pub const MAX_RELOAD_INTERVAL_SECONDS: u64 = 604_800;

    /// Resolve whether the listener should speak TLS.
    pub fn is_enabled(&self) -> bool {
        self.enabled
            .unwrap_or_else(|| self.has_cert_path() || self.has_key_path())
    }

    /// Reject reload settings that cannot take effect.
    ///
    /// # Errors
    ///
    /// Returns a message when `reload_interval_seconds` exceeds
    /// [`Self::MAX_RELOAD_INTERVAL_SECONDS`], or when a non-zero interval is
    /// configured while TLS is disabled.
    pub fn validate(&self) -> Result<(), String> {
        if self.reload_interval_seconds > Self::MAX_RELOAD_INTERVAL_SECONDS {
            return Err(format!(
                "server.tls.reload_interval_seconds must be at most {} (got {})",
                Self::MAX_RELOAD_INTERVAL_SECONDS,
                self.reload_interval_seconds
            ));
        }
        if self.reload_interval_seconds > 0 && !self.is_enabled() {
            return Err("server.tls.reload_interval_seconds requires TLS to be enabled".into());
        }
        Ok(())
    }

    fn has_cert_path(&self) -> bool {
        self.cert_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
    }

    fn has_key_path(&self) -> bool {
        self.key_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
    }
}

/// File name of the sentinel that disables the server until the shared
/// secrets have been rotated. Lives in `paths.data_dir`.
pub const CREDENTIAL_ROTATION_MARKER: &str = "credential_rotation_required";

/// On-disk locations. Only the data directory exists at runtime; everything
/// else the server writes lives inside it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PathsConfig {
    /// All mutable state (database, keypairs, cookbook blobs). Defaults to
    /// `./data`.
    pub data_dir: String,
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            data_dir: "./data".into(),
        }
    }
}

/// Metadata database selection and connection pool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DatabaseConfig {
    /// Backend that stores metadata. Defaults to SQLite.
    pub driver: DatabaseDriver,
    /// Full connection URL. When unset (or empty),
    /// [`Config::resolved_database_url`] builds `sqlite://<data_dir>/microwave.db`.
    pub url: Option<String>,
    /// PostgreSQL connection-pool size for this process. Each server process
    /// opens this many connections, so the sum over all processes must stay
    /// below PostgreSQL's `max_connections`.
    pub pool_size: usize,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            driver: DatabaseDriver::Sqlite,
            url: None,
            pool_size: 10,
        }
    }
}

/// Metadata database backend.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the driver set is closed by the configuration schema; exhaustive matching in the workspace turns a new driver into a compile error"
)]
pub enum DatabaseDriver {
    /// In-process SQLite file under `paths.data_dir`; the default and best
    /// tested deployment.
    #[default]
    Sqlite,
    /// External PostgreSQL server, for replicas sharing one database.
    Postgres,
}

/// Metadata-storage behavior that applies to both database backends.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StorageConfig {
    /// Compression for new `serialized_object` writes. Existing values are
    /// always readable, including after switching this to `none`.
    pub compression: StorageCompression,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            compression: StorageCompression::Zlib,
        }
    }
}

/// Serialization format for stored metadata objects.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the compression set is closed by the storage format; exhaustive matching keeps every encoder paired with a decoder"
)]
pub enum StorageCompression {
    /// Custom MWZ1 envelope: `mwz1:` + base64(zlib(JSON)). This is not
    /// byte-compatible with upstream storage; legacy plain JSON remains
    /// readable.
    #[default]
    Zlib,
    /// Plain JSON text, for operators who need raw database visibility.
    None,
}

/// Search backend selection and its remote connection settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SearchConfig {
    /// Where the search index lives. Defaults to the embedded backend.
    pub backend: SearchBackend,
    /// Remote cluster URL, for example `http://opensearch:9200`. Required by
    /// the remote backends and ignored by the embedded one.
    pub url: Option<String>,
    /// Request timeout in milliseconds for remote backends.
    ///
    /// A bounded timeout keeps `_bulk`, `_delete_by_query`, and `_refresh`
    /// requests from hanging forever when the cluster is unreachable or
    /// unresponsive. Must be greater than zero.
    pub timeout_ms: u64,
    /// Hide search rows the caller cannot READ through object ACLs. Upstream
    /// calls this `strict_search_result_acls`; Microwave defaults to `true` so
    /// remote and embedded backends both filter unless explicitly disabled.
    pub strict_result_acls: bool,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            backend: SearchBackend::Embedded,
            url: None,
            timeout_ms: 30_000,
            strict_result_acls: true,
        }
    }
}

/// Search backend implementation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the backend set is closed by the configuration schema; exhaustive matching in the workspace catches a new backend"
)]
pub enum SearchBackend {
    /// In-process index stored with the metadata; no external service.
    #[default]
    Embedded,
    /// External `OpenSearch` cluster reached over HTTP.
    OpenSearch,
    /// External Elasticsearch cluster reached over HTTP.
    Elasticsearch,
}

/// Cookbook blob storage plus the per-organization bucket map.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ObjectStoreConfig {
    /// Backend that stores cookbook blobs. Defaults to the local filesystem
    /// under `paths.data_dir`.
    pub backend: ObjectStoreBackend,
    /// Shared bucket. It is also the fallback for organizations without an
    /// entry; strict mode (`require_org_bucket`) forbids it.
    pub bucket: Option<String>,
    /// S3-compatible endpoint URL. Required by the `s3` and `garage`
    /// backends and ignored by the local one.
    pub endpoint: Option<String>,
    /// Shared secret for local `/bookshelf` HMAC tokens.
    pub secret: Option<String>,
    /// Bucket region. Defaults to `us-east-1` and must match the gateway.
    pub region: String,
    /// S3 access key ID. When unset the `bookshelf.access_key_id` secret is
    /// used instead.
    pub access_key: Option<String>,
    /// S3 secret access key. When unset the `bookshelf.secret_access_key`
    /// secret is used instead.
    pub secret_key: Option<String>,
    /// Address buckets as `<endpoint>/<bucket>/<key>` instead of
    /// `<bucket>.<endpoint>/<key>`. Defaults to `true`, which is what Garage
    /// and `MinIO` need.
    pub path_style: bool,
    /// Per-organization target buckets, keyed by organization name. Optional
    /// fields fall back to the global value field by field.
    pub organizations: BTreeMap<String, ObjectStoreOrgConfig>,
    /// Tenant mode: unmapped organizations no longer fall back to the shared
    /// bucket, `health_bucket` is the only probe target, and the shared
    /// `bucket` must be absent.
    pub require_org_bucket: bool,
    /// Bucket the status probe (`HEAD <bucket>`) uses. Required in strict mode.
    pub health_bucket: Option<String>,
    /// Interval between automatic reload checks in seconds. `0` disables the
    /// timer; SIGHUP and `microwave-ctl reload` still reload.
    pub reload_interval_seconds: u64,
    /// Probe every configured bucket before a snapshot goes live.
    pub verify_buckets: bool,
}

impl Default for ObjectStoreConfig {
    fn default() -> Self {
        Self {
            backend: ObjectStoreBackend::Local,
            bucket: None,
            endpoint: None,
            secret: None,
            region: "us-east-1".into(),
            access_key: None,
            secret_key: None,
            path_style: true,
            organizations: BTreeMap::new(),
            require_org_bucket: false,
            health_bucket: None,
            reload_interval_seconds: 0,
            verify_buckets: true,
        }
    }
}

impl ObjectStoreConfig {
    /// Structural validation only: no store access and no organization table.
    /// The table-dependent checks live in `tenant_map`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] naming the offending key when the
    /// local backend is combined with a tenant map or strict mode, when strict
    /// mode lacks a `health_bucket`, when a bucket or organization name breaks
    /// the naming rules, when an optional field is present but blank, or when
    /// two organizations resolve to the same endpoint and bucket.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.backend == ObjectStoreBackend::Local {
            if !self.organizations.is_empty() {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.organizations".into(),
                    value: "requires the s3 or garage backend".into(),
                });
            }
            if self.require_org_bucket {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.require_org_bucket".into(),
                    value: "requires the s3 or garage backend".into(),
                });
            }
        }
        if self.require_org_bucket {
            if self.bucket.is_some() {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.bucket".into(),
                    value: "must be absent while object_store.require_org_bucket is true".into(),
                });
            }
            if !has_non_empty(self.health_bucket.as_deref()) {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.health_bucket".into(),
                    value: "required while object_store.require_org_bucket is true".into(),
                });
            }
        }
        if let Some(bucket) = &self.bucket {
            if !valid_bucket_name(bucket.trim()) {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.bucket".into(),
                    value: bucket.clone(),
                });
            }
        }
        if let Some(health_bucket) = &self.health_bucket {
            if !valid_bucket_name(health_bucket.trim()) {
                return Err(ConfigError::InvalidValue {
                    key: "object_store.health_bucket".into(),
                    value: health_bucket.clone(),
                });
            }
        }
        let mut targets: BTreeMap<(Option<&str>, &str), &str> = BTreeMap::new();
        for (organization, entry) in &self.organizations {
            if !valid_org_name(organization) {
                return Err(ConfigError::InvalidValue {
                    key: format!("object_store.organizations.{organization}"),
                    value: organization.clone(),
                });
            }
            if !valid_bucket_name(entry.bucket.trim()) {
                return Err(ConfigError::InvalidValue {
                    key: format!("object_store.organizations.{organization}.bucket"),
                    value: entry.bucket.clone(),
                });
            }
            if let Some(empty) = [
                ("endpoint", entry.endpoint.as_deref()),
                ("region", entry.region.as_deref()),
            ]
            .into_iter()
            .find_map(|(field, value)| {
                value
                    .is_some_and(|value| value.trim().is_empty())
                    .then_some(field)
            }) {
                return Err(ConfigError::InvalidValue {
                    key: format!("object_store.organizations.{organization}.{empty}"),
                    value: String::new(),
                });
            }
            // The request path trims whitespace and ignores a trailing `/`;
            // normalise the same way so neither slips past the duplicate rule.
            let endpoint = entry
                .endpoint
                .as_deref()
                .or(self.endpoint.as_deref())
                .map(|endpoint| endpoint.trim().trim_end_matches('/'));
            if let Some(other) = targets.insert((endpoint, entry.bucket.trim()), organization) {
                return Err(ConfigError::InvalidValue {
                    key: format!("object_store.organizations.{organization}.bucket"),
                    value: format!("duplicate of the target configured for {other}"),
                });
            }
        }
        for (key, value) in [
            ("object_store.endpoint", self.endpoint.as_deref()),
            ("object_store.access_key", self.access_key.as_deref()),
            ("object_store.secret_key", self.secret_key.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(ConfigError::InvalidValue {
                    key: key.into(),
                    value: String::new(),
                });
            }
        }
        Ok(())
    }
}

/// One organization's own bucket target. Optional fields fall back to the
/// global `object_store` value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ObjectStoreOrgConfig {
    /// Bucket that holds this organization's cookbook blobs. Required and
    /// validated against the S3 bucket naming rules.
    pub bucket: String,
    /// Endpoint override; falls back to the global `object_store.endpoint`.
    pub endpoint: Option<String>,
    /// Region override; falls back to the global `object_store.region`.
    pub region: Option<String>,
    /// Path-style override; falls back to the global `object_store.path_style`.
    pub path_style: Option<bool>,
}

/// Per-organization credentials, read out of band from the secrets table as
/// `object_store.<org>.access_key` / `object_store.<org>.secret_key`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OrgCredentials {
    /// S3 access key ID for the organization's bucket.
    pub access_key: String,
    /// S3 secret access key for the organization's bucket.
    pub secret_key: String,
}

/// Where cookbook blobs are stored.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the backend set is closed by the configuration schema; exhaustive matching in the workspace catches a new backend"
)]
pub enum ObjectStoreBackend {
    /// Files under `<paths.data_dir>/bookshelf`, addressed by HMAC-signed
    /// `/bookshelf` URLs. The default.
    #[default]
    Local,
    /// External S3 or S3-compatible object storage.
    S3,
    /// A Garage cluster; behaves like `s3` but matches the bundled deployment.
    Garage,
}

/// Request-signature tolerance, the protected superuser account, and
/// password-reset behavior.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AuthConfig {
    /// Tolerance in seconds for `X-Ops-Timestamp` when verifying signed
    /// requests. Defaults to `900`; `0` accepts only the exact second.
    pub skew_seconds: u64,
    /// Account that cannot be demoted and receives platform-superuser
    /// privileges. Defaults to `pivotal`.
    pub superuser_name: String,
    /// Development-only: include a usable password-reset URL in the HTTP
    /// response. Off by default because the caller is unauthenticated.
    pub password_reset_token_in_response: bool,
    /// How long a password-reset token stays valid, in seconds. Must be
    /// greater than zero and at most [`Self::MAX_PASSWORD_RESET_TTL_SECONDS`].
    pub password_reset_ttl_seconds: u64,
    /// Generate and trust a dedicated `WebUI` keypair for
    /// `X-Ops-Request-Source: web` impersonation. Default `false`: web
    /// impersonation trusts the superuser key.
    pub webui_key: bool,
    /// Optional absolute path for the materialized private key. Defaults to
    /// `<paths.data_dir>/webui_priv.pem`. Requires `webui_key = true`.
    pub webui_key_path: Option<PathBuf>,
}

impl AuthConfig {
    /// Maximum accepted password-reset token lifetime (seven days).
    pub const MAX_PASSWORD_RESET_TTL_SECONDS: u64 = 604_800;
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            skew_seconds: 900,
            superuser_name: "pivotal".into(),
            password_reset_token_in_response: false,
            password_reset_ttl_seconds: 3600,
            webui_key: false,
            webui_key_path: None,
        }
    }
}

/// SMTP transport security. `starttls` upgrades plaintext connections on the
/// configured port, `tls` uses implicit TLS (SMTPS), and `none` is explicit
/// plaintext for trusted local relays.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the transport-security set is closed by the mail configuration; a missing port or TLS branch must not fall back silently"
)]
pub enum MailSecurity {
    /// Speak plaintext first and upgrade with STARTTLS. The default; port 587.
    #[default]
    Starttls,
    /// Implicit TLS from the first byte (SMTPS); port 465.
    Tls,
    /// Explicit plaintext on port 25, allowed only for trusted local relays.
    None,
}

/// SMTP AUTH mechanism. `auto`, `plain`, and `login` all require a username
/// and password; unauthenticated relays must set `auth = "none"` explicitly.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the SMTP auth mechanism set is closed; an unknown mechanism must not silently become auto-negotiation"
)]
pub enum MailAuth {
    /// Pick a mechanism from the server's EHLO capabilities. The default.
    #[default]
    Auto,
    /// AUTH PLAIN only.
    Plain,
    /// AUTH LOGIN only.
    Login,
    /// No authentication; rejects a configured username or password.
    None,
}

/// Outbound SMTP configuration, mirroring upstream's `[mail]` section.
///
/// Mail is disabled by default and never affects startup unless
/// `enabled = true`. The password is accepted from TOML or
/// `MW_MAIL__PASSWORD`, is never serialized, and is redacted from `Debug`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MailConfig {
    /// Master switch. While false, every other field is ignored.
    pub enabled: bool,
    /// SMTP relay hostname. Required when mail is enabled.
    pub host: Option<String>,
    /// Defaults to 587 for STARTTLS, 465 for implicit TLS, and 25 for plaintext
    /// when omitted.
    pub port: Option<u16>,
    /// Transport security used to reach the relay.
    pub security: MailSecurity,
    /// SMTP AUTH username. Requires `password`.
    pub username: Option<String>,
    /// Never printed, logged, or serialized.
    #[serde(skip_serializing)]
    pub password: Option<String>,
    /// SMTP AUTH mechanism.
    pub auth: MailAuth,
    /// `From` header, for example `Chef Infra Server <chef@example.com>`.
    /// Required when mail is enabled.
    pub from: Option<String>,
    /// Optional `Reply-To` header.
    pub reply_to: Option<String>,
    /// SMTP timeout in milliseconds. Defaults to `10000` and must be greater
    /// than zero.
    pub timeout_ms: u64,
    /// EHLO/HELO name. Unset uses the mail library's default.
    pub hello_name: Option<String>,
    /// Extra PEM CA certificate used to verify a relay behind a private CA.
    /// System roots stay trusted. Read when the mailer is built at startup.
    pub tls_ca_path: Option<String>,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: None,
            port: None,
            security: MailSecurity::Starttls,
            username: None,
            password: None,
            auth: MailAuth::Auto,
            from: None,
            reply_to: None,
            timeout_ms: 10_000,
            hello_name: None,
            tls_ca_path: None,
        }
    }
}

impl std::fmt::Debug for MailConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailConfig")
            .field("enabled", &self.enabled)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("auth", &self.auth)
            .field("from", &self.from)
            .field("reply_to", &self.reply_to)
            .field("timeout_ms", &self.timeout_ms)
            .field("hello_name", &self.hello_name)
            .field("tls_ca_path", &self.tls_ca_path)
            .finish()
    }
}

impl MailConfig {
    /// True when mail is explicitly enabled and a usable host is configured.
    /// All other fields are ignored while this is false.
    pub fn is_enabled(&self) -> bool {
        self.enabled && has_non_empty(self.host.as_deref())
    }

    /// Validate the SMTP configuration. Called by [`Config::validate`] so a
    /// broken mail setup fails at startup instead of at the first reset email.
    ///
    /// # Errors
    ///
    /// Returns a message when mail is enabled and `host` or `from` is blank,
    /// `timeout_ms` or `port` is zero, the credentials do not match `auth`
    /// (a half-configured pair, or credentials with `auth = "none"`), or
    /// credentials are combined with `security = "none"` for a non-loopback
    /// host.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if !has_non_empty(self.host.as_deref()) {
            return Err("mail.host is required when mail is enabled".into());
        }
        if !has_non_empty(self.from.as_deref()) {
            return Err("mail.from is required when mail is enabled".into());
        }
        if self.timeout_ms == 0 {
            return Err("mail.timeout_ms must be greater than zero".into());
        }
        if self.port == Some(0) {
            return Err("mail.port must be greater than zero".into());
        }

        let username = self
            .username
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let password = self
            .password
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        match self.auth {
            MailAuth::None => {
                if username.is_some() || password.is_some() {
                    return Err("mail.auth = \"none\" must not be combined with credentials".into());
                }
            }
            MailAuth::Auto | MailAuth::Plain | MailAuth::Login => {
                if username.is_some() && password.is_none() {
                    return Err("mail.username requires mail.password".into());
                }
                if password.is_some() && username.is_none() {
                    return Err("mail.password requires mail.username".into());
                }
                if username.is_none() {
                    return Err(format!(
                        "mail.auth = {:?} requires mail.username and mail.password; \
                         set mail.auth = \"none\" for an unauthenticated relay",
                        self.auth
                    ));
                }
            }
        }

        if self.security == MailSecurity::None
            && username.is_some()
            && !self.host.as_deref().is_some_and(is_loopback_host)
        {
            return Err(
                "mail.security = \"none\" with credentials requires a loopback host; \
                 use starttls or tls for remote relays"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Pre-generated RSA keypair cache settings.
///
/// API key creation paths normally take a keypair from this cache instead of
/// generating one inline. Background workers refill the cache as soon as room
/// appears; `warm_up` additionally fills it synchronously during startup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeygenConfig {
    /// Maximum number of keypairs kept ready. `0` disables caching and makes
    /// every request generate a keypair on demand.
    pub size: usize,
    /// Background worker threads. Capped at `size`; `0` disables background
    /// generation (the cache is then only filled by `warm_up` or on demand).
    pub workers: usize,
    /// Fill the cache synchronously at startup instead of in the background.
    pub warm_up: bool,
}

impl KeygenConfig {
    /// Hard upper bound for `size`. Mirrors the cache's defensive cap.
    pub const MAX_SIZE: usize = 1024;
    /// Hard upper bound for `workers`. Mirrors the cache's defensive cap.
    pub const MAX_WORKERS: usize = 8;

    /// Reject combinations that would make startup allocate or spawn too much.
    ///
    /// # Errors
    ///
    /// Returns a message when `size` exceeds [`Self::MAX_SIZE`], `workers`
    /// exceeds [`Self::MAX_WORKERS`] or exceeds `size`, or `warm_up` is set
    /// while caching is disabled.
    pub fn validate(&self) -> Result<(), String> {
        if self.size > Self::MAX_SIZE {
            return Err(format!(
                "keygen.size must be at most {} (got {})",
                Self::MAX_SIZE,
                self.size
            ));
        }
        if self.workers > Self::MAX_WORKERS {
            return Err(format!(
                "keygen.workers must be at most {} (got {})",
                Self::MAX_WORKERS,
                self.workers
            ));
        }
        if self.workers > self.size {
            return Err(format!(
                "keygen.workers must not exceed keygen.size ({} > {})",
                self.workers, self.size
            ));
        }
        if self.size == 0 && self.warm_up {
            return Err("keygen.warm_up requires keygen.size > 0".into());
        }
        Ok(())
    }
}

impl Default for KeygenConfig {
    fn default() -> Self {
        Self {
            size: 3,
            workers: 1,
            warm_up: false,
        }
    }
}

/// Dependency solver execution limits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DepsolverConfig {
    /// Maximum time a single dependency solve may run, in milliseconds.
    /// Upstream defaults to 20000. Must be greater than zero.
    pub timeout_ms: u64,
    /// Maximum number of dependency solves executed concurrently. Requests
    /// beyond this bound are rejected with 503 instead of queueing. Must be
    /// greater than zero.
    pub max_concurrent: usize,
}

impl Default for DepsolverConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 20_000,
            max_concurrent: 4,
        }
    }
}

/// Process-local admission control and rate limiting, split into global,
/// source, organization, and principal buckets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LimitsConfig {
    /// Master switch. When false every gate is a no-op.
    pub enabled: bool,
    /// Longest wait for an in-flight slot before answering 503.
    pub queue_timeout_ms: u64,
    /// Upper bound for each in-memory bucket map, divided across shards.
    pub max_entries: usize,
    /// Process-wide concurrency gate.
    pub global: LimitsGlobalConfig,
    /// Per-client-address gate, applied before authentication.
    pub source: LimitsRateConfig,
    /// Per-organization gate across all of its principals.
    pub org: LimitsOrgConfig,
    /// Per-principal gate.
    pub principal: LimitsPrincipalConfig,
    /// Per-organization overrides, keyed by organization name.
    pub organizations: std::collections::BTreeMap<String, LimitsOrgOverride>,
}

impl LimitsConfig {
    /// Reject zero rates and bounds that would make the limiter unusable.
    ///
    /// # Errors
    ///
    /// Returns the offending key and its value when `max_entries` is below
    /// 100, when `global.in_flight` is zero, when a source, org or principal
    /// rate or bound is zero, or when an override names an invalid
    /// organization or sets a zero value.
    pub fn validate(&self) -> Result<(), (String, String)> {
        if self.max_entries < 100 {
            return Err(("limits.max_entries".into(), self.max_entries.to_string()));
        }
        if self.global.in_flight == 0 {
            return Err((
                "limits.global.in_flight".into(),
                self.global.in_flight.to_string(),
            ));
        }
        self.source
            .validate()
            .map_err(|(field, value)| (format!("limits.source.{field}"), value))?;
        self.org
            .validate()
            .map_err(|(field, value)| (format!("limits.org.{field}"), value))?;
        self.principal
            .validate()
            .map_err(|(field, value)| (format!("limits.principal.{field}"), value))?;
        for (name, over) in &self.organizations {
            if !valid_org_name(name) {
                return Err((format!("limits.organizations.{name}"), name.clone()));
            }
            if over.rate_per_second == Some(0) {
                return Err((
                    format!("limits.organizations.{name}.rate_per_second"),
                    "0".into(),
                ));
            }
            if over.burst == Some(0) {
                return Err((format!("limits.organizations.{name}.burst"), "0".into()));
            }
            if over.in_flight == Some(0) {
                return Err((format!("limits.organizations.{name}.in_flight"), "0".into()));
            }
        }
        Ok(())
    }
}

/// Per-organization object quotas, opt-in through the presence of an entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuotasConfig {
    /// Master switch. When false every entry stays in the file but stops
    /// acting.
    pub enabled: bool,
    /// Per-organization ceilings, keyed by organization name.
    pub organizations: std::collections::BTreeMap<String, OrgQuotas>,
}

impl Default for QuotasConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            organizations: std::collections::BTreeMap::new(),
        }
    }
}

impl QuotasConfig {
    /// The active ceiling set for one organization, or `None` when quotas are
    /// disabled or the name has no entry.
    pub fn org(&self, name: &str) -> Option<OrgQuotas> {
        if !self.enabled {
            return None;
        }
        self.organizations.get(name).cloned()
    }

    /// Reject organization names that violate the naming rules.
    ///
    /// # Errors
    ///
    /// Returns the offending key and the name when a `quotas.organizations`
    /// entry does not satisfy [`valid_org_name`].
    pub fn validate(&self) -> Result<(), (String, String)> {
        for name in self.organizations.keys() {
            if !valid_org_name(name) {
                return Err((format!("quotas.organizations.{name}"), name.clone()));
            }
        }
        Ok(())
    }
}

/// Hard ceilings for one organization. An unset field means unlimited; zero is
/// a valid ceiling.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OrgQuotas {
    /// Maximum nodes; unset is unlimited.
    pub max_nodes: Option<u64>,
    /// Maximum cookbook versions, counting artifact versions against the same
    /// ceiling; unset is unlimited.
    pub max_cookbook_versions: Option<u64>,
    /// Maximum custom environments; `_default` is exempt and unset is
    /// unlimited.
    pub max_environments: Option<u64>,
    /// Maximum roles; unset is unlimited.
    pub max_roles: Option<u64>,
    /// Maximum policy revisions; unset is unlimited.
    pub max_policy_revisions: Option<u64>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            queue_timeout_ms: 1_500,
            max_entries: 10_000,
            global: LimitsGlobalConfig::default(),
            source: LimitsRateConfig::default(),
            org: LimitsOrgConfig::default(),
            principal: LimitsPrincipalConfig::default(),
            organizations: std::collections::BTreeMap::new(),
        }
    }
}

/// Process-wide concurrency gate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LimitsGlobalConfig {
    /// Concurrent requests admitted per process. Defaults to `32` and must be
    /// greater than zero.
    pub in_flight: usize,
}

impl Default for LimitsGlobalConfig {
    fn default() -> Self {
        Self { in_flight: 32 }
    }
}

/// Per-client-address rate limiting, applied before authentication.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LimitsRateConfig {
    /// Sustained requests per second per client address. Defaults to `500`.
    pub rate_per_second: u32,
    /// Short burst allowance per client address. Defaults to `1000`.
    pub burst: u32,
}

impl LimitsRateConfig {
    fn validate(self) -> Result<(), (&'static str, String)> {
        if self.rate_per_second == 0 {
            return Err(("rate_per_second", self.rate_per_second.to_string()));
        }
        if self.burst == 0 {
            return Err(("burst", self.burst.to_string()));
        }
        Ok(())
    }
}

impl Default for LimitsRateConfig {
    fn default() -> Self {
        Self {
            rate_per_second: 500,
            burst: 1_000,
        }
    }
}

/// Per-organization rate limiting across all of the organization's principals.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LimitsOrgConfig {
    /// Sustained requests per second. Defaults to `200` and must be greater
    /// than zero.
    pub rate_per_second: u32,
    /// Short burst allowance. Defaults to `400`.
    pub burst: u32,
    /// Concurrent requests per organization. Defaults to `16`.
    pub in_flight: usize,
}

impl LimitsOrgConfig {
    fn validate(&self) -> Result<(), (&'static str, String)> {
        if self.rate_per_second == 0 {
            return Err(("rate_per_second", self.rate_per_second.to_string()));
        }
        if self.burst == 0 {
            return Err(("burst", self.burst.to_string()));
        }
        if self.in_flight == 0 {
            return Err(("in_flight", self.in_flight.to_string()));
        }
        Ok(())
    }
}

impl Default for LimitsOrgConfig {
    fn default() -> Self {
        Self {
            rate_per_second: 200,
            burst: 400,
            in_flight: 16,
        }
    }
}

/// Per-principal rate limiting, deliberately tighter than the org bucket.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LimitsPrincipalConfig {
    /// Sustained requests per second per principal. Defaults to `20`.
    pub rate_per_second: u32,
    /// Short burst allowance. Defaults to `40`.
    pub burst: u32,
    /// Concurrent requests per principal. Defaults to `4`.
    pub in_flight: usize,
}

impl LimitsPrincipalConfig {
    fn validate(&self) -> Result<(), (&'static str, String)> {
        if self.rate_per_second == 0 {
            return Err(("rate_per_second", self.rate_per_second.to_string()));
        }
        if self.burst == 0 {
            return Err(("burst", self.burst.to_string()));
        }
        if self.in_flight == 0 {
            return Err(("in_flight", self.in_flight.to_string()));
        }
        Ok(())
    }
}

impl Default for LimitsPrincipalConfig {
    fn default() -> Self {
        Self {
            rate_per_second: 20,
            burst: 40,
            in_flight: 4,
        }
    }
}

/// Per-organization override of the org limits. Only the keys that are set
/// replace the global `limits.org` values.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct LimitsOrgOverride {
    /// Sustained requests per second; unset keeps `limits.org.rate_per_second`.
    pub rate_per_second: Option<u32>,
    /// Burst allowance; unset keeps `limits.org.burst`.
    pub burst: Option<u32>,
    /// Concurrent requests; unset keeps `limits.org.in_flight`.
    pub in_flight: Option<usize>,
}

/// Values advertised by `GET /license`; nothing is enforced against them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LicenseConfig {
    /// Maximum number of nodes permitted by the license. Upstream reads
    /// `node_license` from `oc_chef_wm` configuration.
    pub node_license: u64,
    /// URL advertised by `GET /license`.
    pub upgrade_url: String,
}

impl Default for LicenseConfig {
    fn default() -> Self {
        Self {
            node_license: 1000,
            upgrade_url: "https://www.chef.io/pricing".into(),
        }
    }
}

/// Optional HTTP Basic authentication for `GET /_stats`.
///
/// Upstream nginx protects `/_stats` with an htpasswd file while leaving
/// `/_status` public. Microwave accepts a single username/password pair here
/// and is disabled by default, matching the default deployment where the stats
/// endpoint is only reachable from trusted networks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StatsConfig {
    /// Username enforced by the Basic auth check. A non-empty value enables
    /// the check; unset leaves `/_stats` public.
    pub username: Option<String>,
    /// Password enforced by the Basic auth check. Unset is treated as the
    /// empty password, so a username alone never opens the endpoint.
    pub password: Option<String>,
}

/// Optional OpenTelemetry OTLP metric export.
///
/// Export is off by default: enabling this is the first outbound connection
/// Microwave makes. `endpoint` is a base URL; the signal path is appended.
/// Header values are secrets, so they are redacted wherever configuration is
/// printed and may also be stored with `microwave-ctl set-secret otel headers`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OtelConfig {
    /// Turns metric export on. Off by default; enabling it is the first
    /// outbound connection the server makes.
    pub enabled: bool,
    /// Base collector URL, for example `http://127.0.0.1:4318`.
    pub endpoint: Option<String>,
    /// Only `http/protobuf` is supported.
    pub protocol: String,
    /// Export interval for the periodic reader.
    pub interval_seconds: u64,
    /// Upper bound for one export attempt.
    pub timeout_ms: u64,
    /// How often the gauge refresh task samples store, keygen, and dependencies.
    pub gauge_refresh_seconds: u64,
    /// Budget for the final flush on shutdown.
    pub shutdown_timeout_ms: u64,
    /// `service.name` resource attribute.
    pub service_name: String,
    /// `deployment.environment` resource attribute; omitted when unset.
    pub environment: Option<String>,
    /// `Name: value` entries, for example an `Authorization` header.
    pub headers: Vec<String>,
    /// Extra PEM CA certificate for an `https` collector with a private CA.
    pub tls_ca_path: Option<PathBuf>,
    /// Skip certificate-chain verification for an `https` collector.
    pub insecure_skip_tls_verify: bool,
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: None,
            protocol: "http/protobuf".into(),
            interval_seconds: 60,
            timeout_ms: 10_000,
            gauge_refresh_seconds: 60,
            shutdown_timeout_ms: 5_000,
            service_name: "microwave-server".into(),
            environment: None,
            headers: Vec::new(),
            tls_ca_path: None,
            insecure_skip_tls_verify: false,
        }
    }
}

impl OtelConfig {
    /// Validate the block. Called by [`Config::validate`] so a bad block fails
    /// startup instead of failing silently after the first export attempt.
    ///
    /// The failing key is returned alongside the message because one block can
    /// fail on several keys; [`Config::validate`] maps it onto
    /// [`ConfigError::InvalidValue`].
    ///
    /// # Errors
    ///
    /// Returns the offending key and message when the export is enabled
    /// without an endpoint, the endpoint is not an `http`/`https` URL, an
    /// interval or timeout is zero, `protocol` is not `http/protobuf`, a
    /// header is not `Name: value`, the CA path or the TLS-skip switch is used
    /// with an `http` endpoint, or the CA file does not exist.
    pub fn validate(&self) -> Result<(), (&'static str, String)> {
        let endpoint = self
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if self.enabled && endpoint.is_none() {
            return Err(("otel.endpoint", "required when otel is enabled".to_string()));
        }
        let mut https = false;
        if let Some(endpoint) = endpoint {
            match url::Url::parse(endpoint) {
                Ok(url) if url.scheme() == "http" => {}
                Ok(url) if url.scheme() == "https" => https = true,
                _ => {
                    return Err((
                        "otel.endpoint",
                        format!("{endpoint:?} must be an http or https URL"),
                    ))
                }
            }
        }
        for (key, value) in [
            ("otel.interval_seconds", self.interval_seconds),
            ("otel.timeout_ms", self.timeout_ms),
            ("otel.gauge_refresh_seconds", self.gauge_refresh_seconds),
            ("otel.shutdown_timeout_ms", self.shutdown_timeout_ms),
        ] {
            if value == 0 {
                return Err((key, "must be greater than zero".to_string()));
            }
        }
        if self.protocol != "http/protobuf" {
            return Err((
                "otel.protocol",
                format!(
                    "unsupported protocol {:?}; only \"http/protobuf\" is supported",
                    self.protocol
                ),
            ));
        }
        for header in &self.headers {
            match header.split_once(':') {
                Some((name, _)) if !name.trim().is_empty() => {}
                _ => {
                    return Err((
                        "otel.headers",
                        format!("header {header:?} must be \"Name: value\""),
                    ))
                }
            }
        }
        if self.tls_ca_path.is_some() && !https {
            return Err(("otel.tls_ca_path", "requires an https endpoint".to_string()));
        }
        if self.insecure_skip_tls_verify && !https {
            return Err((
                "otel.insecure_skip_tls_verify",
                "requires an https endpoint".to_string(),
            ));
        }
        if let Some(path) = &self.tls_ca_path {
            if !path.is_file() {
                return Err((
                    "otel.tls_ca_path",
                    format!("{} does not exist", path.display()),
                ));
            }
        }
        Ok(())
    }

    /// Split `headers` into `(name, value)` pairs.
    ///
    /// Every entry must contain a colon and a non-empty name; the value may be
    /// empty. Later entries win when a collector receives duplicates.
    ///
    /// # Errors
    ///
    /// Returns a message naming the offending entry when it has no colon or
    /// the part before the colon is empty.
    pub fn headers_parsed(&self) -> Result<Vec<(String, String)>, String> {
        self.headers
            .iter()
            .map(|header| {
                let Some((name, value)) = header.split_once(':') else {
                    return Err(format!("header {header:?} must be \"Name: value\""));
                };
                let name = name.trim();
                if name.is_empty() {
                    return Err(format!("header {header:?} must have a non-empty name"));
                }
                Ok((name.to_string(), value.trim().to_string()))
            })
            .collect()
    }
}

/// Experimental per-organization MCP endpoint configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfig {
    /// Mounts `POST /organizations/<org>/mcp`. Off by default.
    pub enabled: bool,
    /// Caps the `limit` of every list tool that accepts one. Defaults to
    /// `100`; clamped to 1-1000 by [`Self::clamp_bounds`].
    pub max_results: usize,
    /// Maximum serialized result size in bytes. Defaults to 1 MiB; clamped to
    /// 1 KiB-16 MiB. A larger result is an error, never a truncated one.
    pub max_result_bytes: usize,
    /// Maximum decoded cookbook upload size in bytes. Defaults to 10 MiB;
    /// clamped to 1 byte-250 MiB.
    pub max_upload_bytes: usize,
    /// Hostnames accepted in the `Host` header. Empty derives them from
    /// `server.public_url`.
    pub allowed_hosts: Vec<String>,
    /// Origins accepted in the `Origin` header. Empty disables the check.
    pub allowed_origins: Vec<String>,
    /// Per-organization credentials and permissions, keyed by organization
    /// name. An organization without an entry answers `404`.
    pub organizations: std::collections::HashMap<String, McpOrgConfig>,
}

impl McpConfig {
    /// Clamp MCP resource limits to the supported operational bounds.
    pub fn clamp_bounds(&mut self) {
        self.max_results = self.max_results.clamp(1, 1000);
        self.max_result_bytes = self.max_result_bytes.clamp(1024, 16 * 1024 * 1024);
        self.max_upload_bytes = self.max_upload_bytes.clamp(1, 250 * 1024 * 1024);
    }

    /// Return configured allowed hosts, or derive host variants from the public
    /// URL when no explicit allowlist is configured.
    pub fn effective_allowed_hosts(&self, public_url: Option<&str>) -> Vec<String> {
        if !self.allowed_hosts.is_empty() {
            return self.allowed_hosts.clone();
        }

        let Some(url) = public_url.and_then(|value| url::Url::parse(value).ok()) else {
            return Vec::new();
        };
        let Some(host) = url.host_str() else {
            return Vec::new();
        };
        // The URL crate includes brackets for IPv6 host strings; normalize to
        // the bracket-free form before building host variants.
        let host = host.trim_start_matches('[').trim_end_matches(']');

        let mut hosts = vec![host.to_string()];
        if let Some(port) = url.port() {
            let host_with_port = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            hosts.push(host_with_port);
        }
        hosts
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_results: 100,
            max_result_bytes: 1_048_576,
            max_upload_bytes: 10_485_760,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            organizations: std::collections::HashMap::new(),
        }
    }
}

/// Credentials and write permission for one organization on the MCP endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpOrgConfig {
    /// Inline bearer token. Wins over the `mcp.<org>.token` secret and
    /// requires a restart to change.
    pub token: Option<String>,
    /// User the token acts as. Unset uses `auth.superuser_name`.
    pub principal: Option<String>,
    /// Registers the eight write tools. `false` hides and rejects them; the
    /// principal's ACLs still apply when this is on.
    #[serde(default = "default_true")]
    pub writes: bool,
}

impl Default for McpOrgConfig {
    fn default() -> Self {
        Self {
            token: None,
            principal: None,
            writes: true,
        }
    }
}

fn default_true() -> bool {
    true
}

impl StatsConfig {
    /// The credentials to enforce, or `None` when authentication is disabled.
    ///
    /// Setting a non-empty username enables the check. A missing password is
    /// treated as the empty password, so a partially configured `stats`
    /// section never silently exposes the unauthenticated endpoint.
    pub fn credentials(&self) -> Option<(&str, &str)> {
        let username = self.username.as_deref()?;
        if username.trim().is_empty() {
            return None;
        }
        let password = self.password.as_deref().unwrap_or("");
        Some((username, password))
    }
}

/// Where data-collector payloads are kept.
///
/// `forward` sends them to the external collector (the historic behavior),
/// `local` stores run reports in this server, and `both` does both.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the data-collector target set is closed by the configuration schema; exhaustive matching in the workspace catches a new target"
)]
pub enum DataCollectorStore {
    /// Send payloads to the external collector only; the historic behavior and
    /// the default.
    #[default]
    Forward,
    /// Keep run reports on this server only.
    Local,
    /// Keep them locally and forward them.
    Both,
}

impl DataCollectorStore {
    /// True when run reports are persisted on this server (`local` or `both`).
    pub fn stores_locally(self) -> bool {
        matches!(self, Self::Local | Self::Both)
    }

    /// True when the mode permits forwarding (`forward` or `both`), whether or
    /// not a `root_url` is configured.
    pub fn forwards(self) -> bool {
        matches!(self, Self::Forward | Self::Both)
    }
}

/// Data Collector forwarding configuration, mirroring upstream's
/// `data_collector['root_url']`, `data_collector['token']` and
/// `data_collector['timeout']` settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DataCollectorConfig {
    /// What happens to incoming data-collector payloads. Defaults to
    /// `forward`, the historic behavior.
    pub store: DataCollectorStore,
    /// Number of local run reports kept per node. `0` keeps everything.
    pub keep_runs: usize,
    /// Base URL of the external data collector. Setting this enables forwarding
    /// when `store` is `forward` or `both`; `local`/`both` also keep the
    /// data-collector route enabled.
    pub root_url: Option<String>,
    /// Shared secret accepted from clients as `x-data-collector-token` and
    /// sent upstream. The forwarded value always comes from this server-side
    /// setting (or the `data_collector.token` secret), never from the client.
    pub token: Option<String>,
    /// Request timeout in milliseconds. Upstream key is `timeout` and the
    /// default is 30000.
    #[serde(alias = "timeout_ms")]
    pub timeout: u64,
    /// Send `oc_chef_action` mutation notifications for successful writes.
    /// Notifications additionally require `store` to permit forwarding
    /// (`forward`/`both`); `local` suppresses them even with `root_url` set.
    /// This defaults to false so a configuration that only enables client
    /// payload forwarding does not unexpectedly start server-side writes to the
    /// collector.
    pub actions_enabled: bool,
    /// Hostname reported as `service_hostname` in action messages. When unset
    /// the request `X-Forwarded-Host` (or `Host`) is used.
    pub service_hostname: Option<String>,
}

impl DataCollectorConfig {
    /// True when a non-empty `root_url` is configured.
    pub fn is_configured(&self) -> bool {
        self.root_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }

    /// True when server-side mutation notifications should be dispatched.
    /// Notifications additionally require `store` to permit forwarding
    /// (`forward`/`both`); `local` suppresses them even with `root_url` set.
    pub fn actions_enabled(&self) -> bool {
        self.is_configured() && self.store.forwards() && self.actions_enabled
    }

    /// True when the data-collector surface is active: either payloads are
    /// forwarded to a configured collector, or they are stored locally.
    pub fn is_enabled(&self) -> bool {
        self.is_configured() || self.store.stores_locally()
    }

    /// True when payloads are stored on this server.
    pub fn stores_locally(&self) -> bool {
        self.store.stores_locally()
    }

    /// True when the configured mode permits forwarding, regardless of whether
    /// `root_url` is set.
    pub fn forwards(&self) -> bool {
        self.store.forwards()
    }
}

impl Default for DataCollectorConfig {
    fn default() -> Self {
        Self {
            store: DataCollectorStore::Forward,
            keep_runs: 50,
            root_url: None,
            token: None,
            timeout: 30_000,
            actions_enabled: false,
            service_hostname: None,
        }
    }
}

/// Compliance profile proxy configuration. When `url` is set, the two
/// upstream nginx compatibility routes are forwarded to Automate:
///
/// - `GET /organizations/:org/owners/:owner/compliance[/profile]`
/// - `GET /compliance/organizations/:org/owners/:owner/compliance[/profile]`
///
/// The upstream path is rewritten to `/compliance/profiles/:owner[/profile]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ComplianceProxyConfig {
    /// Base URL of the Automate/compliance service, for example
    /// `https://automate.example.com`. A non-empty value enables the routes.
    pub url: Option<String>,
    /// Optional service token sent on the forwarded request. When omitted the
    /// server falls back to the configured `data_collector.token` (or the
    /// `data_collector.token` secret), matching upstream nginx.
    pub token: Option<String>,
    /// Header used to carry `token`. Defaults to `x-data-collector-token`.
    pub token_header: Option<String>,
    /// Request timeout in milliseconds. Defaults to 30000.
    #[serde(alias = "timeout_ms")]
    pub timeout: u64,
    /// Skip TLS certificate verification for the compliance upstream. Keep
    /// this false outside test environments or a trusted private CA setup.
    pub insecure_skip_tls_verify: bool,
}

impl ComplianceProxyConfig {
    /// True when a non-empty `url` is configured.
    pub fn is_configured(&self) -> bool {
        self.url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }

    /// Validate the upstream URL and token header. Called by
    /// [`Config::validate`] so a bad value fails at startup, not on the first
    /// proxied request.
    ///
    /// # Errors
    ///
    /// Returns a message when the URL does not parse, is not `http`/`https`,
    /// or has no host, and when `token_header` is not a valid header name or
    /// is a framing, routing, or hop-by-hop header (see
    /// `FORBIDDEN_TOKEN_HEADERS`).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(url) = self
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            let parsed = url::Url::parse(url)
                .map_err(|error| format!("compliance_proxy.url is invalid: {error}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!(
                    "compliance_proxy.url must use http or https (got {})",
                    parsed.scheme()
                ));
            }
            if parsed.host_str().is_none() {
                return Err("compliance_proxy.url must include a host".into());
            }
        }

        if let Some(header) = self
            .token_header
            .as_deref()
            .map(str::trim)
            .filter(|header| !header.is_empty())
        {
            validate_token_header_name(header)?;
        }
        Ok(())
    }
}

/// Header names that must never carry the compliance service token: either
/// they change request framing/routing, or they are explicitly managed by the
/// proxy. The list also covers hop-by-hop headers that must not be set by an
/// application.
const FORBIDDEN_TOKEN_HEADERS: &[&str] = &[
    "host",
    "content-type",
    "content-length",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "accept",
    "accept-encoding",
    "user-agent",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-real-ip",
    "forwarded",
    "x-data-collector-auth",
];

fn validate_token_header_name(header: &str) -> Result<(), String> {
    if !header
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!(
            "compliance_proxy.token_header {header:?} is not a valid header name"
        ));
    }
    if FORBIDDEN_TOKEN_HEADERS.contains(&header.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "compliance_proxy.token_header must not be a framing, routing, or hop-by-hop header ({header:?})"
        ));
    }
    Ok(())
}

impl Default for ComplianceProxyConfig {
    fn default() -> Self {
        Self {
            url: None,
            token: None,
            token_header: None,
            timeout: 30_000,
            insecure_skip_tls_verify: false,
        }
    }
}

/// Optional server-enforced recipe, mirroring upstream's
/// `required_recipe['enable']` and `required_recipe['path']`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RequiredRecipeConfig {
    /// Enables `GET /organizations/:org/required_recipe`. The TOML alias is
    /// `enable`.
    #[serde(alias = "enable")]
    pub enabled: bool,
    /// Path to the recipe file served by `GET /organizations/:org/required_recipe`.
    pub path: Option<String>,
}

/// What the embedded credential scanner does with cookbook uploads.
#[expect(
    clippy::exhaustive_enums,
    reason = "the three scan modes are a closed set; a new mode must update the server behavior"
)]
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CookbookScanMode {
    /// Do not scan cookbook uploads (the default).
    #[default]
    Off,
    /// Scan uploads and log findings, but accept the cookbook version.
    Warning,
    /// Scan uploads and reject the cookbook version when a finding is present.
    Strict,
}

/// Credential scanning of cookbook uploads via the embedded `trufflepig` rule
/// set. Scanning runs in-process and never sends blob contents anywhere.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CookbookScanConfig {
    /// `off` (default), `warning`, or `strict`.
    pub mode: CookbookScanMode,
}

/// Live converge log streaming hub settings. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConvergeStreamConfig {
    /// Enable the converge log streaming endpoint. Defaults to `false`.
    pub enabled: bool,
    /// Maximum concurrent subscribers per organization. Defaults to `32`.
    pub max_subscribers_per_org: usize,
    /// Maximum buffered events retained per organization. Defaults to `1024`.
    pub buffered_events_per_org: usize,
    /// SSE heartbeat interval in seconds. Defaults to `15`.
    pub heartbeat_seconds: u64,
}

impl Default for ConvergeStreamConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_subscribers_per_org: 32,
            buffered_events_per_org: 1024,
            heartbeat_seconds: 15,
        }
    }
}

impl ConvergeStreamConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let zero_limit = [
            ("max_subscribers_per_org", self.max_subscribers_per_org == 0),
            ("buffered_events_per_org", self.buffered_events_per_org == 0),
            ("heartbeat_seconds", self.heartbeat_seconds == 0),
        ]
        .into_iter()
        .find_map(|(field, is_zero)| is_zero.then_some(field));
        if let Some(field) = zero_limit {
            return Err(ConfigError::InvalidValue {
                key: format!("converge_stream.{field}"),
                value: "0".into(),
            });
        }
        Ok(())
    }
}

/// Telemetry settings. Export is opt-in and disabled by default: Microwave
/// never phones home unless an operator both enables telemetry and configures
/// a reporting URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TelemetryConfig {
    /// Reserved toggle for the Chef compatibility stub. Enabling it does not
    /// start an outbound sender.
    pub enabled: bool,
    /// Reserved reporting destination for a future opt-in exporter.
    pub reporting_url: Option<String>,
    /// Reserved exporter interval in seconds. Defaults to `86400`.
    pub interval_seconds: u64,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            reporting_url: None,
            interval_seconds: 86_400,
        }
    }
}

/// Everything that can go wrong while locating, parsing, or validating a
/// configuration.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The selected configuration file could not be read.
    #[error("failed to read config file {path}: {source}")]
    Read {
        /// Path that was attempted.
        path: String,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// The file is not valid TOML for the configuration schema.
    #[error("failed to parse config: {0}")]
    Parse(#[from] toml::de::Error),
    /// A value was rejected by validation or by an `MW_*` override.
    #[error("invalid value for {key}: {value}")]
    InvalidValue {
        /// Dotted configuration key or environment variable name.
        key: String,
        /// Rejected value or the reason it was rejected.
        value: String,
    },
}

/// Replace a present secret with a fixed marker, keeping `None` as `None`.
fn masked(secret: Option<&str>) -> Option<String> {
    secret.map(|_| "***".to_string())
}

/// Hide the userinfo password and secret-bearing query parameters of a URL.
///
/// A URL that cannot be parsed falls back to masking the userinfo by hand, so
/// a malformed value never prints its credentials.
pub fn redact_url_credentials(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return redact_url_userinfo(url);
    };
    let mut redacted = false;
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("***"));
        redacted = true;
    }
    if parsed.query().is_some() {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        let mut query_redacted = false;
        for (key, value) in parsed.query_pairs() {
            if is_secret_query_key(&key) {
                query.append_pair(&key, "***");
                query_redacted = true;
            } else {
                query.append_pair(&key, &value);
            }
        }
        if query_redacted {
            parsed.set_query(Some(&query.finish()));
            redacted = true;
        }
    }
    // Leave a value without credentials byte-for-byte unchanged: `Url` would
    // otherwise normalize it (trailing slash, query re-encoding) and callers
    // record this string as the source URL.
    if redacted {
        parsed.to_string()
    } else {
        url.to_string()
    }
}

/// Query parameters that carry a credential, including libpq `options`, which
/// can embed `password=` itself.
fn is_secret_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "password"
            | "sslpassword"
            | "passwd"
            | "pwd"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "access_key"
            | "secret_key"
            | "options"
    )
}

fn redact_url_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(index) => rest.split_at(index),
        None => (rest, ""),
    };
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _password)) => format!("{scheme}://{user}:***@{host}{tail}"),
            None => url.to_string(),
        },
        None => url.to_string(),
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut redacted = self.clone();
        redacted.redact_secrets();
        match serde_json::to_string_pretty(&redacted) {
            Ok(json) => formatter.write_str(&json),
            Err(_) => formatter.write_str("Config { <not serializable> }"),
        }
    }
}

#[cfg(test)]
mod parse_tests {
    use super::Config;

    #[test]
    fn parsing_does_not_validate_so_an_env_override_can_complete_the_file() {
        let input = "[server]\npublic_url = \"https://chef.example.com\"\n[mail]\nenabled = true\n";
        // Without a host the file alone is invalid; `load` lets MW_MAIL__HOST
        // fill it in, so parsing must not reject it first.
        assert!(Config::from_toml_str(input).is_err());
        assert!(Config::parse_toml(input).is_ok());
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::{redact_url_credentials, Config};

    #[test]
    fn redacts_the_userinfo_password_and_secret_query_parameters() {
        assert_eq!(
            redact_url_credentials("postgres://microwave:s3cr3t@db.example.com/microwave"),
            "postgres://microwave:***@db.example.com/microwave"
        );
        assert_eq!(
            redact_url_credentials("postgresql://user:p:a@ss@db/microwave"),
            "postgresql://user:***@db/microwave"
        );
        assert_eq!(
            redact_url_credentials("postgres://user@db/app?password=s3cr3t&sslmode=require"),
            "postgres://user@db/app?password=***&sslmode=require"
        );
        assert_eq!(
            redact_url_credentials("postgres://db/app?options=-c%20password%3Ds3cr3t"),
            "postgres://db/app?options=***"
        );
        // An `@` in the query must not swallow the real host and path.
        assert_eq!(
            redact_url_credentials("postgres://user:s3cr3t@db/app?application_name=a@b"),
            "postgres://user:***@db/app?application_name=a@b"
        );
    }

    #[test]
    fn leaves_credential_free_urls_unchanged() {
        assert_eq!(
            redact_url_credentials("sqlite:///var/lib/microwave/microwave.db"),
            "sqlite:///var/lib/microwave/microwave.db"
        );
        assert_eq!(
            redact_url_credentials("postgres://db.example.com/microwave"),
            "postgres://db.example.com/microwave"
        );
    }

    #[test]
    fn debug_never_prints_a_secret() {
        let mut config = Config::default();
        config.database.url = Some("postgres://microwave:s3cr3t@db.example.com/microwave".into());
        config.stats.password = Some("stats-s3cr3t".into());
        config.mail.password = Some("mail-s3cr3t".into());
        config.otel.headers = vec!["Authorization: Bearer otel-s3cr3t".into()];

        let rendered = format!("{config:?}");

        for secret in ["s3cr3t", "stats-s3cr3t", "mail-s3cr3t", "otel-s3cr3t"] {
            assert!(!rendered.contains(secret), "{secret} leaked: {rendered}");
        }
        assert!(rendered.contains("***"));
        // The Debug output still looks like a configuration.
        assert!(rendered.contains("\"stats\""));
    }
}
