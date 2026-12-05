use crate::backend::{NewNodeRun, NodeRunFilter};
use crate::compression::{decode_serialized, encode_serialized};
use crate::identity::{new_id, now};
use crate::sqlite::{SqliteStore, StoreError};
use rusqlite::OptionalExtension;

/// Normalize an RFC 3339 timestamp to UTC with millisecond precision.
///
/// The result is the form stored in and compared against the `node_runs`
/// columns (`2026-10-27T10:00:00.000Z`), so an input with an offset or a
/// different fractional precision still sorts correctly against stored rows.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when `value` is not a valid RFC 3339
/// timestamp.
pub fn normalize_rfc3339(value: &str) -> Result<String, StoreError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|value| {
            value
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .map_err(|_| StoreError::Invalid(format!("invalid RFC 3339 timestamp: {value}")))
}

/// One persisted Chef `run_converge` report.
///
/// `report` is the decoded JSON body, not the storage-level compressed form.
/// A run is unique per `(org_id, node_name, run_id)`; storing the same triple
/// again updates the existing row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredNodeRun {
    /// Generated run row id; stable across a re-insert of the same run.
    pub id: String,
    /// Organization the node belongs to.
    pub org_id: String,
    /// Node name the run was reported for.
    pub node_name: String,
    /// Chef run id from the report; unique per node.
    pub run_id: String,
    /// Reported run status, for example `success` or `failure`.
    pub status: String,
    /// RFC 3339 start time; defaults to the store time when the report omits it.
    pub start_time: String,
    /// RFC 3339 end time, absent for a run that is still in flight.
    pub end_time: Option<String>,
    /// Number of resources in the run.
    pub resource_count: i64,
    /// Number of resources the run actually changed.
    pub updated_resource_count: i64,
    /// Number of resources that failed.
    pub error_count: i64,
    /// Decoded JSON `run_converge` report.
    pub report: String,
    /// RFC 3339 time the row was first stored.
    pub created_at: String,
}

/// One stored node run without its (potentially large) decoded report.
///
/// List tools that only return summary columns use this projection so they do
/// not decompress every selected report. `get_run`, `latest_run`, and
/// `list_converge_errors` still use [`StoredNodeRun`] and decode the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunSummary {
    /// Generated run row id.
    pub id: String,
    /// Organization the node belongs to.
    pub org_id: String,
    /// Node name the run was reported for.
    pub node_name: String,
    /// Chef run id from the report; unique per node.
    pub run_id: String,
    /// Reported run status, for example `success` or `failure`.
    pub status: String,
    /// RFC 3339 start time.
    pub start_time: String,
    /// RFC 3339 end time, absent for a run that is still in flight.
    pub end_time: Option<String>,
    /// Number of resources in the run.
    pub resource_count: i64,
    /// Number of resources the run actually changed.
    pub updated_resource_count: i64,
    /// Number of resources that failed.
    pub error_count: i64,
    /// RFC 3339 time the row was first stored.
    pub created_at: String,
}

impl From<&StoredNodeRun> for NodeRunSummary {
    fn from(run: &StoredNodeRun) -> Self {
        Self {
            id: run.id.clone(),
            org_id: run.org_id.clone(),
            node_name: run.node_name.clone(),
            run_id: run.run_id.clone(),
            status: run.status.clone(),
            start_time: run.start_time.clone(),
            end_time: run.end_time.clone(),
            resource_count: run.resource_count,
            updated_resource_count: run.updated_resource_count,
            error_count: run.error_count,
            created_at: run.created_at.clone(),
        }
    }
}

impl SqliteStore {
    /// Store a run report and prune the node's history to `keep_runs` rows.
    ///
    /// The insert, the read-back and the prune run in one transaction. A run
    /// that already exists for the same `(org_id, node_name, run_id)` is
    /// updated in place, so a retried upload keeps its original id. The prune
    /// keeps the newest runs by `start_time` and drops everything older;
    /// `keep_runs == 0` disables pruning. A run that is pruned immediately is
    /// still returned to the caller.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the report cannot be encoded,
    /// [`StoreError::Invalid`] when `keep_runs` exceeds the supported range, and
    /// [`StoreError::Sqlite`] when a statement fails.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the signature is fixed by the ReportRepository trait method, which passes the descriptor by value"
    )]
    pub fn store_node_run(
        &self,
        org_id: &str,
        run: NewNodeRun<'_>,
        keep_runs: usize,
    ) -> Result<StoredNodeRun, StoreError> {
        let timer = self.timer("store_node_run");
        let result = (|| {
            let id = new_id();
            let created_at = now();
            let start_time = match run.start_time {
                Some(value) => value.to_string(),
                None => chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            };
            let report = encode_serialized(run.report, self.compression())?;
            let mut connection = self.connection();
            let tx = connection.transaction()?;

            tx.execute(
                "INSERT INTO node_runs
                 (id, org_id, node_name, run_id, status, start_time, end_time,
                  resource_count, updated_resource_count, error_count, report, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(org_id, node_name, run_id) DO UPDATE SET
                    status = excluded.status,
                    start_time = excluded.start_time,
                    end_time = excluded.end_time,
                    resource_count = excluded.resource_count,
                    updated_resource_count = excluded.updated_resource_count,
                    error_count = excluded.error_count,
                    report = excluded.report",
                rusqlite::params![
                    id,
                    org_id,
                    run.node_name,
                    run.run_id,
                    run.status,
                    start_time,
                    run.end_time,
                    run.resource_count,
                    run.updated_resource_count,
                    run.error_count,
                    report,
                    created_at,
                ],
            )?;

            // Read the row before pruning: a retried run that is older than the
            // retained window is inserted (or refreshed) and then intentionally
            // pruned, but the caller still needs the stored value.
            let stored = tx.query_row(
                "SELECT id, org_id, node_name, run_id, status, start_time, end_time,
                        resource_count, updated_resource_count, error_count, report, created_at
                 FROM node_runs WHERE org_id = ?1 AND node_name = ?2 AND run_id = ?3",
                rusqlite::params![org_id, run.node_name, run.run_id],
                |row| {
                    Ok(StoredNodeRun {
                        id: row.get(0)?,
                        org_id: row.get(1)?,
                        node_name: row.get(2)?,
                        run_id: row.get(3)?,
                        status: row.get(4)?,
                        start_time: row.get(5)?,
                        end_time: row.get(6)?,
                        resource_count: row.get(7)?,
                        updated_resource_count: row.get(8)?,
                        error_count: row.get(9)?,
                        report: decode_serialized(&row.get::<_, String>(10)?).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                        created_at: row.get(11)?,
                    })
                },
            )?;

            if keep_runs > 0 {
                let keep_runs = i64::try_from(keep_runs).map_err(|_| {
                    StoreError::Invalid("keep_runs exceeds the supported range".into())
                })?;
                tx.execute(
                    "DELETE FROM node_runs
                     WHERE org_id = ?1 AND node_name = ?2
                       AND id NOT IN (
                         SELECT id FROM node_runs
                         WHERE org_id = ?1 AND node_name = ?2
                         ORDER BY start_time DESC, created_at DESC
                         LIMIT ?3
                       )",
                    rusqlite::params![org_id, run.node_name, keep_runs],
                )?;
            }

            tx.commit()?;
            Ok(stored)
        })();
        timer.finish(result)
    }

    /// List runs of an organization, newest first, with decoded reports.
    ///
    /// `filter.limit` caps the rows returned; the result is ordered by
    /// `start_time` descending and then by `created_at` descending. A
    /// `filter.since` value is normalized to the stored timestamp form before
    /// it is compared.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `filter.since` is not RFC 3339 or
    /// `filter.limit` exceeds the supported range, [`StoreError::Compression`]
    /// when a stored report cannot be decoded, and [`StoreError::Sqlite`] when a
    /// statement fails.
    pub fn list_node_runs(
        &self,
        org_id: &str,
        filter: &NodeRunFilter,
    ) -> Result<Vec<StoredNodeRun>, StoreError> {
        let since = filter
            .since
            .as_deref()
            .map(crate::normalize_rfc3339)
            .transpose()?;
        let limit = i64::try_from(filter.limit)
            .map_err(|_| StoreError::Invalid("run limit exceeds the supported range".into()))?;
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, org_id, node_name, run_id, status, start_time, end_time,
                    resource_count, updated_resource_count, error_count, report, created_at
             FROM node_runs
             WHERE org_id = ?1
               AND (?2 IS NULL OR node_name = ?2)
               AND (?3 IS NULL OR status = ?3)
               AND (?4 IS NULL OR start_time >= ?4)
               AND (?5 = 0 OR status <> 'success' OR error_count > 0)
             ORDER BY start_time DESC, created_at DESC
             LIMIT ?6",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                org_id,
                filter.node_name.as_deref(),
                filter.status.as_deref(),
                since.as_deref(),
                i64::from(filter.failures_only),
                limit,
            ],
            |row| {
                Ok(StoredNodeRun {
                    id: row.get(0)?,
                    org_id: row.get(1)?,
                    node_name: row.get(2)?,
                    run_id: row.get(3)?,
                    status: row.get(4)?,
                    start_time: row.get(5)?,
                    end_time: row.get(6)?,
                    resource_count: row.get(7)?,
                    updated_resource_count: row.get(8)?,
                    error_count: row.get(9)?,
                    report: decode_serialized(&row.get::<_, String>(10)?).map_err(|error| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                    })?,
                    created_at: row.get(11)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// List runs of an organization without decoding their reports.
    ///
    /// Same filtering and ordering as [`SqliteStore::list_node_runs`], but the
    /// projection omits `report`, so a corrupt or oversized report does not make
    /// the summary listing fail.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `filter.since` is not RFC 3339 or
    /// `filter.limit` exceeds the supported range, and [`StoreError::Sqlite`]
    /// when a statement fails.
    pub fn list_node_run_summaries(
        &self,
        org_id: &str,
        filter: &NodeRunFilter,
    ) -> Result<Vec<NodeRunSummary>, StoreError> {
        let since = filter
            .since
            .as_deref()
            .map(crate::normalize_rfc3339)
            .transpose()?;
        let limit = i64::try_from(filter.limit)
            .map_err(|_| StoreError::Invalid("run limit exceeds the supported range".into()))?;
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, org_id, node_name, run_id, status, start_time, end_time,
                    resource_count, updated_resource_count, error_count, created_at
             FROM node_runs
             WHERE org_id = ?1
               AND (?2 IS NULL OR node_name = ?2)
               AND (?3 IS NULL OR status = ?3)
               AND (?4 IS NULL OR start_time >= ?4)
               AND (?5 = 0 OR status <> 'success' OR error_count > 0)
             ORDER BY start_time DESC, created_at DESC
             LIMIT ?6",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                org_id,
                filter.node_name.as_deref(),
                filter.status.as_deref(),
                since.as_deref(),
                i64::from(filter.failures_only),
                limit,
            ],
            |row| {
                Ok(NodeRunSummary {
                    id: row.get(0)?,
                    org_id: row.get(1)?,
                    node_name: row.get(2)?,
                    run_id: row.get(3)?,
                    status: row.get(4)?,
                    start_time: row.get(5)?,
                    end_time: row.get(6)?,
                    resource_count: row.get(7)?,
                    updated_resource_count: row.get(8)?,
                    error_count: row.get(9)?,
                    created_at: row.get(10)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Look up one run by organization, node name and run id.
    ///
    /// Returns `None` when no such run is stored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the stored report cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn find_node_run(
        &self,
        org_id: &str,
        node_name: &str,
        run_id: &str,
    ) -> Result<Option<StoredNodeRun>, StoreError> {
        let connection = self.connection();
        connection
            .query_row(
                "SELECT id, org_id, node_name, run_id, status, start_time, end_time,
                        resource_count, updated_resource_count, error_count, report, created_at
                 FROM node_runs WHERE org_id = ?1 AND node_name = ?2 AND run_id = ?3",
                rusqlite::params![org_id, node_name, run_id],
                |row| {
                    Ok(StoredNodeRun {
                        id: row.get(0)?,
                        org_id: row.get(1)?,
                        node_name: row.get(2)?,
                        run_id: row.get(3)?,
                        status: row.get(4)?,
                        start_time: row.get(5)?,
                        end_time: row.get(6)?,
                        resource_count: row.get(7)?,
                        updated_resource_count: row.get(8)?,
                        error_count: row.get(9)?,
                        report: decode_serialized(&row.get::<_, String>(10)?).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
                        })?,
                        created_at: row.get(11)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Return the newest run of one node, or `None` when it has no runs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the stored report cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn latest_node_run(
        &self,
        org_id: &str,
        node_name: &str,
    ) -> Result<Option<StoredNodeRun>, StoreError> {
        Ok(self
            .list_node_runs(
                org_id,
                &NodeRunFilter {
                    node_name: Some(node_name.to_string()),
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 1,
                },
            )?
            .into_iter()
            .next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MetadataStore;
    use std::sync::Arc;

    async fn fixture() -> (Arc<dyn MetadataStore>, String) {
        let store: Arc<dyn MetadataStore> = Arc::new(SqliteStore::open_in_memory().unwrap());
        let org = store.create_org("reports-org", "Reports").await.unwrap();
        (store, org.id)
    }

    fn run<'a>(node: &'a str, run_id: &'a str, start: &'a str) -> NewNodeRun<'a> {
        NewNodeRun {
            node_name: node,
            run_id,
            status: "success",
            start_time: Some(start),
            end_time: Some("2026-10-27T10:01:00.000Z"),
            resource_count: 3,
            updated_resource_count: 2,
            error_count: 0,
            report: r#"{"message_type":"run_converge","run_id":"placeholder"}"#,
        }
    }

    #[tokio::test]
    async fn stores_lists_and_finds_a_run() {
        let (store, org_id) = fixture().await;
        let stored = store
            .store_node_run(
                &org_id,
                run("web1", "run-1", "2026-10-27T10:00:00.000Z"),
                10,
            )
            .await
            .unwrap();
        assert_eq!(stored.node_name, "web1");
        assert_eq!(
            stored.report,
            r#"{"message_type":"run_converge","run_id":"placeholder"}"#
        );

        let listed = store
            .list_node_runs(
                &org_id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(listed, vec![stored.clone()]);
        assert_eq!(
            store.find_node_run(&org_id, "web1", "run-1").await.unwrap(),
            Some(stored.clone())
        );
        assert_eq!(
            store.latest_node_run(&org_id, "web1").await.unwrap(),
            Some(stored)
        );
    }

    #[tokio::test]
    async fn reinsert_is_idempotent_and_preserves_the_id() {
        let (store, org_id) = fixture().await;
        let first = store
            .store_node_run(
                &org_id,
                run("web1", "run-1", "2026-10-27T10:00:00.000Z"),
                10,
            )
            .await
            .unwrap();
        let mut second_run = run("web1", "run-1", "2026-10-27T10:00:00.000Z");
        second_run.status = "failure";
        second_run.error_count = 1;
        second_run.report = r#"{"message_type":"run_converge","run_id":"retry"}"#;
        let second = store.store_node_run(&org_id, second_run, 10).await.unwrap();

        assert_eq!(second.id, first.id);
        assert_eq!(second.status, "failure");
        assert_eq!(second.error_count, 1);
        assert_eq!(
            store
                .list_node_runs(
                    &org_id,
                    &NodeRunFilter {
                        node_name: Some("web1".into()),
                        status: None,
                        since: None,
                        failures_only: false,
                        limit: 10,
                    },
                )
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn filters_and_orders_by_start_time() {
        let (store, org_id) = fixture().await;
        for (run_id, start, status, errors) in [
            ("run-1", "2026-10-27T10:00:00.000Z", "success", 0),
            ("run-2", "2026-10-27T11:00:00.000Z", "failure", 1),
            ("run-3", "2026-10-27T12:00:00.000Z", "success", 0),
        ] {
            let mut value = run("web1", run_id, start);
            value.status = status;
            value.error_count = errors;
            store.store_node_run(&org_id, value, 10).await.unwrap();
        }

        let failures = store
            .list_node_runs(
                &org_id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: None,
                    failures_only: true,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].run_id, "run-2");

        let since = store
            .list_node_runs(
                &org_id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: Some("2026-10-27T11:30:00.000Z".into()),
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].run_id, "run-3");
    }

    #[tokio::test]
    async fn prunes_to_keep_runs_and_zero_disables_pruning() {
        let (store, org_id) = fixture().await;
        for (run_id, start) in [
            ("run-1", "2026-10-27T10:00:00.000Z"),
            ("run-2", "2026-10-27T11:00:00.000Z"),
            ("run-3", "2026-10-27T12:00:00.000Z"),
        ] {
            store
                .store_node_run(&org_id, run("web1", run_id, start), 2)
                .await
                .unwrap();
        }
        let kept = store
            .list_node_runs(
                &org_id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            kept.iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["run-3", "run-2"]
        );

        store
            .store_node_run(&org_id, run("web2", "run-1", "2026-10-27T10:00:00.000Z"), 0)
            .await
            .unwrap();
        store
            .store_node_run(&org_id, run("web2", "run-2", "2026-10-27T11:00:00.000Z"), 0)
            .await
            .unwrap();
        let web2 = store
            .list_node_runs(
                &org_id,
                &NodeRunFilter {
                    node_name: Some("web2".into()),
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert_eq!(web2.len(), 2);
    }

    #[test]
    fn summaries_do_not_decode_the_report() {
        let store = SqliteStore::open_in_memory().unwrap();
        let org = store.create_org("reports-org", "Reports").unwrap();
        store
            .store_node_run(
                &org.id,
                run("web1", "run-1", "2026-10-27T10:00:00.000Z"),
                10,
            )
            .unwrap();
        // Replace the compressed report with a value that cannot be decoded.
        // List tools that only need summary columns must still work; anything
        // that reads the report must fail.
        store
            .connection()
            .execute("UPDATE node_runs SET report = 'mwz1:not base64!'", [])
            .unwrap();

        let filter = NodeRunFilter {
            node_name: None,
            status: None,
            since: None,
            failures_only: false,
            limit: 10,
        };
        assert!(store.list_node_runs(&org.id, &filter).is_err());
        let summaries = store.list_node_run_summaries(&org.id, &filter).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].run_id, "run-1");
        assert_eq!(summaries[0].node_name, "web1");
    }

    #[tokio::test]
    async fn isolates_organizations_and_round_trips_missing_end_time() {
        let (store, org_id) = fixture().await;
        let other = store.create_org("reports-other", "Other").await.unwrap();
        let mut value = run("web1", "run-1", "2026-10-27T10:00:00.000Z");
        value.end_time = None;
        store.store_node_run(&org_id, value, 10).await.unwrap();

        let other_runs = store
            .list_node_runs(
                &other.id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert!(
            other_runs.is_empty(),
            "expected no runs for the other organization, got {other_runs:?}"
        );
        let stored = store
            .find_node_run(&org_id, "web1", "run-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.end_time, None);
    }
}
