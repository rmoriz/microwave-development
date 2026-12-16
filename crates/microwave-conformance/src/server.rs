//! Lifecycle management for a locally started `microwave-server`.

use crate::artifacts::{keep_artifacts_on_failure, workspace_root, RunDir};
use crate::config::ServerConfig;
use crate::ctl::Ctl;
use crate::world::{ExternalTarget, World};
use crate::HarnessError;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::net::TcpListener;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const LOG_TAIL_LINES: usize = 40;

/// Hidden process, config and artifact ownership for a managed server.
///
/// Dropping this kills and reaps the child before retaining or removing the
/// run directory, matching the public [`ManagedServer`] lifecycle.
#[derive(Debug)]
pub(crate) struct ManagedOwned {
    child: Option<Child>,
    base_url: String,
    config_path: PathBuf,
    data_dir: PathBuf,
    run_dir: RunDir,
}

impl ManagedOwned {
    async fn restart(&mut self) -> Result<(), HarnessError> {
        let binary = server_binary()?;
        stop_child(&mut self.child);
        let log_path = self.run_dir.path().join("server.log");
        let child = launch_ready(
            &binary,
            &self.config_path,
            &log_path,
            &self.base_url,
            &mut self.run_dir,
        )
        .await?;
        self.child = Some(child);
        Ok(())
    }
}

impl Drop for ManagedOwned {
    fn drop(&mut self) {
        stop_child(&mut self.child);
        keep_artifacts_on_failure(&mut self.run_dir);
    }
}

/// A running `microwave-server` process with its own fresh data directory.
///
/// Each server binds an unused loopback port, keeps its generated config,
/// data, logs and future artifacts in a per-run directory, and is killed and
/// reaped when dropped. On panic or `MW_CONFORMANCE_KEEP=1` the artifact
/// directory is retained and its path printed.
#[derive(Debug)]
pub struct ManagedServer {
    world: World,
    owned: ManagedOwned,
}

impl ManagedServer {
    /// Creates a fresh run directory, applies `edit` to the base config, writes
    /// the config and starts `microwave-server`, waiting up to 60 seconds for
    /// `GET /_status` to succeed.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Unavailable`] when the server binary cannot be
    /// found, [`HarnessError::Io`] for local setup failures, and
    /// [`HarnessError::Server`] containing the retained artifact path and the
    /// tail of `server.log` when the process exits early or never becomes
    /// ready.
    pub async fn start(edit: impl FnOnce(&mut ServerConfig)) -> Result<Self, HarnessError> {
        let (owned, world) = start_managed(edit).await?;
        Ok(Self { world, owned })
    }

    /// Target-neutral world handle connected to this server with the generated
    /// superuser key.
    ///
    /// The world stays valid across [`Self::restart`] because the base URL,
    /// key and signing options do not change.
    #[must_use]
    pub fn world(&self) -> &World {
        &self.world
    }

    /// Base HTTP URL of the managed server, for example `http://127.0.0.1:<port>`.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.owned.base_url
    }

    /// Path to the generated `microwave.toml`.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.owned.config_path
    }

    /// Path to the server's data directory containing `pivotal.pem` and SQLite files.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.owned.data_dir
    }

    /// Path to the per-run artifact directory holding config, data and logs.
    #[must_use]
    pub fn artifact_dir(&self) -> &Path {
        self.owned.run_dir.path()
    }

    /// Handle for running `microwave-ctl` against this server's generated
    /// `microwave.toml`.
    #[must_use]
    pub fn ctl(&self) -> Ctl<'_> {
        Ctl::new(&self.owned.config_path)
    }

    /// Process id of the current server child, or zero when no child is running.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.owned.child.as_ref().map_or(0, Child::id)
    }

    /// Terminates the current child, waits for it to exit and starts a new
    /// child with the same config file, data directory and port. Log output is
    /// appended to the existing `server.log`.
    ///
    /// # Errors
    ///
    /// Returns the same setup and startup errors as [`Self::start`]; on a
    /// startup failure artifacts are kept and the log tail is included.
    pub async fn restart(&mut self) -> Result<(), HarnessError> {
        self.owned.restart().await
    }
}

pub(crate) async fn start_managed(
    edit: impl FnOnce(&mut ServerConfig),
) -> Result<(ManagedOwned, World), HarnessError> {
    let binary = server_binary()?;
    let port = pick_unused_port().await?;
    let mut run_dir = RunDir::create("server")?;
    let data_dir = run_dir.path().join("data");
    std::fs::create_dir_all(&data_dir)?;
    let config_path = run_dir.path().join("microwave.toml");
    let log_path = run_dir.path().join("server.log");

    let mut config = ServerConfig::new(port, &data_dir);
    edit(&mut config);
    config.write_to(&config_path)?;

    let base_url = format!("http://127.0.0.1:{port}");
    let child = launch_ready(&binary, &config_path, &log_path, &base_url, &mut run_dir).await?;

    let world = match build_world(&base_url, &data_dir, run_dir.path()) {
        Ok(world) => world,
        Err(error) => {
            let mut child = Some(child);
            stop_child(&mut child);
            return Err(startup_failure(
                &mut run_dir,
                &log_path,
                format!("failed to initialize world: {error}"),
            ));
        }
    };

    Ok((
        ManagedOwned {
            child: Some(child),
            base_url,
            config_path,
            data_dir,
            run_dir,
        },
        world,
    ))
}

fn build_world(
    base_url: &str,
    data_dir: &Path,
    artifact_dir: &Path,
) -> Result<World, HarnessError> {
    let superuser_key = std::fs::read_to_string(data_dir.join("pivotal.pem"))?;
    let target = ExternalTarget {
        base_url: base_url.to_string(),
        superuser_name: String::from("pivotal"),
        superuser_key,
        signing: crate::SigningOptions::default(),
    };
    World::in_dir(target, artifact_dir.to_path_buf())
}

fn server_binary() -> Result<PathBuf, HarnessError> {
    let path = match std::env::var_os("MW_SERVER_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => workspace_root()
            .join("target")
            .join("debug")
            .join("microwave-server"),
    };
    if path.is_file() {
        Ok(path)
    } else {
        Err(HarnessError::Unavailable(
            "microwave-server binary not found; build it with `cargo build --bin microwave-server` or run through `scripts/run-conformance.sh`",
        ))
    }
}

async fn pick_unused_port() -> Result<u16, HarnessError> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn spawn_server(binary: &Path, config_path: &Path, log_path: &Path) -> Result<Child, HarnessError> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let stderr = log.try_clone()?;
    let child = Command::new(binary)
        .arg("serve")
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .spawn()?;
    Ok(child)
}

async fn launch_ready(
    binary: &Path,
    config_path: &Path,
    log_path: &Path,
    base_url: &str,
    run_dir: &mut RunDir,
) -> Result<Child, HarnessError> {
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut child = match spawn_server(binary, config_path, log_path) {
        Ok(child) => child,
        Err(error) => {
            let artifact_dir = run_dir.path().to_path_buf();
            run_dir.keep();
            return Err(HarnessError::Server(format!(
                "failed to spawn microwave-server {}: {error}; artifacts kept at {}; see {}",
                binary.display(),
                artifact_dir.display(),
                log_path.display()
            )));
        }
    };

    let status_url = format!("{base_url}/_status");
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(startup_failure(
                    run_dir,
                    log_path,
                    format!("server exited during startup with {status}"),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(startup_failure(
                    run_dir,
                    log_path,
                    format!("failed to poll server process: {error}"),
                ));
            }
        }

        if let Ok(response) = client
            .get(&status_url)
            .timeout(Duration::from_secs(1))
            .send()
            .await
        {
            if response.status().is_success() {
                return Ok(child);
            }
        }

        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(startup_failure(
                run_dir,
                log_path,
                format!(
                    "server at {base_url} did not become ready within {}s",
                    STARTUP_TIMEOUT.as_secs()
                ),
            ));
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn startup_failure(
    run_dir: &mut RunDir,
    log_path: &Path,
    summary: impl std::fmt::Display,
) -> HarnessError {
    let tail = read_log_tail(log_path);
    let artifact_dir = run_dir.path().to_path_buf();
    run_dir.keep();
    HarnessError::Server(format!(
        "{summary}; artifacts kept at {}; see {}:\n{tail}",
        artifact_dir.display(),
        log_path.display()
    ))
}

fn read_log_tail(log_path: &Path) -> String {
    let content = match std::fs::read_to_string(log_path) {
        Ok(content) => content,
        Err(error) => return format!("<could not read {}: {error}>", log_path.display()),
    };
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(LOG_TAIL_LINES);
    if start == lines.len() {
        return String::from("<server.log is empty>");
    }
    lines[start..].join("\n")
}

fn stop_child(child: &mut Option<Child>) {
    if let Some(mut running) = child.take() {
        let _ = running.kill();
        let _ = running.wait();
    }
}
