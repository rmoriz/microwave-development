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

/// Whether a finished run directory should be retained or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retention {
    Remove,
    Keep,
}

/// Retains the run directory when the current thread is panicking or when
/// `MW_CONFORMANCE_KEEP=1` is set, printing the kept path for debugging.
#[expect(
    clippy::print_stderr,
    reason = "a kept failure artifact directory is only useful if the test output names its path"
)]
pub(crate) fn keep_artifacts_on_failure(run_dir: &mut RunDir) {
    let retention =
        if std::thread::panicking() || keep_flag_requested(&|key| std::env::var(key).ok()) {
            Retention::Keep
        } else {
            Retention::Remove
        };
    if let Some(report) = retain_on_failure(run_dir, retention) {
        eprintln!("{report}");
    }
}

/// Reports whether `MW_CONFORMANCE_KEEP=1` is requested through `lookup`.
pub(crate) fn keep_flag_requested(lookup: &impl Fn(&str) -> Option<String>) -> bool {
    lookup("MW_CONFORMANCE_KEEP").is_some_and(|value| value == "1")
}

/// Marks the directory kept and returns the message to report when retention
/// was requested.
pub(crate) fn retain_on_failure(run_dir: &mut RunDir, retention: Retention) -> Option<String> {
    if retention == Retention::Remove {
        return None;
    }
    let path = run_dir.path().to_path_buf();
    run_dir.keep();
    Some(format!("conformance artifacts kept at {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::{keep_flag_requested, retain_on_failure, Retention, RunDir};

    #[test]
    fn keep_flag_lookup_accepts_only_one() {
        assert!(!keep_flag_requested(&|_| None));
        assert!(keep_flag_requested(
            &|key| (key == "MW_CONFORMANCE_KEEP").then(|| String::from("1"))
        ));
        assert!(!keep_flag_requested(
            &|key| (key == "MW_CONFORMANCE_KEEP").then(|| String::from("0"))
        ));
        assert!(!keep_flag_requested(
            &|key| (key == "MW_CONFORMANCE_KEEP").then(String::new)
        ));
    }

    #[test]
    fn retention_decision_keeps_and_reports_only_when_requested() {
        let mut dropped = RunDir::create("retain-drop").unwrap();
        let dropped_path = dropped.path().to_path_buf();
        assert!(
            retain_on_failure(&mut dropped, Retention::Remove).is_none(),
            "default drop must not report retention"
        );
        drop(dropped);
        assert!(
            !dropped_path.exists(),
            "default drop must remove {}",
            dropped_path.display()
        );

        let mut kept = RunDir::create("retain-keep").unwrap();
        let kept_path = kept.path().to_path_buf();
        let report = retain_on_failure(&mut kept, Retention::Keep)
            .expect("requested retention must keep the run directory");
        assert!(
            report.contains("conformance artifacts kept at"),
            "report: {report}"
        );
        assert!(
            report.contains(&kept_path.display().to_string()),
            "report does not name the kept path: {report}"
        );
        drop(kept);
        assert!(
            kept_path.exists(),
            "kept artifact directory was removed: {}",
            kept_path.display()
        );
        std::fs::remove_dir_all(&kept_path).unwrap();
    }
}
