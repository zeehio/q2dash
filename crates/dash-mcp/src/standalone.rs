//! First-class standalone interactive dashboard export.
//!
//! Unlike `render` (static HTML with disabled controls) and `preview` (a live
//! server), `export` writes one self-contained HTML file: the q2dash browser
//! runtime (dash-wasm + ggsql-wasm + fonts, from `q2dash-assets`) and the
//! source tables are embedded so filters, parameters, tabs and chart-click
//! cross-filtering work offline from `file://`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use dash_exec::{UriReader, dialect_for_reader};
use dash_ir::Source;
use dash_render::{RenderOptions, load_brand_file, render_dashboard_with_options};
use dash_runtime::Runtime;
use dash_schema::validate_with_schema;
use dash_semantics::ValidationReport;
use ggsql::array_util::value_to_display;
use ggsql::reader::Reader;
use serde::Serialize;
use serde_json::{Value, json};

use crate::tools::{
    diagnostics_payload, discover_tables, parse_dashboard, read_init_sql, resolve_source,
    run_init_sql, sanitize_error, source_summary,
};

const ASSET_URL_PLACEHOLDER: &str = "__q2dash_standalone_assets__";

/// A source table serialized as strings/null for registration in ggsql-wasm.
#[derive(Debug, Clone, Serialize)]
struct EmbeddedTable {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    row_count: usize,
}

/// Options for standalone export (used by previews/tools that need to embed
/// only a subset of tables or supply per-viewer credentials).
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    pub output: Option<PathBuf>,
    pub init_sql: Option<PathBuf>,
    pub source: Option<String>,
    /// Environment/credential values for `${VAR}` placeholders in the source URI.
    pub credentials: BTreeMap<String, String>,
    /// Restrict embedded tables to these names (`catalog.schema.table`,
    /// `schema.table`, or bare table names). `Some(vec![])` embeds no tables.
    pub tables: Option<Vec<String>>,
    /// Maximum rows embedded per table (useful for bounded previews).
    pub max_rows: Option<usize>,
}

/// Export a dashboard to a self-contained interactive HTML file.
///
/// Embeds the browser runtime assets and every table of the selected live
/// source. Intended for local SQLite/small datasets: the exported page runs
/// SQL against the embedded rows in the browser (SQLite dialect), so a large
/// warehouse source should keep using `render`/`preview` instead.
pub fn export_dashboard(
    path: &Path,
    output: Option<&Path>,
    init_sql: Option<&Path>,
    source: Option<&str>,
) -> Result<Value, String> {
    export_dashboard_with_options(
        path,
        &ExportOptions {
            output: output.map(Path::to_path_buf),
            init_sql: init_sql.map(Path::to_path_buf),
            source: source.map(str::to_string),
            ..Default::default()
        },
    )
}

/// Like [`export_dashboard`], with explicit table filtering, row caps and
/// credentials (e.g. for a bounded in-app preview).
pub fn export_dashboard_with_options(
    path: &Path,
    options: &ExportOptions,
) -> Result<Value, String> {
    let parsed = parse_dashboard(path)?;
    let dashboard = parsed.dashboard.clone();
    let (name, resolved_source) = resolve_source(&dashboard, options.source.as_deref())?;
    let init_sql_text = read_init_sql(options.init_sql.as_deref())?;
    let reader = match UriReader::open_with_env(&resolved_source.ggsql_uri, &options.credentials) {
        Ok(reader) => reader,
        Err(error) => {
            let mut message = sanitize_error(&error.to_string(), &resolved_source.ggsql_uri);
            for value in options.credentials.values() {
                if value.len() >= 3 {
                    message = message.replace(value, "***");
                }
            }
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "message": "live source unreachable; standalone export requires data access",
                "error": message,
                "source": source_summary(&name, &resolved_source),
            }));
        }
    };
    run_init_sql(&reader, init_sql_text.as_deref())?;

    let static_report = dash_semantics::validate(&dashboard);
    let schema_report = validate_with_schema(&dashboard, &reader);
    let mut diagnostics = static_report.diagnostics;
    diagnostics.extend(schema_report.diagnostics);
    let report = ValidationReport { diagnostics };
    if !report.is_valid() {
        let (lsp, text) = diagnostics_payload(&report, &dashboard, path, &parsed.source_text);
        return Ok(json!({
            "ok": false,
            "status": "reachable",
            "valid": false,
            "errors": report.errors().count(),
            "warnings": report.warnings().count(),
            "source": source_summary(&name, &resolved_source),
            "diagnostics": lsp,
            "text": text,
            "message": "dashboard validation failed; nothing was exported",
        }));
    }

    let runtime = Runtime::new(dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let brand = load_brand_file(
        &path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("_brand.yml"),
    )
    .ok()
    .flatten();
    let render_options = RenderOptions {
        debug_plan: false,
        interactive: true,
        client_assets: Some(ASSET_URL_PLACEHOLDER.to_string()),
        brand,
        base_dir: Some(
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        ),
    };
    let html = render_dashboard_with_options(&dashboard, &runtime, &reader, &render_options)
        .map_err(|err| format!("render failed: {err}"))?;

    let collected = collect_source_tables(
        &reader,
        &resolved_source,
        options.tables.as_deref(),
        options.max_rows,
    );
    let tables = collected.tables;
    let aliases = collected.aliases;
    let mut warnings = collected.warnings;
    if let Some(limit) = options.max_rows {
        warnings.push(format!("embedded at most {limit} rows per table"));
    }
    if dashboard
        .frontmatter
        .params
        .values()
        .any(|param| param.kind == dash_ir::ParamKind::SearchSelect)
    {
        warnings.push(
            "search_select suggestions need a server and are unavailable in standalone HTML"
                .to_string(),
        );
    }
    let html = assemble_standalone_html(&html, &tables, &aliases)?;

    let output_path: PathBuf = match options.output.as_deref() {
        Some(output) => output.to_path_buf(),
        None => {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("dashboard");
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".q2dash/exports")
                .join(format!("{stem}.html"))
        }
    };
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    fs::write(&output_path, &html)
        .map_err(|err| format!("could not write {}: {err}", output_path.display()))?;

    let embedded_tables: Vec<Value> = tables
        .iter()
        .map(|(table_name, table)| {
            json!({
                "name": table_name,
                "rows": table.row_count,
                "columns": table.columns.len(),
            })
        })
        .collect();
    let manifest: Value = serde_json::from_str(q2dash_assets::MANIFEST).unwrap_or(Value::Null);

    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "valid": true,
        "status": "reachable",
        "output": output_path.display().to_string(),
        "bytes": html.len(),
        "tables": embedded_tables,
        "warnings": warnings,
        "source": source_summary(&name, &resolved_source),
        "assets": {
            "bundle": manifest.get("bundle").cloned().unwrap_or_else(|| json!("q2dash-browser-assets")),
            "format": manifest.get("format").cloned().unwrap_or(Value::Null),
            "ggsql_wasm_version": manifest.get("ggsql_wasm_version").cloned().unwrap_or(Value::Null),
            "files": manifest.get("files").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        }
    }))
}

fn quote_qualified_table(reader: &dyn Reader, table: &crate::snapshot::SnapshotTable) -> String {
    let dialect = reader.dialect();
    let mut parts = Vec::new();
    if !table.catalog.is_empty() {
        parts.push(dialect.quote_ident(&table.catalog));
    }
    if !table.schema.is_empty() {
        parts.push(dialect.quote_ident(&table.schema));
    }
    parts.push(dialect.quote_ident(&table.name));
    parts.join(".")
}

fn requested_table(name: &str, source: &Source) -> crate::snapshot::SnapshotTable {
    let cleaned = name.trim().replace(['`', '"', '[', ']'], "");
    let parts: Vec<&str> = cleaned
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (catalog, schema, table) = match parts.as_slice() {
        [catalog, schema, table] => (
            (*catalog).to_string(),
            (*schema).to_string(),
            (*table).to_string(),
        ),
        [schema, table] => (
            source.catalog.clone().unwrap_or_default(),
            (*schema).to_string(),
            (*table).to_string(),
        ),
        [table] => (
            source.catalog.clone().unwrap_or_default(),
            source.schema.clone().unwrap_or_default(),
            (*table).to_string(),
        ),
        _ => (String::new(), String::new(), cleaned.trim().to_string()),
    };
    crate::snapshot::SnapshotTable {
        catalog,
        schema,
        name: table,
        table_type: "table".to_string(),
        columns: Vec::new(),
    }
}

fn table_aliases(table: &crate::snapshot::SnapshotTable) -> Vec<(String, String)> {
    let mut aliases = Vec::new();
    let bare = table.name.clone();
    if !table.schema.is_empty() && !table.name.is_empty() {
        aliases.push((format!("{}.{}", table.schema, table.name), bare.clone()));
    }
    if !table.catalog.is_empty() && !table.schema.is_empty() && !table.name.is_empty() {
        aliases.push((
            format!("{}.{}.{}", table.catalog, table.schema, table.name),
            bare,
        ));
    }
    aliases
}

struct CollectedTables {
    tables: BTreeMap<String, EmbeddedTable>,
    aliases: Vec<(String, String)>,
    warnings: Vec<String>,
}

fn collect_source_tables(
    reader: &dyn Reader,
    source: &Source,
    requested_tables: Option<&[String]>,
    max_rows: Option<usize>,
) -> CollectedTables {
    let mut tables = BTreeMap::new();
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut warnings = Vec::new();
    let candidates = match requested_tables {
        Some([]) => {
            return CollectedTables {
                tables,
                aliases,
                warnings,
            };
        }
        Some(requested) => requested
            .iter()
            .map(|name| requested_table(name, source))
            .collect::<Vec<_>>(),
        None => discover_tables(reader, source.catalog.as_deref(), source.schema.as_deref()),
    };
    for table in candidates {
        if table.name.to_ascii_lowercase().starts_with("sqlite_") {
            continue;
        }
        if tables.contains_key(&table.name) {
            warnings.push(format!(
                "duplicate table name {:?} skipped; only the first table is embedded",
                table.name
            ));
            continue;
        }
        let qualified = quote_qualified_table(reader, &table);
        let query = match max_rows {
            Some(limit) => format!("SELECT * FROM {qualified} LIMIT {limit}"),
            None => format!("SELECT * FROM {qualified}"),
        };
        let df = match reader.execute_sql(&query) {
            Ok(df) => df,
            Err(error) => {
                warnings.push(format!("could not embed table {:?}: {error}", table.name));
                continue;
            }
        };
        let columns = df.get_column_names();
        let arrays = df.get_columns();
        let mut rows = Vec::with_capacity(df.height());
        for row in 0..df.height() {
            let values = arrays
                .iter()
                .map(|array| value_to_display(array, row))
                .collect::<Vec<_>>();
            rows.push(values);
        }
        let row_count = rows.len();
        aliases.extend(table_aliases(&table));
        tables.insert(
            table.name.clone(),
            EmbeddedTable {
                columns,
                rows,
                row_count,
            },
        );
    }
    CollectedTables {
        tables,
        aliases,
        warnings,
    }
}

fn table_reference_variants(full_name: &str) -> Vec<String> {
    let parts: Vec<&str> = full_name.split('.').collect();
    vec![
        full_name.to_string(),
        parts
            .iter()
            .map(|part| format!("`{part}`"))
            .collect::<Vec<_>>()
            .join("."),
        parts
            .iter()
            .map(|part| format!("\"{part}\""))
            .collect::<Vec<_>>()
            .join("."),
    ]
}

/// Rewrite `catalog.schema.table` / `schema.table` references to the bare
/// registered table name in SQL strings embedded for browser execution.
fn rewrite_table_references(sql: &str, aliases: &[(String, String)]) -> String {
    let mut out = sql.to_string();
    for (full_name, bare) in aliases {
        for variant in table_reference_variants(full_name) {
            if out.contains(&variant) {
                out = out.replace(&variant, bare);
            }
        }
    }
    out
}

fn rewrite_json_table_references(value: &mut Value, aliases: &[(String, String)]) {
    match value {
        Value::String(text) => *text = rewrite_table_references(text, aliases),
        Value::Array(items) => {
            for item in items {
                rewrite_json_table_references(item, aliases);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_json_table_references(item, aliases);
            }
        }
        _ => {}
    }
}

fn rewrite_embedded_dashboard(
    html: &mut String,
    aliases: &[(String, String)],
) -> Result<(), String> {
    if aliases.is_empty() {
        return Ok(());
    }
    let marker = "<script type=\"application/json\" id=\"dash-dashboard\">";
    let Some(start) = html.find(marker) else {
        return Ok(());
    };
    let json_start = start + marker.len();
    let Some(end_rel) = html[json_start..].find("</script>") else {
        return Ok(());
    };
    let json_end = json_start + end_rel;
    let mut value: Value = serde_json::from_str(&html[json_start..json_end])
        .map_err(|err| format!("could not parse embedded dashboard JSON: {err}"))?;
    rewrite_json_table_references(&mut value, aliases);
    let serialized = serde_json::to_string(&value)
        .map_err(|err| format!("could not serialize embedded dashboard JSON: {err}"))?
        .replace('<', "\\u003c");
    html.replace_range(json_start..json_end, &serialized);
    Ok(())
}

/// Replace the server-backed client snippet from the static render with the
/// inline standalone runtime and embedded source tables.
fn assemble_standalone_html(
    html: &str,
    tables: &BTreeMap<String, EmbeddedTable>,
    aliases: &[(String, String)],
) -> Result<String, String> {
    let mut html = html.to_string();
    rewrite_embedded_dashboard(&mut html, aliases)?;

    // Remove the generated `<script type="module">` that imports assets from
    // ASSET_URL_PLACEHOLDER; we replace it with the inline boot script below.
    let marker = format!("{ASSET_URL_PLACEHOLDER}/ggsql-wasm/ggsql.js");
    if let Some(marker_pos) = html.find(&marker) {
        let start = html[..marker_pos]
            .rfind("<script type=\"module\">")
            .ok_or_else(|| "could not locate generated client script".to_string())?;
        let end_rel = html[marker_pos..]
            .find("</script>")
            .ok_or_else(|| "could not locate generated client script end".to_string())?;
        let end = marker_pos + end_rel + "</script>".len();
        html.replace_range(start..end, "");
    }

    // Model extracts are replaced by raw source tables (so parameter changes
    // that alter model SQL also work offline); drop the extract payload.
    if let Some(start) = html.find("<script type=\"application/json\" id=\"dash-extracts\">")
        && let Some(end_rel) = html[start..].find("</script>")
    {
        let end = start + end_rel + "</script>".len();
        html.replace_range(start..end, "");
    }

    let style = "<style id=\"q2dash-standalone-style\">\n\
.dash-boot-status { position: fixed; right: 16px; bottom: 16px; z-index: 9999; background: #1f2933; color: #fff; padding: 8px 12px; border-radius: 8px; font-size: 0.85rem; box-shadow: 0 2px 8px rgba(0,0,0,0.2); }\n\
.dash-boot-status.dash-boot-error { background: #b3261e; max-width: 460px; }\n\
</style>\n";
    if let Some(pos) = html.find("</head>") {
        html.insert_str(pos, style);
    }

    let mut inject = String::new();
    let tables_json = serde_json::to_string(tables)
        .map_err(|err| format!("could not serialize source tables: {err}"))?
        .replace('<', "\\u003c");
    inject.push_str(&format!(
        "<script type=\"application/json\" id=\"dash-source-tables\">{tables_json}</script>\n"
    ));
    inject.push_str(
        "<div id=\"dash-boot-status\" class=\"dash-boot-status\" role=\"status\">Starting interactive charts…</div>\n",
    );

    let asset_payloads: [(&str, &[u8]); 11] = [
        ("q2dash-asset-ggsql-js", q2dash_assets::GGSQL_JS.as_bytes()),
        (
            "q2dash-asset-ggsql-wasm-js",
            q2dash_assets::GGSQL_WASM_JS.as_bytes(),
        ),
        ("q2dash-asset-ggsql-wasm-bg", q2dash_assets::GGSQL_WASM),
        ("q2dash-asset-dash-wasm", q2dash_assets::DASH_WASM),
        (
            "q2dash-asset-dash-client",
            q2dash_assets::DASH_CLIENT.as_bytes(),
        ),
        ("q2dash-asset-font-regular", q2dash_assets::FONT_REGULAR),
        ("q2dash-asset-font-bold", q2dash_assets::FONT_BOLD),
        ("q2dash-asset-font-italic", q2dash_assets::FONT_ITALIC),
        (
            "q2dash-asset-font-bolditalic",
            q2dash_assets::FONT_BOLD_ITALIC,
        ),
        (
            "q2dash-asset-ggsql-license",
            q2dash_assets::GGSQL_LICENSE.as_bytes(),
        ),
        ("q2dash-asset-font-ofl", q2dash_assets::FONT_OFL.as_bytes()),
    ];
    for (id, bytes) in asset_payloads {
        inject.push_str(&format!(
            "<script type=\"application/octet-stream\" id=\"{id}\">{}</script>\n",
            base64_encode(bytes)
        ));
    }
    inject.push_str("<script type=\"module\">\n");
    inject.push_str(include_str!("standalone_client.js"));
    inject.push_str("\n</script>\n");

    if let Some(pos) = html.rfind("</body>") {
        html.insert_str(pos, &inject);
    } else {
        html.push_str(&inject);
    }
    Ok(html)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn qualified_table_references_are_rewritten_for_browser_sql() {
        let aliases = vec![
            ("main.retail.orders".to_string(), "orders".to_string()),
            ("retail.customers".to_string(), "customers".to_string()),
        ];
        assert_eq!(
            rewrite_table_references(
                "SELECT * FROM main.retail.orders JOIN `retail`.`customers` ON 1=1",
                &aliases
            ),
            "SELECT * FROM orders JOIN customers ON 1=1"
        );
        assert_eq!(
            rewrite_table_references("SELECT * FROM other.retail.orders", &aliases),
            "SELECT * FROM other.retail.orders"
        );
    }

    #[test]
    fn standalone_assets_are_embedded_once_and_extracts_removed() {
        let html = "<html><head></head><body><script type=\"application/json\" id=\"dash-extracts\">{\"x\":1}</script><script type=\"module\">import x from \"__q2dash_standalone_assets__/ggsql-wasm/ggsql.js\";</script></body></html>";
        let tables = BTreeMap::new();
        let exported = assemble_standalone_html(html, &tables, &[]).unwrap();
        assert!(!exported.contains("__q2dash_standalone_assets__"));
        assert!(!exported.contains("dash-extracts"));
        assert!(exported.contains("dash-source-tables"));
        assert!(exported.contains("q2dash-asset-dash-wasm"));
        assert_eq!(exported.matches("id=\"dash-source-tables\"").count(), 1);
    }
}
