"""q2dash Python bindings.

The `q2dash.dash_python` extension module exposes q2dash's native session
engine (used by generated Shiny for Python apps) plus draft inspection, QMD
operations and bundle generation helpers used by hosted authoring apps.
"""

import json as _json
import os as _os

from .dash_python import (
    dash_choices,
    dash_component,
    dash_create,
    dash_destroy,
    dash_event,
    dash_metadata,
    dash_render,
    dash_state,
    export_dashboard as _export_dashboard_native,
    package_version,
    qmd_apply_operation,
    qmd_inspect,
    shiny_bundle_python,
    skill_text,
)


def export_dashboard(
    path,
    output=None,
    init_sql=None,
    source=None,
    credentials=None,
    tables=None,
    max_rows=None,
):
    """Export one self-contained interactive HTML dashboard.

    Args:
        path: Dashboard `.qmd` path.
        output: Optional output HTML path (defaults next to the QMD).
        init_sql: Optional SQL file executed before validation/export.
        source: Optional source name from frontmatter.
        credentials: Optional mapping of environment/URI placeholder values,
            e.g. ``{"DATABRICKS_TOKEN": "..."}`` (never written to output).
        tables: Optional list of table names to embed (``catalog.schema.table``,
            ``schema.table``, or bare names). Empty list embeds no tables.
        max_rows: Optional per-table row cap for bounded previews.

    Returns:
        JSON string with ``ok``/``status``/``output``/``tables``/``warnings``.
    """
    return _export_dashboard_native(
        _os.fspath(path),
        _os.fspath(output) if output is not None else None,
        _os.fspath(init_sql) if init_sql is not None else None,
        source,
        _json.dumps(credentials) if credentials is not None else None,
        _json.dumps(tables) if tables is not None else None,
        max_rows,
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
