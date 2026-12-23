"""q2dash Python bindings.

The `q2dash.dash_python` extension module exposes q2dash's native session
engine (used by generated Shiny for Python apps) plus draft inspection, QMD
operations and bundle generation helpers used by hosted authoring apps.
"""

from .dash_python import (
    dash_choices,
    dash_component,
    dash_create,
    dash_destroy,
    dash_event,
    dash_metadata,
    dash_render,
    dash_state,
    export_dashboard,
    package_version,
    qmd_apply_operation,
    qmd_inspect,
    shiny_bundle_python,
    skill_text,
)

__all__ = [
    "dash_choices",
    "dash_component",
    "dash_create",
    "dash_destroy",
    "dash_event",
    "dash_metadata",
    "dash_render",
    "dash_state",
    "export_dashboard",
    "package_version",
    "qmd_apply_operation",
    "qmd_inspect",
    "shiny_bundle_python",
    "skill_text",
]
