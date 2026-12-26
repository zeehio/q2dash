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
| `gauge_missing_metric` / `gauge_unknown_metric` | A gauge does not name a metric or names an undeclared one. |
| `gauge_invalid_range` / `gauge_invalid_target` | Gauge `min`/`max` are missing, non-numeric or `min >= max`; `target` is not a finite number. |
| `gauge_invalid_threshold` | A gauge threshold is not `{to, color}` or uses a colour outside `ok`, `warning`, `danger`, `accent`, `neutral`. |
| `funnel_no_stages` / `funnel_unknown_metric` | A funnel has no stages or a stage names an undeclared metric. |
| `funnel_invalid_selection_dimension` | `selection_dimension` is empty or collides with the funnel selection dimensions. |
| `pivot_missing_model` / `pivot_unknown_model` | A pivot does not name a model or names an undeclared one. |
| `pivot_no_rows` / `pivot_no_columns` / `pivot_no_values` | A pivot lacks row dimensions, its single column dimension or value definitions. |
| `pivot_invalid_value` / `pivot_invalid_aggregation` | A pivot value is malformed, uses an unsupported aggregation or an invalid `concat` option. |
| `pivot_invalid_format` | A pivot value format is not a known preset or number pattern. |
| `pivot_invalid_totals` / `pivot_invalid_subtotals` / `pivot_invalid_page_size` | Invalid `totals` enum, `subtotals: true` without at least two row dimensions, or `page_size` outside 1–500. |
| `image_missing_src` / `image_missing_alt` / `image_invalid_src` / `image_invalid_fit` | Image source/alt/fit missing or invalid, or the source uses a forbidden scheme (`data:`, `file:`, `javascript:`). |
| `image_missing_file` | A local image path does not exist relative to the QMD. |
| `image_too_large` (warning) | A local image exceeds 5 MB or the total embedded image size exceeds 20 MB. |
| `image_areas_conflict` / `image_unknown_areas_model` | An image declares both `areas` and `areas_model`, or `areas_model` names an undeclared model. |
| `image_invalid_area` / `image_invalid_area_shape` / `image_invalid_area_values` / `image_invalid_area_action` | A static area lacks required geometry/label/selection values, has an unsupported shape, or combines `selection` and `action` or uses invalid values/action. |
| `image_areas_model_poly` / `image_areas_model_unsupported` | `areas_model` uses `area_shape: poly`, has no single image selection, or pairs with unsupported area features. |
| `image_area_selection_mismatch` | Area selection values/dimensions do not match the declared frontmatter selection for the image. |
| `image_areas_model_self_filter` | The areas model is filtered by a selection emitted by the same image. |
| `image_too_many_areas` | A static or SQL-driven image defines more than 500 active areas. |
| `button_missing_label` / `button_invalid_style` / `button_missing_action` / `button_invalid_action` | Button label/style/action missing or invalid. |
| `button_unknown_param` / `button_unknown_tab` / `button_invalid_url` | Actions reference an undeclared parameter or tab, or an `open_url` URL outside `https://`, `http://`, `mailto:`. |
| `button_invalid_param_mode` / `button_invalid_param_value` | `set_param` uses `add`/`remove`/`toggle` on a non-`multi_select` parameter or a value incompatible with the parameter type/choices. |
| `selection_unsupported_gesture` | A selection gesture is invalid for its source component (for example `row_click`/`column_click` misuse on a pivot or funnel/image gesture other than `click`). |
| `selection_dimension_mismatch` | A pivot/area selection lists dimensions that are not available for the clicked target or do not match the component declaration. |
| `export_invalid_config` | The frontmatter `export:` mapping has an unknown key. |
| `export_invalid_format` | `export.formats` names a value other than `svg`, `pdf`, `png`, `csv` or `xlsx`. |
| `export_invalid_max_rows` | `export.max_rows` is not a positive integer. |
| `export_invalid_component_option` | A component's `export` option is neither `true` nor `false`. |

The LSP server additionally reports document-level parsing failures at the
start of the file with `qmd_parse_error` (QMD/pampa parse failure),
`frontmatter_error` (frontmatter does not deserialize into dashboard fields),
`yaml_error` (invalid YAML in a referenced declaration file), `io_error`
(unreadable path or `--init-sql` file) and `declaration_error` (invalid
multi-file declaration). These come from `dash-q2-adapter` and are documented
in [lsp.md](lsp.md#protocol-behaviour).
