//! The SQLite and PostgreSQL schemas must describe the same logical database.
//!
//! Column declarations differ per dialect (TEXT vs TIMESTAMPTZ, INTEGER
//! PRIMARY KEY vs BIGSERIAL), so this compares table and column *names*. One
//! exception is recorded explicitly: `sandbox_checksums` is a legacy SQLite
//! table kept for databases created before `sandboxed_checksums`.
use std::collections::{BTreeMap, BTreeSet};

const SQLITE: &str = include_str!("../migrations/0001_initial.sql");
const POSTGRES: &str = include_str!("../../microwave-store-postgres/migrations/0001_initial.sql");

/// Tables allowed to exist on only one backend, with the reason.
const SQLITE_ONLY: &[(&str, &str)] = &[(
    "sandbox_checksums",
    "legacy duplicate of sandboxed_checksums kept for old SQLite databases",
)];

fn tables(sql: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut tables = BTreeMap::new();
    let marker = "CREATE TABLE IF NOT EXISTS ";
    let mut rest = sql;
    while let Some(start) = rest.find(marker) {
        rest = &rest[start + marker.len()..];
        let name_end = rest
            .find(|character: char| character.is_whitespace() || character == '(')
            .unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_string();
        let open = rest[name_end..]
            .find('(')
            .map_or(rest.len(), |offset| name_end + offset);
        let body_start = open + 1;
        let mut depth = 0_usize;
        let mut body_end = rest.len();
        for (offset, character) in rest[body_start..].char_indices() {
            match character {
                '(' => depth += 1,
                ')' if depth == 0 => {
                    body_end = body_start + offset;
                    break;
                }
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let columns = columns(&rest[body_start..body_end]);
        tables.insert(name, columns);
        rest = &rest[body_end.saturating_add(1)..];
    }
    tables
}

fn columns(body: &str) -> BTreeSet<String> {
    let mut columns = BTreeSet::new();
    for part in split_top_level(body) {
        let part = part.trim();
        let Some(first) = part.split_whitespace().next() else {
            continue;
        };
        let keyword = first.trim_matches('"').to_ascii_uppercase();
        if matches!(
            keyword.as_str(),
            "PRIMARY" | "FOREIGN" | "UNIQUE" | "CHECK" | "CONSTRAINT" | "EXCLUDE"
        ) {
            continue;
        }
        columns.insert(first.trim_matches('"').to_string());
    }
    columns
}

fn split_top_level(body: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0_usize;
    for (offset, character) in body.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&body[start..offset]);
                start = offset + 1;
            }
            _ => {}
        }
    }
    parts.push(&body[start..]);
    parts
}

#[test]
fn sqlite_and_postgres_schemas_agree_on_tables_and_columns() {
    let sqlite = tables(SQLITE);
    let postgres = tables(POSTGRES);

    for (table, columns) in &sqlite {
        let reason = SQLITE_ONLY
            .iter()
            .find(|(name, _)| name == table)
            .map(|(_, reason)| *reason);
        if let Some(reason) = reason {
            assert!(
                !postgres.contains_key(table),
                "{table} is listed as SQLite-only ({reason}) but PostgreSQL has it too"
            );
            continue;
        }
        let postgres_columns = postgres
            .get(table)
            .unwrap_or_else(|| panic!("PostgreSQL schema is missing table {table}; SQLite has it"));
        assert_eq!(
            columns, postgres_columns,
            "table {table} has different columns between SQLite and PostgreSQL"
        );
    }

    for table in postgres.keys() {
        assert!(
            sqlite.contains_key(table),
            "SQLite schema is missing table {table}; PostgreSQL has it"
        );
    }
    assert_eq!(
        sqlite.len(),
        postgres.len() + SQLITE_ONLY.len(),
        "an unlisted table exists on only one backend"
    );
}
