//! Direct Python bindings (PyO3) for q2-dash sessions.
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

#[pymodule]
fn dash_python(m: &Bound<'_, PyModule>) -> PyResult<()> {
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
