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

use dash_exec::dialect_for_reader;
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
    diagnostics_payload, discover_tables, open_source_reader, parse_dashboard, read_init_sql,
    resolve_source, run_init_sql, source_summary,
};

const ASSET_URL_PLACEHOLDER: &str = "__q2dash_standalone_assets__";

/// A source table serialized as strings/null for registration in ggsql-wasm.
#[derive(Debug, Clone, Serialize)]
struct EmbeddedTable {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    row_count: usize,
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
    let parsed = parse_dashboard(path)?;
    let dashboard = parsed.dashboard.clone();
    let (name, resolved_source) = resolve_source(&dashboard, source)?;
    let init_sql_text = read_init_sql(init_sql)?;
    let reader = match open_source_reader(&resolved_source) {
        Ok(reader) => reader,
        Err(error) => {
            return Ok(json!({
                "ok": false,
                "status": "unavailable",
                "message": "live source unreachable; standalone export requires data access",
                "error": error,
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
    let options = RenderOptions {
        debug_plan: false,
        interactive: true,
        client_assets: Some(ASSET_URL_PLACEHOLDER.to_string()),
        brand,
    };
    let html = render_dashboard_with_options(&dashboard, &runtime, &reader, &options)
        .map_err(|err| format!("render failed: {err}"))?;

    let (tables, mut warnings) = collect_source_tables(&reader, &resolved_source);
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
    let html = assemble_standalone_html(&html, &tables)?;

    let output_path: PathBuf = match output {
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

fn collect_source_tables(
    reader: &dyn Reader,
    source: &Source,
) -> (BTreeMap<String, EmbeddedTable>, Vec<String>) {
    let mut tables = BTreeMap::new();
    let mut warnings = Vec::new();
    for table in discover_tables(reader, source.catalog.as_deref(), source.schema.as_deref()) {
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
        let df = match reader.execute_sql(&format!("SELECT * FROM {qualified}")) {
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
        tables.insert(
            table.name.clone(),
            EmbeddedTable {
                columns,
                rows,
                row_count,
            },
        );
    }
    (tables, warnings)
}

/// Replace the server-backed client snippet from the static render with the
/// inline standalone runtime and embedded source tables.
fn assemble_standalone_html(
    html: &str,
    tables: &BTreeMap<String, EmbeddedTable>,
) -> Result<String, String> {
    let mut html = html.to_string();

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
    fn standalone_assets_are_embedded_once_and_extracts_removed() {
        let html = "<html><head></head><body><script type=\"application/json\" id=\"dash-extracts\">{\"x\":1}</script><script type=\"module\">import x from \"__q2dash_standalone_assets__/ggsql-wasm/ggsql.js\";</script></body></html>";
        let tables = BTreeMap::new();
        let exported = assemble_standalone_html(html, &tables).unwrap();
        assert!(!exported.contains("__q2dash_standalone_assets__"));
        assert!(!exported.contains("dash-extracts"));
        assert!(exported.contains("dash-source-tables"));
        assert!(exported.contains("q2dash-asset-dash-wasm"));
        assert_eq!(exported.matches("id=\"dash-source-tables\"").count(), 1);
    }
}
