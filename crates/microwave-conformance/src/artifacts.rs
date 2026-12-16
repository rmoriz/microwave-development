//! Run directories and failure artifact retention.

use crate::HarnessError;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Root directory under which run directories are created.
///
/// Uses `MW_CONFORMANCE_ARTIFACTS` when set and non-empty, otherwise
/// `<workspace>/target/conformance`.
#[must_use]
pub fn artifacts_root() -> PathBuf {
    if let Some(value) = std::env::var_os("MW_CONFORMANCE_ARTIFACTS") {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    workspace_root().join("target").join("conformance")
}

/// The workspace root, derived from this crate's manifest directory.
pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate manifest directory lives under <workspace>/crates")
        .to_path_buf()
}

/// A per-run artifact directory.
///
/// Dropping the directory removes it from disk unless [`Self::keep`] was
/// called. This makes successful runs self-cleaning while failures can retain
/// their logs and generated config for inspection.
#[derive(Debug)]
pub struct RunDir {
    path: PathBuf,
    kept: bool,
}

impl RunDir {
    /// Creates `<artifacts root>/<prefix>-<8 hex uuid>/`.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Io`] when the directory cannot be created.
    pub fn create(prefix: &str) -> Result<Self, HarnessError> {
        let short: String = Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect();
        let path = artifacts_root().join(format!("{prefix}-{short}"));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path, kept: false })
    }

    /// Returns the directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Marks the directory for retention across `Drop`.
    pub fn keep(&mut self) {
        self.kept = true;
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Retains the run directory when the current thread is panicking or when
/// `MW_CONFORMANCE_KEEP=1` is set, printing the kept path for debugging.
#[expect(
    clippy::print_stderr,
    reason = "a kept failure artifact directory is only useful if the test output names its path"
)]
pub(crate) fn keep_artifacts_on_failure(run_dir: &mut RunDir) {
    let keep_env = std::env::var("MW_CONFORMANCE_KEEP").is_ok_and(|value| value == "1");
    if std::thread::panicking() || keep_env {
        let path = run_dir.path().to_path_buf();
        run_dir.keep();
        eprintln!("conformance artifacts kept at {}", path.display());
    }
}
