//! Source URI construction, credential hygiene and schema discovery for the
//! studio. Secrets are only ever held in memory (session credentials) or read
//! from the server environment; they are never written to disk or returned in
//! API payloads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use dash_exec::UriReader;
use dash_ir::{Dashboard, Source};
use ggsql::reader::Reader;
use serde::Deserialize;
use serde_json::{Value, json};

pub const DEFAULT_SOURCE_NAME: &str = "local";
pub const DEFAULT_SOURCE_URI: &str = "sqlite://:memory:";

/// Environment variable placeholders (`${NAME}`) referenced by a connection URI.
pub fn env_placeholders(uri: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut rest = uri;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let name = &after[..end];
        if !name.is_empty() {
            names.insert(name.to_string());
        }
        rest = &after[end + 1..];
    }
    names.into_iter().collect()
}

fn is_placeholder(text: &str) -> bool {
    text.starts_with("${")
        && text.ends_with('}')
        && text.len() > 3
        && !text[2..text.len() - 1].contains('}')
}

/// Redact literal credentials from a URI while preserving `${ENV}` placeholders
/// so the studio can show an editable, non-secret reader template.
pub fn safe_reader_display(uri: &str) -> String {
    let Some(scheme_end) = uri.find("://") else {
        return mask_key_value_text(uri);
    };
    let after_scheme = scheme_end + 3;
    let authority_end = uri[after_scheme..]
        .find(['/', '?', '#'])
        .map(|offset| after_scheme + offset)
        .unwrap_or(uri.len());
    let mut out = String::new();
    out.push_str(&uri[..after_scheme]);
    let authority = &uri[after_scheme..authority_end];
    match authority.rfind('@') {
        Some(at) => {
            let userinfo = &authority[..at];
            let host = &authority[at + 1..];
            if let Some((user, password)) = userinfo.split_once(':') {
                out.push_str(user);
                out.push(':');
                if is_placeholder(password) {
                    out.push_str(password);
                } else if password.contains("${") {
                    // Keep only placeholder segments, masking literal text.
                    let mut rest = password;
                    while let Some(start) = rest.find("${") {
                        if let Some(end) = rest[start..].find('}') {
                            out.push_str(&rest[start..start + end + 1]);
                            rest = &rest[start + end + 1..];
                        } else {
                            break;
                        }
                    }
                } else {
                    out.push_str("***");
                }
            } else {
                out.push_str(userinfo);
            }
            out.push('@');
            out.push_str(host);
        }
        None => out.push_str(authority),
    }
    let tail = &uri[authority_end..];
    match tail.find('?') {
        Some(query_start) => {
            out.push_str(&tail[..=query_start]);
            let query = &tail[query_start + 1..];
            let (query, fragment) = match query.find('#') {
                Some(hash) => (&query[..hash], Some(&query[hash..])),
                None => (query, None),
            };
            let redacted: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((key, value)) if is_secret_key(key) && !is_placeholder(value) => {
                        format!("{key}=***")
                    }
                    _ => pair.to_string(),
                })
                .collect();
            out.push_str(&redacted.join("&"));
            if let Some(fragment) = fragment {
                out.push_str(fragment);
            }
        }
        None => out.push_str(&mask_key_value_text(tail)),
    }
    out
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("password")
        || lower.contains("pwd")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("access_key")
        || lower.contains("credential")
        || lower.contains("auth")
}

fn mask_key_value_text(text: &str) -> String {
    let separator = if text.contains(';') { ';' } else { '&' };
    text.split(separator)
        .map(|part| {
            if let Some((key, value)) = part.split_once('=')
                && is_secret_key(key)
                && !is_placeholder(value.trim())
            {
                return format!("{}=***", key.trim());
            }
            part.to_string()
        })
        .collect::<Vec<_>>()
        .join(&separator.to_string())
}

fn mask_uris_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let after = index + 3;
        out.push_str(&rest[..after]);
        let candidate = &rest[after..];
        let end = candidate
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}' | ',' | ';')
            })
            .unwrap_or(candidate.len());
        let token = &candidate[..end];
        let authority_end = token.find(['/', '?', '#']).unwrap_or(token.len());
        let authority = &token[..authority_end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***@");
                out.push_str(&authority[at + 1..]);
            }
            None => out.push_str(authority),
        }
        out.push_str(&token[authority_end..]);
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

/// Remove secret values, URI credentials and key=value secrets from an error.
pub fn sanitize_error(
    message: &str,
    uri: &str,
    credentials: &BTreeMap<String, String>,
    extra_secrets: &[String],
) -> String {
    let mut out = message.to_string();
    let mut secrets: BTreeSet<String> = BTreeSet::new();
    for name in env_placeholders(uri) {
        if let Some(value) = credentials.get(&name) {
            secrets.insert(value.clone());
        } else if let Ok(value) = std::env::var(&name) {
            secrets.insert(value);
        }
    }
    for value in credentials.values().chain(extra_secrets.iter()) {
        secrets.insert(value.clone());
    }
    for secret in secrets {
        if secret.len() >= 3 {
            out = out.replace(&secret, "***");
        }
    }
    mask_uris_in_text(&out)
}

/// Rewrite relative `sqlite://...` paths against the project root so renderers
/// can open project-local SQLite files regardless of the process cwd.
pub fn resolve_reader_uri(uri: &str, root: &Path) -> String {
    let Some(rest) = uri.strip_prefix("sqlite://") else {
        return uri.to_string();
    };
    let (path_part, suffix) = match rest.find('?') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if path_part == ":memory:" || path_part == "memory" || path_part.is_empty() {
        return uri.to_string();
    }
    let path = Path::new(path_part);
    if path.is_absolute() {
        return uri.to_string();
    }
    let absolute = root.join(path);
    format!("sqlite://{}{}", absolute.display(), suffix)
}

/// Open the first declared source (or the default in-memory SQLite source)
/// with session credentials taking precedence over the process environment.
pub fn open_dashboard_reader(
    dashboard: &Dashboard,
    root: &Path,
    credentials: &BTreeMap<String, String>,
) -> Result<UriReader, String> {
    let uri = active_source(dashboard)
        .map(|(_, source)| source.ggsql_uri.clone())
        .unwrap_or_else(|| DEFAULT_SOURCE_URI.to_string());
    let resolved = resolve_reader_uri(&uri, root);
    UriReader::open_with_env(&resolved, credentials).map_err(|err| err.to_string())
}

/// The first declared source, or the implicit local memory source.
pub fn active_source(dashboard: &Dashboard) -> Option<(String, Source)> {
    let mut sources = dashboard.frontmatter.sources.iter();
    sources
        .next()
        .map(|(name, source)| (name.clone(), source.clone()))
}

/// Credential placeholders required by the active source.
pub fn required_credentials(dashboard: &Dashboard) -> Vec<String> {
    active_source(dashboard)
        .map(|(_, source)| env_placeholders(&source.ggsql_uri))
        .unwrap_or_default()
}

/// Status of every required placeholder (never includes values).
pub fn credential_status(
    required: &[String],
    credentials: &BTreeMap<String, String>,
) -> Vec<Value> {
    required
        .iter()
        .map(|name| {
            let session = credentials.contains_key(name);
            let env = !session && std::env::var(name).is_ok();
            json!({
                "name": name,
                "session": session,
                "env": env,
                "missing": !session && !env,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Source forms
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SourceFields {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub catalog: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub http_path: Option<String>,
    #[serde(default)]
    pub dsn: Option<String>,
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SourceForm {
    pub backend: String,
    #[serde(default)]
    pub fields: SourceFields,
    #[serde(default)]
    pub env_var: Option<String>,
}

fn field(value: &Option<String>) -> &str {
    value.as_deref().map(str::trim).unwrap_or("")
}

fn encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn validate_env_var(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(format!(
            "environment variable name {trimmed:?} must match [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    Ok(trimmed.to_string())
}

fn default_env_var(backend: &str) -> &'static str {
    match backend {
        "databricks" => "DATABRICKS_TOKEN",
        "postgres" => "PGPASSWORD",
        "mysql" => "MYSQL_PASSWORD",
        "mssql" => "MSSQL_PASSWORD",
        "odbc" => "ODBC_PASSWORD",
        _ => "",
    }
}

/// Result of building a source URI from a structured form.
#[derive(Debug, Clone)]
pub struct BuiltSource {
    pub ggsql_uri: String,
    pub env_var: Option<String>,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    /// Placeholder names referenced by `ggsql_uri`.
    pub placeholders: Vec<String>,
}

/// Build a non-secret connection URI from the structured Add Source fields.
/// Structured backends reference their secret through `${ENV_VAR}` only.
pub fn build_source(form: &SourceForm) -> Result<BuiltSource, String> {
    let backend = form.backend.trim().to_ascii_lowercase();
    let fields = &form.fields;
    let env_var = form
        .env_var
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(validate_env_var)
        .transpose()?
        .or_else(|| {
            let default = default_env_var(&backend);
            (!default.is_empty()).then(|| default.to_string())
        });
    let catalog = (!field(&fields.catalog).is_empty()).then(|| field(&fields.catalog).to_string());
    let schema = (!field(&fields.schema).is_empty()).then(|| field(&fields.schema).to_string());
    let reader = match backend.as_str() {
        "sqlite" => {
            let file = field(&fields.file);
            if file.is_empty() {
                return Err("SQLite file path is required".to_string());
            }
            format!("sqlite://{file}")
        }
        "databricks" => {
            let secret = env_var
                .as_deref()
                .ok_or_else(|| "Databricks token env variable name is required".to_string())?;
            let host = field(&fields.host);
            if host.is_empty() {
                return Err("Databricks host is required".to_string());
            }
            let host = host
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_end_matches('/');
            let http_path = field(&fields.http_path);
            let path = if http_path.is_empty() {
                String::new()
            } else {
                format!("/{}", http_path.trim_start_matches('/'))
            };
            let mut uri = format!("databricks://token:${{{secret}}}@{host}{path}");
            let mut query = Vec::new();
            if let Some(catalog) = &catalog {
                query.push(format!("catalog={}", encode_component(catalog)));
            }
            if let Some(schema) = &schema {
                query.push(format!("schema={}", encode_component(schema)));
            }
            if !query.is_empty() {
                uri.push('?');
                uri.push_str(&query.join("&"));
            }
            uri
        }
        "postgres" | "postgresql" => {
            let secret = env_var
                .as_deref()
                .ok_or_else(|| "PostgreSQL password env variable name is required".to_string())?;
            let host = field(&fields.host);
            let database = field(&fields.database);
            if host.is_empty() || database.is_empty() {
                return Err("PostgreSQL host and database are required".to_string());
            }
            let user = field(&fields.user);
            let user_part = if user.is_empty() {
                format!(":${{{secret}}}")
            } else {
                format!("{}:${{{secret}}}", encode_component(user))
            };
            let port = field(&fields.port);
            let authority = if port.is_empty() {
                host.to_string()
            } else {
                format!("{host}:{port}")
            };
            let mut uri = format!(
                "postgres://{user_part}@{authority}/{}",
                encode_component(database)
            );
            if let Some(schema) = &schema {
                uri.push('?');
                uri.push_str(&format!("schema={}", encode_component(schema)));
            }
            uri
        }
        "mysql" | "mariadb" => {
            let secret = env_var
                .as_deref()
                .ok_or_else(|| "MySQL password env variable name is required".to_string())?;
            let host = field(&fields.host);
            let database = field(&fields.database);
            if host.is_empty() || database.is_empty() {
                return Err("MySQL host and database are required".to_string());
            }
            let user = field(&fields.user);
            let user_part = if user.is_empty() {
                format!(":${{{secret}}}")
            } else {
                format!("{}:${{{secret}}}", encode_component(user))
            };
            let port = field(&fields.port);
            let authority = if port.is_empty() {
                host.to_string()
            } else {
                format!("{host}:{port}")
            };
            format!(
                "mysql://{user_part}@{authority}/{}",
                encode_component(database)
            )
        }
        "mssql" | "sqlserver" => {
            let secret = env_var
                .as_deref()
                .ok_or_else(|| "SQL Server password env variable name is required".to_string())?;
            let host = field(&fields.host);
            let database = field(&fields.database);
            if host.is_empty() || database.is_empty() {
                return Err("SQL Server host and database are required".to_string());
            }
            let user = field(&fields.user);
            let user_part = if user.is_empty() {
                format!(":${{{secret}}}")
            } else {
                format!("{}:${{{secret}}}", encode_component(user))
            };
            let port = if field(&fields.port).is_empty() {
                "1433"
            } else {
                field(&fields.port)
            };
            format!(
                "mssql://{user_part}@{host}:{port}/{}",
                encode_component(database)
            )
        }
        "odbc" => {
            let dsn = field(&fields.dsn);
            if !dsn.is_empty() {
                format!("odbc://DSN={dsn}")
            } else {
                let secret = env_var.as_deref().unwrap_or("ODBC_PASSWORD");
                let driver = field(&fields.driver);
                let host = field(&fields.host);
                let database = field(&fields.database);
                if driver.is_empty() || host.is_empty() || database.is_empty() {
                    return Err("ODBC requires a DSN or driver, host and database".to_string());
                }
                let mut parts = vec![
                    format!("Driver={{{driver}}}"),
                    format!("Server={host}"),
                    format!("Database={database}"),
                ];
                if !field(&fields.user).is_empty() {
                    parts.push(format!("Uid={}", field(&fields.user)));
                }
                parts.push(format!("Pwd=${{{secret}}}"));
                format!("odbc://{}", parts.join(";"))
            }
        }
        "custom" => {
            let uri = field(&fields.uri);
            if uri.is_empty() {
                return Err("Custom connection URI is required".to_string());
            }
            // Never persist literal credentials typed into a custom URI; ask
            // for an editable ${ENV_VAR} placeholder instead.
            if let Some((_, rest)) = uri.split_once("://") {
                let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                let authority = &rest[..authority_end];
                if let Some((userinfo, _)) = authority.rsplit_once('@')
                    && let Some((_, password)) = userinfo.split_once(':')
                    && !password.is_empty()
                    && !password.contains("${")
                {
                    return Err(
                        "custom URI passwords/tokens must use an editable ${ENV_VAR} placeholder (for example token:${MY_TOKEN}@host)"
                            .to_string(),
                    );
                }
            }
            uri.to_string()
        }
        other => return Err(format!("unknown source backend {other:?}")),
    };
    let placeholders = env_placeholders(&reader);
    Ok(BuiltSource {
        ggsql_uri: reader,
        env_var,
        catalog,
        schema,
        placeholders,
    })
}

fn execute_probe(reader: &dyn Reader) -> Result<(), String> {
    reader
        .execute_sql("SELECT 1 AS ok")
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// Test a structured source form. The optional transient secret is only used
/// for this probe unless `remember` is set (callers storing it in session
/// memory must use the dedicated credentials endpoint instead).
pub fn test_source(
    form: &SourceForm,
    secret: Option<&str>,
    credentials: &BTreeMap<String, String>,
    root: &Path,
) -> Value {
    let built = match build_source(form) {
        Ok(built) => built,
        Err(message) => {
            return json!({ "ok": false, "message": message });
        }
    };
    let mut local_creds = credentials.clone();
    if let Some(secret) = secret.filter(|value| !value.is_empty())
        && let Some(name) = &built.env_var
    {
        local_creds.insert(name.clone(), secret.to_string());
    }
    let missing: Vec<String> = built
        .placeholders
        .iter()
        .filter(|name| !local_creds.contains_key(*name) && std::env::var(*name).is_err())
        .cloned()
        .collect();
    let display = safe_reader_display(&built.ggsql_uri);
    if !missing.is_empty() {
        return json!({
            "ok": false,
            "connection_required": true,
            "message": format!("missing credentials: {}", missing.join(", ")),
            "missing_credentials": missing,
            "ggsql_uri": display,
            "env_var": built.env_var,
            "placeholders": built.placeholders,
            "catalog": built.catalog,
            "schema": built.schema,
            "status": "connection_required",
        });
    }
    let resolved = resolve_reader_uri(&built.ggsql_uri, root);
    let probe = UriReader::open_with_env(&resolved, &local_creds)
        .map_err(|err| err.to_string())
        .and_then(|reader| execute_probe(&reader));
    match probe {
        Ok(()) => json!({
            "ok": true,
            "status": "reachable",
            "message": "Connection successful",
            "ggsql_uri": display,
            "env_var": built.env_var,
            "placeholders": built.placeholders,
            "catalog": built.catalog,
            "schema": built.schema,
        }),
        Err(error) => {
            let extra: Vec<String> = secret.map(str::to_string).into_iter().collect();
            let message = sanitize_error(&error, &built.ggsql_uri, &local_creds, &extra);
            json!({
                "ok": false,
                "status": "unreachable",
                "connection_required": true,
                "message": format!("Connection failed: {message}"),
                "ggsql_uri": display,
                "env_var": built.env_var,
                "placeholders": built.placeholders,
                "catalog": built.catalog,
                "schema": built.schema,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Schema discovery / snapshot fallback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ColumnSchema {
    pub name: String,
    pub data_type: String,
}

/// List tables/columns from a live reader. Failures degrade to an empty list
/// (autocomplete is best-effort and must not block editing).
pub fn live_schema(reader: &dyn Reader) -> Vec<TableSchema> {
    let catalogs = reader.list_catalogs().unwrap_or_default();
    let catalogs = if catalogs.is_empty() {
        vec![String::new()]
    } else {
        catalogs
    };
    let mut tables = Vec::new();
    let mut seen = BTreeSet::new();
    for catalog in catalogs {
        let schemas = reader.list_schemas(&catalog).unwrap_or_default();
        let schemas = if schemas.is_empty() {
            vec![String::new()]
        } else {
            schemas
        };
        for schema in schemas {
            let Ok(found) = reader.list_tables(&catalog, &schema) else {
                continue;
            };
            for table in found {
                let key = (catalog.clone(), schema.clone(), table.name.clone());
                if !seen.insert(key) {
                    continue;
                }
                let name = if schema.is_empty() {
                    table.name.clone()
                } else {
                    format!("{schema}.{}", table.name)
                };
                let columns = reader
                    .list_columns(&catalog, &schema, &table.name)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|column| ColumnSchema {
                        name: column.name,
                        data_type: column.data_type,
                    })
                    .collect();
                tables.push(TableSchema { name, columns });
                if tables.len() >= 500 {
                    return tables;
                }
            }
        }
    }
    tables.sort_by(|left, right| left.name.cmp(&right.name));
    tables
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

/// Load tables/columns from `.q2dash/schema/<source>.json` for autocomplete
/// when the live source is unavailable.
pub fn snapshot_schema(root: &Path, source_name: &str) -> Vec<TableSchema> {
    let path = root
        .join(".q2dash/schema")
        .join(format!("{}.json", sanitize_file_stem(source_name)));
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut tables = Vec::new();
    if let Some(items) = value.get("tables").and_then(Value::as_array) {
        for table in items {
            let Some(name) = table.get("name").and_then(Value::as_str) else {
                continue;
            };
            let schema = table.get("schema").and_then(Value::as_str).unwrap_or("");
            let full_name = if schema.is_empty() {
                name.to_string()
            } else {
                format!("{schema}.{name}")
            };
            let columns = table
                .get("columns")
                .and_then(Value::as_array)
                .map(|columns| {
                    columns
                        .iter()
                        .filter_map(|column| {
                            let name = column.get("name").and_then(Value::as_str)?;
                            let data_type = column
                                .get("data_type")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            Some(ColumnSchema {
                                name: name.to_string(),
                                data_type: data_type.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            tables.push(TableSchema {
                name: full_name,
                columns,
            });
        }
    }
    tables
}

/// Path to the project-local SQLite file used by CSV imports.
pub fn project_sqlite_path(root: &Path) -> PathBuf {
    root.join("data/source.sqlite")
}
