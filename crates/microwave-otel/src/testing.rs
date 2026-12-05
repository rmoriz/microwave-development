//! Construction helpers for tests.
//!
//! A plain module rather than `#[cfg(test)]` so integration tests can use it
//! too. It shares the whole provider construction path with [`crate::init`],
//! only the reader differs: an in-memory exporter instead of OTLP.

use crate::{build, OtelError, OtelGuard, ReaderRuntime, TrackingExporter};
use microwave_config::OtelConfig;
use microwave_metrics::Metrics;
use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use std::sync::Arc;
use std::time::Duration;

/// Build a provider that exports into `exporter` on flush.
///
/// # Errors
///
/// Returns the same failures as [`crate::init`] except configuration: the
/// default [`OtelConfig`] is always valid, so only
/// [`crate::OtelError::Reader`] (reader runtime) and
/// [`crate::OtelError::AlreadyAttached`] (a recorder is already on `metrics`)
/// are reachable.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the owned Arc mirrors the published init signature so callers can swap the two without changing the call"
)]
pub fn init_with_exporter(
    metrics: Arc<Metrics>,
    exporter: InMemoryMetricExporter,
) -> Result<OtelGuard, OtelError> {
    let config = OtelConfig::default();
    let reader = PeriodicReader::builder(
        TrackingExporter::new(exporter, Arc::clone(&metrics), "in-memory".to_string()),
        ReaderRuntime::new()?,
    )
    // Long enough that only an explicit force_flush exports.
    .with_interval(Duration::from_secs(3_600))
    .build();
    build(&config, &metrics, "http", "embedded", reader)
}
