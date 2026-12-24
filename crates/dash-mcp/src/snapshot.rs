//! Schema snapshots: a small JSON catalog of tables/columns captured from a
//! live source so authoring tools can still describe tables and run best-effort
//! schema validation when the database is not reachable (offline, no VPN, or a
//! remote MCP server without database access).
//!
//! Snapshots live under `.q2dash/schema/<source-name>.json` next to the
//! dashboard QMD. Connection URIs are stored redacted; secrets never are.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use ggsql::reader::{Reader, SqliteReader};
use serde::{Deserialize, Serialize};

/// Snapshot format version written by this crate.
pub const SNAPSHOT_FORMAT: u32 = 2;
/// Directory (relative to the dashboard QMD) holding schema snapshots.
pub const SNAPSHOT_DIR: &str = ".q2dash/schema";

/// Redacted description of the source a snapshot was captured from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSource {
    pub name: String,
    /// Connection URI with credentials masked (placeholders like `${VAR}` may
    /// remain in the scheme/host part, but no secret values are stored).
    pub ggsql_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

/// One column in a snapshot table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotColumn {
    pub name: String,
    #[serde(default)]
    pub data_type: String,
}

/// One table or view in a schema snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotTable {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub catalog: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub table_type: String,
    #[serde(default)]
    pub columns: Vec<SnapshotColumn>,
}

/// A serializable schema snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaSnapshot {
    pub format: u32,
    pub source: SnapshotSource,
    /// RFC 3339 timestamp of the capture.
    pub captured_at: String,
    #[serde(default)]
    pub tables: Vec<SnapshotTable>,
}

impl SchemaSnapshot {
    /// Find a table by `name`, `schema.name` or `catalog.schema.name`
    /// (case-insensitive), preferring an exact case match.
    pub fn find_table(&self, wanted: &str) -> Option<&SnapshotTable> {
        let wanted_lower = wanted.to_ascii_lowercase();
        let matches = |table: &SnapshotTable| {
            let name = table.name.to_ascii_lowercase();
            let schema_name = if table.schema.is_empty() {
                name.clone()
            } else {
                format!("{}.{}", table.schema.to_ascii_lowercase(), name)
            };
            let catalog_schema_name = if table.catalog.is_empty() {
                schema_name.clone()
            } else {
                format!("{}.{}", table.catalog.to_ascii_lowercase(), schema_name)
            };
            wanted_lower == name
                || wanted_lower == schema_name
                || wanted_lower == catalog_schema_name
        };
        self.tables
            .iter()
            .find(|table| {
                matches(table)
                    && (table.name == wanted
                        || format!("{}.{}", table.schema, table.name) == wanted
                        || format!("{}.{}.{}", table.catalog, table.schema, table.name) == wanted)
            })
            .or_else(|| self.tables.iter().find(|table| matches(table)))
    }

    /// All table names in `schema.name` form (or plain `name` when the
    /// snapshot has no schema).
    pub fn table_names(&self) -> Vec<String> {
        self.tables
            .iter()
            .map(|table| {
                if table.schema.is_empty() {
                    table.name.clone()
                } else {
                    format!("{}.{}", table.schema, table.name)
                }
            })
            .collect()
    }
}

/// Default snapshot location for a dashboard QMD and source name.
pub fn snapshot_path(dashboard_path: &Path, source_name: &str) -> PathBuf {
    let base = dashboard_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(SNAPSHOT_DIR)
        .join(format!("{}.json", sanitize_file_stem(source_name)))
}

fn sanitize_file_stem(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "source".to_string()
    } else {
        sanitized
    }
}

/// Capture a snapshot from a live reader. `source.catalog`/`schema` narrow
/// discovery; otherwise catalogs/schemas are listed from the reader.
pub fn capture_snapshot(reader: &dyn Reader, mut source: SnapshotSource) -> SchemaSnapshot {
    let catalog_filter = source.catalog.clone();
    let schema_filter = source.schema.clone();
    let mut catalogs = match &catalog_filter {
        Some(catalog) if !catalog.is_empty() => vec![catalog.clone()],
        _ => reader.list_catalogs().unwrap_or_default(),
    };
    if catalogs.is_empty() {
        catalogs.push(String::new());
    }
    let mut tables = Vec::new();
    let mut seen = BTreeSet::new();
    for catalog in &catalogs {
        let mut schemas = match &schema_filter {
            Some(schema) if !schema.is_empty() => vec![schema.clone()],
            _ => reader.list_schemas(catalog).unwrap_or_default(),
        };
        if schemas.is_empty() {
            schemas.push(String::new());
        }
        for schema in &schemas {
            let Ok(found) = reader.list_tables(catalog, schema) else {
                continue;
            };
            for table in found {
                let key = (catalog.clone(), schema.clone(), table.name.clone());
                if !seen.insert(key) {
                    continue;
                }
                let columns = reader
                    .list_columns(catalog, schema, &table.name)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|column| SnapshotColumn {
                        name: column.name,
                        data_type: column.data_type,
                    })
                    .collect();
                tables.push(SnapshotTable {
                    catalog: catalog.clone(),
                    schema: schema.clone(),
                    name: table.name,
                    table_type: table.table_type,
                    columns,
                });
            }
        }
    }
    tables.sort_by(|left, right| {
        (&left.catalog, &left.schema, &left.name).cmp(&(&right.catalog, &right.schema, &right.name))
    });
    // Keep the source filters only when they actually narrowed coverage.
    if catalog_filter.is_none() {
        source.catalog = None;
    }
    if schema_filter.is_none() {
        source.schema = None;
    }
    SchemaSnapshot {
        format: SNAPSHOT_FORMAT,
        source,
        captured_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        tables,
    }
}

/// Load and sanity-check a snapshot file.
pub fn load_snapshot(path: &Path) -> Result<SchemaSnapshot, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("could not read schema snapshot {}: {err}", path.display()))?;
    let snapshot: SchemaSnapshot = serde_json::from_str(&text)
        .map_err(|err| format!("invalid schema snapshot {}: {err}", path.display()))?;
    if snapshot.format != SNAPSHOT_FORMAT {
        return Err(format!(
            "unsupported schema snapshot format {} in {} (expected {})",
            snapshot.format,
            path.display(),
            SNAPSHOT_FORMAT
        ));
    }
    Ok(snapshot)
}

/// Write a snapshot atomically (temp file + rename).
pub fn save_snapshot(path: &Path, snapshot: &SchemaSnapshot) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(snapshot)
        .map_err(|err| format!("could not serialize schema snapshot: {err}"))?;
    text.push('\n');
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("snapshot.json");
    let temp = path.with_file_name(format!(".{file_name}.tmp"));
    fs::write(&temp, text).map_err(|err| format!("could not write {}: {err}", temp.display()))?;
    fs::rename(&temp, path)
        .map_err(|err| format!("could not replace {}: {err}", path.display()))?;
    Ok(())
}

/// An in-memory SQLite database populated with the snapshot's tables (no rows)
/// used for best-effort schema probing while offline.
pub struct SnapshotReader {
    pub reader: SqliteReader,
    pub loaded_tables: usize,
    pub skipped_tables: Vec<String>,
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn safe_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let allowed = trimmed.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || matches!(ch, '_' | ' ' | '(' | ')' | ',' | '[' | ']' | '.')
    });
    allowed.then(|| trimmed.to_string())
}

/// Build an in-memory SQLite reader from a snapshot. Tables with a schema are
/// attached under that schema name so both `table` and `schema.table`
/// references resolve; catalog prefixes are not modeled by SQLite.
pub fn build_snapshot_reader(snapshot: &SchemaSnapshot) -> Result<SnapshotReader, String> {
    let reader =
        SqliteReader::new().map_err(|err| format!("could not open snapshot SQLite: {err}"))?;
    let mut attached = BTreeSet::new();
    for table in &snapshot.tables {
        let schema = table.schema.trim();
        if !schema.is_empty()
            && !schema.eq_ignore_ascii_case("main")
            && !schema.eq_ignore_ascii_case("temp")
            && attached.insert(schema.to_ascii_lowercase())
        {
            let _ = reader.execute_sql(&format!("ATTACH ':memory:' AS {}", quote_ident(schema)));
        }
    }
    let mut loaded_tables = 0;
    let mut skipped_tables = Vec::new();
    for table in &snapshot.tables {
        let columns: Vec<String> = table
            .columns
            .iter()
            .filter(|column| !column.name.trim().is_empty())
            .map(|column| match safe_type(&column.data_type) {
                Some(data_type) => format!("{} {data_type}", quote_ident(&column.name)),
                None => quote_ident(&column.name),
            })
            .collect();
        if columns.is_empty() {
            skipped_tables.push(table.name.clone());
            continue;
        }
        let schema = table.schema.trim();
        let qualified = if !schema.is_empty() && attached.contains(&schema.to_ascii_lowercase()) {
            format!("{}.{}", quote_ident(schema), quote_ident(&table.name))
        } else {
            quote_ident(&table.name)
        };
        let ddl = format!("CREATE TABLE {qualified} ({})", columns.join(", "));
        match reader.execute_sql(&ddl) {
            Ok(_) => loaded_tables += 1,
            Err(_) => skipped_tables.push(table.name.clone()),
        }
    }
    Ok(SnapshotReader {
        reader,
        loaded_tables,
        skipped_tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_path_is_per_source_under_q2dash() {
        let path = snapshot_path(Path::new("/tmp/project/dashboard.qmd"), "warehouse");
        assert_eq!(
            path,
            PathBuf::from("/tmp/project/.q2dash/schema/warehouse.json")
        );
    }

    #[test]
    fn find_table_accepts_plain_and_qualified_names() {
        let snapshot = SchemaSnapshot {
            format: SNAPSHOT_FORMAT,
            source: SnapshotSource {
                name: "warehouse".into(),
                ggsql_uri: "databricks://host".into(),
                catalog: None,
                schema: None,
            },
            captured_at: "2026-01-01T00:00:00Z".into(),
            tables: vec![SnapshotTable {
                catalog: "main".into(),
                schema: "retail".into(),
                name: "fct_orders".into(),
                table_type: "BASE TABLE".into(),
                columns: vec![],
            }],
        };
        assert!(snapshot.find_table("fct_orders").is_some());
        assert!(snapshot.find_table("RETAIL.FCT_ORDERS").is_some());
        assert!(snapshot.find_table("main.retail.fct_orders").is_some());
        assert!(snapshot.find_table("missing").is_none());
    }
}
