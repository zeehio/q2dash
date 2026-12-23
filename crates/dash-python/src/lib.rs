//! Direct Python bindings (PyO3) for q2dash sessions.
//!
//! Generated Shiny for Python apps import this extension module and call
//! `dash_create`, `dash_component`, `dash_event`, ... directly (no worker
//! subprocess or pipe protocol).

use pyo3::prelude::*;

#[pyfunction]
fn dash_create(dashboard_json: &str, init_sql: &str, credentials_json: &str) -> String {
    dash_bindings::create(dashboard_json, init_sql, credentials_json)
}

#[pyfunction]
fn dash_destroy(handle: u64) -> String {
    dash_bindings::destroy(handle)
}

#[pyfunction]
fn dash_metadata(handle: u64) -> String {
    dash_bindings::metadata(handle)
}

#[pyfunction]
fn dash_component(handle: u64, component_id: &str) -> String {
    dash_bindings::component(handle, component_id)
}

#[pyfunction]
fn dash_render(handle: u64) -> String {
    dash_bindings::render(handle)
}

#[pyfunction]
fn dash_event(handle: u64, event_json: &str) -> String {
    dash_bindings::event(handle, event_json)
}

#[pyfunction]
fn dash_choices(handle: u64, param: &str, query: &str) -> String {
    dash_bindings::choices(handle, param, query)
}

#[pyfunction]
fn dash_state(handle: u64) -> String {
    dash_bindings::state(handle)
}

/// Static inspection of a draft QMD: parsed dashboard view + diagnostics.
#[pyfunction]
fn qmd_inspect(source: &str, base_dir: &str) -> String {
    use dash_semantics::validate;
    use dash_studio::view::{dashboard_view, diagnostics_json, parse_error_diagnostics};
    let base = std::path::Path::new(base_dir);
    match dash_q2_adapter::parse_dashboard_with_base(source, base) {
        Ok(dashboard) => {
            let report = validate(&dashboard);
            let (diagnostics, lsp) = diagnostics_json(&report, &dashboard);
            serde_json::json!({
                "ok": true,
                "parse_ok": true,
                "valid": report.is_valid(),
                "dashboard": dashboard_view(&dashboard),
                "raw_dashboard": dashboard,
                "diagnostics": diagnostics,
                "lsp_diagnostics": lsp,
            })
            .to_string()
        }
        Err(err) => {
            let message = err.to_string();
            let diagnostics = parse_error_diagnostics(&message);
            serde_json::json!({
                "ok": false,
                "parse_ok": false,
                "valid": false,
                "parse_error": message,
                "dashboard": serde_json::Value::Null,
                "diagnostics": diagnostics,
                "lsp_diagnostics": [],
            })
            .to_string()
        }
    }
}

/// Apply one visual QMD studio operation (see `docs/studio.md`).
#[pyfunction]
fn qmd_apply_operation(source: &str, base_dir: &str, op_json: &str) -> String {
    let result = serde_json::from_str::<serde_json::Value>(op_json)
        .map_err(|err| format!("invalid operation JSON: {err}"))
        .and_then(|op| {
            dash_studio::qmd::apply_operation(source, std::path::Path::new(base_dir), &op)
        });
    match result {
        Ok(text) => serde_json::json!({ "ok": true, "text": text }).to_string(),
        Err(error) => serde_json::json!({ "ok": false, "error": error }).to_string(),
    }
}

/// Generate a Connect-ready Shiny for Python bundle that imports the
/// installed `q2dash` wheel instead of shipping a native `.so`.
#[pyfunction]
fn shiny_bundle_python(
    source: &str,
    base_dir: &str,
    app_dir: &str,
    init_sql: Option<&str>,
    requirements: Option<&str>,
) -> String {
    let base = std::path::Path::new(base_dir);
    let app_path = std::path::Path::new(app_dir);
    let result = dash_q2_adapter::parse_dashboard_with_base(source, base)
        .map_err(|err| format!("could not parse dashboard: {err}"))
        .and_then(|dashboard| {
            let requirements = requirements.unwrap_or("shiny\nq2dash\n");
            dash_shiny::generate_shiny_python_installed_app(
                &dashboard,
                init_sql,
                None,
                app_path,
                requirements,
            )
            .map_err(|err| err.to_string())
        });
    match result {
        Ok(path) => serde_json::json!({
            "ok": true,
            "app_dir": path.parent().map(|p| p.display().to_string()),
            "entrypoint": path.display().to_string(),
            "requirements": app_path.join("requirements.txt").display().to_string(),
        })
        .to_string(),
        Err(error) => serde_json::json!({ "ok": false, "error": error }).to_string(),
    }
}

/// Export one self-contained interactive HTML dashboard (embedded runtime +
/// embedded source tables) and return the JSON result object.
#[pyfunction]
#[pyo3(signature = (path, output=None, init_sql=None, source=None))]
fn export_dashboard(
    path: &str,
    output: Option<&str>,
    init_sql: Option<&str>,
    source: Option<&str>,
) -> String {
    let result = dash_mcp::standalone::export_dashboard(
        std::path::Path::new(path),
        output.map(std::path::Path::new),
        init_sql.map(std::path::Path::new),
        source,
    );
    match result {
        Ok(value) => value.to_string(),
        Err(error) => serde_json::json!({
            "ok": false,
            "status": "error",
            "error": error,
        })
        .to_string(),
    }
}

/// The bundled q2dash authoring Skill (for LLM system prompts / resources).
#[pyfunction]
fn skill_text() -> &'static str {
    include_str!("../../../skills/q2dash-dashboard/SKILL.md")
}

/// Package version advertised by the wheel.
#[pyfunction]
fn package_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[pymodule]
fn dash_python(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(qmd_inspect, m)?)?;
    m.add_function(wrap_pyfunction!(qmd_apply_operation, m)?)?;
    m.add_function(wrap_pyfunction!(shiny_bundle_python, m)?)?;
    m.add_function(wrap_pyfunction!(export_dashboard, m)?)?;
    m.add_function(wrap_pyfunction!(skill_text, m)?)?;
    m.add_function(wrap_pyfunction!(package_version, m)?)?;
    m.add_function(wrap_pyfunction!(dash_create, m)?)?;
    m.add_function(wrap_pyfunction!(dash_destroy, m)?)?;
    m.add_function(wrap_pyfunction!(dash_metadata, m)?)?;
    m.add_function(wrap_pyfunction!(dash_component, m)?)?;
    m.add_function(wrap_pyfunction!(dash_render, m)?)?;
    m.add_function(wrap_pyfunction!(dash_event, m)?)?;
    m.add_function(wrap_pyfunction!(dash_choices, m)?)?;
    m.add_function(wrap_pyfunction!(dash_state, m)?)?;
    Ok(())
}
