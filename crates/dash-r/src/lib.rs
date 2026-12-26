//! Direct R bindings (extendr) for q2dash sessions.
//!
//! The generated Shiny for R app loads this shared library with `dyn.load()`
//! and calls the registered `.Call` wrappers (`wrap__dash_*`) directly instead
//! of spawning a worker subprocess and exchanging JSON lines over pipes.

use extendr_api::prelude::*;

fn handle_id(handle: f64) -> u64 {
    handle.max(0.0).round() as u64
}

#[extendr]
fn dash_create(
    dashboard_json: &str,
    init_sql: &str,
    credentials_json: &str,
    base_dir: &str,
) -> String {
    dash_bindings::create_with_base_dir(
        dashboard_json,
        init_sql,
        credentials_json,
        (!base_dir.trim().is_empty()).then_some(base_dir),
    )
}

#[extendr]
fn dash_destroy(handle: f64) -> String {
    dash_bindings::destroy(handle_id(handle))
}

#[extendr]
fn dash_metadata(handle: f64) -> String {
    dash_bindings::metadata(handle_id(handle))
}

#[extendr]
fn dash_component(handle: f64, component_id: &str) -> String {
    dash_bindings::component(handle_id(handle), component_id)
}

#[extendr]
fn dash_render(handle: f64) -> String {
    dash_bindings::render(handle_id(handle))
}

#[extendr]
fn dash_event(handle: f64, event_json: &str) -> String {
    dash_bindings::event(handle_id(handle), event_json)
}

#[extendr]
fn dash_choices(handle: f64, param: &str, query: &str) -> String {
    dash_bindings::choices(handle_id(handle), param, query)
}

#[extendr]
fn dash_state(handle: f64) -> String {
    dash_bindings::state(handle_id(handle))
}

#[extendr]
fn dash_export(handle: f64, component_id: &str, format: &str) -> String {
    dash_bindings::export_component(handle_id(handle), component_id, format)
}

extendr_module! {
    mod dash_r;
    fn dash_create;
    fn dash_destroy;
    fn dash_metadata;
    fn dash_component;
    fn dash_render;
    fn dash_event;
    fn dash_choices;
    fn dash_state;
    fn dash_export;
}
