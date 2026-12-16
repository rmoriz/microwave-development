//! Target-neutral world handle and external target configuration.

use crate::artifacts::{keep_artifacts_on_failure, RunDir};
use crate::client::{Client, SigningOptions};
use crate::server::ManagedOwned;
use crate::HarnessError;
use microwave_crypto::SignVersion;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// An already running Chef-compatible server addressed with standard signed
/// API credentials.
#[derive(Clone)]
pub struct ExternalTarget {
    /// Base HTTP(S) URL without a trailing slash.
    pub base_url: String,
    /// Superuser name used for signing, defaulting to `pivotal`.
    pub superuser_name: String,
    /// PEM-encoded private key of the superuser.
    pub superuser_key: String,
    /// Protocol settings for signed requests.
    pub signing: SigningOptions,
}

impl std::fmt::Debug for ExternalTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalTarget")
            .field("base_url", &self.base_url)
            .field("superuser_name", &self.superuser_name)
            .field("superuser_key", &"[redacted]")
            .field("signing", &self.signing)
            .finish()
    }
}

impl ExternalTarget {
    /// Builds a target from the `MW_CONFORMANCE_*` environment variables.
    ///
    /// # Errors
    ///
    /// Returns the same configuration and I/O errors as [`Self::from_lookup`].
    pub fn from_env() -> Result<Self, HarnessError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Builds a target from a variable lookup function.
    ///
    /// `MW_CONFORMANCE_URL` is required. The key comes from
    /// `MW_CONFORMANCE_SUPERUSER_KEY` or is read from the file named by
    /// `MW_CONFORMANCE_SUPERUSER_KEY_PATH`. Superuser name, Chef version, sign
    /// version (`1.0`, `1.1`, `1.3`) and API version default to `pivotal`,
    /// `18.10.17`, `1.3` and `0`.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] when a required variable is missing,
    /// the URL is empty, the sign version is unsupported, or the key file
    /// cannot be read.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, HarnessError> {
        let get = |name: &str| lookup(name).filter(|value| !value.is_empty());

        let base_url = get("MW_CONFORMANCE_URL")
            .ok_or_else(|| HarnessError::Config(String::from("MW_CONFORMANCE_URL is required")))?;
        let base_url = base_url.trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(HarnessError::Config(String::from(
                "MW_CONFORMANCE_URL must not be empty",
            )));
        }

        let superuser_name =
            get("MW_CONFORMANCE_SUPERUSER_NAME").unwrap_or_else(|| String::from("pivotal"));

        let superuser_key = if let Some(key) = get("MW_CONFORMANCE_SUPERUSER_KEY") {
            key
        } else if let Some(path) = get("MW_CONFORMANCE_SUPERUSER_KEY_PATH") {
            std::fs::read_to_string(&path).map_err(|error| {
                HarnessError::Config(format!(
                    "failed to read MW_CONFORMANCE_SUPERUSER_KEY_PATH {path}: {error}"
                ))
            })?
        } else {
            return Err(HarnessError::Config(String::from(
                "MW_CONFORMANCE_SUPERUSER_KEY or MW_CONFORMANCE_SUPERUSER_KEY_PATH is required",
            )));
        };

        let version = match get("MW_CONFORMANCE_SIGN_VERSION").as_deref() {
            None | Some("1.3") => SignVersion::V1_3,
            Some("1.0") => SignVersion::V1_0,
            Some("1.1") => SignVersion::V1_1,
            Some(other) => {
                return Err(HarnessError::Config(format!(
                    "unsupported MW_CONFORMANCE_SIGN_VERSION {other:?}; expected 1.0, 1.1 or 1.3"
                )));
            }
        };
        let chef_version =
            get("MW_CONFORMANCE_CHEF_VERSION").unwrap_or_else(|| String::from("18.10.17"));
        let api_version = get("MW_CONFORMANCE_API_VERSION").unwrap_or_else(|| String::from("0"));

        Ok(Self {
            base_url,
            superuser_name,
            superuser_key,
            signing: SigningOptions {
                version,
                chef_version,
                api_version,
            },
        })
    }
}

/// Target-neutral access point to a Chef-compatible server.
///
/// A world owns the base URL, superuser credentials, signing options and the
/// shared redacted HTTP trace at `<artifacts_dir>/http.jsonl`.
pub struct World {
    base_url: String,
    superuser_name: String,
    superuser_key: String,
    signing: SigningOptions,
    artifacts_dir: PathBuf,
    trace: Arc<Mutex<std::fs::File>>,
    run_dir: Option<RunDir>,
    managed: Option<Box<ManagedOwned>>,
}

impl std::fmt::Debug for World {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("World")
            .field("base_url", &self.base_url)
            .field("superuser_name", &self.superuser_name)
            .field("superuser_key", &"[redacted]")
            .field("signing", &self.signing)
            .field("artifacts_dir", &self.artifacts_dir)
            .field("trace", &self.trace)
            .field("run_dir", &self.run_dir)
            .field("managed", &self.managed.is_some())
            .finish()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Managed worlds keep `run_dir: None`; `ManagedOwned::drop` owns their
        // artifact retention. External worlds own their run directory here.
        if let Some(run_dir) = self.run_dir.as_mut() {
            keep_artifacts_on_failure(run_dir);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Managed,
    External,
}

fn target_mode(lookup: &impl Fn(&str) -> Option<String>) -> Result<TargetMode, HarnessError> {
    match lookup("MW_CONFORMANCE_TARGET")
        .filter(|value| !value.is_empty())
        .as_deref()
    {
        None | Some("managed") => Ok(TargetMode::Managed),
        Some("external") => Ok(TargetMode::External),
        Some(other) => Err(HarnessError::Config(format!(
            "unsupported MW_CONFORMANCE_TARGET {other:?}; expected \"managed\" or \"external\""
        ))),
    }
}

impl World {
    /// Connects to the target selected by `MW_CONFORMANCE_TARGET`.
    ///
    /// When the variable is unset, empty or `managed`, starts a private
    /// managed server with the default config and keeps ownership of its
    /// process, config and artifacts hidden inside the returned world, which
    /// kills the server when dropped. When the variable is `external`,
    /// connects using [`ExternalTarget::from_env`] and the
    /// `MW_CONFORMANCE_URL` and credential variables.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] when `MW_CONFORMANCE_TARGET` has an
    /// unsupported value or external-target configuration is missing,
    /// [`HarnessError::Unavailable`] when managed mode cannot find the server
    /// binary, and [`HarnessError::Server`] when the hidden server fails to
    /// start.
    pub async fn from_env() -> Result<Self, HarnessError> {
        Self::from_lookup(|key| std::env::var(key).ok()).await
    }

    pub(crate) async fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, HarnessError> {
        match target_mode(&lookup)? {
            TargetMode::Managed => {
                let (owned, mut world) = crate::server::start_managed(|_| {}).await?;
                world.managed = Some(Box::new(owned));
                Ok(world)
            }
            TargetMode::External => {
                let target = ExternalTarget::from_lookup(lookup)?;
                Self::connect(target).await
            }
        }
    }

    /// Connects to an external target, creating a fresh run directory for its
    /// trace and keys.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] when the target URL is empty,
    /// [`HarnessError::Io`] when the run directory or trace file cannot be
    /// created.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "connect is async to match the target-neutral API and future network-backed world setup"
    )]
    pub async fn connect(target: ExternalTarget) -> Result<Self, HarnessError> {
        let run_dir = RunDir::create("world")?;
        let artifacts_dir = run_dir.path().to_path_buf();
        let mut world = Self::in_dir(target, artifacts_dir)?;
        world.run_dir = Some(run_dir);
        Ok(world)
    }

    pub(crate) fn in_dir(
        target: ExternalTarget,
        artifacts_dir: PathBuf,
    ) -> Result<Self, HarnessError> {
        let base_url = target.base_url.trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(HarnessError::Config(String::from(
                "target base URL must not be empty",
            )));
        }
        std::fs::create_dir_all(&artifacts_dir)?;
        let trace = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(artifacts_dir.join("http.jsonl"))?;
        Ok(Self {
            base_url,
            superuser_name: target.superuser_name,
            superuser_key: target.superuser_key,
            signing: target.signing,
            artifacts_dir,
            trace: Arc::new(Mutex::new(trace)),
            run_dir: None,
            managed: None,
        })
    }

    /// Base HTTP(S) URL of the target without a trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// A signed client authenticated as the superuser.
    #[must_use]
    pub fn superuser(&self) -> Client {
        Client::new(
            &self.base_url,
            self.superuser_name.clone(),
            self.superuser_key.clone(),
            self.signing.clone(),
            Arc::clone(&self.trace),
        )
    }

    /// Directory holding this world's `http.jsonl` trace and key artifacts.
    #[must_use]
    pub fn artifacts_dir(&self) -> &Path {
        &self.artifacts_dir
    }

    pub(crate) fn client_for(&self, user_id: &str, private_key_pem: &str) -> Client {
        Client::new(
            &self.base_url,
            user_id.to_string(),
            private_key_pem.to_string(),
            self.signing.clone(),
            Arc::clone(&self.trace),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{target_mode, ExternalTarget, TargetMode, World};
    use crate::client::SigningOptions;
    use crate::HarnessError;
    use std::sync::{Arc, Mutex};

    const FAKE_KEY: &str = "fake-key-material-do-not-show";

    fn target() -> ExternalTarget {
        ExternalTarget {
            base_url: "http://127.0.0.1:1".to_string(),
            superuser_name: "pivotal".to_string(),
            superuser_key: FAKE_KEY.to_string(),
            signing: SigningOptions::default(),
        }
    }

    #[test]
    fn external_target_debug_redacts_key() {
        let debug = format!("{:?}", target());
        assert!(!debug.contains(FAKE_KEY), "debug: {debug}");
        assert!(debug.contains("[redacted]"), "debug: {debug}");
    }

    #[test]
    fn world_debug_redacts_key() {
        let trace = tempfile::tempfile().unwrap();
        let world = World {
            base_url: "http://127.0.0.1:1".to_string(),
            superuser_name: "pivotal".to_string(),
            superuser_key: target().superuser_key,
            signing: SigningOptions::default(),
            artifacts_dir: std::env::temp_dir(),
            trace: Arc::new(Mutex::new(trace)),
            run_dir: None,
            managed: None,
        };
        let debug = format!("{world:?}");
        assert!(!debug.contains(FAKE_KEY), "debug: {debug}");
        assert!(debug.contains("[redacted]"), "debug: {debug}");
    }

    #[test]
    fn target_mode_defaults_to_managed_and_rejects_unknown_values() {
        assert_eq!(target_mode(&|_| None).unwrap(), TargetMode::Managed);
        assert_eq!(
            target_mode(&|key| (key == "MW_CONFORMANCE_TARGET").then(String::new)).unwrap(),
            TargetMode::Managed
        );
        assert_eq!(
            target_mode(&|key| {
                (key == "MW_CONFORMANCE_TARGET").then(|| String::from("managed"))
            })
            .unwrap(),
            TargetMode::Managed
        );
        assert_eq!(
            target_mode(&|key| {
                (key == "MW_CONFORMANCE_TARGET").then(|| String::from("external"))
            })
            .unwrap(),
            TargetMode::External
        );
        let error =
            target_mode(&|key| (key == "MW_CONFORMANCE_TARGET").then(|| String::from("remote")))
                .expect_err("unknown target mode must fail");
        let HarnessError::Config(message) = error else {
            panic!("expected HarnessError::Config, got {error:?}");
        };
        assert!(
            message.contains("MW_CONFORMANCE_TARGET"),
            "message: {message}"
        );
        assert!(message.contains("managed"), "message: {message}");
        assert!(message.contains("external"), "message: {message}");
    }

    #[tokio::test]
    async fn from_lookup_external_uses_external_variables() {
        let world = World::from_lookup(|key| match key {
            "MW_CONFORMANCE_TARGET" => Some(String::from("external")),
            "MW_CONFORMANCE_URL" => Some(String::from("http://127.0.0.1:9/")),
            "MW_CONFORMANCE_SUPERUSER_KEY" => Some(String::from(FAKE_KEY)),
            _ => None,
        })
        .await
        .unwrap();
        assert_eq!(world.base_url(), "http://127.0.0.1:9");
        assert_eq!(world.superuser_name, "pivotal");
        assert_eq!(world.superuser_key, FAKE_KEY);
        assert!(world.managed.is_none());
        assert!(world.artifacts_dir().join("http.jsonl").exists());
    }

    #[tokio::test]
    async fn external_world_drop_removes_run_dir_unless_keep_requested() {
        let world = World::connect(target()).await.unwrap();
        let artifacts_dir = world.artifacts_dir().to_path_buf();
        assert!(artifacts_dir.join("http.jsonl").exists());
        drop(world);
        if std::env::var("MW_CONFORMANCE_KEEP").is_ok_and(|value| value == "1") {
            assert!(
                artifacts_dir.exists(),
                "MW_CONFORMANCE_KEEP=1 must retain {}",
                artifacts_dir.display()
            );
            std::fs::remove_dir_all(&artifacts_dir).unwrap();
        } else {
            assert!(
                !artifacts_dir.exists(),
                "normal external drop must remove {}",
                artifacts_dir.display()
            );
        }
    }

    #[test]
    fn external_world_retains_run_dir_on_panic() {
        let artifacts = Arc::new(Mutex::new(None));
        let recorder = Arc::clone(&artifacts);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let world = runtime.block_on(World::connect(target())).unwrap();
            *recorder.lock().unwrap() = Some(world.artifacts_dir().to_path_buf());
            panic!("intentional panic to verify external world artifact retention");
        }));
        assert!(result.is_err(), "closure must panic");
        let kept = artifacts
            .lock()
            .unwrap()
            .clone()
            .expect("artifact directory must be recorded before panicking");
        assert!(
            kept.exists(),
            "panic must keep external world artifacts at {}",
            kept.display()
        );
        assert!(
            kept.join("http.jsonl").exists(),
            "missing trace in kept directory {}",
            kept.display()
        );
        std::fs::remove_dir_all(&kept).unwrap();
    }
}
