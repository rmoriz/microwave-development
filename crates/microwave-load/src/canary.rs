//! The canary: real `chef-client` runs after the driver.
//!
//! The driver imitates `chef-client` over signed HTTP. A canary is the real
//! binary converging a seeded node, so a fidelity bug in the driver shows up as
//! a canary failure next to a green driver run. It is a diagnostic: its outcome
//! goes into the report and never into the exit status.

use crate::fixture::CANARY_ENVIRONMENT;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::{Id, JoinSet};
use tokio::time::timeout;

/// At most this many canary processes run at once.
pub const MAX_CONCURRENCY: usize = 4;
/// Stderr lines kept per canary; a failed converge can be verbose.
pub const STDERR_TAIL: usize = 20;
/// A single canary child may run this long, then it is killed and reported as
/// `failed (timeout)`.
///
/// Ten minutes is well past a slow real converge; the bound matters because the
/// canary runs after the driver, so a hung child would otherwise keep the run
/// from ever writing its report.
pub const CANARY_TIMEOUT: Duration = Duration::from_mins(10);
/// How long a killed child's stderr pipe may stay open, e.g. because a
/// grandchild inherited it.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// `ETXTBSY`, the errno a spawn reports while another fork still holds the
/// binary open for writing (Linux and macOS agree on 26).
const ETXTBSY: i32 = 26;
/// Retries for such a spawn; ten milliseconds apart the writer is gone, so
/// the bound is generous.
const SPAWN_ATTEMPTS: u32 = 20;

/// The note a run without a usable binary carries.
pub const SKIPPED: &str = "canary skipped: chef-client not found";

/// One canary node and the client key that signs for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Canary node name to converge.
    pub node: String,
    /// Client key the real `chef-client` signs with.
    pub key: PathBuf,
}

/// A finished canary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Node name the canary converged.
    pub node: String,
    /// Whether the child exited successfully.
    ok: bool,
    /// Why it failed: the exit code, or the spawn/wait error.
    reason: String,
    /// The last [`STDERR_TAIL`] stderr lines.
    stderr: Vec<String>,
}

impl Outcome {
    /// The `canary-<n>: ok|failed` report line, with the stderr tail indented
    /// under a failure.
    pub fn line(&self) -> String {
        let status = if self.ok { "ok" } else { "failed" };
        let mut line = format!("{}: {status}", self.node);
        if !self.reason.is_empty() {
            let _ = write!(line, " ({})", self.reason);
        }
        for stderr in &self.stderr {
            line.push_str("\n  ");
            line.push_str(stderr);
        }
        line
    }
}

/// What the canary contributed to a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Canary {
    /// One outcome per canary that ran, in numeric index order.
    pub outcomes: Vec<Outcome>,
    /// Why the canary did not run, e.g. a missing binary.
    pub note: Option<String>,
}

impl Canary {
    /// The report lines, one per outcome.
    pub fn lines(&self) -> Vec<String> {
        self.outcomes.iter().map(Outcome::line).collect()
    }
}

/// Run every target, four at a time, and never fail the caller.
///
/// A missing binary and an empty target list both end as a note instead of a
/// child.
pub async fn run(binary: &str, targets: Vec<Target>, server_url: &str) -> Canary {
    if targets.is_empty() {
        return Canary {
            outcomes: Vec::new(),
            note: Some("canary skipped: the manifest lists no canary entries".to_string()),
        };
    }
    let binary = match find_binary(binary) {
        Ok(binary) => binary,
        Err(note) => {
            return Canary {
                outcomes: Vec::new(),
                note: Some(note),
            }
        }
    };

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENCY));
    let mut tasks: JoinSet<Outcome> = JoinSet::new();
    let mut nodes: HashMap<Id, String> = HashMap::new();
    for target in targets {
        let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
            break;
        };
        let binary = binary.clone();
        let server_url = server_url.to_string();
        let node = target.node.clone();
        let handle = tasks.spawn(async move {
            let _permit = permit;
            converge(&binary, &target, &server_url, CANARY_TIMEOUT).await
        });
        nodes.insert(handle.id(), node);
    }

    let mut outcomes = Vec::new();
    while let Some(finished) = tasks.join_next_with_id().await {
        match finished {
            Ok((id, outcome)) => {
                nodes.remove(&id);
                outcomes.push(outcome);
            }
            // A panicked child task has no outcome of its own; name it after
            // the target the task was spawned for.
            Err(error) => outcomes.push(Outcome {
                node: nodes
                    .remove(&error.id())
                    .unwrap_or_else(|| "canary-?".to_string()),
                ok: false,
                reason: "panicked".to_string(),
                stderr: vec![error.to_string()],
            }),
        }
    }
    order(&mut outcomes);
    Canary {
        outcomes,
        note: None,
    }
}

/// Sort by the numeric index, so `canary-2` precedes `canary-10`.
fn order(outcomes: &mut [Outcome]) {
    outcomes.sort_by(|left, right| {
        index(&left.node)
            .cmp(&index(&right.node))
            .then_with(|| left.node.cmp(&right.node))
    });
}

/// The numeric suffix of a `canary-<n>` name; non-numeric names sort last.
fn index(node: &str) -> (u64, &str) {
    let number = node
        .rsplit_once('-')
        .and_then(|(_, suffix)| suffix.parse().ok())
        .unwrap_or(u64::MAX);
    (number, node)
}

/// Spawn the canary, retrying while the kernel reports the binary as busy.
///
/// `ETXTBSY` appears when another thread forked while the binary was still open
/// for writing, so the fork holds a write descriptor over our exec. That happens
/// while the fork's own exec is pending and clears within moments.
async fn spawn_retrying<F>(mut spawn: F) -> std::io::Result<tokio::process::Child>
where
    F: FnMut() -> std::io::Result<tokio::process::Child>,
{
    let mut attempt = 0;
    loop {
        match spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.raw_os_error() == Some(ETXTBSY) && attempt < SPAWN_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Converge one canary like a real `chef-client`: its node, its environment,
/// its client key, the license flag accepted.
///
/// The child is killed after `limit`; its stderr is drained in a separate task
/// so a talkative child cannot block on a full pipe while we wait.
async fn converge(binary: &Path, target: &Target, server_url: &str, limit: Duration) -> Outcome {
    let mut spawn = || {
        Command::new(binary)
            .arg("--node-name")
            .arg(&target.node)
            .arg("--environment")
            .arg(CANARY_ENVIRONMENT)
            .arg("--client_key")
            .arg(&target.key)
            .arg("--server")
            .arg(server_url)
            .arg("--chef-license")
            .arg("accept")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };
    let mut child = match spawn_retrying(&mut spawn).await {
        Ok(child) => child,
        Err(error) => {
            return Outcome {
                node: target.node.clone(),
                ok: false,
                reason: format!("spawn: {error}"),
                stderr: Vec::new(),
            }
        }
    };
    let reader = child.stderr.take().map(|mut pipe| {
        tokio::spawn(async move {
            let mut stderr = String::new();
            let _ = pipe.read_to_string(&mut stderr).await;
            stderr
        })
    });
    let (status, timed_out) = match timeout(limit, child.wait()).await {
        Ok(Ok(status)) => (Some(status), false),
        Ok(Err(error)) => {
            return Outcome {
                node: target.node.clone(),
                ok: false,
                reason: format!("wait: {error}"),
                stderr: Vec::new(),
            }
        }
        Err(_) => {
            // `kill` also reaps the child, so the reader reaches EOF.
            let _ = child.kill().await;
            (None, true)
        }
    };
    let stderr = match reader {
        // A converged child can leave a grandchild (a daemon it started)
        // holding the inherited pipe, so neither arm may wait forever.
        Some(reader) => timeout(STDERR_GRACE, reader)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => String::new(),
    };
    let stderr = tail(&stderr, STDERR_TAIL);

    if timed_out {
        return Outcome {
            node: target.node.clone(),
            ok: false,
            reason: "timeout".to_string(),
            stderr,
        };
    }
    let status = status.expect("a finished wait carries a status");
    if status.success() {
        return Outcome {
            node: target.node.clone(),
            ok: true,
            reason: String::new(),
            stderr,
        };
    }
    Outcome {
        node: target.node.clone(),
        ok: false,
        reason: exit(status),
        stderr,
    }
}

/// The last `count` non-empty stderr lines, trimmed.
fn tail(stderr: &str, count: usize) -> Vec<String> {
    let lines: Vec<String> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    lines[lines.len().saturating_sub(count)..].to_vec()
}

/// How a canary ended: its exit code, or the signal that killed it.
fn exit(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit {code}"),
        None => "killed by a signal".to_string(),
    }
}

/// The binary as a path, or the note explaining why it cannot run.
///
/// A name with a slash is used as given; a bare name is looked up on `PATH`. An
/// existing file without the executable bit says so instead of passing for
/// missing.
fn find_binary(binary: &str) -> Result<PathBuf, String> {
    let check = |path: &Path| -> Result<(), String> {
        match std::fs::metadata(path) {
            Ok(metadata) if !metadata.is_file() => Err(format!(
                "canary skipped: chef-client is not a regular file: {}",
                path.display()
            )),
            Ok(metadata) if metadata.permissions().mode() & 0o111 == 0 => Err(format!(
                "canary skipped: chef-client is not executable: {}",
                path.display()
            )),
            Ok(_) => Ok(()),
            Err(_) => Err(SKIPPED.to_string()),
        }
    };
    if binary.contains('/') {
        let path = PathBuf::from(binary);
        check(&path)?;
        return Ok(path);
    }
    let path = std::env::var_os("PATH").ok_or_else(|| SKIPPED.to_string())?;
    let mut first = None;
    for candidate in std::env::split_paths(&path).map(|directory| directory.join(binary)) {
        match check(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(note) => first = first.or(Some(note)),
        }
    }
    Err(first.unwrap_or_else(|| SKIPPED.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_stderr_lines_are_kept() {
        let mut stderr = String::new();
        for line in 0..30 {
            writeln!(stderr, "line {line}").expect("a String write cannot fail");
        }
        let tail = tail(&stderr, STDERR_TAIL);

        assert_eq!(tail.len(), STDERR_TAIL);
        assert_eq!(tail[0], "line 10");
        assert_eq!(tail[STDERR_TAIL - 1], "line 29");
    }

    #[test]
    fn blank_stderr_lines_do_not_fill_the_tail() {
        assert_eq!(tail("\n\n  \n", 20), Vec::<String>::new());
        assert_eq!(tail("  warned  \n", 20), vec!["  warned"]);
    }

    #[test]
    fn a_line_carries_ok_or_failed_and_the_tail() {
        let ok = Outcome {
            node: "canary-0".into(),
            ok: true,
            reason: String::new(),
            stderr: vec!["a warning".into()],
        };
        assert_eq!(ok.line(), "canary-0: ok\n  a warning");

        let failed = Outcome {
            node: "canary-1".into(),
            ok: false,
            reason: "exit 1".into(),
            stderr: vec!["converge failed".into()],
        };
        assert_eq!(
            failed.line(),
            "canary-1: failed (exit 1)\n  converge failed"
        );
    }

    #[test]
    fn outcomes_order_by_the_numeric_index() {
        let make = |node: &str| Outcome {
            node: node.into(),
            ok: true,
            reason: String::new(),
            stderr: Vec::new(),
        };
        let mut outcomes = vec![make("canary-10"), make("canary-2"), make("canary-1")];

        order(&mut outcomes);

        let nodes: Vec<&str> = outcomes
            .iter()
            .map(|outcome| outcome.node.as_str())
            .collect();
        assert_eq!(nodes, ["canary-1", "canary-2", "canary-10"]);
    }

    #[test]
    fn a_missing_binary_and_a_file_without_the_executable_bit_differ() {
        assert_eq!(
            find_binary("/no/such/chef-client").expect_err("missing"),
            SKIPPED
        );

        let directory = tempfile::tempdir().expect("tempdir");
        let script = directory.path().join("chef-client");
        std::fs::write(&script, "#!/bin/sh\n").expect("script writes");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).expect("mode");
        let note = find_binary(&script.display().to_string()).expect_err("not executable");
        assert!(note.contains("not executable"), "{note}");
        assert!(note.contains("chef-client"), "{note}");
    }

    /// A script that runs `body` and is executable.
    fn script(directory: &Path, body: &str) -> PathBuf {
        let path = directory.join("chef-client");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script writes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        path
    }

    fn target(directory: &Path) -> Target {
        Target {
            node: "canary-0".into(),
            key: directory.join("canary-0.pem"),
        }
    }

    /// A busy text segment clears after a few tries; a different error does not.
    #[tokio::test]
    async fn a_busy_binary_is_retried_and_other_errors_surface() {
        let mut busy_left = 2;
        let mut spawn = || {
            if busy_left > 0 {
                busy_left -= 1;
                Err(std::io::Error::from_raw_os_error(ETXTBSY))
            } else {
                Command::new("/bin/sh")
                    .arg("-c")
                    .arg("exit 0")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
        };
        assert!(spawn_retrying(&mut spawn).await.is_ok());

        let mut spawn = || Err::<tokio::process::Child, _>(std::io::Error::from_raw_os_error(2));
        let error = spawn_retrying(&mut spawn).await.expect_err("missing");
        assert_eq!(error.raw_os_error(), Some(2));
    }

    #[tokio::test]
    async fn a_successful_child_still_contributes_its_stderr_tail() {
        let directory = tempfile::tempdir().expect("tempdir");
        let binary = script(directory.path(), "printf 'a warning\\n' >&2");

        let outcome = converge(
            &binary,
            &target(directory.path()),
            "http://127.0.0.1:1",
            CANARY_TIMEOUT,
        )
        .await;

        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.stderr, vec!["a warning"]);
    }

    #[tokio::test]
    async fn a_hung_child_is_killed_and_reported_as_a_timeout() {
        let directory = tempfile::tempdir().expect("tempdir");
        let binary = script(directory.path(), "sleep 5");

        let outcome = converge(
            &binary,
            &target(directory.path()),
            "http://127.0.0.1:1",
            Duration::from_millis(200),
        )
        .await;

        assert!(!outcome.ok, "{outcome:?}");
        assert_eq!(outcome.reason, "timeout");
        assert_eq!(outcome.line(), "canary-0: failed (timeout)");
    }
}
