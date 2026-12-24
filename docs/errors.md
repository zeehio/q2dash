# q2dash error codes

Diagnostics use q2-compatible structured messages (`quarto-error-reporting`)
with source spans from the QMD parser. q2dash codes are registered in the
`DashCatalog` catalog provider alongside Quarto's `Q-*` catalog, so LSP
diagnostics carry a `codeDescription.href` pointing at the anchors below.

| Code | Meaning |
| --- | --- |
| `unknown_param` | A template, selection reset or model references an undeclared parameter. |
| `unknown_model` | A template references a model that is not declared. |
| `unknown_dimension` | A metric, selection or component references an undeclared semantic dimension. |
| `unknown_metric` | A KPI card or template references an undeclared metric. |
| `unknown_selection` | A model's `filter_by` names an undeclared selection. |
| `template_error` | A `{{kind.name}}` template expression is malformed. |
| `selection_in_template` | Selections must be consumed with `filter_by`, not inserted directly in SQL. |
| `model_cycle` | Models reference each other cyclically. |
| `model_empty_sql` | A model has no SQL. |
| `component_id_duplicate` | Two components share an explicit id. |
| `component_empty_query` | A ggsql block has an empty query. |
| `plot_missing_visualise` | A plot block is missing `VISUALISE`/`VISUALIZE`. |
| `table_missing_tabulate` | A table block is missing `TABULATE`. |
| `metric_card_missing_metric` | A KPI card does not name a metric. |
| `metric_empty_expr` | A metric has an empty expression. |
| `metric_missing_model` | A metric does not declare a `model`. |
| `param_missing_choices` | A select parameter has neither `from` nor `choices`. |
| `param_slider_range` | A slider's `min` is greater than its `max`. |
| `param_search_missing_query` | A `search_select` query does not use `{{search.q}}`. |
| `unknown_search_placeholder` | A `search_select` query uses an unknown `{{search.*}}` placeholder. |
| `search_ref_outside_search_select` | `{{search.*}}` is used outside a `search_select` `from` query. |
| `hover_cannot_filter` | A hover selection uses `self: filter` (hover is transient). |
| `selection_missing_source` / `selection_unknown_source` | A selection has no source component or names a missing one. |
| `selection_empty_dimensions` / `selection_unused` | A selection declares no dimensions / is not consumed by any model. |
| `source_empty_ggsql_uri` | A source has an empty ggsql URI. |
| `dimension_empty_from` | A semantic dimension has no expression. |
| `model_schema_error` / `metric_schema_error` | SQL does not validate against the live schema. |
| `param_choices_schema_error` | A parameter choice query does not validate. |
| `selection_dimension_schema_error` | A selection dimension does not resolve against its filtered model. |
| `component_ggsql_error` / `component_sql_schema_error` | A component ggsql/SQL query is invalid against the schema. |
| `component_ggsql_warning` | A component ggsql query produced a validation warning. |
| `grid_placement_missing` | A grid-mode chart has no `col`/`row`/`w`/`h` attributes. |
| `grid_placement_invalid` | A placement attribute is incomplete, non-numeric, zero or outside the 12-column grid. |
| `grid_overlap` | Two grid items overlap on the same tab. |
| `grid_unsupported_node` | A node that cannot be a grid item (e.g. an input or loose text) appears on the grid. |
| `tab_invalid` | `.tabs`/`.tab` misuse: not in grid mode, multiple `.tabs`, missing/duplicate tab ids, non-tab children or content mixed outside `.tabs`. |

The LSP server additionally reports document-level parsing failures at the
start of the file with `qmd_parse_error` (QMD/pampa parse failure),
`frontmatter_error` (frontmatter does not deserialize into dashboard fields),
`yaml_error` (invalid YAML in a referenced declaration file), `io_error`
(unreadable path or `--init-sql` file) and `declaration_error` (invalid
multi-file declaration). These come from `dash-q2-adapter` and are documented
in [lsp.md](lsp.md#protocol-behaviour).
