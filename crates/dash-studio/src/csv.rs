//! CSV preview and project-local import (originals under `data/<name>.csv`,
//! tables in `data/source.sqlite`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sources::project_sqlite_path;

#[derive(Debug, Clone, Deserialize)]
pub struct CsvFileInput {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CsvType {
    Integer,
    Real,
    Date,
    Text,
}

impl CsvType {
    pub fn sql_type(self) -> &'static str {
        match self {
            Self::Integer => "INTEGER",
            Self::Real => "REAL",
            Self::Date => "DATE",
            Self::Text => "TEXT",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CsvColumn {
    pub name: String,
    pub kind: CsvType,
}

#[derive(Debug, Clone)]
pub struct ParsedCsv {
    pub columns: Vec<CsvColumn>,
    /// `None` is SQL NULL (empty cell or `NA`).
    pub rows: Vec<Vec<Option<String>>>,
    pub default_table: String,
    pub stored_name: String,
}

/// Parse UTF-8 comma-separated CSV with a header row (RFC 4180 quoting).
pub fn parse_csv(input_name: &str, content: &str) -> Result<ParsedCsv, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut records = parse_records(content)?;
    if records.is_empty() {
        return Err("CSV file is empty; a header row is required".to_string());
    }
    let header = records.remove(0);
    if header.is_empty() || header.iter().all(|cell| cell.trim().is_empty()) {
        return Err("CSV header row is empty".to_string());
    }
    let mut seen = BTreeSet::new();
    let mut names = Vec::new();
    for (index, raw) in header.iter().enumerate() {
        let trimmed = raw.trim();
        let mut name = if trimmed.is_empty() {
            format!("column_{}", index + 1)
        } else {
            trimmed.to_string()
        };
        let base = name.clone();
        let mut suffix = 2;
        while !seen.insert(name.clone()) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        names.push(name);
    }
    let width = names.len();
    for (row_index, row) in records.iter().enumerate() {
        if row.len() != width {
            return Err(format!(
                "row {} has {} columns; expected {} to match the header",
                row_index + 2,
                row.len(),
                width
            ));
        }
    }
    let normalized: Vec<Vec<Option<String>>> = records
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|cell| {
                    if cell.is_empty() || cell.trim() == "NA" {
                        None
                    } else {
                        Some(cell)
                    }
                })
                .collect()
        })
        .collect();
    let columns: Vec<CsvColumn> = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let values: Vec<&str> = normalized
                .iter()
                .filter_map(|row| row[index].as_deref())
                .collect();
            CsvColumn {
                name: name.clone(),
                kind: infer_type(&values),
            }
        })
        .collect();
    let stem = Path::new(input_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("data");
    let default_table = sanitize_table_name(stem);
    let stored_name = sanitize_file_name(input_name);
    Ok(ParsedCsv {
        columns,
        rows: normalized,
        default_table,
        stored_name,
    })
}

fn parse_records(text: &str) -> Result<Vec<Vec<String>>, String> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut row_has_content = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                other => field.push(other),
            }
            continue;
        }
        match ch {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
                row_has_content = true;
            }
            ',' => {
                record.push(std::mem::take(&mut field));
                at_field_start = true;
                row_has_content = true;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                record.push(std::mem::take(&mut field));
                if row_has_content || record.len() > 1 || !record[0].is_empty() {
                    records.push(std::mem::take(&mut record));
                } else {
                    record.clear();
                }
                at_field_start = true;
                row_has_content = false;
            }
            '\n' => {
                record.push(std::mem::take(&mut field));
                if row_has_content || record.len() > 1 || !record[0].is_empty() {
                    records.push(std::mem::take(&mut record));
                } else {
                    record.clear();
                }
                at_field_start = true;
                row_has_content = false;
            }
            other => {
                field.push(other);
                at_field_start = false;
                row_has_content = true;
            }
        }
    }
    if in_quotes {
        return Err("CSV has an unterminated quoted field".to_string());
    }
    if row_has_content || !record.is_empty() || !field.is_empty() {
        record.push(field);
        if row_has_content || record.len() > 1 || !record[0].is_empty() {
            records.push(record);
        }
    }
    Ok(records)
}

fn is_integer(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<i64>().is_ok()
}

fn infer_type(values: &[&str]) -> CsvType {
    if values.is_empty() {
        return CsvType::Text;
    }
    if values.iter().all(|value| is_integer(value)) {
        return CsvType::Integer;
    }
    if values.iter().all(|value| {
        let trimmed = value.trim();
        !trimmed.is_empty()
            && trimmed
                .parse::<f64>()
                .is_ok_and(|number| number.is_finite())
    }) {
        return CsvType::Real;
    }
    if values
        .iter()
        .all(|value| chrono::NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").is_ok())
    {
        return CsvType::Date;
    }
    CsvType::Text
}

/// Sanitize a filename stem into an editable default SQL table identifier.
pub fn sanitize_table_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    let mut name = if trimmed.is_empty() {
        "table".to_string()
    } else {
        trimmed
    };
    if name.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        name.insert(0, '_');
    }
    name
}

/// Validate a user-edited SQL table identifier.
pub fn validate_table_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn sanitize_file_name(name: &str) -> String {
    let leaf = Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("data.csv");
    let mut cleaned: String = leaf
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = "data.csv".to_string();
    }
    if !cleaned.to_ascii_lowercase().ends_with(".csv") {
        cleaned.push_str(".csv");
    }
    cleaned
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Open the project sqlite database read-only if it exists and report whether
/// a table exists.
pub fn table_exists(root: &Path, table: &str) -> bool {
    let path = project_sqlite_path(root);
    if !path.is_file() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return false;
    };
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

/// Preview CSV uploads: inferred columns/types and proposed table names. Does
/// not write anything to disk.
pub fn preview_upload(root: &Path, files: &[CsvFileInput]) -> Result<Value, String> {
    if files.is_empty() {
        return Err("no CSV files were uploaded".to_string());
    }
    let mut used_tables = BTreeSet::new();
    let mut previews = Vec::new();
    let mut stored_names = BTreeSet::new();
    for file in files {
        let parsed = parse_csv(&file.name, &file.content)?;
        if !stored_names.insert(parsed.stored_name.clone()) {
            return Err(format!(
                "two uploaded files map to the same stored filename {:?}",
                parsed.stored_name
            ));
        }
        let mut table = parsed.default_table.clone();
        let base = table.clone();
        let mut suffix = 2;
        while !used_tables.insert(table.clone()) {
            table = format!("{base}_{suffix}");
            suffix += 1;
        }
        let exists = table_exists(root, &table);
        previews.push(json!({
            "name": file.name,
            "stored_name": parsed.stored_name,
            "table": table,
            "table_exists": exists,
            "row_count": parsed.rows.len(),
            "columns": parsed.columns.iter().map(|column| json!({
                "name": column.name,
                "type": column.kind,
                "sql_type": column.kind.sql_type(),
            })).collect::<Vec<_>>(),
            "sample_rows": parsed.rows.iter().take(5).map(|row| {
                row.iter().map(|cell| match cell {
                    Some(value) => Value::String(value.clone()),
                    None => Value::Null,
                }).collect::<Vec<_>>()
            }).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({
        "ok": true,
        "files": previews,
        "sqlite_path": project_sqlite_path(root).display().to_string(),
    }))
}

#[derive(Debug, Clone, Deserialize)]
pub struct CsvTableChoice {
    pub name: String,
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Clone)]
pub struct CsvCommitOutcome {
    pub imported: Value,
    pub source_uri: String,
}

#[derive(Debug)]
pub enum CsvCommitError {
    Message(String),
    NeedsConfirmation(Vec<String>),
}

impl From<String> for CsvCommitError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

fn to_sql_value(cell: Option<String>, kind: CsvType) -> Result<SqlValue, String> {
    let Some(cell) = cell else {
        return Ok(SqlValue::Null);
    };
    match kind {
        CsvType::Integer => cell
            .trim()
            .parse::<i64>()
            .map(SqlValue::Integer)
            .map_err(|err| format!("invalid integer {cell:?}: {err}")),
        CsvType::Real => cell
            .trim()
            .parse::<f64>()
            .map(SqlValue::Real)
            .map_err(|err| format!("invalid real {cell:?}: {err}")),
        CsvType::Date | CsvType::Text => Ok(SqlValue::Text(cell)),
    }
}

/// Import CSV uploads into `data/source.sqlite` and persist originals under
/// `data/<stored-name>.csv`. Existing tables are only replaced when the matching
/// choice has `replace: true`; otherwise no files are changed and the existing
/// table names are returned as needing confirmation.
pub fn commit_upload(
    root: &Path,
    files: &[CsvFileInput],
    choices: &[CsvTableChoice],
) -> Result<CsvCommitOutcome, CsvCommitError> {
    if files.is_empty() {
        return Err(CsvCommitError::Message(
            "no CSV files were uploaded".to_string(),
        ));
    }
    if files.len() != choices.len() {
        return Err(CsvCommitError::Message(
            "each uploaded CSV needs a table choice".to_string(),
        ));
    }
    let mut parsed_files = Vec::new();
    let mut stored_names = BTreeSet::new();
    let mut table_names = BTreeSet::new();
    for (file, choice) in files.iter().zip(choices) {
        let table = choice.name.trim().to_string();
        if !validate_table_name(&table) {
            return Err(CsvCommitError::Message(format!(
                "table name {table:?} is not a valid identifier ([A-Za-z_][A-Za-z0-9_]*)"
            )));
        }
        if !table_names.insert(table.clone()) {
            return Err(CsvCommitError::Message(format!(
                "duplicate table name {table:?}"
            )));
        }
        let parsed = parse_csv(&file.name, &file.content)?;
        if !stored_names.insert(parsed.stored_name.clone()) {
            return Err(CsvCommitError::Message(format!(
                "two uploaded files map to the same stored filename {:?}",
                parsed.stored_name
            )));
        }
        parsed_files.push((parsed, table, choice.replace));
    }
    let mut needs_confirmation = Vec::new();
    for (_, table, replace) in &parsed_files {
        if table_exists(root, table) && !replace {
            needs_confirmation.push(table.clone());
        }
    }
    if !needs_confirmation.is_empty() {
        return Err(CsvCommitError::NeedsConfirmation(needs_confirmation));
    }
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).map_err(|err| {
        CsvCommitError::Message(format!("could not create {}: {err}", data_dir.display()))
    })?;
    let db_path = project_sqlite_path(root);
    let mut conn = Connection::open(&db_path).map_err(|err| {
        CsvCommitError::Message(format!("could not open {}: {err}", db_path.display()))
    })?;
    let transaction = conn
        .transaction()
        .map_err(|err| CsvCommitError::Message(err.to_string()))?;
    let mut imported = Vec::new();
    for (parsed, table, _) in &parsed_files {
        transaction
            .execute(&format!("DROP TABLE IF EXISTS {}", quote_ident(table)), [])
            .map_err(|err| CsvCommitError::Message(err.to_string()))?;
        let column_defs: Vec<String> = parsed
            .columns
            .iter()
            .map(|column| format!("{} {}", quote_ident(&column.name), column.kind.sql_type()))
            .collect();
        transaction
            .execute(
                &format!(
                    "CREATE TABLE {} ({})",
                    quote_ident(table),
                    column_defs.join(", ")
                ),
                [],
            )
            .map_err(|err| CsvCommitError::Message(err.to_string()))?;
        if !parsed.rows.is_empty() {
            let placeholders = (0..parsed.columns.len())
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = transaction
                .prepare(&format!(
                    "INSERT INTO {} VALUES ({})",
                    quote_ident(table),
                    placeholders
                ))
                .map_err(|err| CsvCommitError::Message(err.to_string()))?;
            for row in &parsed.rows {
                let values: Vec<SqlValue> = row
                    .iter()
                    .enumerate()
                    .map(|(index, cell)| to_sql_value(cell.clone(), parsed.columns[index].kind))
                    .collect::<Result<_, _>>()?;
                statement
                    .execute(params_from_iter(values))
                    .map_err(|err| CsvCommitError::Message(err.to_string()))?;
            }
        }
        imported.push(json!({
            "name": parsed.stored_name.clone(),
            "table": table,
            "path": data_dir.join(&parsed.stored_name).display().to_string(),
            "rows": parsed.rows.len(),
            "columns": parsed.columns.iter().map(|column| json!({
                "name": column.name,
                "type": column.kind,
            })).collect::<Vec<_>>(),
        }));
    }
    transaction
        .commit()
        .map_err(|err| CsvCommitError::Message(err.to_string()))?;
    // Persist originals after the database transaction succeeded.
    for (file, (parsed, _, _)) in files.iter().zip(&parsed_files) {
        let target = data_dir.join(&parsed.stored_name);
        fs::write(&target, file.content.as_bytes()).map_err(|err| {
            CsvCommitError::Message(format!("could not write {}: {err}", target.display()))
        })?;
    }
    Ok(CsvCommitOutcome {
        imported: Value::Array(imported),
        source_uri: sqlite_source_uri_for(&db_path, root),
    })
}

/// Relative source URI (`sqlite://data/source.sqlite`) when inside the project.
pub fn sqlite_source_uri_for(db_path: &Path, root: &Path) -> String {
    match db_path.strip_prefix(root) {
        Ok(relative) => format!("sqlite://{}", relative.display()),
        Err(_) => format!("sqlite://{}", db_path.display()),
    }
}

/// Absolute path of the SQLite database used by CSV imports.
pub fn project_database_path(root: &Path) -> PathBuf {
    project_sqlite_path(root)
}
