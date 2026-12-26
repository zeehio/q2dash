//! Shared component-export helpers: policy, table encoding (CSV/XLSX),
//! filenames and slugs. This crate is deliberately dependency-light so the
//! same encoders compile natively and to WebAssembly.

use std::fmt::Write as _;

use dash_ir::{Dashboard, ExportFormat, StringMap, component_export_enabled};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Rows behind a component export.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExportTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl ExportTable {
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        Self { columns, rows }
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableError {
    TooManyRows { rows: usize, limit: usize },
    TooManyColumns { columns: usize, limit: usize },
    UnsupportedFormat(String),
}

impl std::fmt::Display for TableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyRows { rows, limit } => {
                write!(f, "export has {rows} rows (limit {limit})")
            }
            Self::TooManyColumns { columns, limit } => {
                write!(f, "export has {columns} columns (limit {limit})")
            }
            Self::UnsupportedFormat(format) => {
                write!(f, "unsupported table export format {format:?}")
            }
        }
    }
}

impl std::error::Error for TableError {}

/// Which kind of component is being exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportComponentKind {
    Plot,
    Table,
    Pivot,
    /// KPI cards, gauges and funnels (metric-based data-only components).
    Metric,
}

impl ExportComponentKind {
    pub fn supports(self, format: ExportFormat) -> bool {
        match self {
            Self::Plot => true,
            Self::Table | Self::Pivot | Self::Metric => format.is_data(),
        }
    }
}

/// Formats enabled for a component, in menu order.
pub fn export_formats(
    dashboard: &Dashboard,
    kind: ExportComponentKind,
    attrs: &StringMap,
) -> Vec<ExportFormat> {
    if !dashboard.export_enabled() || !component_export_enabled(attrs) {
        return Vec::new();
    }
    ExportFormat::ALL
        .into_iter()
        .filter(|format| kind.supports(*format) && dashboard.export_format_allowed(*format))
        .collect()
}

/// Serialise a table as RFC 4180 CSV (UTF-8, header row, `\n` endings).
pub fn encode_csv(table: &ExportTable) -> String {
    let mut out = String::new();
    push_csv_row(
        &mut out,
        table
            .columns
            .iter()
            .map(|column| Value::String(column.clone())),
    );
    for row in &table.rows {
        push_csv_row(&mut out, row.iter().cloned());
    }
    out
}

fn push_csv_row(out: &mut String, values: impl IntoIterator<Item = Value>) {
    let mut first = true;
    for value in values {
        if !first {
            out.push(',');
        }
        first = false;
        let text = csv_text(&value);
        if text.contains([',', '"', '\n', '\r']) {
            out.push('"');
            for ch in text.chars() {
                if ch == '"' {
                    out.push('"');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(&text);
        }
    }
    out.push('\n');
}

fn csv_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Encode a table as a minimal single-sheet OOXML workbook.
pub fn encode_xlsx(table: &ExportTable) -> Result<Vec<u8>, TableError> {
    const EXCEL_MAX_ROWS: usize = 1_048_576;
    const EXCEL_MAX_COLUMNS: usize = 16_384;
    if table.rows.len() + 1 > EXCEL_MAX_ROWS {
        return Err(TableError::TooManyRows {
            rows: table.rows.len() + 1,
            limit: EXCEL_MAX_ROWS,
        });
    }
    if table.columns.len() > EXCEL_MAX_COLUMNS {
        return Err(TableError::TooManyColumns {
            columns: table.columns.len(),
            limit: EXCEL_MAX_COLUMNS,
        });
    }

    let mut sheet = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>",
    );
    append_xlsx_row(
        &mut sheet,
        1,
        table
            .columns
            .iter()
            .map(|column| Some(Value::String(column.clone()))),
    );
    for (index, row) in table.rows.iter().enumerate() {
        append_xlsx_row(&mut sheet, index + 2, row.iter().cloned().map(Some));
    }
    sheet.push_str("</sheetData></worksheet>");

    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
<Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
<Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>\
</Types>";
    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
</Relationships>";
    let workbook = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
<sheets><sheet name=\"Data\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>";
    let workbook_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\
</Relationships>";
    let styles = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts>\
<fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills>\
<borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>\
<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>\
<cellXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs>\
</styleSheet>";

    Ok(build_zip(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes()),
        ("xl/styles.xml", styles.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ]))
}

/// Encode a table for one of the data export formats.
pub fn encode_table(table: &ExportTable, format: ExportFormat) -> Result<Vec<u8>, TableError> {
    match format {
        ExportFormat::Csv => Ok(encode_csv(table).into_bytes()),
        ExportFormat::Xlsx => encode_xlsx(table),
        other => Err(TableError::UnsupportedFormat(other.id().to_string())),
    }
}

fn append_xlsx_row(
    out: &mut String,
    row_number: usize,
    values: impl IntoIterator<Item = Option<Value>>,
) {
    let _ = write!(out, "<row r=\"{row_number}\">");
    for (index, value) in values.into_iter().enumerate() {
        let Some(value) = value else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let reference = format!("{}{}", column_letters(index + 1), row_number);
        match value {
            Value::Bool(flag) => {
                let _ = write!(
                    out,
                    "<c r=\"{reference}\" t=\"b\"><v>{}</v></c>",
                    if flag { 1 } else { 0 }
                );
            }
            Value::Number(number) => {
                let _ = write!(out, "<c r=\"{reference}\"><v>{number}</v></c>");
            }
            Value::String(text) => {
                let escaped = xml_escape(&text);
                let _ = write!(
                    out,
                    "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
                );
            }
            other => {
                let escaped = xml_escape(&other.to_string());
                let _ = write!(
                    out,
                    "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
                );
            }
        }
    }
    out.push_str("</row>");
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let allowed = match ch as u32 {
            0x9 | 0xA | 0xD => true,
            0x0..=0x1F => false,
            0xFFFE | 0xFFFF => false,
            _ => true,
        };
        if !allowed {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn column_letters(mut column: usize) -> String {
    let mut letters = Vec::new();
    while column > 0 {
        let remainder = (column - 1) % 26;
        letters.push((b'A' + remainder as u8) as char);
        column = (column - 1) / 26;
    }
    letters.iter().rev().collect()
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;
        let name_len = name_bytes.len() as u16;
        // Local file header.
        push_u32(&mut out, 0x0403_4b50);
        push_u16(&mut out, 20);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0x0021);
        push_u32(&mut out, crc);
        push_u32(&mut out, size);
        push_u32(&mut out, size);
        push_u16(&mut out, name_len);
        push_u16(&mut out, 0);
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        // Central directory record.
        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 20);
        push_u16(&mut central, 20);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0x0021);
        push_u32(&mut central, crc);
        push_u32(&mut central, size);
        push_u32(&mut central, size);
        push_u16(&mut central, name_len);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, 0);
        push_u32(&mut central, offset);
        central.extend_from_slice(name_bytes);
    }
    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);
    push_u32(&mut out, 0x0605_4b50);
    push_u16(&mut out, 0);
    push_u16(&mut out, 0);
    push_u16(&mut out, entries.len() as u16);
    push_u16(&mut out, entries.len() as u16);
    push_u32(&mut out, central_size);
    push_u32(&mut out, central_offset);
    push_u16(&mut out, 0);
    out
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, entry) in table.iter_mut().enumerate() {
        let mut crc = index as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
        *entry = crc;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Lowercase ASCII slug: letters/digits with single hyphens between runs.
pub fn slugify(value: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() && out.len() < 64 {
                out.push('-');
            }
            pending_dash = false;
            if out.len() < 64 {
                out.push(ch.to_ascii_lowercase());
            }
        } else if !out.is_empty() {
            pending_dash = true;
        }
    }
    out
}

/// Slug with a fallback when the input has no slug characters.
pub fn slug_or(value: &str, fallback: &str) -> String {
    let slug = slugify(value);
    if slug.is_empty() {
        slugify(fallback)
    } else {
        slug
    }
}

/// Download filename for a component export.
pub fn export_filename(dashboard: &str, component: &str, format: ExportFormat) -> String {
    let dashboard = slug_or(dashboard, "dashboard");
    let component = slug_or(component, "component");
    format!("{dashboard}-{component}.{}", format.extension())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quotes_commas_quotes_newlines_and_nulls() {
        let table = ExportTable::new(
            vec!["name".into(), "note".into(), "n".into()],
            vec![
                vec![
                    Value::String("a,b".into()),
                    Value::String("say \"hi\"\nnow".into()),
                    serde_json::json!(12),
                ],
                vec![
                    Value::String("plain".into()),
                    Value::Null,
                    Value::Bool(true),
                ],
            ],
        );
        let csv = encode_csv(&table);
        assert_eq!(
            csv,
            "name,note,n\n\"a,b\",\"say \"\"hi\"\"\nnow\",12\nplain,,true\n"
        );
    }

    #[test]
    fn xlsx_starts_as_zip_and_contains_sheet() {
        let table = ExportTable::new(
            vec!["a".into(), "b".into()],
            vec![vec![Value::String("<x&>".into()), serde_json::json!(2.5)]],
        );
        let bytes = encode_xlsx(&table).unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert!(bytes.windows(5).any(|window| window == b"sheet"));
    }

    #[test]
    fn column_letters_continue_past_z() {
        assert_eq!(column_letters(1), "A");
        assert_eq!(column_letters(26), "Z");
        assert_eq!(column_letters(27), "AA");
        assert_eq!(column_letters(703), "AAA");
    }

    #[test]
    fn slug_and_filenames_are_safe() {
        assert_eq!(slugify("Weekly Revenue (USD)!"), "weekly-revenue-usd");
        assert_eq!(slug_or("!!!", "component"), "component");
        assert_eq!(
            export_filename("My Dash", "Trend Plot", ExportFormat::Csv),
            "my-dash-trend-plot.csv"
        );
    }
}
