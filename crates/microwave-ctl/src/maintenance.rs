//! Authorization cleanup commands.

use crate::{context::Context, CtlError};
use std::time::Duration;

/// Remove authorization actors and objects that no identity or object table
/// references.
///
/// `estimate_only` reports the number of orphaned `authz_entities` rows
/// without changing anything. `wait_time` gives in-flight requests time to
/// finish before the count/delete (zero skips the wait). `force_cleanup` is
/// accepted for `chef-server-ctl` compatibility; Microwave has no legacy
/// cleanup tracking tables, so it only reports that fact.
///
/// Whether `cleanup-bifrost` only counts the orphaned authorization rows or
/// deletes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupMode {
    /// Count the orphans and delete nothing.
    EstimateOnly,
    /// Delete the orphans.
    Delete,
}

impl From<bool> for CleanupMode {
    fn from(estimate_only: bool) -> Self {
        if estimate_only {
            Self::EstimateOnly
        } else {
            Self::Delete
        }
    }
}

/// Whether `--force-cleanup` was passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForceCleanup {
    /// The flag was passed.
    Requested,
    /// The flag was not passed.
    Default,
}

impl From<bool> for ForceCleanup {
    fn from(force: bool) -> Self {
        if force {
            Self::Requested
        } else {
            Self::Default
        }
    }
}

/// The command is deliberately non-interactive: `cleanup-bifrost` has no
/// `--yes` flag upstream, and every invocation prints the resulting count.
#[expect(
    clippy::print_stdout,
    reason = "the count report is the command's output"
)]
pub(crate) fn cleanup_bifrost(
    context: &Context,
    mode: CleanupMode,
    wait_time: u64,
    force: ForceCleanup,
) -> Result<(), CtlError> {
    if wait_time > 0 {
        println!(
            "Waiting {wait_time} second(s) for in-flight requests before cleaning authorization data..."
        );
        std::thread::sleep(Duration::from_secs(wait_time));
    }

    let store = context.open_metadata_store()?;
    if mode == CleanupMode::EstimateOnly {
        let count = store.run(store.store().count_orphan_authz_entities())?;
        println!("Unused authorization entities: {count} (estimate only; nothing deleted)");
    } else {
        let removed = store.run(store.store().delete_orphan_authz_entities())?;
        println!("Removed {removed} unused authorization entities.");
    }

    if force == ForceCleanup::Requested {
        println!(
            "No legacy authorization cleanup tracking tables exist in Microwave; \
             --force-cleanup has nothing extra to remove."
        );
    }

    Ok(())
}
