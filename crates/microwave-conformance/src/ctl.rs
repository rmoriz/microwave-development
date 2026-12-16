//! Invocation of `microwave-ctl` against a managed server's configuration.

use crate::artifacts::workspace_root;
use crate::HarnessError;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Captured result of one `microwave-ctl` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtlOutput {
    /// Process exit status, or `-1` when the process was terminated by a signal.
    pub status: i32,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

/// Handle for running `microwave-ctl` with a fixed `--config` path.
#[derive(Debug, Clone)]
pub struct Ctl<'a> {
    config_path: &'a Path,
}

impl<'a> Ctl<'a> {
    pub(crate) fn new(config_path: &'a Path) -> Self {
        Self { config_path }
    }

    /// Runs `microwave-ctl --config <config_path> <args...>` and captures its
    /// output.
    ///
    /// A non-zero exit is returned as a [`CtlOutput`] with its status and
    /// streams rather than as an error.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Unavailable`] when the `microwave-ctl` binary
    /// cannot be found, and [`HarnessError::Server`] when the process cannot be
    /// spawned or its output cannot be collected.
    pub async fn run(&self, args: &[&str]) -> Result<CtlOutput, HarnessError> {
        let binary = ctl_binary()?;
        let output = Command::new(&binary)
            .arg("--config")
            .arg(self.config_path)
            .args(args)
            .output()
            .await
            .map_err(|error| {
                HarnessError::Server(format!(
                    "failed to run microwave-ctl {}: {error}",
                    binary.display()
                ))
            })?;
        Ok(CtlOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Stores `value` under the secret group `group` and name `name` with
    /// `microwave-ctl set-secret`.
    ///
    /// # Errors
    ///
    /// Returns the same invocation errors as [`Self::run`], plus
    /// [`HarnessError::Server`] containing stderr when `microwave-ctl` exits
    /// non-zero. The secret value is not included in the error message.
    pub async fn set_secret(
        &self,
        group: &str,
        name: &str,
        value: &str,
    ) -> Result<(), HarnessError> {
        let output = self.run(&["set-secret", group, name, value]).await?;
        if output.status != 0 {
            return Err(HarnessError::Server(format!(
                "microwave-ctl set-secret {group} {name} exited with status {}: {}",
                output.status,
                output.stderr.trim()
            )));
        }
        Ok(())
    }
}

fn ctl_binary() -> Result<PathBuf, HarnessError> {
    let path = match std::env::var_os("MW_CTL_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => workspace_root()
            .join("target")
            .join("debug")
            .join("microwave-ctl"),
    };
    if path.is_file() {
        Ok(path)
    } else {
        Err(HarnessError::Unavailable(
            "microwave-ctl binary not found; build it with `cargo build --bin microwave-ctl` or run through `scripts/run-conformance.sh`",
        ))
    }
}
