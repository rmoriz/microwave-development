//! Shared application state, the authenticated principal and API version
//! negotiation.
use crate::health::HealthCache;
use crate::search::{build_search_backend, SearchBackend, SearchError, TimedSearch};
use microwave_config::{Config, MailSecurity};
use microwave_crypto::{CryptoError, KeygenCache};
use microwave_metrics::Metrics;
use microwave_objectstore::ObjectStore;
use microwave_store::{MetadataStore, Org, Principal, SqliteStore};
use std::sync::Arc;
use std::time::Duration;

/// Errors that can occur while building application state.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StateError {
    /// The configured search backend could not be built.
    #[error(transparent)]
    Search(#[from] SearchError),
    /// The configured mailer could not be built.
    #[error(transparent)]
    Mail(#[from] microwave_mail::MailError),
}

/// Everything a handler needs, cloned per request.
///
/// All heavy members are behind [`Arc`], so cloning the state never copies a
/// store, a client or a search index.
#[derive(Clone)]
pub struct AppState {
    /// Backend-neutral metadata store. API handlers must only use this handle.
    pub store: Arc<dyn MetadataStore>,
    /// SQLite-only escape hatch for tests and SQLite-specific helpers. Always
    /// `None` when the server runs against PostgreSQL.
    #[doc(hidden)]
    pub sqlite: Option<Arc<SqliteStore>>,
    /// Live server configuration.
    pub config: Arc<Config>,
    /// Object store behind `/bookshelf`.
    pub object_store: Arc<dyn ObjectStore + Send + Sync>,
    /// HMAC key for local `/bookshelf` tokens. Shared with the reloader, which
    /// stores the rotated key after a reload swaps in the matching local store.
    pub local_bookshelf_secret: Arc<arc_swap::ArcSwap<String>>,
    /// Quota section of the live configuration. Shared with the reloader, so an
    /// entry added by a reload applies to the next organization creation.
    pub quotas: Arc<arc_swap::ArcSwap<microwave_config::QuotasConfig>>,
    /// Configured search backend, wrapped in the timing decorator.
    pub search: Arc<dyn SearchBackend>,
    /// Process-local request metrics served by `GET /_stats`.
    pub metrics: Arc<Metrics>,
    /// Pre-generated 2048-bit RSA keypairs used by API key creation paths.
    pub keygen: Arc<KeygenCache>,
    /// Short-lived dependency probe results served by `GET /_status`.
    pub(crate) health: Arc<HealthCache>,
    /// Shared connection pool for outbound compatibility forwards. Per-request
    /// deadlines are applied by each caller so the pool can be reused safely.
    pub(crate) http_client: reqwest::Client,
    /// Client used for compliance-proxy forwards. Kept separate because it may
    /// deliberately skip TLS verification for a private/test upstream.
    pub(crate) compliance_client: reqwest::Client,
    /// Opt-in data collector mutation notifications.
    pub(crate) actions: Arc<crate::actions::ActionDispatcher>,
    /// Bounds concurrent dependency solver runs. Acquired without waiting so
    /// excess requests fail fast with 503.
    pub(crate) depsolver: Arc<tokio::sync::Semaphore>,
    /// Process-local request limits.
    pub limits: Arc<crate::limits::Limiter>,
    /// Outbound mail surface for notifications and password resets.
    pub mailer: Arc<dyn microwave_mail::Mailer>,
    /// Public PEM of the dedicated `WebUI` key when `auth.webui_key` is enabled.
    pub webui_key: Option<String>,
}

impl std::fmt::Debug for AppState {
    /// Print the identifying backend names and never the secret material.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppState")
            .field("search", &self.search.name())
            .field("webui_key", &self.webui_key.as_ref().map(|_| "<set>"))
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// Build application state for any metadata backend and select the
    /// configured search backend.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] when the search backend or the mailer cannot be
    /// built from `config`.
    pub fn new(
        store: Arc<dyn MetadataStore>,
        config: Arc<Config>,
        object_store: Arc<dyn ObjectStore + Send + Sync>,
    ) -> Result<Self, StateError> {
        Self::with_metrics(store, config, object_store, Arc::new(Metrics::new()))
    }

    /// Build application state around an existing metrics registry.
    ///
    /// The server creates the registry before the OTLP provider, so the
    /// provider's recorder and the `/_stats` view share one catalogue.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] when the search backend, the mailer or one of the
    /// shared HTTP clients cannot be built from `config`.
    pub fn with_metrics(
        store: Arc<dyn MetadataStore>,
        config: Arc<Config>,
        object_store: Arc<dyn ObjectStore + Send + Sync>,
        metrics: Arc<Metrics>,
    ) -> Result<Self, StateError> {
        let local_bookshelf_secret = Arc::new(arc_swap::ArcSwap::from_pointee(
            config.object_store.secret.clone().unwrap_or_default(),
        ));
        let mailer = microwave_mail::build_mailer(&config.mail)?;
        let search = build_search_backend(&config.search, Arc::clone(&store))?;
        let search: Arc<dyn SearchBackend> =
            Arc::new(TimedSearch::new(search, Arc::clone(&metrics)));
        let http_client = build_http_client(&config)?;
        let compliance_client = build_compliance_client(&config)?;
        let keygen = build_keygen_cache(&config);
        let actions =
            crate::actions::ActionDispatcher::new(&config, http_client.clone(), Arc::clone(&store));
        let depsolver = build_depsolver_semaphore(&config);
        let limits = Arc::new(crate::limits::Limiter::new(
            &config.limits,
            Arc::clone(&metrics),
        ));
        if config.mail.is_enabled() {
            if let Some(url) = config.server.public_url.as_deref() {
                if url.trim().starts_with("http://") {
                    tracing::warn!(
                        "mail is enabled with an http public_url; use https in production"
                    );
                }
            }
            if config.mail.security == MailSecurity::None {
                tracing::warn!("mail uses plaintext SMTP (security = none); use this only for trusted local relays");
            }
        }
        let quotas = Arc::new(arc_swap::ArcSwap::from_pointee(config.quotas.clone()));
        Ok(Self {
            store,
            sqlite: None,
            config,
            object_store,
            local_bookshelf_secret,
            quotas,
            search,
            metrics,
            keygen,
            actions,
            health: Arc::new(HealthCache::new()),
            http_client,
            compliance_client,
            depsolver,
            limits,
            mailer,
            webui_key: None,
        })
    }

    /// Build application state around a SQLite store.
    ///
    /// SQLite remains the default backend and this constructor keeps the
    /// concrete handle available through [`AppState::sqlite`] for tests and
    /// migration-only helpers.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] under the same conditions as
    /// [`AppState::with_metrics`].
    pub fn from_sqlite(
        store: Arc<SqliteStore>,
        config: Arc<Config>,
        object_store: Arc<dyn ObjectStore + Send + Sync>,
    ) -> Result<Self, StateError> {
        let sqlite = Arc::clone(&store);
        let mut state = Self::with_metrics(sqlite, config, object_store, Arc::new(Metrics::new()))?;
        state.sqlite = Some(store);
        Ok(state)
    }

    /// Probe every dependency and report `(name, up)` pairs.
    ///
    /// The health cache bounds and deduplicates the probes, so the gauge
    /// refresh task can call this on every tick. A probe that is down is still
    /// reported, with `up` false.
    pub async fn dependency_states(&self) -> Vec<(&'static str, bool)> {
        let snapshot = self
            .health
            .snapshot(&self.store, &self.search, &self.object_store)
            .await;
        snapshot
            .probes
            .iter()
            .map(|probe| (probe.name, probe.status == "pong"))
            .collect()
    }

    /// Borrow the concrete SQLite store.
    ///
    /// # Panics
    ///
    /// Panics when the server is running against a non-SQLite backend.
    #[doc(hidden)]
    pub fn sqlite(&self) -> &SqliteStore {
        self.sqlite
            .as_deref()
            .expect("AppState::sqlite() called while running against a non-SQLite backend")
    }

    /// Replace the mailer on this state and return it.
    ///
    /// This is doc-hidden test support: it allows tests to inject a recording or
    /// stub mailer without changing the configuration.
    #[doc(hidden)]
    #[must_use]
    pub fn with_mailer(mut self, mailer: Arc<dyn microwave_mail::Mailer>) -> Self {
        self.mailer = mailer;
        self
    }

    /// Load the dedicated `WebUI` public key used for web impersonation.
    #[must_use]
    pub fn with_webui_key(mut self, public_key_pem: String) -> Self {
        self.webui_key = Some(public_key_pem);
        self
    }

    /// Produce a fresh 2048-bit RSA keypair for an API response.
    ///
    /// A cached keypair is returned immediately. On a cache miss, generation
    /// runs on Tokio's blocking pool so the async runtime is never stalled by
    /// RSA key generation.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError`] when the blocking generation task is cancelled or
    /// fails to produce a keypair.
    pub async fn generate_keypair(&self) -> Result<(String, String), CryptoError> {
        if let Some(pair) = self.keygen.try_take() {
            return Ok(pair);
        }
        let cache = Arc::clone(&self.keygen);
        tokio::task::spawn_blocking(move || cache.take())
            .await
            .map_err(|_| CryptoError::InvalidKey("key generation task failed".into()))?
    }

    /// Try to reserve one dependency-solver slot without waiting.
    ///
    /// Returns `None` when every configured slot is busy. Exposed so
    /// integration tests can simulate an overloaded solver.
    #[doc(hidden)]
    pub fn try_acquire_depsolver(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.depsolver).try_acquire_owned().ok()
    }
}

fn build_depsolver_semaphore(config: &Config) -> Arc<tokio::sync::Semaphore> {
    // Configuration validation rejects zero, but tests may build a `Config`
    // directly; clamping keeps such states usable instead of rejecting every
    // solve.
    Arc::new(tokio::sync::Semaphore::new(
        config.depsolver.max_concurrent.max(1),
    ))
}

fn build_keygen_cache(config: &Config) -> Arc<KeygenCache> {
    let cache = KeygenCache::new(config.keygen.size, config.keygen.workers);
    if config.keygen.warm_up {
        cache.warm_up();
    }
    Arc::new(cache)
}

fn build_http_client(config: &Config) -> Result<reqwest::Client, SearchError> {
    let request_timeout = Duration::from_millis(config.data_collector.timeout.max(1));
    reqwest::Client::builder()
        .connect_timeout(request_timeout.min(Duration::from_secs(10)))
        // `read_timeout` is what aborts a stalled response body after headers
        // have arrived; the total deadline is applied per request.
        .read_timeout(request_timeout)
        // Compatibility forwards preserve upstream redirects rather than
        // following them, matching nginx's proxy behavior.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            SearchError::Configuration(format!("failed to build shared HTTP client: {error}"))
        })
}

fn build_compliance_client(config: &Config) -> Result<reqwest::Client, SearchError> {
    let request_timeout = Duration::from_millis(config.compliance_proxy.timeout.max(1));
    let mut builder = reqwest::Client::builder()
        .connect_timeout(request_timeout.min(Duration::from_secs(10)))
        .read_timeout(request_timeout)
        .redirect(reqwest::redirect::Policy::none());
    if config.compliance_proxy.insecure_skip_tls_verify {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().map_err(|error| {
        SearchError::Configuration(format!("failed to build compliance HTTP client: {error}"))
    })
}

/// The Chef Server API version negotiated for the current request.
#[derive(Debug, Clone, Copy)]
pub struct ApiVersion(pub u8);

/// The authenticated principal of the current request.
#[derive(Debug, Clone)]
pub struct AuthContext {
    /// The user or client that signed the request.
    pub principal: Principal,
    /// The organization the request is scoped to, when it is org-scoped.
    pub org: Option<Org>,
    /// Name of the actor key that verified the request signature, when known.
    pub key_name: Option<String>,
    /// Whether the principal is the configured platform superuser.
    pub is_superuser: bool,
}

impl microwave_oauth::ProvidesOAuthState for AppState {
    fn oauth_state(&self) -> microwave_oauth::OAuthState {
        microwave_oauth::OAuthState {
            store: Arc::clone(&self.store),
            config: Arc::clone(&self.config),
            keygen: Arc::clone(&self.keygen),
            mailer: Arc::clone(&self.mailer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::build_http_client;
    use microwave_config::Config;

    #[test]
    fn builds_a_shared_http_client_from_defaults() {
        assert!(build_http_client(&Config::default()).is_ok());
    }

    #[tokio::test]
    async fn default_config_uses_the_disabled_mailer() {
        use crate::state::AppState;
        use microwave_config::Config;
        use microwave_store::SqliteStore;
        use std::sync::Arc;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let store = Arc::new(SqliteStore::open(&temp_dir.path().join("test.db")).unwrap());
        let config = Arc::new(Config::default());
        let object_store: Arc<dyn microwave_objectstore::ObjectStore + Send + Sync> =
            Arc::new(microwave_objectstore::LocalObjectStore::new(
                temp_dir.path().join("objects"),
                "secret",
                "http://0.0.0.0:8000",
            ));

        let state = AppState::from_sqlite(store, config, object_store).unwrap();
        assert!(!state.mailer.is_enabled());
    }

    #[tokio::test]
    async fn with_mailer_replaces_the_state_mailer_and_oauth_view() {
        use crate::state::AppState;
        use microwave_config::Config;
        use microwave_mail::{MailError, MailMessage, Mailer};
        use microwave_oauth::ProvidesOAuthState;
        use microwave_store::SqliteStore;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tempfile::TempDir;

        #[derive(Clone)]
        struct RecordingMailer {
            count: Arc<AtomicUsize>,
        }

        impl RecordingMailer {
            fn new() -> Self {
                Self {
                    count: Arc::new(AtomicUsize::new(0)),
                }
            }
        }

        #[async_trait::async_trait]
        impl Mailer for RecordingMailer {
            fn is_enabled(&self) -> bool {
                true
            }

            async fn send(&self, _message: &MailMessage) -> Result<(), MailError> {
                self.count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let temp_dir = TempDir::new().unwrap();
        let store = Arc::new(SqliteStore::open(&temp_dir.path().join("test.db")).unwrap());
        let config = Arc::new(Config::default());
        let object_store: Arc<dyn microwave_objectstore::ObjectStore + Send + Sync> =
            Arc::new(microwave_objectstore::LocalObjectStore::new(
                temp_dir.path().join("objects"),
                "secret",
                "http://0.0.0.0:8000",
            ));

        let recording = Arc::new(RecordingMailer::new());
        let state = AppState::from_sqlite(store, config, object_store)
            .unwrap()
            .with_mailer(recording);

        assert!(state.mailer.is_enabled());
        assert!(state.oauth_state().mailer.is_enabled());
    }

    /// The configured backend is wrapped in the timing decorator, so a search
    /// through the state lands in the registry while `name()` still reports the
    /// real backend.
    #[tokio::test]
    async fn with_metrics_wraps_the_search_backend_in_the_timer() {
        use crate::search::{IndexKind, SearchQuery, SearchRequest};
        use crate::state::AppState;
        use microwave_config::Config;
        use microwave_store::SqliteStore;
        use std::sync::Arc;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let store = Arc::new(SqliteStore::open(&temp_dir.path().join("test.db")).unwrap());
        let config = Arc::new(Config::default());
        let object_store: Arc<dyn microwave_objectstore::ObjectStore + Send + Sync> =
            Arc::new(microwave_objectstore::LocalObjectStore::new(
                temp_dir.path().join("objects"),
                "secret",
                "http://0.0.0.0:8000",
            ));

        let state = AppState::with_metrics(
            store,
            config,
            object_store,
            Arc::new(microwave_metrics::Metrics::new()),
        )
        .unwrap();

        let request = SearchRequest {
            org_id: "acme".into(),
            kind: IndexKind::Node,
            query: SearchQuery::MatchAll,
            start: 0,
            rows: 10,
            actor_authz_id: None,
        };
        state.search.search(&request).await.unwrap();

        assert_eq!(state.search.name(), "embedded");
        let series = state.metrics.search_series();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].backend, "embedded");
        assert_eq!(series[0].outcome, "ok");
    }
}
