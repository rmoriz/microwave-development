//! `microwave-server`: the signed HTTP API, the `experimental` MCP surface and
//! the object-store routing reloader.
//!
//! Startup follows a fixed order: configuration, TLS and its signal handlers,
//! database bootstrap, secret bootstrap, the object-store snapshot, the
//! listener, and finally the OTLP exporter. Every step fails fast, so a bad
//! certificate, database URL or bucket never leaves a half-started server.

mod bootstrap;
mod object_store;
mod quotas;
mod reload;

use clap::{Parser, Subcommand};
use microwave_api::{router, AppState};
use microwave_config::{
    Config, DatabaseDriver, ObjectStoreBackend, SearchBackend, StorageCompression,
};
use microwave_metrics::{DependencyState, KeygenGauges, Metrics, PoolGauges};
use microwave_objectstore::{
    verify_buckets, ObjectStore, RoutingObjectStore, TenantSnapshot, TimedObjectStore,
};
use microwave_store::{Compression, MetadataStore, SqliteStore};
use microwave_store_postgres::PostgresStore;
use object_store::assemble;
use reload::{Reloader, Trigger};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Time allowed to drain in-flight requests after SIGTERM/SIGINT on the TLS
/// listener. Plain HTTP uses axum's graceful shutdown, which waits for active
/// requests without a separate timer.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "microwave-server", version, about = "Microwave Server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the server version.
    Version,
    /// Print the resolved configuration as JSON.
    Config {
        /// Path to a TOML configuration file.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Start the server.
    Serve {
        /// Path to a TOML configuration file.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Load configuration and initialize storage, then exit.
        #[arg(long)]
        check: bool,
    },
}

/// Serve every allocation from mimalloc's per-thread heaps.
///
/// glibc serialises a free that lands on a different thread than the
/// allocation once its per-thread cache (seven chunks per size class) is full,
/// and a Tokio service does that constantly: work stealing moves a task
/// between workers across `.await`, and the response path hands buffers to
/// `spawn_blocking` and takes them back. mimalloc keeps a heap per thread and
/// returns memory without a shared arena lock, which removes that contention
/// from the JSON-heavy request path.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
#[expect(
    clippy::print_stdout,
    reason = "`version` and `config` print their result, which is the command's output"
)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Command::Version => {
            println!("{}", env!("CARGO_PKG_VERSION"));
        }
        Command::Config { config } => {
            let mut config = Config::load(config.as_deref())?;
            // `config` is a user-facing diagnostic. Never print credentials.
            redact_config_for_output(&mut config);
            println!("{}", serde_json::to_string_pretty(&config)?);
        }
        Command::Serve { config, check } => {
            let mode = if check {
                ServeMode::Check
            } else {
                ServeMode::Run
            };
            serve_command(config, mode).await?;
        }
    }

    Ok(())
}

/// The listener handles set up before database bootstrap.
struct ReloadTasks {
    /// rustls handle the TLS reloader swaps certificates into.
    tls_config: Option<axum_server::tls_rustls::RustlsConfig>,
    /// Slot the startup snapshot fills once it exists.
    object_store: Arc<tokio::sync::RwLock<Option<Arc<Reloader>>>>,
}

/// Whether `serve` only validates the startup or also serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServeMode {
    /// Initialize storage and report the resolved facts, then exit.
    Check,
    /// Serve until SIGTERM/SIGINT.
    Run,
}

/// Load the configuration, bootstrap the store, and serve until shutdown.
async fn serve_command(
    config: Option<PathBuf>,
    mode: ServeMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = config.clone();
    let mut config = Config::load(config.as_deref())?;
    warn_implicit_mcp_superuser(&config);
    // Load and validate the pair before touching the database so a bad
    // certificate fails fast for both `serve` and `serve --check`.
    let tls = {
        if config.server.tls.is_enabled() {
            Some(microwave_tls::load(&config.server.tls).map_err(|error| error.to_string())?)
        } else {
            None
        }
    };
    let scheme = if tls.is_some() { "https" } else { "http" };
    let reload = install_tls_reload(tls.as_ref(), config.server.tls.reload_interval_seconds);

    // Register SIGTERM/SIGINT before database bootstrap and the listener
    // bind. The notification is retained if a signal arrives before the
    // server waits for it, so `docker stop` during startup still drains
    // instead of being a default terminate.
    let shutdown = Arc::new(tokio::sync::Notify::new());
    spawn_shutdown_handler(Arc::clone(&shutdown));

    // One registry for the whole process: the request middleware, the
    // `/_stats` view and the OTLP recorder all record into it.
    let metrics = Arc::new(Metrics::new());

    let database_url = config.resolved_database_url();
    let (store, sqlite) = open_store(&config, &database_url, &metrics).await?;
    let (webui_key, secret) = bootstrap_startup(&mut config, store.as_ref()).await?;
    store.set_quotas(quotas::resolve(&config, store.as_ref()).await?);
    // Shared with the API verifier and the reloader, so a rotated local
    // secret is honored by both sides of a reload.
    let local_secret = Arc::new(arc_swap::ArcSwap::from_pointee(secret.clone()));
    // Shared with the API, so an entry a reload adds applies to the next
    // organization creation instead of the startup snapshot.
    let quotas_config = Arc::new(arc_swap::ArcSwap::from_pointee(config.quotas.clone()));
    let (object_store, router) =
        build_timed_object_store(&config, &secret, store.as_ref(), Arc::clone(&metrics)).await?;

    if mode == ServeMode::Check {
        print_check_summary(&config, scheme, &database_url);
        return Ok(());
    }

    // Probe before the listener binds, with the exact stores the router will
    // serve: a typo or a key without `HeadBucket` rights must fail startup
    // just like it fails a reload.
    verify_buckets(&config.object_store, &router.current()).await?;

    // The boot id makes the ctl drop a status left by an older process. The
    // status is published before the listener accepts, so a ctl that starts
    // right after can rely on it.
    let reloader = Arc::new(Reloader::new(
        config_path,
        Arc::clone(&store),
        router,
        PathBuf::from(&config.paths.data_dir),
        Uuid::new_v4().to_string(),
        Arc::clone(&local_secret),
        Arc::clone(&quotas_config),
    ));
    if let Err(error) = reloader.write_boot_status() {
        tracing::warn!(%error, "failed to write the object store reload status");
    }
    let interval = config.object_store.reload_interval_seconds;
    if interval > 0 {
        reload::spawn_periodic_reloader(Arc::clone(&reloader), interval);
    }
    *reload.object_store.write().await = Some(reloader);

    let bind = config.server.bind.clone();
    let gauge_refresh_seconds = config.otel.gauge_refresh_seconds;
    // Bind before the provider exists: a bind failure must not leave an
    // initialized exporter behind with nothing to serve.
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let local_addr = listener.local_addr()?;

    let (mut state, otel) =
        build_state(config, sqlite, store, object_store, &metrics, scheme).await?;
    // The constructor seeded the handles from the config; use the ones the
    // reloader updates instead.
    state.local_bookshelf_secret = local_secret;
    state.quotas = quotas_config;
    let state = match webui_key {
        Some(public_key_pem) => state.with_webui_key(public_key_pem),
        None => state,
    };
    tracing::info!(%bind, %local_addr, scheme, "microwave-server listening");
    let reindex_worker = microwave_api::reindex_job::spawn(state.clone());
    let gauge_refresh = otel
        .as_ref()
        .map(|_| spawn_gauge_refresh(state.clone(), Arc::clone(&metrics), gauge_refresh_seconds));
    let served = serve(state, listener, reload.tls_config, shutdown).await;
    if let Some(worker) = reindex_worker {
        worker.abort();
    }
    flush_on_exit(gauge_refresh, otel).await;
    served?;
    Ok(())
}

/// Build the rustls handle and install the SIGHUP handler and the TLS polling
/// timer before any database work, bootstrap, or listener bind.
///
/// An early `kill -HUP` must never hit the default terminate action. The handler
/// is installed for plain HTTP too and reports that there is nothing to reload,
/// so a configured `ExecReload`/`docker kill --signal=HUP` stays safe.
fn install_tls_reload(
    tls: Option<&microwave_tls::LoadedTls>,
    reload_interval_seconds: u64,
) -> ReloadTasks {
    let tls_config =
        tls.map(|tls| axum_server::tls_rustls::RustlsConfig::from_config(Arc::clone(&tls.config)));
    let tls_reloader = Arc::new(TlsReloader::new(
        tls_config.clone(),
        tls.map(|tls| (tls.cert_path.clone(), tls.key_path.clone())),
    ));
    // Filled once the store and the startup snapshot exist; the handler logs
    // "reload not ready" until then.
    let object_store_reload: Arc<tokio::sync::RwLock<Option<Arc<Reloader>>>> =
        Arc::new(tokio::sync::RwLock::new(None));
    spawn_sighup_handler(Arc::clone(&tls_reloader), Arc::clone(&object_store_reload));
    if reload_interval_seconds > 0 {
        spawn_periodic_reloader(Arc::clone(&tls_reloader), reload_interval_seconds);
    }
    ReloadTasks {
        tls_config,
        object_store: object_store_reload,
    }
}

/// Open the metadata store the configured driver names and attach the metrics
/// registry.
///
/// SQLite also returns its concrete handle, which the API prefers for the
/// synchronous paths; Postgres works through the trait object only.
async fn open_store(
    config: &Config,
    database_url: &str,
    metrics: &Arc<Metrics>,
) -> Result<(Arc<dyn MetadataStore>, Option<Arc<SqliteStore>>), Box<dyn std::error::Error>> {
    let compression = store_compression(config.storage.compression);
    match config.database.driver {
        DatabaseDriver::Sqlite => {
            let path = sqlite_path(database_url);
            let store = Arc::new(SqliteStore::open_with_compression(
                Path::new(path),
                compression,
            )?);
            store.set_metrics(Arc::clone(metrics));
            Ok((Arc::<SqliteStore>::clone(&store), Some(store)))
        }
        DatabaseDriver::Postgres => {
            if !(database_url.starts_with("postgres://")
                || database_url.starts_with("postgresql://"))
            {
                return Err("database.driver = postgres requires database.url /                      MW_DATABASE__URL with a postgres:// URL"
                    .into());
            }
            let store = Arc::new(
                PostgresStore::connect_with_compression_and_pool(
                    database_url,
                    compression,
                    config.database.pool_size,
                )
                .await?,
            );
            store.set_metrics(Arc::clone(metrics));
            Ok((store, None))
        }
    }
}

/// Run the startup bootstrap: superuser, inherited ACLs, web UI key, the stored
/// `OTel` header secret and the object-store secret.
///
/// Returns the web UI public key (when one is configured) and the local
/// bookshelf secret, which is empty for S3/Garage because those clients sign
/// presigned URLs directly.
async fn bootstrap_startup(
    config: &mut Config,
    store: &dyn MetadataStore,
) -> Result<(Option<String>, String), Box<dyn std::error::Error>> {
    bootstrap::ensure_superuser(store, config).await?;
    bootstrap::upgrade_legacy_acls(store, config).await?;
    let webui_key = bootstrap::ensure_webui_key(config, store).await?;
    // Configuration and environment win over the stored header secret;
    // loading it here fails startup when the stored value is malformed
    // instead of failing the first export.
    bootstrap::apply_otel_secrets(config, store).await?;
    let secret = if matches!(config.object_store.backend, ObjectStoreBackend::Local) {
        let secret = bootstrap::ensure_object_store_secret(config, store).await?;
        config.object_store.secret = Some(secret.clone());
        secret
    } else {
        // S3/Garage clients use presigned URLs directly, so there is no local
        // bookshelf token secret to bootstrap. Credentials may still come from
        // the secret store.
        bootstrap::apply_bookshelf_secrets(config, store).await?;
        config.object_store.secret.clone().unwrap_or_default()
    };
    Ok((webui_key, secret))
}

/// Report the resolved startup facts for `serve --check` without dialing the
/// collector or probing a bucket.
///
/// The database URL is never printed: it may contain credentials.
#[expect(
    clippy::print_stderr,
    reason = "`serve --check` reports its result on stderr, which is the command's output"
)]
fn print_check_summary(config: &Config, scheme: &str, database_url: &str) {
    let backend = match config.database.driver {
        DatabaseDriver::Sqlite => format!("sqlite ({})", sqlite_path(database_url)),
        DatabaseDriver::Postgres => "postgres".to_string(),
    };
    eprintln!(
        "serve: configuration ok (bind {}, scheme {scheme}, database backend {backend})",
        config.server.bind
    );
    // Report the state without initializing the provider: `--check` must never
    // dial the collector.
    eprintln!(
        "otel: {}",
        if config.otel.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
}

/// Build the API state and, when enabled, the OTLP exporter.
///
/// A state that fails to construct shuts the exporter down again, so no
/// background export task survives the early return.
async fn build_state(
    config: Config,
    sqlite: Option<Arc<SqliteStore>>,
    store: Arc<dyn MetadataStore>,
    object_store: Arc<dyn ObjectStore + Send + Sync>,
    metrics: &Arc<Metrics>,
    scheme: &'static str,
) -> Result<(AppState, Option<microwave_otel::OtelGuard>), Box<dyn std::error::Error>> {
    let indexing_mode = indexing_mode(config.search.backend);
    let otel = if config.otel.enabled {
        Some(microwave_otel::init(
            &config.otel,
            Arc::clone(metrics),
            scheme,
            indexing_mode,
        )?)
    } else {
        None
    };
    let state = match sqlite {
        Some(sqlite) => {
            AppState::with_metrics(sqlite, Arc::new(config), object_store, Arc::clone(metrics))
        }
        None => AppState::with_metrics(store, Arc::new(config), object_store, Arc::clone(metrics)),
    };
    match state {
        Ok(state) => Ok((state, otel)),
        Err(error) => {
            if let Some(otel) = otel {
                if let Err(error) = otel.shutdown().await {
                    tracing::warn!(%error, "OTLP metric shutdown did not complete");
                }
            }
            Err(error.into())
        }
    }
}

/// Stop gauge sampling and flush the exporter on the way out.
///
/// Sampling stops before the final flush, so the last export is not raced by a
/// tick that still writes gauge values.
async fn flush_on_exit(
    gauge_refresh: Option<tokio::task::JoinHandle<()>>,
    otel: Option<microwave_otel::OtelGuard>,
) {
    if let Some(gauge_refresh) = gauge_refresh {
        gauge_refresh.abort();
        let _ = gauge_refresh.await;
    }
    if let Some(otel) = otel {
        // The guard applies `shutdown_timeout_ms` itself.
        if let Err(error) = otel.shutdown().await {
            tracing::warn!(%error, "OTLP metric shutdown did not complete");
        }
    }
}

/// Serve until shutdown, returning the accept-loop or TLS-serve error.
///
/// The caller keeps ownership of the metric guard and the refresh task, so an
/// early return here still reaches the flush path.
async fn serve(
    state: AppState,
    listener: tokio::net::TcpListener,
    tls_config: Option<axum_server::tls_rustls::RustlsConfig>,
    shutdown: Arc<tokio::sync::Notify>,
) -> Result<(), Box<dyn std::error::Error>> {
    // End every open converge log stream before draining requests, so SSE
    // handlers return promptly instead of holding shutdown until the grace
    // timer expires.
    let hub = Arc::clone(&state.converge_stream);
    if let Some(rustls_config) = tls_config {
        let hub = Arc::clone(&hub);
        let listener = listener.into_std()?;
        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();
        tokio::spawn(async move {
            shutdown.notified().await;
            hub.shutdown();
            shutdown_handle.graceful_shutdown(Some(SHUTDOWN_GRACE));
        });
        axum_server::from_tcp_rustls(listener, rustls_config)?
            .handle(handle)
            .serve(router(state).into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await?;
    } else {
        let hub = Arc::clone(&hub);
        let shutdown = Arc::clone(&shutdown);
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.notified().await;
            hub.shutdown();
        })
        .await?;
    }
    Ok(())
}

/// The `indexing.mode` attribute on the build-info series.
fn indexing_mode(backend: SearchBackend) -> &'static str {
    match backend {
        SearchBackend::Embedded => "embedded",
        SearchBackend::OpenSearch => "opensearch",
        SearchBackend::Elasticsearch => "elasticsearch",
    }
}

/// Sample the store, keygen and dependency probes into the registry once per
/// interval. The first tick fires immediately.
///
/// Backend errors are logged and skipped so one failing read does not stop the
/// loop; the next tick retries.
fn spawn_gauge_refresh(
    state: AppState,
    metrics: Arc<Metrics>,
    interval_seconds: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // `Config::validate` rejects zero, but an env-only config can still
        // reach this point with one; the interval panics on zero.
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_seconds.max(1)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let dependencies = state
                .dependency_states()
                .await
                .into_iter()
                .map(|(name, up)| DependencyState { name, up })
                .collect();
            metrics.set_dependencies(dependencies);
            metrics.set_pool(state.store.pool_stats().await.map(|pool| PoolGauges {
                idle: pool.idle,
                in_use: pool.in_use,
                max: pool.max,
            }));
            match state.store.maintenance_enabled().await {
                Ok(enabled) => metrics.set_maintenance(enabled),
                Err(error) => {
                    tracing::warn!(%error, "failed to read maintenance mode for metrics");
                }
            }
            match state.store.count_nodes().await {
                Ok(nodes) => metrics.set_nodes(nodes),
                Err(error) => tracing::warn!(%error, "failed to count nodes for metrics"),
            }
            let keygen = state.keygen.status();
            metrics.set_keygen(KeygenGauges {
                cached: keygen.cached,
                capacity: keygen.capacity,
                workers: keygen.workers,
                worker_failures: keygen.worker_failures,
                warm_up_failures: keygen.warm_up_failures,
                generated_on_demand: keygen.generated_on_demand,
                worker_healthy: keygen.worker_healthy,
            });
        }
    })
}

fn sqlite_path(database_url: &str) -> &str {
    database_url
        .strip_prefix("sqlite://")
        .unwrap_or(database_url)
}

/// Warn when an MCP organization resolves to the superuser principal (because
/// `principal` is unset or names the superuser) while writes are enabled. The
/// safe defaults stay unchanged; this only makes the risky combination visible
/// at startup.
fn warn_implicit_mcp_superuser(config: &Config) {
    if !config.mcp.enabled {
        return;
    }
    for (organization, entry) in &config.mcp.organizations {
        let configured = entry
            .principal
            .as_deref()
            .map(str::trim)
            .filter(|principal| !principal.is_empty());
        let implicit =
            configured.is_none() || configured == Some(config.auth.superuser_name.as_str());
        if implicit && entry.writes {
            tracing::warn!(
                organization = %organization,
                principal = configured.unwrap_or(config.auth.superuser_name.as_str()),
                "MCP organization uses the superuser principal with writes enabled; configure an explicit non-superuser principal or set writes = false"
            );
        }
    }
}

fn store_compression(compression: StorageCompression) -> Compression {
    match compression {
        StorageCompression::Zlib => Compression::Zlib,
        StorageCompression::None => Compression::None,
    }
}

/// Hide credentials before printing configuration.
fn redact_config_for_output(config: &mut Config) {
    config.redact_secrets();
}

fn listener_scheme(config: &Config) -> &'static str {
    if config.server.tls.is_enabled() {
        "https"
    } else {
        "http"
    }
}

/// Base URL for local `/bookshelf` presigned links.
///
/// `server.public_url` wins so a proxy-hosted deployment can hand out links on
/// the name clients use instead of the socket it listens on. Without it the
/// listener scheme and `server.bind` are used, because the server may serve
/// HTTPS directly.
pub(crate) fn local_object_store_base_url(config: &Config) -> String {
    match config.server.public_url.as_deref() {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => format!("{}://{}", listener_scheme(config), config.server.bind),
    }
}

/// Store kind for the object-store `backend` metric label. Never a path,
/// bucket or host.
fn object_store_backend_label(backend: ObjectStoreBackend) -> &'static str {
    match backend {
        ObjectStoreBackend::Local => "local",
        ObjectStoreBackend::S3 => "s3",
        ObjectStoreBackend::Garage => "garage",
    }
}

/// Wrap a built object store in the timing decorator. The label comes from the
/// configured backend, not from the store itself, so it never leaks a path.
fn timed_object_store(
    store: Arc<dyn ObjectStore + Send + Sync>,
    metrics: Arc<Metrics>,
    backend: ObjectStoreBackend,
) -> Arc<dyn ObjectStore + Send + Sync> {
    Arc::new(TimedObjectStore::new(
        store,
        metrics,
        object_store_backend_label(backend),
    ))
}

/// Build the configured object store and wrap it in the timing decorator.
///
/// The wrap lives here, next to the build, so the one call site cannot drop it
/// while the store keeps working silently unmeasured.
async fn build_timed_object_store(
    config: &Config,
    secret: &str,
    store: &dyn MetadataStore,
    metrics: Arc<Metrics>,
) -> Result<(Arc<dyn ObjectStore + Send + Sync>, Arc<RoutingObjectStore>), Box<dyn std::error::Error>>
{
    let router = build_object_store(config, secret, store).await?;
    let shared = Arc::<RoutingObjectStore>::clone(&router);
    let timed = timed_object_store(shared, metrics, config.object_store.backend);
    Ok((timed, router))
}

/// Build the router and install the startup snapshot.
///
/// The build itself lives in [`object_store::assemble`] so the reloader runs
/// the same loader. No bucket is probed here, so `serve --check` stays
/// network-free.
async fn build_object_store(
    config: &Config,
    secret: &str,
    store: &dyn MetadataStore,
) -> Result<Arc<RoutingObjectStore>, Box<dyn std::error::Error>> {
    let router = Arc::new(RoutingObjectStore::new(TenantSnapshot::default()));
    router.install(assemble(config, store, secret).await?);
    Ok(router)
}

/// Shared TLS reload state for the signal handler and the polling timer.
///
/// Reloads are serialized: a SIGHUP that arrives while a timer reload is
/// running waits for it and then reloads again instead of racing the file reads
/// and the `ArcSwap` update.
struct TlsReloader {
    target: Option<TlsReloadTarget>,
    lock: tokio::sync::Mutex<()>,
}

struct TlsReloadTarget {
    handle: axum_server::tls_rustls::RustlsConfig,
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl TlsReloader {
    fn new(
        handle: Option<axum_server::tls_rustls::RustlsConfig>,
        paths: Option<(PathBuf, PathBuf)>,
    ) -> Self {
        let target = match (handle, paths) {
            (Some(handle), Some((cert_path, key_path))) => Some(TlsReloadTarget {
                handle,
                cert_path,
                key_path,
            }),
            _ => None,
        };
        Self {
            target,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    async fn reload(&self, trigger: &'static str) {
        let Some(target) = &self.target else {
            tracing::info!(trigger, "TLS is disabled; nothing to reload");
            return;
        };
        let _guard = self.lock.lock().await;
        reload_tls(&target.handle, &target.cert_path, &target.key_path, trigger).await;
    }
}

/// Install the SIGHUP handler synchronously, before database bootstrap and the
/// listener bind. Plain-HTTP deployments get the handler too, so a configured
/// `ExecReload`/`docker kill --signal=HUP` is always safe.
///
/// The TLS reload runs first; the tenant routing reload follows through the
/// slot once startup has filled it. A HUP before that only reloads TLS.
fn spawn_sighup_handler(
    tls: Arc<TlsReloader>,
    object_store: Arc<tokio::sync::RwLock<Option<Arc<Reloader>>>>,
) {
    #[cfg(unix)]
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(mut hangup) => {
            tracing::info!("installed SIGHUP handler");
            tokio::spawn(async move {
                while hangup.recv().await.is_some() {
                    tls.reload("SIGHUP").await;
                    let reloader = object_store.read().await.clone();
                    if let Some(reloader) = reloader {
                        if let Err(error) = reloader.reload(Trigger::Sighup).await {
                            tracing::error!(
                                %error,
                                "object store reload failed; keeping the previous snapshot"
                            );
                        }
                    } else {
                        tracing::info!("object store reload not ready");
                    }
                }
            });
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "failed to install the SIGHUP handler; signals will not reload TLS"
            );
        }
    }

    #[cfg(not(unix))]
    let _ = (tls, object_store);
}

/// Install SIGTERM and SIGINT handlers before database bootstrap and the
/// listener bind. The notification is retained if a signal arrives before the
/// server starts waiting, so a container stop during startup still drains.
fn spawn_shutdown_handler(shutdown: Arc<tokio::sync::Notify>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut terminate), Ok(mut interrupt)) => {
                tracing::info!("installed SIGTERM/SIGINT shutdown handlers");
                tokio::spawn(async move {
                    let signal = tokio::select! {
                        _ = terminate.recv() => "SIGTERM",
                        _ = interrupt.recv() => "SIGINT",
                    };
                    tracing::info!(
                        signal,
                        "shutdown signal received; draining in-flight requests"
                    );
                    shutdown.notify_one();
                });
            }
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(
                    %error,
                    "failed to install SIGTERM/SIGINT handlers; the process will terminate without draining"
                );
            }
        }
    }

    #[cfg(not(unix))]
    {
        tokio::spawn(async move {
            match tokio::signal::ctrl_c().await {
                Ok(()) => {
                    tracing::info!(
                        signal = "SIGINT",
                        "shutdown signal received; draining in-flight requests"
                    );
                    shutdown.notify_one();
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "failed to wait for Ctrl-C; the process will terminate without draining"
                    );
                }
            }
        });
    }
}

/// Poll the configured certificate/key files. The first tick is immediate and
/// performs one unconditional reload, covering a rotation that landed during
/// startup or database bootstrap. Later ticks reload only when the file
/// metadata changed.
fn spawn_periodic_reloader(reloader: Arc<TlsReloader>, interval_seconds: u64) {
    tokio::spawn(async move {
        let Some(target) = reloader.target.as_ref() else {
            return;
        };
        // Capture the stamps before the priming reload. Any write after this
        // point changes the stamp and triggers another reload, so a change
        // racing the priming read cannot be missed.
        let mut last_seen = pair_stamp(&target.cert_path, &target.key_path);
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_seconds));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        reloader.reload("startup-check").await;
        loop {
            ticker.tick().await;
            let current = pair_stamp(&target.cert_path, &target.key_path);
            if current == last_seen {
                continue;
            }
            // Record the observed files even when loading fails, so an
            // unchanged invalid pair produces one clear error instead of one
            // per tick. The next write changes the stamp and retries.
            last_seen = current;
            reloader.reload("interval").await;
        }
    });
}

/// Metadata used to notice replaced certificate/key files without re-reading
/// unchanged files on every timer tick.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn pair_stamp(cert_path: &Path, key_path: &Path) -> (Option<FileStamp>, Option<FileStamp>) {
    (file_stamp(cert_path), file_stamp(key_path))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Validate and install a replacement pair. On failure the previous pair stays
/// active. Errors mention the configured paths but never key material.
async fn reload_tls(
    handle: &axum_server::tls_rustls::RustlsConfig,
    cert_path: &Path,
    key_path: &Path,
    trigger: &'static str,
) {
    let cert_path_owned = cert_path.to_path_buf();
    let key_path_owned = key_path.to_path_buf();
    let loaded = tokio::task::spawn_blocking(move || {
        microwave_tls::load_paths(&cert_path_owned, &key_path_owned)
    })
    .await;

    match loaded {
        Ok(Ok(loaded)) => {
            handle.reload_from_config(loaded.config);
            tracing::info!(
                trigger,
                cert = %cert_path.display(),
                key = %key_path.display(),
                "reloaded TLS certificate and key"
            );
        }
        Ok(Err(error)) => {
            tracing::error!(
                trigger,
                cert = %cert_path.display(),
                key = %key_path.display(),
                %error,
                "TLS certificate reload failed; keeping the previous certificate"
            );
        }
        Err(error) => {
            tracing::error!(
                trigger,
                cert = %cert_path.display(),
                key = %key_path.display(),
                %error,
                "TLS certificate reload task failed; keeping the previous certificate"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_object_store, build_timed_object_store, local_object_store_base_url,
        object_store_backend_label, redact_config_for_output, spawn_gauge_refresh,
        warn_implicit_mcp_superuser, PoolGauges,
    };
    use microwave_api::AppState;
    use microwave_config::{Config, McpOrgConfig, ObjectStoreBackend};
    use microwave_metrics::Metrics;
    use microwave_objectstore::{LocalObjectStore, ObjectStore};
    use microwave_store::{MaintenanceMode, NewNode, SqliteStore};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl Write for LogCapture {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for LogCapture {
        type Writer = LogCapture;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The startup warning is the only signal that a write-enabled organization
    /// still runs as the ACL-bypassing superuser. Pin its trigger conditions.
    #[test]
    fn warns_only_for_write_enabled_implicit_superuser_organizations() {
        let capture = LogCapture::default();
        let writer = capture.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .try_init()
            .ok();

        let mut config = Config::default();
        config.mcp.enabled = true;
        let superuser = config.auth.superuser_name.clone();
        config
            .mcp
            .organizations
            .insert("implicit".into(), McpOrgConfig::default());
        config.mcp.organizations.insert(
            superuser.clone(),
            McpOrgConfig {
                principal: Some(superuser),
                ..Default::default()
            },
        );
        config.mcp.organizations.insert(
            "explicit".into(),
            McpOrgConfig {
                principal: Some("agent".into()),
                ..Default::default()
            },
        );
        config.mcp.organizations.insert(
            "read-only".into(),
            McpOrgConfig {
                writes: false,
                ..Default::default()
            },
        );

        warn_implicit_mcp_superuser(&config);
        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("organization=implicit"), "logs: {logs}");
        assert!(logs.contains("organization=pivotal"), "logs: {logs}");
        assert!(!logs.contains("organization=explicit"), "logs: {logs}");
        assert!(!logs.contains("organization=read-only"), "logs: {logs}");

        let mut disabled = Config::default();
        disabled
            .mcp
            .organizations
            .insert("disabled".into(), McpOrgConfig::default());
        capture.0.lock().unwrap().clear();
        warn_implicit_mcp_superuser(&disabled);
        assert!(capture.0.lock().unwrap().is_empty());
    }

    /// The interval is set to an hour, so only the immediate first tick can
    /// fill the gauges; a regression to a delayed first tick would time out.
    #[tokio::test]
    async fn gauge_refresh_populates_every_gauge_on_the_first_tick() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open(&dir.path().join("test.db")).unwrap());
        let org = store.create_org("gauge-org", "Gauge Org").unwrap();
        let creator = store.create_actor().unwrap();
        store
            .create_container_for_org_with_acl(&org.id, "nodes", &creator)
            .unwrap();
        store
            .create_node(
                &org.id,
                NewNode {
                    name: "node-1",
                    body: r#"{"name":"node-1"}"#,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: &creator,
                },
            )
            .unwrap();
        store
            .set_maintenance_enabled(MaintenanceMode::Enabled)
            .unwrap();

        let config = Arc::new(Config::default());
        let object_store: Arc<dyn ObjectStore + Send + Sync> = Arc::new(LocalObjectStore::new(
            dir.path().join("objects"),
            "secret",
            "http://0.0.0.0:8000",
        ));
        let metrics = Arc::new(Metrics::new());
        let state =
            AppState::with_metrics(store, config, object_store, Arc::clone(&metrics)).unwrap();

        let gauge_refresh = spawn_gauge_refresh(state.clone(), Arc::clone(&metrics), 3600);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if metrics.maintenance()
                    && metrics.nodes() == 1
                    && metrics.keygen().capacity > 0
                    && !metrics.dependencies().is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the refresh task must populate the gauges on its first tick");
        gauge_refresh.abort();
        let _ = gauge_refresh.await;

        assert_eq!(metrics.nodes(), 1);
        assert!(metrics.maintenance());
        assert_eq!(metrics.keygen().capacity, state.config.keygen.size);
        assert!(
            !metrics.dependencies().is_empty(),
            "the refresh must record the dependency probes"
        );
        assert_eq!(
            metrics.pool(),
            state.store.pool_stats().await.map(|pool| PoolGauges {
                idle: pool.idle,
                in_use: pool.in_use,
                max: pool.max,
            })
        );
    }

    /// One label per configured backend, and never the path or endpoint.
    #[test]
    fn object_store_backend_labels_are_bounded() {
        for (backend, expected) in [
            (ObjectStoreBackend::Local, "local"),
            (ObjectStoreBackend::S3, "s3"),
            (ObjectStoreBackend::Garage, "garage"),
        ] {
            assert_eq!(object_store_backend_label(backend), expected);
        }
    }

    /// The built object store reaches the metrics through the timer, and the
    /// label comes from the configured backend rather than the store. This goes
    /// through the same helper the `serve` path uses, so dropping the wrap
    /// there fails here.
    #[tokio::test]
    async fn timed_object_store_wraps_the_store_with_the_backend_label() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let mut config = Config::default();
        config.object_store.backend = ObjectStoreBackend::Local;
        config.paths.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = Arc::new(Metrics::new());

        let (store, _router) =
            build_timed_object_store(&config, "secret", &store, Arc::clone(&metrics))
                .await
                .unwrap();
        store.health_check().unwrap();

        let series = metrics.object_store_series();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].backend, "local");
        assert_eq!(series[0].operation, "health_check");
        assert_eq!(series[0].outcome, "ok");
    }

    /// `local` never routes per organization: the whole deployment shares one
    /// default store.
    #[tokio::test]
    async fn a_local_deployment_gets_only_a_default_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let mut config = Config::default();
        config.object_store.backend = ObjectStoreBackend::Local;
        config.paths.data_dir = dir.path().to_string_lossy().into_owned();

        let router = build_object_store(&config, "secret", &store).await.unwrap();

        router.health_check().unwrap();
        assert!(matches!(
            router.get("some-org", "0123456789abcdef0123456789abcdef"),
            Err(microwave_objectstore::ObjectStoreError::NotFound)
        ));
    }

    #[test]
    fn local_object_store_uses_https_only_when_tls_is_enabled() {
        let plain = Config::default();
        assert_eq!(local_object_store_base_url(&plain), "http://0.0.0.0:8000");

        let mut tls = Config::default();
        tls.server.tls.cert_path = Some("/etc/microwave/tls.crt".into());
        tls.server.tls.key_path = Some("/etc/microwave/tls.key".into());
        assert_eq!(local_object_store_base_url(&tls), "https://0.0.0.0:8000");

        let mut disabled = tls;
        disabled.server.tls.enabled = Some(false);
        assert_eq!(
            local_object_store_base_url(&disabled),
            "http://0.0.0.0:8000"
        );
    }

    #[test]
    fn local_object_store_prefers_the_public_url() {
        let mut config = Config::default();
        config.server.public_url = Some("https://microwave.example.com".into());
        assert_eq!(
            local_object_store_base_url(&config),
            "https://microwave.example.com"
        );

        // A trailing slash would produce `//bookshelf` in the presigned path.
        config.server.public_url = Some("https://microwave.example.com/".into());
        assert_eq!(
            local_object_store_base_url(&config),
            "https://microwave.example.com"
        );
    }

    #[test]
    fn redacts_database_data_collector_and_object_store_credentials() {
        let mut config = Config::default();
        config.database.url =
            Some("postgres://microwave:s3cr3t@db.example.com/microwave".to_string());
        config.data_collector.token = Some("collector-token".to_string());
        config.object_store.secret = Some("bookshelf-secret".to_string());
        config.object_store.access_key = Some("access-key".to_string());
        config.object_store.secret_key = Some("secret-key".to_string());
        config.stats.password = Some("stats-secret".to_string());
        config.compliance_proxy.token = Some("compliance-token".to_string());
        config.compliance_proxy.url = Some("https://ops:hunter2@automate.example.com/api".into());
        config.search.url = Some("https://elastic:hunter2@search.example.com/".into());
        config.mcp.organizations.insert(
            "acme".to_string(),
            microwave_config::McpOrgConfig {
                token: Some("mcp-token".to_string()),
                ..Default::default()
            },
        );

        redact_config_for_output(&mut config);

        assert_eq!(
            config.database.url.as_deref(),
            Some("postgres://microwave:***@db.example.com/microwave")
        );
        assert_eq!(config.data_collector.token.as_deref(), Some("***"));
        assert_eq!(config.object_store.secret.as_deref(), Some("***"));
        assert_eq!(config.object_store.access_key.as_deref(), Some("***"));
        assert_eq!(config.object_store.secret_key.as_deref(), Some("***"));
        assert_eq!(config.stats.password.as_deref(), Some("***"));
        assert_eq!(config.compliance_proxy.token.as_deref(), Some("***"));
        assert_eq!(
            config.compliance_proxy.url.as_deref(),
            Some("https://ops:***@automate.example.com/api")
        );
        assert_eq!(
            config.search.url.as_deref(),
            Some("https://elastic:***@search.example.com/")
        );
        assert_eq!(
            config.mcp.organizations["acme"].token.as_deref(),
            Some("***")
        );
    }

    #[test]
    fn keeps_none_secrets_none() {
        let mut config = Config::default();
        config.stats.password = None;

        redact_config_for_output(&mut config);

        assert_eq!(config.stats.password, None);
    }
}
