const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => Array.from(root.querySelectorAll(selector));

const state = {
  root: "",
  dashboards: [],
  active: null,
  text: "",
  savedText: "",
  view: null,
  schema: [],
  diagnostics: [],
  lspDiagnostics: [],
  requiredCredentials: [],
  credentialStatus: [],
  missingCredentials: [],
  renderStatus: "",
  connectionRequired: false,
  selectedPath: null,
  activeTab: null,
  renderSeq: 0,
  undo: [],
  redo: [],
  lastEditorRecord: 0,
  lastRenderToken: 0,
  renderTimer: null,
  entitySave: null,
  csvUpload: null,
  csvPreview: null,
  dropResult: null,
  justDragged: false,
};

const canvasFrame = $("#canvas-frame");
const sourceEditor = $("#source-editor");
const sourcePanel = $("#source-panel");

function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function clamp(value, min, max) {
  return Math.min(max, Math.max(min, value));
}

async function api(path, options = {}) {
  const init = { method: options.method || "GET", headers: { ...(options.headers || {}) } };
  if (options.body !== undefined) {
    init.headers["Content-Type"] = "application/json";
    init.body = typeof options.body === "string" ? options.body : JSON.stringify(options.body);
  }
  const response = await fetch(path, init);
  let body = {};
  try {
    body = await response.json();
  } catch {
    body = { ok: false, error: `HTTP ${response.status}` };
  }
  return { status: response.status, ok: response.ok, body };
}

let toastTimer = 0;
function toast(message, kind = "") {
  const element = $("#toast");
  element.textContent = message;
  element.className = "toast" + (kind ? " " + kind : "");
  element.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    element.hidden = true;
  }, 4200);
}

function showDialog(dialog) {
  if (!dialog) return;
  if (typeof dialog.showModal === "function") {
    try {
      dialog.showModal();
      return;
    } catch {
      // fall through to the open attribute fallback
    }
  }
  dialog.setAttribute("open", "");
}

function closeDialog(dialog) {
  if (!dialog) return;
  if (typeof dialog.close === "function") {
    try {
      dialog.close();
      return;
    } catch {
      // fall through
    }
  }
  dialog.removeAttribute("open");
}

function isDirty() {
  return state.text !== state.savedText;
}

function findViewItem(path) {
  if (!state.view || !path) return null;
  for (const tab of state.view.tabs || []) {
    for (const item of tab.items || []) {
      if (item.path === path) return item;
    }
  }
  return null;
}

function tabForItem(path) {
  if (!state.view || !path) return null;
  for (const tab of state.view.tabs || []) {
    if ((tab.items || []).some((item) => item.path === path)) return tab;
  }
  return null;
}

// ---------------------------------------------------------------------------
// History, text updates and rendering
// ---------------------------------------------------------------------------

function updateDirty() {
  $("#dirty-indicator").hidden = !isDirty();
  updateHistoryButtons();
}

function updateHistoryButtons() {
  $("#btn-undo").disabled = state.undo.length === 0;
  $("#btn-redo").disabled = state.redo.length === 0;
}

function pushUndo() {
  state.undo.push(state.text);
  if (state.undo.length > 120) state.undo.shift();
  state.redo = [];
  updateHistoryButtons();
}

function afterHistoryChange() {
  sourceEditor.value = state.text;
  state.lastEditorRecord = 0;
  updateDirty();
  updateTopbar();
  scheduleRender(120);
}

function undo() {
  if (!state.undo.length) return;
  state.redo.push(state.text);
  state.text = state.undo.pop();
  afterHistoryChange();
}

function redo() {
  if (!state.redo.length) return;
  state.undo.push(state.text);
  state.text = state.redo.pop();
  afterHistoryChange();
}

function setStatus(text, kind = "") {
  const element = $("#canvas-status");
  element.textContent = text;
  element.className = "status" + (kind ? " " + kind : "");
}

function scheduleRender(delay = 350) {
  clearTimeout(state.renderTimer);
  if (!state.active && !state.view) {
    setStatus("No dashboard open", "");
  } else {
    setStatus("Rendering…", "");
  }
  state.renderTimer = setTimeout(() => {
    void renderDraft();
  }, delay);
}

async function renderDraft() {
  const token = ++state.lastRenderToken;
  const text = state.text;
  if (!state.active) {
    applyRenderResponse({
      parse_ok: false,
      valid: false,
      status: "empty",
      connection_required: false,
      diagnostics: [],
      lsp_diagnostics: [],
      dashboard: null,
      schema: [],
      credentials: [],
      required_credentials: [],
      render_seq: ++state.renderSeq,
    });
    return;
  }
  try {
    const response = await fetch("/api/render", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ text }),
    });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const body = await response.json();
    if (token !== state.lastRenderToken) return;
    if (state.text !== text) {
      scheduleRender(80);
      return;
    }
    applyRenderResponse(body);
  } catch (error) {
    if (token !== state.lastRenderToken) return;
    setStatus("Render failed", "error");
    const message = error && error.message ? error.message : String(error);
    state.diagnostics = [
      {
        code: "render_request_failed",
        severity: "error",
        message,
        path: "",
        line: 0,
        character: 0,
      },
    ];
    renderDiagnostics();
  }
}

function applyRenderResponse(data) {
  state.view = data.dashboard || null;
  state.schema = data.schema || [];
  state.diagnostics = data.diagnostics || [];
  state.lspDiagnostics = data.lsp_diagnostics || [];
  state.requiredCredentials = data.required_credentials || [];
  state.credentialStatus = data.credentials || [];
  state.missingCredentials = data.missing_credentials || [];
  state.renderStatus = data.status || "";
  state.connectionRequired = Boolean(data.connection_required);
  state.renderSeq = data.render_seq || Date.now();
  if (state.selectedPath && !findViewItem(state.selectedPath)) {
    state.selectedPath = null;
  }
  const status = state.renderStatus;
  if (status === "ok") setStatus("Live canvas", "ok");
  else if (status === "connection_required" || status === "unreachable") setStatus("Connection required", "warn");
  else if (status === "invalid" || status === "parse_error") setStatus("Diagnostics need attention", "error");
  else if (status === "empty") setStatus("No dashboard open", "");
  else setStatus(status || "Ready", "");

  canvasFrame.src = "/api/canvas?r=" + encodeURIComponent(state.renderSeq);
  renderAllPanels();
}

async function applyOp(op) {
  try {
    const response = await api("/api/op", { method: "POST", body: { text: state.text, op } });
    if (!response.body.ok) throw new Error(response.body.error || "Operation failed");
    const newText = response.body.text;
    if (typeof newText !== "string") throw new Error("Operation returned no text");
    if (newText !== state.text) {
      pushUndo();
      state.text = newText;
      sourceEditor.value = newText;
      state.lastEditorRecord = 0;
      updateDirty();
      updateTopbar();
      scheduleRender(260);
    }
    return newText;
  } catch (error) {
    toast(error.message || String(error), "error");
    return null;
  }
}

// ---------------------------------------------------------------------------
// Project state / top bar / save / open / new
// ---------------------------------------------------------------------------

function updateTopbar() {
  const picker = $("#dashboard-picker");
  picker.innerHTML = "";
  if (!state.dashboards.length) {
    const option = document.createElement("option");
    option.value = "";
    option.textContent = "No dashboards yet";
    picker.appendChild(option);
  } else {
    for (const entry of state.dashboards) {
      const option = document.createElement("option");
      option.value = entry.path;
      const liveTitle =
        state.active && entry.path === state.active.path && state.view && state.view.title
          ? state.view.title
          : entry.title;
      option.textContent = liveTitle ? `${liveTitle} (${entry.path})` : entry.path;
      picker.appendChild(option);
    }
  }
  picker.value = state.active ? state.active.path : "";
  const titleInput = $("#dash-title");
  if (document.activeElement !== titleInput) {
    titleInput.value = (state.view && state.view.title) || (state.active && state.active.title) || "";
  }
  $("#dirty-indicator").hidden = !isDirty();
  updateHistoryButtons();
}

function renderAllPanels() {
  updateTopbar();
  renderTabsPanel();
  renderInputsPanel();
  renderModelsPanel();
  renderMetricsPanel();
  renderSelectionsPanel();
  renderSourcePanel();
  renderInspector();
  renderDiagnostics();
}

function loadProjectState(payload) {
  state.root = payload.root || state.root;
  state.dashboards = payload.dashboards || [];
  state.active = payload.active || null;
  state.text = payload.text || "";
  state.savedText = state.text;
  state.view = null;
  state.schema = [];
  state.diagnostics = [];
  state.requiredCredentials = (payload.credentials || []).map((item) => item.name);
  state.credentialStatus = payload.credentials || [];
  state.missingCredentials = [];
  state.selectedPath = null;
  state.activeTab = null;
  state.undo = [];
  state.redo = [];
  state.lastEditorRecord = 0;
  sourceEditor.value = state.text;
  updateDirty();
  updateTopbar();
  renderAllPanels();
  scheduleRender(0);
}

async function refreshProjectState() {
  const response = await api("/api/state");
  if (!response.body.ok) throw new Error(response.body.error || "Could not load project");
  loadProjectState(response.body);
}

async function openDashboard(path) {
  if (!path) return;
  if (state.active && path === state.active.path) {
    updateTopbar();
    return;
  }
  if (isDirty() && !window.confirm("Discard unsaved changes and open another dashboard?")) {
    updateTopbar();
    return;
  }
  const response = await api("/api/open", { method: "POST", body: { path } });
  if (!response.body.ok) {
    toast(response.body.error || "Could not open dashboard", "error");
    updateTopbar();
    return;
  }
  loadProjectState(response.body);
}

async function saveDashboard(path = null, overwrite = false) {
  const targetPath = path || (state.active && state.active.path) || null;
  if (!targetPath) {
    openSaveAsDialog();
    return false;
  }
  const textToSave = state.text;
  const response = await api("/api/save", {
    method: "POST",
    body: { text: textToSave, path: targetPath, overwrite },
  });
  if (response.body.exists) {
    if (window.confirm(`${response.body.path} already exists. Overwrite it?`)) {
      return saveDashboard(response.body.path, true);
    }
    return false;
  }
  if (!response.body.ok) {
    toast(response.body.error || "Save failed", "error");
    return false;
  }
  state.dashboards = response.body.dashboards || state.dashboards;
  state.active = response.body.active || state.active;
  if (state.text === textToSave) {
    state.savedText = textToSave;
  }
  updateDirty();
  updateTopbar();
  toast(`Saved ${response.body.path}`, "ok");
  return true;
}

function openNewDialog() {
  if (isDirty() && !window.confirm("Discard unsaved changes and create a new dashboard?")) return;
  $("#new-name").value = "";
  showDialog($("#new-dialog"));
  setTimeout(() => $("#new-name").focus(), 20);
}

function openSaveAsDialog() {
  const current = state.active ? state.active.path : "";
  $("#saveas-name").value = current;
  showDialog($("#saveas-dialog"));
  setTimeout(() => {
    const input = $("#saveas-name");
    input.focus();
    const dot = current.lastIndexOf(".");
    if (dot > 0) input.setSelectionRange(0, dot);
  }, 20);
}

// ---------------------------------------------------------------------------
// Sidebar panels: tabs, inputs, models, metrics, interactions, source
// ---------------------------------------------------------------------------

function renderTabsPanel() {
  const host = $("#tabs-list");
  host.innerHTML = "";
  if (!state.view) {
    host.innerHTML = '<div class="list-empty">No dashboard open.</div>';
    return;
  }
  const tabs = state.view.tabs || [];
  if (!tabs.length) {
    host.innerHTML = '<div class="list-empty">No tabs.</div>';
    return;
  }
  for (const tab of tabs) {
    const row = document.createElement("div");
    row.className = "list-row tab-row";
    row.dataset.tabId = tab.id;
    const main = document.createElement("div");
    main.className = "row-main";
    if (tab.implicit) {
      main.innerHTML = `<span class="link-button">${escapeHtml(tab.title)}</span> <span class="type-badge">implicit</span>`;
    } else {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "link-button";
      button.textContent = tab.title;
      button.title = "Show this tab";
      button.addEventListener("click", () => focusTab(tab.id));
      main.appendChild(button);
      const badge = document.createElement("span");
      badge.className = "type-badge";
      badge.textContent = tab.id;
      badge.style.marginLeft = "5px";
      main.appendChild(badge);
    }
    row.appendChild(main);
    const actions = document.createElement("span");
    actions.className = "row-actions";
    if (!tab.implicit) {
      const rename = rowButton("✎", "Rename tab", () => renameTab(tab));
      actions.appendChild(rename);
      const up = rowButton("↑", "Move tab up", () => applyOp({ op: "reorder_tab", id: tab.id, direction: "up" }));
      up.disabled = tabs.indexOf(tab) === 0;
      actions.appendChild(up);
      const down = rowButton("↓", "Move tab down", () => applyOp({ op: "reorder_tab", id: tab.id, direction: "down" }));
      down.disabled = tabs.indexOf(tab) === tabs.length - 1;
      actions.appendChild(down);
      const remove = rowButton("×", "Delete tab", () => deleteTab(tab), true);
      remove.disabled = tabs.length <= 1;
      actions.appendChild(remove);
    } else {
      const rename = rowButton("✎", "Rename tab (converts to an explicit tab)", () => renameTab(tab));
      actions.appendChild(rename);
    }
    row.appendChild(actions);
    host.appendChild(row);
  }
}

function rowButton(label, title, handler, danger = false) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "row-button" + (danger ? " danger" : "");
  button.textContent = label;
  button.title = title;
  button.setAttribute("aria-label", title);
  button.addEventListener("click", (event) => {
    event.preventDefault();
    event.stopPropagation();
    void handler();
  });
  return button;
}

function focusTab(id) {
  const doc = canvasFrame.contentDocument;
  const buttons = doc ? Array.from(doc.querySelectorAll("[data-dash-tab-target]")) : [];
  const button = buttons.find((candidate) => candidate.getAttribute("data-dash-tab-target") === id);
  if (button) button.click();
  else state.activeTab = id;
}

function renameTab(tab) {
  const title = window.prompt("Tab title:", tab.title || "");
  if (title === null || !title.trim()) return;
  void applyOp({ op: "rename_tab", id: tab.id, title: title.trim() });
}

function deleteTab(tab) {
  if (!window.confirm(`Delete tab "${tab.title}"?`)) return;
  void applyOp({ op: "delete_tab", id: tab.id });
}

function renderInputsPanel() {
  const host = $("#inputs-list");
  host.innerHTML = "";
  const inputs = (state.view && state.view.inputs) || [];
  if (!inputs.length) {
    host.innerHTML = '<div class="list-empty">No inputs. Use “+ Input” to add a filter.</div>';
    return;
  }
  for (const entry of inputs) {
    const param = entry.param || {};
    const row = document.createElement("div");
    row.className = "list-row";
    const main = document.createElement("div");
    main.className = "row-main";
    main.innerHTML = `<span class="link-button" style="cursor:default">${escapeHtml(entry.name)}</span> <span class="type-badge">${escapeHtml(param.type || "input")}</span><span class="row-sub">${escapeHtml(param.label || "")}</span>`;
    row.appendChild(main);
    const actions = document.createElement("span");
    actions.className = "row-actions";
    actions.appendChild(rowButton("✎", "Edit input", () => openParamDialog(entry.name, param)));
    actions.appendChild(rowButton("×", "Delete input", () => deleteParam(entry.name), true));
    row.appendChild(actions);
    host.appendChild(row);
  }
}

function renderResourceList(hostSelector, entries, options) {
  const host = $(hostSelector);
  host.innerHTML = "";
  const keys = Object.keys(entries || {});
  if (!keys.length) {
    host.innerHTML = `<div class="list-empty">${escapeHtml(options.empty)}</div>`;
    return;
  }
  for (const name of keys) {
    const value = entries[name] || {};
    const row = document.createElement("div");
    row.className = "list-row";
    const main = document.createElement("div");
    main.className = "row-main";
    main.innerHTML = `<span class="link-button" style="cursor:default">${escapeHtml(name)}</span><span class="row-sub">${escapeHtml(options.summary(name, value))}</span>`;
    row.appendChild(main);
    const actions = document.createElement("span");
    actions.className = "row-actions";
    actions.appendChild(rowButton("✎", `Edit ${options.label}`, () => options.edit(name, value)));
    actions.appendChild(rowButton("×", `Delete ${options.label}`, () => options.remove(name), true));
    row.appendChild(actions);
    host.appendChild(row);
  }
}

function renderModelsPanel() {
  renderResourceList("#models-list", state.view && state.view.models, {
    empty: "No models. Add SQL models for charts and metrics.",
    label: "model",
    summary: (_, model) => model.sql || "",
    edit: (name, model) => openModelDialog(name, model),
    remove: async (name) => {
      if (window.confirm(`Delete model "${name}"?`)) await applyOp({ op: "delete_model", name });
    },
  });
}

function renderMetricsPanel() {
  renderResourceList("#metrics-list", state.view && state.view.metrics, {
    empty: "No metrics. Add a metric for KPI cards.",
    label: "metric",
    summary: (_, metric) => `${metric.expr || ""}${metric.format ? " · " + metric.format : ""}`,
    edit: (name, metric) => openMetricDialog(name, metric),
    remove: async (name) => {
      if (window.confirm(`Delete metric "${name}"?`)) await applyOp({ op: "delete_metric", name });
    },
  });
}

function renderSelectionsPanel() {
  renderResourceList("#selections-list", state.view && state.view.selections, {
    empty: "No interactions. Add selections to cross-filter charts.",
    label: "interaction",
    summary: (_, selection) => `${selection.from || "?"} → ${(selection.dimensions || []).join(", ")} · ${selection.on || "click"} · self ${selection.self || "keep"}`,
    edit: (name, selection) => openSelectionDialog(name, selection),
    remove: async (name) => {
      if (window.confirm(`Delete interaction "${name}"?`)) await applyOp({ op: "delete_selection", name });
    },
  });
}

function renderSourcePanel() {
  const host = $("#source-summary");
  const credentialHost = $("#credential-summary");
  const credentialsButton = $("#btn-credentials");
  host.innerHTML = "";
  credentialHost.innerHTML = "";
  const source = state.view && state.view.source;
  if (!source) {
    host.innerHTML = '<div class="hint">No source connected. Add a source or import a CSV to bind data.</div>';
  } else {
    const parts = [];
    parts.push(`<div><span class="source-name">${escapeHtml(source.name)}</span>${source.catalog ? ` <span class="type-badge">catalog ${escapeHtml(source.catalog)}</span>` : ""}${source.schema ? ` <span class="type-badge">schema ${escapeHtml(source.schema)}</span>` : ""}</div>`);
    parts.push(`<div class="source-reader">${escapeHtml(source.ggsql_uri || "")}</div>`);
    host.innerHTML = parts.join("");
  }
  const statuses = state.credentialStatus || [];
  if (statuses.length) {
    for (const item of statuses) {
      const dotClass = item.session ? "session" : item.env ? "env" : "missing";
      const label = item.session ? "session" : item.env ? "environment" : "missing";
      const row = document.createElement("div");
      row.className = "credential-row";
      row.innerHTML = `<span class="credential-dot ${dotClass}"></span><code>${escapeHtml(item.name)}</code><span class="hint" style="margin:0">${label}</span>`;
      credentialHost.appendChild(row);
    }
  }
  const hasCredentials = state.requiredCredentials.length > 0;
  credentialsButton.hidden = !hasCredentials;
  if (hasCredentials) {
    credentialsButton.textContent = state.missingCredentials.length ? "Enter credentials" : "Session credentials";
  }
}

// ---------------------------------------------------------------------------
// Entity dialogs (params, models, metrics, interactions)
// ---------------------------------------------------------------------------

function fieldHtml(label, name, value = "", options = {}) {
  const type = options.type || "text";
  const attrs = [
    `name="${escapeHtml(name)}"`,
    options.required ? "required" : "",
    options.disabled ? "disabled" : "",
    options.placeholder ? `placeholder="${escapeHtml(options.placeholder)}"` : "",
    options.min !== undefined ? `min="${options.min}"` : "",
  ]
    .filter(Boolean)
    .join(" ");
  if (type === "textarea") {
    const rows = options.rows || 5;
    return `<label class="field"><span>${escapeHtml(label)}</span><textarea name="${escapeHtml(name)}" rows="${rows}" ${attrs}>${escapeHtml(value)}</textarea></label>`;
  }
  if (type === "select") {
    const choices = (options.choices || [])
      .map((choice) => {
        const valueAttr = typeof choice === "object" ? choice.value : choice;
        const text = typeof choice === "object" ? choice.label : choice;
        return `<option value="${escapeHtml(valueAttr)}" ${String(valueAttr) === String(value) ? "selected" : ""}>${escapeHtml(text)}</option>`;
      })
      .join("");
    return `<label class="field"><span>${escapeHtml(label)}</span><select name="${escapeHtml(name)}" ${attrs}>${choices}</select></label>`;
  }
  return `<label class="field"><span>${escapeHtml(label)}</span><input type="${escapeHtml(type)}" value="${escapeHtml(value)}" ${attrs} autocomplete="off"></label>`;
}

function openEntityDialog(title, html, onSave) {
  $("#entity-dialog-title").textContent = title;
  $("#entity-fields").innerHTML = html;
  $("#entity-error").textContent = "";
  state.entitySave = onSave;
  showDialog($("#entity-dialog"));
}

function formValue(fd, name) {
  const value = fd.get(name);
  return value == null ? "" : String(value).trim();
}

function formList(fd, name) {
  return formValue(fd, name)
    .split(/[\n,]+/)
    .map((part) => part.trim())
    .filter(Boolean);
}

function formNumber(fd, name) {
  const raw = formValue(fd, name);
  if (raw === "") return null;
  const value = Number(raw);
  return Number.isFinite(value) ? value : null;
}

function updateParamDialogVisibility() {
  const form = $("#entity-form");
  const typeSelect = form.querySelector('[name="param_type"]');
  if (!typeSelect) return;
  const kind = typeSelect.value;
  $$("[data-param-group]", form).forEach((group) => {
    const kinds = group.dataset.paramGroup.split(/\s+/);
    group.hidden = !kinds.includes(kind);
  });
}

function openParamDialog(name, param) {
  const editing = Boolean(name);
  const kind = (param && param.type) || "select";
  const types = [
    "select", "multi_select", "search_select", "slider", "search", "toggle", "text", "date_range",
  ];
  const choicesValue = (param && Array.isArray(param.choices) ? param.choices : []).join(", ");
  const defaultText = param && param.default != null && typeof param.default !== "object" ? String(param.default) : "";
  let defaultMulti = "";
  if (param && Array.isArray(param.default)) defaultMulti = param.default.join(", ");
  else if (param && param.default != null) defaultMulti = String(param.default);
  const dateDefault = param && Array.isArray(param.default) ? param.default : ["", ""];
  const sliderDefault = param && param.default != null ? String(param.default) : "";
  const toggleValue = param && param.default === true ? "true" : "false";
  const html = [
    `<div class="field-row">`,
    `<label class="field"><span>Name</span><input name="name" value="${escapeHtml(name || "")}" ${editing ? "disabled" : "required"} pattern="[A-Za-z_][A-Za-z0-9_]*" placeholder="region"></label>`,
    `<label class="field"><span>Type</span><select name="param_type">${types.map((type) => `<option value="${type}" ${type === kind ? "selected" : ""}>${type}</option>`).join("")}</select></label>`,
    `</div>`,
    fieldHtml("Label", "label", (param && param.label) || "", { placeholder: "Region" }),
    `<div data-param-group="select multi_select">`,
    fieldHtml("Static choices (comma or newline separated)", "choices", choicesValue, { type: "textarea", rows: 3, placeholder: "all, North, South" }),
    fieldHtml("Choices query (from) — optional", "from", (param && param.from) || "", { type: "textarea", rows: 3, placeholder: "SELECT DISTINCT region FROM orders ORDER BY 1" }),
    `</div>`,
    `<div data-param-group="select">${fieldHtml("Default", "default_text", defaultText)}</div>`,
    `<div data-param-group="multi_select">${fieldHtml("Default (comma separated)", "default_multi", defaultMulti, { placeholder: "North, South" })}</div>`,
    `<div data-param-group="search_select">`,
    fieldHtml("Choices query (from) — use {{search.q}} and {{search.limit}}", "search_from", (param && param.from) || "", { type: "textarea", rows: 3, placeholder: "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' LIMIT {{search.limit}}" }),
    `<div class="field-row">${fieldHtml("Default", "default_text", defaultText)}${fieldHtml("Min characters", "min_chars", (param && param.min_chars) || 1, { type: "number", min: 1 })}</div>`,
    fieldHtml("Limit", "limit", (param && param.limit) || 50, { type: "number", min: 1 }),
    `</div>`,
    `<div data-param-group="slider">`,
    `<div class="field-row">${fieldHtml("Min", "min", (param && param.min != null) ? param.min : 0, { type: "number" })}${fieldHtml("Max", "max", (param && param.max != null) ? param.max : 100, { type: "number" })}</div>`,
    `<div class="field-row">${fieldHtml("Step", "step", (param && param.step != null) ? param.step : 1, { type: "number" })}${fieldHtml("Default", "default_slider", sliderDefault, { type: "number" })}</div>`,
    `</div>`,
    `<div data-param-group="toggle">${fieldHtml("Default", "default_toggle", toggleValue, { type: "select", choices: [{ value: "false", label: "Off" }, { value: "true", label: "On" }] })}</div>`,
    `<div data-param-group="search text">${fieldHtml("Default", "default_text", defaultText)}</div>`,
    `<div data-param-group="date_range"><div class="field-row">${fieldHtml("Default start", "default_start", dateDefault[0] || "", { type: "date" })}${fieldHtml("Default end", "default_end", dateDefault[1] || "", { type: "date" })}</div></div>`,
  ].join("");
  openEntityDialog(editing ? `Edit input · ${name}` : "Add input", html, async (fd) => {
    const finalName = editing ? name : formValue(fd, "name");
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(finalName)) {
      throw new Error("Input name must match [A-Za-z_][A-Za-z0-9_]*");
    }
    const kindValue = formValue(fd, "param_type");
    const param = { type: kindValue };
    const label = formValue(fd, "label");
    if (label) param.label = label;
    const choices = formList(fd, "choices");
    const from = kindValue === "search_select" ? formValue(fd, "search_from") : formValue(fd, "from");
    if ((kindValue === "select" || kindValue === "multi_select") && choices.length) param.choices = choices;
    if ((kindValue === "select" || kindValue === "multi_select" || kindValue === "search_select") && from) param.from = from;
    if (kindValue === "select" || kindValue === "search_select" || kindValue === "search" || kindValue === "text") {
      const value = formValue(fd, "default_text");
      if (value !== "") param.default = value;
    } else if (kindValue === "multi_select") {
      const list = formList(fd, "default_multi");
      if (list.length) param.default = list;
    } else if (kindValue === "slider") {
      const value = formNumber(fd, "default_slider");
      const min = formNumber(fd, "min");
      const max = formNumber(fd, "max");
      const step = formNumber(fd, "step");
      if (value !== null) param.default = value;
      if (min !== null) param.min = min;
      if (max !== null) param.max = max;
      if (step !== null) param.step = step;
    } else if (kindValue === "toggle") {
      param.default = formValue(fd, "default_toggle") === "true";
    } else if (kindValue === "date_range") {
      const start = formValue(fd, "default_start");
      const end = formValue(fd, "default_end");
      if (start || end) param.default = [start, end];
    }
    if (kindValue === "search_select") {
      const minChars = formNumber(fd, "min_chars");
      const limit = formNumber(fd, "limit");
      if (minChars !== null) param.min_chars = Math.max(1, Math.trunc(minChars));
      if (limit !== null) param.limit = Math.max(1, Math.trunc(limit));
    }
    const result = await applyOp({ op: "upsert_param", name: finalName, param });
    return result !== null;
  });
  const typeSelect = $("#entity-form").querySelector('[name="param_type"]');
  typeSelect.addEventListener("change", updateParamDialogVisibility);
  updateParamDialogVisibility();
}

function openModelDialog(name, model) {
  const editing = Boolean(name);
  const html = [
    fieldHtml("Name", "name", name || "", { disabled: editing, required: true, placeholder: "sales" }),
    fieldHtml("SQL", "sql", (model && model.sql) || "", { type: "textarea", rows: 8, required: true, placeholder: "SELECT week, region, revenue FROM orders" }),
    fieldHtml("Filter by interactions (comma separated)", "filter_by", ((model && model.filter_by) || []).join(", "), { placeholder: "region_pick, week_brush" }),
  ].join("");
  openEntityDialog(editing ? `Edit model · ${name}` : "Add model", html, async (fd) => {
    const finalName = editing ? name : formValue(fd, "name");
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(finalName)) throw new Error("Model name must match [A-Za-z_][A-Za-z0-9_]*");
    const modelValue = { sql: formValue(fd, "sql"), filter_by: formList(fd, "filter_by") };
    const result = await applyOp({ op: "upsert_model", name: finalName, model: modelValue });
    return result !== null;
  });
}

function openMetricDialog(name, metric) {
  const editing = Boolean(name);
  const models = Object.keys((state.view && state.view.models) || {});
  const formats = ["", "usd", "currency", "int", "percent"];
  const html = [
    fieldHtml("Name", "name", name || "", { disabled: editing, required: true, placeholder: "revenue" }),
    `<label class="field"><span>Model</span><input name="model" list="metric-model-options" value="${escapeHtml((metric && metric.model) || "")}" placeholder="sales"><datalist id="metric-model-options">${models.map((m) => `<option value="${escapeHtml(m)}"></option>`).join("")}</datalist></label>`,
    fieldHtml("Expression", "expr", (metric && metric.expr) || "", { required: true, placeholder: "sum(revenue)" }),
    `<label class="field"><span>Format</span><select name="format">${formats.map((format) => `<option value="${format}" ${format === ((metric && metric.format) || "") ? "selected" : ""}>${format || "raw"}</option>`).join("")}</select></label>`,
    fieldHtml("Label", "label", (metric && metric.label) || "", { placeholder: "Revenue" }),
  ].join("");
  openEntityDialog(editing ? `Edit metric · ${name}` : "Add metric", html, async (fd) => {
    const finalName = editing ? name : formValue(fd, "name");
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(finalName)) throw new Error("Metric name must match [A-Za-z_][A-Za-z0-9_]*");
    const metricValue = {
      model: formValue(fd, "model"),
      expr: formValue(fd, "expr"),
      format: formValue(fd, "format"),
      label: formValue(fd, "label"),
    };
    const result = await applyOp({ op: "upsert_metric", name: finalName, metric: metricValue });
    return result !== null;
  });
}

function openSelectionDialog(name, selection) {
  const editing = Boolean(name);
  const componentIds = (state.view && state.view.component_ids) || [];
  const models = Object.keys((state.view && state.view.models) || {});
  const fields = ["click", "brush", "row_click", "hover"];
  const modes = ["replace", "toggle", "multi"];
  const selfModes = ["keep", "highlight", "filter"];
  const selectOptions = (values, current) => values.map((value) => `<option value="${value}" ${value === current ? "selected" : ""}>${value}</option>`).join("");
  const html = [
    fieldHtml("Name", "name", name || "", { disabled: editing, required: true, placeholder: "region_pick" }),
    `<div class="field-row">`,
    `<label class="field"><span>Source chart</span><input name="from" list="selection-source-options" value="${escapeHtml((selection && selection.from) || "")}" placeholder="trend"><datalist id="selection-source-options">${componentIds.map((id) => `<option value="${escapeHtml(id)}"></option>`).join("")}</datalist></label>`,
    `<label class="field"><span>Gesture</span><select name="on">${selectOptions(fields, (selection && selection.on) || "click")}</select></label>`,
    `</div>`,
    fieldHtml("Dimensions (comma separated)", "dimensions", ((selection && selection.dimensions) || []).join(", "), { placeholder: "region", required: true }),
    `<div class="field-row">`,
    `<label class="field"><span>Mode</span><select name="mode">${selectOptions(modes, (selection && selection.mode) || "replace")}</select></label>`,
    `<label class="field"><span>Self</span><select name="self">${selectOptions(selfModes, (selection && selection.self) || "keep")}</select></label>`,
    `</div>`,
    fieldHtml("Reset on params (comma separated)", "reset_on", ((selection && selection.reset_on) || []).join(", "), { placeholder: "region" }),
    `<p class="hint">Consuming models list this interaction in <code>filter_by</code>. ${models.length ? "Models: " + escapeHtml(models.join(", ")) : ""}</p>`,
  ].join("");
  openEntityDialog(editing ? `Edit interaction · ${name}` : "Add interaction", html, async (fd) => {
    const finalName = editing ? name : formValue(fd, "name");
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(finalName)) throw new Error("Interaction name must match [A-Za-z_][A-Za-z0-9_]*");
    const selectionValue = {
      from: formValue(fd, "from"),
      on: formValue(fd, "on"),
      dimensions: formList(fd, "dimensions"),
      mode: formValue(fd, "mode"),
      self: formValue(fd, "self"),
      reset_on: formList(fd, "reset_on"),
    };
    const result = await applyOp({ op: "upsert_selection", name: finalName, selection: selectionValue });
    return result !== null;
  });
}

// ---------------------------------------------------------------------------
// Inspector
// ---------------------------------------------------------------------------

function placementDefaults(item) {
  const fallback = item.default_size || { w: 6, h: 2 };
  return item.placement || { col: 1, row: 1, w: fallback.w, h: fallback.h };
}

function renderInspector() {
  const host = $("#inspector");
  if (!state.view) {
    host.innerHTML = '<p class="hint">No dashboard open.</p>';
    return;
  }
  const item = findViewItem(state.selectedPath);
  if (!item) {
    host.innerHTML = '<p class="hint">Select a chart or Markdown card on the canvas to edit it. Drag the ⋮⋮ handle to move it; drag the bottom-right handle to resize.</p>';
    return;
  }
  const placement = placementDefaults(item);
  const metrics = state.view.metrics || {};
  const metricOptions = Object.keys(metrics);
  const currentTab = tabForItem(item.path);
  const tabs = state.view.tabs || [];
  const kindLabel = { kpi: "KPI", plot: "Plot", table: "Table", markdown: "Markdown", other: "Block" }[item.kind] || item.kind;
  const parts = [];
  parts.push(`<div class="inspector-kind"><span class="type-badge">${escapeHtml(kindLabel)}</span><strong>${escapeHtml(item.title || item.id || "Untitled")}</strong></div>`);
  parts.push(`<div class="inspector-path">${escapeHtml(item.path)}</div>`);
  parts.push('<form id="inspector-form">');
  parts.push(fieldHtml("Title", "title", item.title || "", { placeholder: "Visible title" }));
  if (item.kind !== "markdown") {
    parts.push(fieldHtml("ID", "id", item.id || "", { placeholder: item.kind + "-id" }));
  }
  if (item.kind === "kpi") {
    parts.push(`<label class="field"><span>Metric</span><input name="metric" list="inspector-metric-options" value="${escapeHtml(item.metric || "")}" placeholder="revenue"><datalist id="inspector-metric-options">${metricOptions.map((name) => `<option value="${escapeHtml(name)}"></option>`).join("")}</datalist></label>`);
    const currentFormat = item.format || "";
    parts.push(`<label class="field"><span>Format</span><select name="format">${["", "usd", "currency", "int", "percent"].map((format) => `<option value="${format}" ${format === currentFormat ? "selected" : ""}>${format || "raw"}</option>`).join("")}</select></label>`);
  }
  if (item.kind === "plot" || item.kind === "table") {
    parts.push(fieldHtml(item.kind === "plot" ? "ggsql query (SQL + VISUALISE)" : "SQL / ggsql query (TABULATE)", "query", item.query || "", { type: "textarea", rows: 8 }));
  }
  if (item.kind === "markdown") {
    parts.push(fieldHtml("Markdown", "markdown", item.markdown || "", { type: "textarea", rows: 7 }));
  }
  if (state.view.explicit_tabs && tabs.length > 1) {
    const currentId = currentTab ? currentTab.id : "";
    parts.push(`<label class="field"><span>Tab</span><select name="tab_id">${tabs.map((tab) => `<option value="${escapeHtml(tab.id)}" ${tab.id === currentId ? "selected" : ""}>${escapeHtml(tab.title)}</option>`).join("")}</select></label>`);
  }
  parts.push('<div class="field" style="margin-top:9px"><span>Grid position (1-based column/row; spans)</span><div class="grid-fields-4">');
  for (const [name, label] of [["col", "Col"], ["row", "Row"], ["w", "W"], ["h", "H"]]) {
    parts.push(`<label class="field"><span>${label}</span><input type="number" name="${name}" min="1" ${name === "col" || name === "w" ? "max=\"12\"" : ""} value="${placement[name]}" required></label>`);
  }
  parts.push("</div></div>");
  parts.push(`<p class="inspector-note">Minimum ${item.min.w}×${item.min.h} · default ${item.default_size.w}×${item.default_size.h}. Overlapped charts are pushed down automatically.${item.below_min ? " This card is below its minimum and scrolls internally." : ""}</p>`);
  parts.push('<div class="inspector-actions"><button type="submit" class="mini primary">Apply</button><span class="spacer"></span><button type="button" class="mini danger" id="inspector-delete">Delete</button></div>');
  parts.push("</form>");
  host.innerHTML = parts.join("");

  const form = $("#inspector-form");
  const queryArea = form.querySelector('[name="query"]');
  if (queryArea) setupAutocomplete(queryArea, sqlSuggestions);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const fd = new FormData(form);
    const op = { op: "update_item", path: item.path };
    const title = formValue(fd, "title");
    op.title = title;
    if (item.kind !== "markdown") op.id = formValue(fd, "id");
    if (item.kind === "kpi") op.metric = formValue(fd, "metric");
    if (item.kind === "plot" || item.kind === "table") op.query = String(fd.get("query") || "");
    if (item.kind === "markdown") op.markdown = String(fd.get("markdown") || "");
    op.col = Number(formValue(fd, "col"));
    op.row = Number(formValue(fd, "row"));
    op.w = Number(formValue(fd, "w"));
    op.h = Number(formValue(fd, "h"));
    if (![op.col, op.row, op.w, op.h].every((value) => Number.isInteger(value) && value >= 1)) {
      toast("Grid values must be positive integers", "error");
      return;
    }
    if (op.col > 12 || op.w > 12 || op.col + op.w - 1 > 12) {
      toast("The item must fit inside the 12-column grid", "error");
      return;
    }
    const formatChanged = item.kind === "kpi" && formValue(fd, "format") !== (item.format || "");
    const chosenFormat = formValue(fd, "format");
    const metricName = op.metric;
    const metricDef = metrics[metricName];
    const selectedTab = state.view.explicit_tabs ? formValue(fd, "tab_id") : "";
    const result = await applyOp(op);
    if (result === null) return;
    if (formatChanged && metricDef && metricName) {
      await applyOp({
        op: "upsert_metric",
        name: metricName,
        metric: {
          model: metricDef.model || "",
          expr: metricDef.expr || "",
          format: chosenFormat,
          label: metricDef.label || "",
        },
      });
    }
    if (selectedTab && currentTab && selectedTab !== currentTab.id) {
      await applyOp({ op: "move_item", path: item.path, tab_id: selectedTab });
    }
    toast("Updated " + (kindLabel.toLowerCase()), "ok");
  });
  $("#inspector-delete").addEventListener("click", async () => {
    const label = item.title || item.id || kindLabel;
    if (!window.confirm(`Delete ${label}?`)) return;
    const result = await applyOp({ op: "delete_item", path: item.path });
    if (result !== null) {
      state.selectedPath = null;
      renderInspector();
    }
  });
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

function renderDiagnostics() {
  const host = $("#diagnostics-list");
  const badge = $("#diag-badge");
  const count = $("#diag-count");
  const diagnostics = state.diagnostics || [];
  const errors = diagnostics.filter((item) => item.severity === "error").length;
  const warnings = diagnostics.filter((item) => item.severity === "warning").length;
  if (!diagnostics.length) {
    host.innerHTML = '<div class="diag-empty">No diagnostics.</div>';
    badge.textContent = "No diagnostics";
    badge.className = "diag-badge";
    count.textContent = "";
    return;
  }
  badge.textContent = `${errors} error${errors === 1 ? "" : "s"} · ${warnings} warning${warnings === 1 ? "" : "s"}`;
  badge.className = "diag-badge" + (errors ? " error" : warnings ? " warn" : "");
  count.textContent = `${errors + warnings} total`;
  host.innerHTML = "";
  for (const diagnostic of diagnostics) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "diagnostic " + (diagnostic.severity === "error" ? "error" : "warning");
    const locationParts = [];
    if (diagnostic.path) locationParts.push(diagnostic.path);
    if (diagnostic.line || diagnostic.character) {
      locationParts.push(`line ${Number(diagnostic.line) + 1}, col ${Number(diagnostic.character) + 1}`);
    }
    button.innerHTML = `<code>${escapeHtml(diagnostic.code || "diagnostic")}</code>${escapeHtml(diagnostic.message || "")}` +
      (locationParts.length ? `<span class="diagnostic-location">${escapeHtml(locationParts.join(" · "))}</span>` : "");
    button.addEventListener("click", () => jumpToDiagnostic(diagnostic));
    host.appendChild(button);
  }
}

function jumpToDiagnostic(diagnostic) {
  if (!diagnostic || (!diagnostic.line && !diagnostic.character && !diagnostic.path)) return;
  sourcePanel.hidden = false;
  const text = state.text;
  const lines = text.split("\n");
  const line = Math.max(0, Math.min(lines.length - 1, Number(diagnostic.line) || 0));
  const character = Math.max(0, Number(diagnostic.character) || 0);
  let offset = 0;
  for (let index = 0; index < line; index += 1) offset += lines[index].length + 1;
  offset += Math.min(character, lines[line] ? lines[line].length : 0);
  sourceEditor.focus();
  sourceEditor.setSelectionRange(offset, offset);
  const before = text.slice(0, offset).split("\n");
  sourceEditor.scrollTop = Math.max(0, (before.length - 4) * 19.5);
}

// ---------------------------------------------------------------------------
// Source editor
// ---------------------------------------------------------------------------

function sqlSuggestions() {
  const suggestions = new Map();
  const add = (value, kind = "sql") => {
    if (!value) return;
    if (!suggestions.has(value)) suggestions.set(value, kind);
  };
  for (const table of state.schema || []) {
    add(table.name, "table");
    for (const column of table.columns || []) {
      add(column.name, "column");
      add(`${table.name}.${column.name}`, "column");
    }
  }
  const view = state.view;
  if (view) {
    for (const name of Object.keys(view.params || {})) add(`{{params.${name}}}`, "param");
    for (const name of Object.keys(view.dimensions || {})) add(`{{dimensions.${name}}}`, "dimension");
    for (const name of Object.keys(view.models || {})) add(`{{models.${name}}}`, "model");
    for (const name of Object.keys(view.metrics || {})) add(`{{metrics.${name}}}`, "metric");
    for (const name of Object.keys(view.selections || {})) add(`{{selections.${name}}}`, "selection");
  }
  for (const keyword of [
    "SELECT", "FROM", "WHERE", "GROUP BY", "ORDER BY", "LIMIT", "VISUALISE", "VISUALIZE", "DRAW", "TABULATE", "FORMAT", "LABEL", "::: {.sidebar}", "::: {.tabs}", "::: {.tab id=\"\" title=\"\"}", "::: {.card title=\"\" col=1 row=1 w=6 h=2}", "```{ggsql}",
  ]) {
    add(keyword, "snippet");
  }
  return Array.from(suggestions.entries()).map(([value, kind]) => ({ value, kind }));
}

function setupAutocomplete(textarea, getSuggestions) {
  const popup = document.createElement("div");
  popup.className = "autocomplete";
  popup.hidden = true;
  (textarea.parentElement || document.body).appendChild(popup);
  let items = [];
  let active = 0;

  function context() {
    const pos = textarea.selectionStart || 0;
    const before = textarea.value.slice(0, pos);
    const match = before.match(/(?:\{\{[\w.]*|[\w.]+)$/);
    const token = match ? match[0] : "";
    return { pos, token, start: pos - token.length };
  }

  function close() {
    popup.hidden = true;
    items = [];
  }

  function position() {
    const pos = textarea.selectionStart || 0;
    const before = textarea.value.slice(0, pos);
    const lines = before.split("\n");
    const line = lines.length - 1;
    const column = lines[lines.length - 1].length;
    const rect = textarea.getBoundingClientRect();
    const style = window.getComputedStyle(textarea);
    const lineHeight = parseFloat(style.lineHeight) || 19.5;
    const fontSize = parseFloat(style.fontSize) || 13;
    const charWidth = fontSize * 0.62;
    let left = rect.left + 12 + column * charWidth - textarea.scrollLeft;
    let top = rect.top + 10 + (line + 1) * lineHeight - textarea.scrollTop;
    left = clamp(left, 6, Math.max(6, window.innerWidth - 350));
    top = clamp(top, 6, Math.max(6, window.innerHeight - 230));
    popup.style.left = left + "px";
    popup.style.top = top + "px";
  }

  function draw() {
    popup.innerHTML = "";
    items.forEach((item, index) => {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.index = String(index);
      if (index === active) button.classList.add("active");
      button.innerHTML = `${escapeHtml(item.value)}<span class="autocomplete-kind">${escapeHtml(item.kind || "")}</span>`;
      popup.appendChild(button);
    });
    popup.hidden = false;
    position();
  }

  function show() {
    if (document.activeElement !== textarea) return close();
    const { token } = context();
    if (!token) return close();
    const lower = token.toLowerCase();
    const all = getSuggestions();
    let filtered = all.filter((item) => item.value.toLowerCase().startsWith(lower));
    if (!filtered.length && token.length >= 2) {
      filtered = all.filter((item) => item.value.toLowerCase().includes(lower));
    }
    filtered = filtered.slice(0, 14);
    if (!filtered.length) return close();
    items = filtered;
    active = 0;
    draw();
  }

  function choose(index) {
    if (index < 0 || index >= items.length) return;
    const { pos, start } = context();
    const insert = items[index].value;
    textarea.setRangeText(insert, start, pos, "end");
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    close();
  }

  textarea.addEventListener("input", show);
  textarea.addEventListener("click", show);
  textarea.addEventListener("keydown", (event) => {
    if (popup.hidden) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      active = (active + 1) % items.length;
      draw();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      active = (active - 1 + items.length) % items.length;
      draw();
    } else if (event.key === "Enter" || event.key === "Tab") {
      event.preventDefault();
      choose(active);
    } else if (event.key === "Escape") {
      event.preventDefault();
      close();
    }
  });
  textarea.addEventListener("blur", () => setTimeout(close, 160));
  popup.addEventListener("mousedown", (event) => {
    event.preventDefault();
    const button = event.target.closest("button[data-index]");
    if (button) choose(Number(button.dataset.index));
  });
  return { close };
}

// ---------------------------------------------------------------------------
// Source dialog + credentials
// ---------------------------------------------------------------------------

const SOURCE_FIELD_DEFS = {
  sqlite: [{ name: "file", label: "SQLite file", placeholder: "data/source.sqlite" }],
  databricks: [
    { name: "host", label: "Host", placeholder: "dbc.cloud.databricks.com" },
    { name: "http_path", label: "HTTP path", placeholder: "/sql/1.0/warehouses/abc" },
    { name: "catalog", label: "Catalog", placeholder: "main" },
    { name: "schema", label: "Schema", placeholder: "retail" },
    { name: "env_var", label: "Secret env variable", placeholder: "DATABRICKS_TOKEN", default: "DATABRICKS_TOKEN" },
    { name: "secret", label: "Secret value (session only)", type: "password", placeholder: "Leave blank if set in env or session", transient: true },
  ],
  postgres: [
    { name: "host", label: "Host", placeholder: "db.example.com" },
    { name: "port", label: "Port", placeholder: "5432", default: "5432" },
    { name: "database", label: "Database", placeholder: "warehouse" },
    { name: "schema", label: "Schema (optional)", placeholder: "public" },
    { name: "user", label: "User", placeholder: "analyst" },
    { name: "env_var", label: "Password env variable", default: "PGPASSWORD" },
    { name: "secret", label: "Password (session only)", type: "password", placeholder: "Leave blank if set in env or session", transient: true },
  ],
  mysql: [
    { name: "host", label: "Host", placeholder: "db.example.com" },
    { name: "port", label: "Port", default: "3306" },
    { name: "database", label: "Database", placeholder: "warehouse" },
    { name: "user", label: "User", placeholder: "analyst" },
    { name: "env_var", label: "Password env variable", default: "MYSQL_PASSWORD" },
    { name: "secret", label: "Password (session only)", type: "password", placeholder: "Leave blank if set in env or session", transient: true },
  ],
  mssql: [
    { name: "host", label: "Host", placeholder: "db.example.com" },
    { name: "port", label: "Port", default: "1433" },
    { name: "database", label: "Database", placeholder: "warehouse" },
    { name: "user", label: "User", placeholder: "analyst" },
    { name: "env_var", label: "Password env variable", default: "MSSQL_PASSWORD" },
    { name: "secret", label: "Password (session only)", type: "password", placeholder: "Leave blank if set in env or session", transient: true },
  ],
  odbc: [
    { name: "dsn", label: "DSN (optional if driver/host details are filled)", placeholder: "MyDSN" },
    { name: "driver", label: "ODBC driver", placeholder: "ODBC Driver 18 for SQL Server" },
    { name: "host", label: "Server / host", placeholder: "sql.example.com" },
    { name: "database", label: "Database", placeholder: "warehouse" },
    { name: "user", label: "User", placeholder: "analyst" },
    { name: "env_var", label: "Password env variable", default: "ODBC_PASSWORD" },
    { name: "secret", label: "Password (session only)", type: "password", placeholder: "Leave blank if set in env or session", transient: true },
  ],
  custom: [
    { name: "uri", label: "Connection URI (use ${ENV_VAR} placeholders for secrets)", type: "textarea", placeholder: "postgres://user:${PGPASSWORD}@host:5432/db" },
  ],
};

function renderSourceFields(initial = {}) {
  const backend = $("#source-backend").value;
  const defs = SOURCE_FIELD_DEFS[backend] || [];
  $("#source-fields").innerHTML = defs.map((def) => {
    const value = initial[def.name] !== undefined && initial[def.name] !== null ? initial[def.name] : (def.default || "");
    if (def.type === "textarea") {
      return `<label class="field"><span>${escapeHtml(def.label)}</span><textarea rows="3" data-source-field="${escapeHtml(def.name)}" placeholder="${escapeHtml(def.placeholder || "")}">${escapeHtml(value)}</textarea></label>`;
    }
    return `<label class="field"><span>${escapeHtml(def.label)}</span><input type="${def.type || "text"}" data-source-field="${escapeHtml(def.name)}" ${def.transient ? "data-transient-secret" : ""} value="${escapeHtml(value)}" placeholder="${escapeHtml(def.placeholder || "")}" autocomplete="off"></label>`;
  }).join("");
  $("#source-test-result").hidden = true;
}

function openSourceDialog() {
  const source = state.view && state.view.source;
  let backend = "sqlite";
  let initial = {};
  if (source && source.ggsql_uri) {
    if (source.ggsql_uri.startsWith("sqlite://")) {
      backend = "sqlite";
      initial = { file: source.ggsql_uri.slice("sqlite://".length) };
    } else {
      backend = "custom";
      initial = { uri: source.ggsql_uri_template || source.ggsql_uri };
    }
  }
  $("#source-backend").value = backend;
  renderSourceFields(initial);
  showDialog($("#source-dialog"));
}

function gatherSourceForm() {
  const backend = $("#source-backend").value;
  const fields = {};
  let envVar = null;
  let secret = "";
  $$("#source-fields [data-source-field]").forEach((element) => {
    const name = element.dataset.sourceField;
    const value = element.value.trim();
    if (name === "env_var") envVar = value;
    else if (name === "secret") secret = element.value;
    else fields[name] = value;
  });
  return { backend, fields, env_var: envVar || null, secret };
}

function showSourceResult(kind, message) {
  const element = $("#source-test-result");
  element.hidden = false;
  element.className = "test-result " + kind;
  element.textContent = message;
}

async function testSourceConnection() {
  const form = gatherSourceForm();
  showSourceResult("info", "Testing connection…");
  const response = await api("/api/source/test", {
    method: "POST",
    body: { backend: form.backend, fields: form.fields, env_var: form.env_var, secret: form.secret || null },
  });
  if (response.body.ok) showSourceResult("ok", response.body.message || "Connection successful");
  else showSourceResult(response.body.connection_required ? "info" : "error", response.body.message || response.body.error || "Connection failed");
}

async function saveSourceForm() {
  const form = gatherSourceForm();
  const build = await api("/api/source/build", {
    method: "POST",
    body: { backend: form.backend, fields: form.fields, env_var: form.env_var },
  });
  if (!build.body.ok) {
    showSourceResult("error", build.body.message || build.body.error || "Could not build source");
    return;
  }
  if (form.secret && form.env_var) {
    const stored = await api("/api/credentials", {
      method: "POST",
      body: { values: { [form.env_var]: form.secret } },
    });
    if (!stored.body.ok) {
      showSourceResult("error", stored.body.error || "Could not store session credential");
      return;
    }
  }
  const result = await applyOp({
    op: "set_source",
    name: "local",
    ggsql_uri: build.body.ggsql_uri,
    catalog: build.body.catalog || null,
    schema: build.body.schema || null,
  });
  if (result === null) {
    showSourceResult("error", "Could not update the dashboard source");
    return;
  }
  closeDialog($("#source-dialog"));
  toast("Active source updated", "ok");
}

function openCredentialsDialog() {
  const fields = $("#credentials-fields");
  const statuses = state.credentialStatus || [];
  if (!statuses.length) {
    fields.innerHTML = '<p class="hint">This source does not use environment placeholders.</p>';
  } else {
    fields.innerHTML = statuses.map((item) => {
      const stateLabel = item.session ? "stored in session" : item.env ? "set in server environment" : "missing";
      return `<label class="field"><span><code>${escapeHtml(item.name)}</code> — ${stateLabel}</span><input type="password" name="cred_${escapeHtml(item.name)}" data-credential-name="${escapeHtml(item.name)}" placeholder="${item.session || item.env ? "Leave blank to keep" : "Enter value"}" autocomplete="off"></label>`;
    }).join("");
  }
  showDialog($("#credentials-dialog"));
}

async function submitCredentials(form) {
  const values = {};
  $$("[data-credential-name]", form).forEach((input) => {
    if (input.value !== "") values[input.dataset.credentialName] = input.value;
    input.value = "";
  });
  if (!Object.keys(values).length) {
    closeDialog($("#credentials-dialog"));
    return;
  }
  const response = await api("/api/credentials", { method: "POST", body: { values } });
  if (!response.body.ok) {
    toast(response.body.error || "Could not store credentials", "error");
    return;
  }
  closeDialog($("#credentials-dialog"));
  toast("Session credentials updated", "ok");
  scheduleRender(0);
}

// ---------------------------------------------------------------------------
// CSV import dialog
// ---------------------------------------------------------------------------

function openCsvDialog() {
  $("#csv-files").value = "";
  $("#csv-preview").innerHTML = "";
  $("#csv-status").textContent = "";
  $("#csv-import-btn").disabled = true;
  state.csvUpload = null;
  state.csvPreview = null;
  showDialog($("#csv-dialog"));
}

function renderCsvPreview() {
  const preview = state.csvPreview;
  const host = $("#csv-preview");
  host.innerHTML = "";
  if (!preview || !preview.ok) return;
  preview.files.forEach((file, index) => {
    const card = document.createElement("div");
    card.className = "csv-file-card";
    card.dataset.index = String(index);
    card.dataset.exists = file.table_exists ? "true" : "false";
    const columns = (file.columns || []).map((column) => `<span class="csv-column-chip">${escapeHtml(column.name)}<span>${escapeHtml(column.type)}</span></span>`).join("");
    card.innerHTML = [
      `<div class="csv-file-head"><strong>${escapeHtml(file.name)}</strong><span class="hint">${file.row_count} row${file.row_count === 1 ? "" : "s"} · saved as ${escapeHtml(file.stored_name)}</span></div>`,
      `<label class="field"><span>SQL table name (editable)</span><input class="csv-table-input" type="text" value="${escapeHtml(file.table)}" pattern="[A-Za-z_][A-Za-z0-9_]*" required></label>`,
      `<div class="csv-columns">${columns}</div>`,
      file.table_exists ? `<label class="checkbox-field"><input type="checkbox" class="csv-replace"> Replace existing table "${escapeHtml(file.table)}" (asks for confirmation)</label><div class="csv-warning">A table with this name already exists in data/source.sqlite. Tick the box or rename the table.</div>` : "",
    ].join("");
    host.appendChild(card);
  });
}

async function previewCsvUpload() {
  const input = $("#csv-files");
  const files = Array.from(input.files || []);
  if (!files.length) {
    $("#csv-status").textContent = "Choose one or more CSV files first.";
    return;
  }
  $("#csv-status").textContent = "Reading files…";
  const payload = [];
  try {
    for (const file of files) payload.push({ name: file.name, content: await file.text() });
  } catch (error) {
    $("#csv-status").textContent = "Could not read file: " + error.message;
    return;
  }
  const response = await api("/api/csv/preview", { method: "POST", body: { files: payload } });
  if (!response.body.ok) {
    $("#csv-status").textContent = response.body.error || "Could not preview CSV files";
    $("#csv-preview").innerHTML = "";
    $("#csv-import-btn").disabled = true;
    state.csvUpload = null;
    return;
  }
  state.csvUpload = payload;
  state.csvPreview = response.body;
  renderCsvPreview();
  $("#csv-status").textContent = `${payload.length} file${payload.length === 1 ? "" : "s"} ready. Review table names and import.`;
  $("#csv-import-btn").disabled = false;
}

async function submitCsvImport(tables) {
  const response = await api("/api/csv/commit", {
    method: "POST",
    body: { text: state.text, files: state.csvUpload, tables },
  });
  if (response.body.ok) {
    const imported = response.body.imported || [];
    pushUndo();
    state.text = response.body.text;
    sourceEditor.value = state.text;
    state.lastEditorRecord = 0;
    updateDirty();
    updateTopbar();
    closeDialog($("#csv-dialog"));
    state.csvUpload = null;
    state.csvPreview = null;
    scheduleRender(0);
    toast(`Imported ${imported.length} CSV file${imported.length === 1 ? "" : "s"} into data/source.sqlite`, "ok");
    return;
  }
  if (response.body.needs_confirmation) {
    const names = response.body.needs_confirmation;
    if (!window.confirm(`Replace existing table${names.length === 1 ? "" : "s"} ${names.join(", ")} in data/source.sqlite? This overwrites their rows.`)) {
      return;
    }
    const replaced = tables.map((choice) => names.includes(choice.name) ? { ...choice, replace: true } : choice);
    await submitCsvImport(replaced);
    return;
  }
  $("#csv-status").textContent = response.body.error || "Import failed";
  toast(response.body.error || "Import failed", "error");
}

async function importCsvFromDialog() {
  if (!state.csvUpload) return;
  const cards = $$(".csv-file-card", $("#csv-preview"));
  const tables = [];
  for (const card of cards) {
    const name = card.querySelector(".csv-table-input").value.trim();
    const checkbox = card.querySelector(".csv-replace");
    let replace = checkbox ? checkbox.checked : false;
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
      $("#csv-status").textContent = `Table name "${name}" is not a valid identifier.`;
      card.querySelector(".csv-table-input").focus();
      return;
    }
    if (card.dataset.exists === "true" && !replace) {
      if (!window.confirm(`Replace existing table "${name}" in data/source.sqlite? This overwrites its rows.`)) return;
      replace = true;
      if (checkbox) checkbox.checked = true;
    }
    tables.push({ name, replace });
  }
  // Detect duplicate edited names early.
  const names = tables.map((choice) => choice.name);
  if (new Set(names).size !== names.length) {
    $("#csv-status").textContent = "Table names must be unique.";
    return;
  }
  $("#csv-status").textContent = "Importing…";
  await submitCsvImport(tables);
}

// ---------------------------------------------------------------------------
// Canvas iframe integration: selection, drag/resize handles and palette drop
// ---------------------------------------------------------------------------

const CANVAS_INJECTED_CSS = `
.studio-grid-item { position: relative !important; outline: 1px dashed transparent; outline-offset: 1px; }
.studio-grid-item:hover { outline-color: rgba(0, 103, 165, 0.45); }
.studio-grid-item.studio-selected { outline: 2px solid #0067a5; outline-offset: 2px; z-index: 5; }
.studio-drag-handle, .studio-resize-handle {
  position: absolute; z-index: 30; border: 1px solid #b9d3e6; border-radius: 5px;
  background: rgba(255, 255, 255, 0.94); color: #0067a5; font: 700 11px/1 system-ui, sans-serif;
  padding: 3px 5px; cursor: grab; opacity: 0; transition: opacity .12s ease; user-select: none; touch-action: none;
}
.studio-drag-handle { top: 5px; right: 5px; cursor: grab; }
.studio-resize-handle { right: 5px; bottom: 5px; cursor: nwse-resize; }
.studio-grid-item:hover .studio-drag-handle, .studio-grid-item:hover .studio-resize-handle,
.studio-grid-item.studio-selected .studio-drag-handle, .studio-grid-item.studio-selected .studio-resize-handle { opacity: 1; }
`;

function syncActiveTab() {
  if (!state.view || !state.view.explicit_tabs) {
    state.activeTab = "main";
    return;
  }
  const doc = canvasFrame.contentDocument;
  const selected = doc && doc.querySelector("[data-dash-tab-target][aria-selected=\"true\"]");
  if (selected) {
    state.activeTab = selected.getAttribute("data-dash-tab-target");
    return;
  }
  const tabs = state.view.tabs || [];
  if (!tabs.some((tab) => tab.id === state.activeTab)) state.activeTab = tabs.length ? tabs[0].id : null;
}

function getActiveTabId() {
  if (!state.view || !state.view.explicit_tabs) return null;
  syncActiveTab();
  const tabs = state.view.tabs || [];
  if (state.activeTab && tabs.some((tab) => tab.id === state.activeTab)) return state.activeTab;
  return tabs.length ? tabs[0].id : null;
}

function selectItem(path) {
  state.selectedPath = path || null;
  const doc = canvasFrame.contentDocument;
  if (doc) {
    for (const item of doc.querySelectorAll(".grid-item[data-dash-path]")) {
      item.classList.toggle("studio-selected", item.dataset.dashPath === state.selectedPath);
    }
  }
  renderInspector();
}

function setupCanvasFrame() {
  const doc = canvasFrame.contentDocument;
  if (!doc || !doc.head) return;
  const style = doc.createElement("style");
  style.textContent = CANVAS_INJECTED_CSS;
  doc.head.appendChild(style);
  doc.addEventListener("click", (event) => {
    const target = event.target;
    if (!target || !target.closest) return;
    const tabButton = target.closest("[data-dash-tab-target]");
    if (tabButton) {
      setTimeout(syncActiveTab, 0);
      return;
    }
    const item = target.closest(".grid-item[data-dash-path]");
    if (item) {
      if (state.selectedPath !== item.dataset.dashPath) selectItem(item.dataset.dashPath);
    }
  }, true);
  for (const item of doc.querySelectorAll(".grid-item[data-dash-path]")) {
    item.classList.add("studio-grid-item");
    if (state.selectedPath && item.dataset.dashPath === state.selectedPath) item.classList.add("studio-selected");
    if (item.querySelector(":scope > .studio-drag-handle")) continue;
    const drag = doc.createElement("button");
    drag.type = "button";
    drag.className = "studio-drag-handle";
    drag.textContent = "⋮⋮";
    drag.title = "Drag to move";
    drag.setAttribute("aria-label", "Move chart");
    drag.addEventListener("pointerdown", (event) => startItemDrag(event, item, "move"));
    const resize = doc.createElement("button");
    resize.type = "button";
    resize.className = "studio-resize-handle";
    resize.textContent = "⤡";
    resize.title = "Drag to resize";
    resize.setAttribute("aria-label", "Resize chart");
    resize.addEventListener("pointerdown", (event) => startItemDrag(event, item, "resize"));
    item.appendChild(drag);
    item.appendChild(resize);
  }
  syncActiveTab();
}

function startItemDrag(event, item, mode) {
  if (event.button !== undefined && event.button !== 0) return;
  event.preventDefault();
  event.stopPropagation();
  const path = item.dataset.dashPath;
  selectItem(path);
  const viewItem = findViewItem(path);
  if (!viewItem) return;
  const placement = placementDefaults(viewItem);
  const doc = item.ownerDocument;
  const win = doc.defaultView;
  const grid = item.closest(".dash-grid");
  if (!grid) return;
  const gridRect = grid.getBoundingClientRect();
  const colPitch = (gridRect.width - 11 * 16) / 12 + 16;
  if (!(colPitch > 0)) return;
  const startX = event.clientX;
  const startY = event.clientY;
  const handle = event.currentTarget;
  try {
    handle.setPointerCapture(event.pointerId);
  } catch {
    // capture is optional
  }
  let next = { ...placement };
  let changed = false;
  const onMove = (moveEvent) => {
    const dx = moveEvent.clientX - startX;
    const dy = moveEvent.clientY - startY;
    if (mode === "move") {
      const col = clamp(placement.col + Math.round(dx / colPitch), 1, 13 - placement.w);
      const row = Math.max(1, placement.row + Math.round(dy / 64));
      next = { ...placement, col, row };
    } else {
      const w = clamp(placement.w + Math.round(dx / colPitch), 1, 13 - placement.col);
      const h = Math.max(1, placement.h + Math.round(dy / 64));
      next = { ...placement, w, h };
    }
    item.style.gridColumn = `${next.col} / span ${next.w}`;
    item.style.gridRow = `${next.row} / span ${next.h}`;
    changed = next.col !== placement.col || next.row !== placement.row || next.w !== placement.w || next.h !== placement.h;
  };
  const finish = async (cancelled) => {
    win.removeEventListener("pointermove", onMove);
    win.removeEventListener("pointerup", onUp);
    win.removeEventListener("pointercancel", onCancel);
    try {
      handle.releasePointerCapture(event.pointerId);
    } catch {
      // ignore
    }
    if (cancelled || !changed) {
      if (changed) reloadCanvasOnly();
      return;
    }
    const result = await applyOp({ op: "update_item", path, col: next.col, row: next.row, w: next.w, h: next.h });
    if (result === null) reloadCanvasOnly();
  };
  const onUp = () => void finish(false);
  const onCancel = () => void finish(true);
  win.addEventListener("pointermove", onMove);
  win.addEventListener("pointerup", onUp);
  win.addEventListener("pointercancel", onCancel);
}

function reloadCanvasOnly() {
  canvasFrame.src = `/api/canvas?r=${encodeURIComponent(state.renderSeq)}&reset=${Date.now()}`;
}

async function addPaletteItem(kind, placement = null) {
  if (!state.active) {
    toast("Create or open a dashboard first", "error");
    return;
  }
  const op = { op: "add_item", kind };
  const tabId = getActiveTabId();
  if (tabId) op.tab_id = tabId;
  if (placement) Object.assign(op, placement);
  await applyOp(op);
}

function computeDrop(clientX, clientY, kind) {
  const frameRect = canvasFrame.getBoundingClientRect();
  if (clientX < frameRect.left || clientX > frameRect.right || clientY < frameRect.top || clientY > frameRect.bottom) return null;
  const doc = canvasFrame.contentDocument;
  if (!doc) return null;
  const grid = doc.querySelector(".dash-grid:not([hidden])");
  if (!grid) return null;
  const gridRect = grid.getBoundingClientRect();
  if (!(gridRect.width > 40)) return null;
  const colPitch = (gridRect.width - 11 * 16) / 12 + 16;
  const relativeX = clientX - frameRect.left - gridRect.left;
  const relativeY = clientY - frameRect.top - gridRect.top;
  if (relativeX < -8) return null;
  const col = clamp(Math.floor(relativeX / colPitch) + 1, 1, 12);
  const row = Math.max(1, Math.floor(Math.max(0, relativeY) / 64) + 1);
  const sizes = { kpi: { w: 2, h: 2 }, plot: { w: 6, h: 6 }, table: { w: 6, h: 6 }, markdown: { w: 6, h: 2 } };
  const size = sizes[kind] || { w: 6, h: 2 };
  const w = Math.min(size.w, 12);
  const finalCol = col + w - 1 > 12 ? 13 - w : col;
  const left = frameRect.left + gridRect.left + (finalCol - 1) * colPitch;
  const top = frameRect.top + gridRect.top + (row - 1) * 64;
  return {
    col: finalCol,
    row,
    w,
    h: size.h,
    left,
    top,
    width: w * colPitch - 16,
    height: size.h * 64 - 16,
  };
}

function updateDropMarker(result) {
  const marker = $("#canvas-drop-marker");
  if (!result) {
    marker.hidden = true;
    return;
  }
  marker.hidden = false;
  marker.style.left = result.left + "px";
  marker.style.top = result.top + "px";
  marker.style.width = Math.max(20, result.width) + "px";
  marker.style.height = Math.max(20, result.height) + "px";
}

function setupPaletteDrag() {
  for (const button of $$(".palette-item")) {
    const kind = button.dataset.addKind;
    button.addEventListener("click", () => {
      if (state.justDragged) return;
      void addPaletteItem(kind, null);
    });
    button.addEventListener("pointerdown", (event) => {
      if (event.button !== undefined && event.button !== 0) return;
      const startX = event.clientX;
      const startY = event.clientY;
      let dragging = false;
      const move = (moveEvent) => {
        if (!dragging && Math.hypot(moveEvent.clientX - startX, moveEvent.clientY - startY) > 6) {
          dragging = true;
          document.body.classList.add("palette-dragging");
          canvasFrame.style.pointerEvents = "none";
        }
        if (!dragging) return;
        state.dropResult = computeDrop(moveEvent.clientX, moveEvent.clientY, kind);
        updateDropMarker(state.dropResult);
      };
      const finish = async (upEvent) => {
        window.removeEventListener("pointermove", move);
        window.removeEventListener("pointerup", finish);
        window.removeEventListener("pointercancel", finish);
        if (!dragging) return;
        state.justDragged = true;
        setTimeout(() => { state.justDragged = false; }, 200);
        document.body.classList.remove("palette-dragging");
        canvasFrame.style.pointerEvents = "";
        const result = state.dropResult;
        state.dropResult = null;
        updateDropMarker(null);
        if (result && state.active) {
          await addPaletteItem(kind, { col: result.col, row: result.row, w: result.w, h: result.h });
        }
      };
      window.addEventListener("pointermove", move);
      window.addEventListener("pointerup", finish);
      window.addEventListener("pointercancel", finish);
    });
  }
}

// ---------------------------------------------------------------------------
// Static event wiring and boot
// ---------------------------------------------------------------------------

function bindStaticEvents() {
  $("#dashboard-picker").addEventListener("change", (event) => void openDashboard(event.target.value));
  $("#btn-new").addEventListener("click", openNewDialog);
  $("#btn-save").addEventListener("click", () => void saveDashboard());
  $("#btn-save-as").addEventListener("click", openSaveAsDialog);
  $("#btn-undo").addEventListener("click", undo);
  $("#btn-redo").addEventListener("click", redo);
  $("#btn-source-panel").addEventListener("click", () => {
    sourcePanel.hidden = !sourcePanel.hidden;
    if (!sourcePanel.hidden) sourceEditor.focus();
  });
  $("#btn-source-close").addEventListener("click", () => {
    sourcePanel.hidden = true;
  });
  $("#dash-title").addEventListener("change", (event) => {
    const value = event.target.value.trim();
    void applyOp({ op: "set_title", title: value });
  });
  $$("[data-close-dialog]").forEach((button) => {
    button.addEventListener("click", () => closeDialog(button.closest("dialog")));
  });
  $("#new-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const name = $("#new-name").value.trim();
    if (!name) return;
    const response = await api("/api/new", { method: "POST", body: { name } });
    if (!response.body.ok) {
      toast(response.body.error || "Could not create dashboard", "error");
      return;
    }
    closeDialog($("#new-dialog"));
    loadProjectState(response.body);
    toast(`Created ${response.body.active.path}`, "ok");
  });
  $("#saveas-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const name = $("#saveas-name").value.trim();
    if (!name) return;
    const ok = await saveDashboard(name, false);
    if (ok) closeDialog($("#saveas-dialog"));
  });
  $("#entity-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!state.entitySave) return;
    $("#entity-error").textContent = "";
    try {
      const ok = await state.entitySave(new FormData(event.target));
      if (ok !== false) closeDialog($("#entity-dialog"));
    } catch (error) {
      $("#entity-error").textContent = error.message || String(error);
    }
  });
  $("#btn-add-tab").addEventListener("click", () => {
    if (!state.active) return;
    const title = window.prompt("New tab title:", "Tab");
    if (title === null || !title.trim()) return;
    void applyOp({ op: "add_tab", title: title.trim() });
  });
  $("#btn-add-input").addEventListener("click", () => {
    if (!state.active) return;
    openParamDialog(null, { type: "select" });
  });
  $("#btn-add-model").addEventListener("click", () => {
    if (!state.active) return;
    openModelDialog(null, { sql: "", filter_by: [] });
  });
  $("#btn-add-metric").addEventListener("click", () => {
    if (!state.active) return;
    openMetricDialog(null, { model: "", expr: "", format: "", label: "" });
  });
  $("#btn-add-selection").addEventListener("click", () => {
    if (!state.active) return;
    openSelectionDialog(null, { from: "", on: "click", dimensions: [], mode: "replace", self: "keep", reset_on: [] });
  });
  $("#btn-add-source").addEventListener("click", openSourceDialog);
  $("#source-backend").addEventListener("change", () => renderSourceFields());
  $("#source-test-btn").addEventListener("click", () => void testSourceConnection());
  $("#source-form").addEventListener("submit", (event) => {
    event.preventDefault();
    void saveSourceForm();
  });
  $("#btn-import-csv").addEventListener("click", () => {
    if (!state.active) {
      toast("Create or open a dashboard before importing CSV data", "error");
      return;
    }
    openCsvDialog();
  });
  $("#csv-preview-btn").addEventListener("click", () => void previewCsvUpload());
  $("#csv-form").addEventListener("submit", (event) => {
    event.preventDefault();
    void importCsvFromDialog();
  });
  $("#btn-credentials").addEventListener("click", openCredentialsDialog);
  $("#credentials-form").addEventListener("submit", (event) => {
    event.preventDefault();
    void submitCredentials(event.target);
  });
  sourceEditor.addEventListener("input", () => {
    const now = Date.now();
    if (now - state.lastEditorRecord > 700) pushUndo();
    state.lastEditorRecord = now;
    state.text = sourceEditor.value;
    updateDirty();
    updateTopbar();
    scheduleRender(360);
  });
  sourceEditor.addEventListener("keyup", updateSourcePosition);
  sourceEditor.addEventListener("click", updateSourcePosition);
  window.addEventListener("resize", () => updateDropMarker(state.dropResult));
  window.addEventListener("beforeunload", (event) => {
    if (isDirty()) {
      event.preventDefault();
      event.returnValue = "";
      return "";
    }
    return undefined;
  });
  document.addEventListener("keydown", (event) => {
    const mod = event.ctrlKey || event.metaKey;
    if (!mod) return;
    const key = event.key.toLowerCase();
    if (key === "s") {
      event.preventDefault();
      if (event.shiftKey) openSaveAsDialog();
      else void saveDashboard();
      return;
    }
    const dialogOpen = Boolean(document.querySelector("dialog[open]"));
    if (dialogOpen) return;
    if (key === "z" && !event.shiftKey) {
      event.preventDefault();
      undo();
    } else if ((key === "z" && event.shiftKey) || key === "y") {
      event.preventDefault();
      redo();
    }
  });
  canvasFrame.addEventListener("load", setupCanvasFrame);
}

function updateSourcePosition() {
  const pos = sourceEditor.selectionStart || 0;
  const before = sourceEditor.value.slice(0, pos).split("\n");
  $("#source-position").textContent = `Ln ${before.length}, Col ${before[before.length - 1].length + 1}`;
}

async function init() {
  bindStaticEvents();
  setupAutocomplete(sourceEditor, sqlSuggestions);
  setupPaletteDrag();
  try {
    await refreshProjectState();
  } catch (error) {
    setStatus("Could not load project", "error");
    toast(error.message || String(error), "error");
  }
}

void init();
