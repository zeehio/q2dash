// Offline cross-filter layer for the Palmer Penguins showcase.
//
// The static q2dash render is complete HTML/SVG with no server. This script
// embeds the same 344 observations and mirrors the two selections declared in
// examples/penguins.qmd:
//   species_pick: click a scatter point (dimensions: [species], self: highlight)
//   island_pick:  click an island bar  (dimensions: [island],  self: highlight)
// Both selections use mode: toggle, so clicking another mark adds its value
// (for example Adelie + Gentoo) and clicking an already-selected value removes
// it. Source components highlight while other views filter to the selection.
(function () {
  "use strict";

  const payloadElement = document.getElementById("dash-penguins-data");
  if (!payloadElement) return;
  const payload = JSON.parse(payloadElement.textContent || "{}");
  const columns = payload.columns || [];
  const rows = (payload.rows || []).map((values) =>
    Object.fromEntries(columns.map((column, index) => [column, values[index]])),
  );

  const SPECIES_ORDER = ["Adelie", "Chinstrap", "Gentoo"];
  const ISLAND_ORDER = ["Biscoe", "Dream", "Torgersen"];
  const ALL_YEARS = ["2007", "2008", "2009"];
  const COLORS = {
    Adelie: "#0067a5",
    Chinstrap: "#f38400",
    Gentoo: "#008856",
  };
  const FALLBACK_COLOR = "#6b7280";
  const FONT = "system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif";
  const AXIS_TEXT = "#4d4d4d";
  const GRID = "#ffffff";
  const PLOT_BG = "#ebebeb";
  const state = {
    species: new Set(),
    island: new Set(),
    sex: "",
    years: new Set(ALL_YEARS),
  };

  const hasValue = (value) =>
    value !== null && value !== undefined && value !== "" && value !== "NA";
  const toNumber = (value) => {
    if (!hasValue(value)) return null;
    const number = Number(value);
    return Number.isFinite(number) ? number : null;
  };
  const matchesFilters = (row, options = {}) => {
    const useSpecies = options.species !== false;
    const useIsland = options.island !== false;
    const useSex = options.sex !== false;
    const useYear = options.year !== false;
    if (useSpecies && state.species.size && !state.species.has(row.species)) return false;
    if (useIsland && state.island.size && !state.island.has(row.island)) return false;
    if (useSex && state.sex && row.sex !== state.sex) return false;
    if (useYear && !state.years.has(String(row.year))) return false;
    return true;
  };
  const toggleValue = (set, value) => {
    if (set.has(value)) set.delete(value);
    else set.add(value);
  };
  const sortedValues = (set, order) => {
    const rank = (value) => {
      const index = order.indexOf(value);
      return index < 0 ? order.length : index;
    };
    return [...set].sort((left, right) => rank(left) - rank(right) || left.localeCompare(right));
  };
  const hasSelection = () =>
    state.species.size > 0 ||
    state.island.size > 0 ||
    state.sex !== "" ||
    state.years.size !== ALL_YEARS.length;
  const speciesColor = (species) => COLORS[species] || FALLBACK_COLOR;
  const escapeXml = (value) =>
    String(value)
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;");
  const component = (id) =>
    document.querySelector(`.component-output[data-component="${id}"]`);

  // Source downloads: plain files plus a tiny stored-ZIP writer (no server or
  // third-party library needed to hand the audience the QMD/SQL/JS sources).
  const sourcePayloadElement = document.getElementById("dash-penguins-sources");
  const sourceFiles = sourcePayloadElement
    ? JSON.parse(sourcePayloadElement.textContent || "{}").files || []
    : [];
  const CRC_TABLE = (() => {
    const table = new Uint32Array(256);
    for (let n = 0; n < 256; n += 1) {
      let value = n;
      for (let k = 0; k < 8; k += 1) {
        value = value & 1 ? 0xedb88320 ^ (value >>> 1) : value >>> 1;
      }
      table[n] = value >>> 0;
    }
    return table;
  })();
  function crc32(bytes) {
    let crc = 0xffffffff;
    for (const byte of bytes) crc = CRC_TABLE[(crc ^ byte) & 0xff] ^ (crc >>> 8);
    return (crc ^ 0xffffffff) >>> 0;
  }
  function createZip(files) {
    const encoder = new TextEncoder();
    const localParts = [];
    const centralParts = [];
    let offset = 0;
    for (const file of files) {
      const nameBytes = encoder.encode(file.name);
      const dataBytes = encoder.encode(file.content);
      const checksum = crc32(dataBytes);
      const local = new Uint8Array(30 + nameBytes.length);
      const localView = new DataView(local.buffer);
      localView.setUint32(0, 0x04034b50, true);
      localView.setUint16(4, 20, true);
      localView.setUint16(6, 0x0800, true); // UTF-8 names
      localView.setUint16(10, 0, true); // stored (no compression)
      localView.setUint16(12, 0x21, true); // 1980-01-01
      localView.setUint32(14, checksum, true);
      localView.setUint32(18, dataBytes.length, true);
      localView.setUint32(22, dataBytes.length, true);
      localView.setUint16(26, nameBytes.length, true);
      local.set(nameBytes, 30);
      localParts.push(local, dataBytes);

      const central = new Uint8Array(46 + nameBytes.length);
      const centralView = new DataView(central.buffer);
      centralView.setUint32(0, 0x02014b50, true);
      centralView.setUint16(4, 20, true);
      centralView.setUint16(6, 20, true);
      centralView.setUint16(8, 0x0800, true);
      centralView.setUint16(12, 0, true);
      centralView.setUint16(14, 0x21, true);
      centralView.setUint32(16, checksum, true);
      centralView.setUint32(20, dataBytes.length, true);
      centralView.setUint32(24, dataBytes.length, true);
      centralView.setUint16(28, nameBytes.length, true);
      centralView.setUint32(42, offset, true);
      central.set(nameBytes, 46);
      centralParts.push(central);
      offset += local.length + dataBytes.length;
    }
    let centralSize = 0;
    for (const part of centralParts) centralSize += part.length;
    const end = new Uint8Array(22);
    const endView = new DataView(end.buffer);
    endView.setUint32(0, 0x06054b50, true);
    endView.setUint16(8, files.length, true);
    endView.setUint16(10, files.length, true);
    endView.setUint32(12, centralSize, true);
    endView.setUint32(16, offset, true);
    const out = new Uint8Array(offset + centralSize + end.length);
    let position = 0;
    for (const part of [...localParts, ...centralParts, end]) {
      out.set(part, position);
      position += part.length;
    }
    return out;
  }
  function downloadBytes(filename, content, type) {
    const bytes = typeof content === "string" ? new TextEncoder().encode(content) : content;
    const blob = new Blob([bytes], { type });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = filename;
    anchor.style.display = "none";
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 4000);
  }

  function formatInt(value) {
    if (value === null || !Number.isFinite(value)) return "—";
    return Math.round(value).toLocaleString("en-US");
  }
  function formatOne(value) {
    if (value === null || !Number.isFinite(value)) return "—";
    return value.toFixed(1);
  }
  function setKpi(name, text) {
    const element = document.querySelector(
      `[data-metric="${name}"] .kpi-value`,
    );
    if (element) element.textContent = text;
  }
  function averageOf(data, key) {
    let total = 0;
    let count = 0;
    for (const row of data) {
      const value = toNumber(row[key]);
      if (value === null) continue;
      total += value;
      count += 1;
    }
    return count ? total / count : null;
  }
  function niceAxis(maxValue, targetTicks = 4) {
    if (!Number.isFinite(maxValue) || maxValue <= 0) {
      return { max: 1, ticks: [0, 1] };
    }
    const rawStep = maxValue / targetTicks;
    const magnitude = Math.pow(10, Math.floor(Math.log10(rawStep)));
    const normalized = rawStep / magnitude;
    const factor = normalized <= 1 ? 1 : normalized <= 2 ? 2 : normalized <= 5 ? 5 : 10;
    const step = factor * magnitude;
    const max = Math.ceil(maxValue / step) * step;
    const ticks = [];
    for (let value = 0; value <= max + step * 0.001; value += step) {
      ticks.push(Math.round(value * 1000) / 1000);
    }
    return { max, ticks };
  }

  function svgOpen(width, height) {
    return (
      `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" ` +
      `viewBox="0 0 ${width} ${height}" role="img" font-family="${FONT}" font-size="12">`
    );
  }
  function emptyChart(host, message) {
    host.innerHTML =
      svgOpen(900, 300) +
      `<rect width="900" height="300" fill="#ffffff"/>` +
      `<text x="450" y="150" text-anchor="middle" fill="${AXIS_TEXT}" font-size="14">${escapeXml(message)}</text></svg>`;
  }
  function axisText(x, y, text, extra = "") {
    return `<text x="${x.toFixed(1)}" y="${y.toFixed(1)}" fill="${AXIS_TEXT}"${extra}>${escapeXml(text)}</text>`;
  }
  function bindActivate(element, handler) {
    element.addEventListener("click", handler);
    element.addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        handler(event);
      }
    });
  }

  // ---------------------------------------------------------------------
  // Toolbar + chips
  // ---------------------------------------------------------------------
  let toolbar = null;
  let chipHost = null;
  let clearButton = null;
  let hint = null;
  const selectorElements = { sex: null, year: null };

  function setupSelectors() {
    const sex = document.querySelector('select[data-param="sex_filter"]');
    if (sex) {
      sex.disabled = false;
      selectorElements.sex = sex;
      state.sex = sex.value && sex.value !== "all" ? sex.value : "";
      sex.addEventListener("change", () => {
        state.sex = sex.value === "all" ? "" : sex.value;
        renderAll();
      });
    }
    const year = document.querySelector('select[data-param="year_filter"]');
    if (year) {
      year.disabled = false;
      selectorElements.year = year;
      const selectedYears = () =>
        new Set(
          Array.from(year.options)
            .filter((option) => option.selected)
            .map((option) => option.value),
        );
      state.years = selectedYears();
      year.addEventListener("change", () => {
        state.years = selectedYears();
        renderAll();
      });
    }
  }

  function syncSelectors() {
    if (selectorElements.sex) selectorElements.sex.value = state.sex || "all";
    if (selectorElements.year) {
      for (const option of selectorElements.year.options) {
        option.selected = state.years.has(option.value);
      }
    }
  }

  function setupToolbar() {
    toolbar = document.createElement("div");
    toolbar.className = "dash-toolbar dash-offline-toolbar";
    chipHost = document.createElement("span");
    chipHost.className = "dash-chips";
    chipHost.setAttribute("data-selection-chips", "");
    clearButton = document.createElement("button");
    clearButton.type = "button";
    clearButton.setAttribute("data-clear-selections", "");
    clearButton.textContent = "Clear filters";
    clearButton.addEventListener("click", () => {
      state.species.clear();
      state.island.clear();
      state.sex = "";
      state.years = new Set(ALL_YEARS);
      renderAll();
    });
    hint = document.createElement("span");
    hint.className = "dash-offline-hint";
    hint.setAttribute("aria-live", "polite");
    toolbar.append(chipHost, clearButton, hint);

    if (sourceFiles.length) {
      const downloads = document.createElement("span");
      downloads.className = "dash-offline-downloads";
      const addDownload = (label, filename, payload, type) => {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = label;
        button.addEventListener("click", () => {
          const content = typeof payload === "function" ? payload() : payload;
          downloadBytes(filename, content, type);
        });
        downloads.appendChild(button);
      };
      const qmd = sourceFiles.find((file) => file.name.endsWith(".qmd"));
      const sql = sourceFiles.find((file) => file.name.endsWith(".sql"));
      if (qmd) {
        addDownload("Download .qmd", qmd.name.split("/").pop(), qmd.content, "text/markdown");
      }
      if (sql) {
        addDownload("Download .sql", sql.name.split("/").pop(), sql.content, "application/sql");
      }
      addDownload(
        "Download source .zip",
        "penguins-dashboard-source.zip",
        () => createZip(sourceFiles),
        "application/zip",
      );
      toolbar.appendChild(downloads);
    }
    const layout = document.querySelector(".layout");
    if (layout && layout.parentNode) {
      layout.parentNode.insertBefore(toolbar, layout);
    } else {
      document.body.prepend(toolbar);
    }
  }

  function addChip(label, value, onRemove) {
    const chip = document.createElement("span");
    chip.className = "dash-chip";
    chip.appendChild(document.createTextNode(`${label}: ${value}`));
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "×";
    remove.setAttribute("aria-label", `Remove ${label} filter`);
    remove.addEventListener("click", onRemove);
    chip.appendChild(remove);
    chipHost.appendChild(chip);
  }

  function renderToolbar(filteredCount) {
    chipHost.textContent = "";
    if (state.species.size) {
      addChip(
        "species",
        sortedValues(state.species, SPECIES_ORDER).join(", "),
        () => {
          state.species.clear();
          renderAll();
        },
      );
    }
    if (state.island.size) {
      addChip(
        "island",
        sortedValues(state.island, ISLAND_ORDER).join(", "),
        () => {
          state.island.clear();
          renderAll();
        },
      );
    }
    if (state.sex) {
      addChip("sex", state.sex, () => {
        state.sex = "";
        renderAll();
      });
    }
    if (state.years.size !== ALL_YEARS.length) {
      const label = state.years.size
        ? sortedValues(state.years, ALL_YEARS).join(", ")
        : "none";
      addChip("year", label, () => {
        state.years = new Set(ALL_YEARS);
        renderAll();
      });
    }
    clearButton.disabled = !hasSelection();
    hint.textContent = !hasSelection()
      ? "Click scatter points or island bars to cross-filter; use the Sex and Years selectors in the sidebar."
      : `Showing ${formatInt(filteredCount)} of ${formatInt(rows.length)} penguins.`;
  }

  // ---------------------------------------------------------------------
  // KPIs and tables
  // ---------------------------------------------------------------------
  function renderKpis(filtered) {
    const species = new Set(filtered.map((row) => row.species).filter(hasValue));
    const islands = new Set(filtered.map((row) => row.island).filter(hasValue));
    setKpi("penguins", formatInt(filtered.length));
    setKpi("species_count", formatInt(species.size));
    setKpi("island_count", formatInt(islands.size));
    setKpi("avg_mass", formatInt(averageOf(filtered, "body_mass_g")));
    setKpi("avg_flipper", formatInt(averageOf(filtered, "flipper_length_mm")));
  }

  function tableHtml(headers, bodyRows) {
    return (
      "<table><thead><tr>" +
      headers.map((header) => `<th>${escapeXml(header)}</th>`).join("") +
      "</tr></thead><tbody>" +
      bodyRows
        .map(
          (row) =>
            "<tr>" +
            row.map((cell) => `<td>${escapeXml(cell)}</td>`).join("") +
            "</tr>",
        )
        .join("") +
      "</tbody></table>"
    );
  }

  function renderSummaryTable(filtered) {
    const host = component("summary_table");
    if (!host) return;
    const groups = new Map();
    for (const row of filtered) {
      if (!hasValue(row.species) || !hasValue(row.sex)) continue;
      const key = `${row.species}\u0000${row.sex}`;
      if (!groups.has(key)) {
        groups.set(key, {
          species: row.species,
          sex: row.sex,
          count: 0,
          mass: 0,
          massCount: 0,
          bill: 0,
          billCount: 0,
          flipper: 0,
          flipperCount: 0,
        });
      }
      const group = groups.get(key);
      group.count += 1;
      for (const [property, column] of [
        ["mass", "body_mass_g"],
        ["bill", "bill_length_mm"],
        ["flipper", "flipper_length_mm"],
      ]) {
        const value = toNumber(row[column]);
        if (value !== null) {
          group[property] += value;
          group[`${property}Count`] += 1;
        }
      }
    }
    const speciesRank = (species) => {
      const index = SPECIES_ORDER.indexOf(species);
      return index < 0 ? SPECIES_ORDER.length : index;
    };
    const entries = [...groups.values()].sort(
      (left, right) =>
        speciesRank(left.species) - speciesRank(right.species) ||
        left.species.localeCompare(right.species) ||
        left.sex.localeCompare(right.sex),
    );
    const bodyRows = entries.map((group) => [
      group.species,
      group.sex,
      String(group.count),
      group.massCount ? formatInt(group.mass / group.massCount) : "—",
      group.billCount ? formatOne(group.bill / group.billCount) : "—",
      group.flipperCount ? formatOne(group.flipper / group.flipperCount) : "—",
    ]);
    if (!bodyRows.length) {
      bodyRows.push(["No penguins match these filters.", "", "", "", "", ""]);
    }
    host.innerHTML = tableHtml(
      ["species", "sex", "penguins", "avg_mass_g", "avg_bill_mm", "avg_flipper_mm"],
      bodyRows,
    );
  }

  function renderHeaviestTable(filtered) {
    const host = component("heaviest");
    if (!host) return;
    const heaviest = filtered
      .filter((row) => toNumber(row.body_mass_g) !== null)
      .sort((left, right) => right.body_mass_g - left.body_mass_g)
      .slice(0, 10);
    const bodyRows = heaviest.map((row) => [
      row.species,
      row.island,
      hasValue(row.sex) ? row.sex : "—",
      String(row.year),
      formatInt(row.body_mass_g),
      formatInt(row.flipper_length_mm),
      formatOne(row.bill_length_mm),
      formatOne(row.bill_depth_mm),
    ]);
    if (!bodyRows.length) {
      bodyRows.push(["No penguins match these filters.", "", "", "", "", "", "", ""]);
    }
    host.innerHTML = tableHtml(
      [
        "species",
        "island",
        "sex",
        "year",
        "body_mass_g",
        "flipper_length_mm",
        "bill_length_mm",
        "bill_depth_mm",
      ],
      bodyRows,
    );
  }

  // ---------------------------------------------------------------------
  // Scatter: source of species_pick (self: highlight)
  // ---------------------------------------------------------------------
  function renderScatter() {
    const host = component("scatter");
    if (!host) return;
    // Source component: filtered only by the *other* selection (island) and
    // highlights the selected species instead of removing it.
    const data = rows
      .filter((row) => matchesFilters(row, { species: false }))
      .filter(
        (row) => toNumber(row.bill_length_mm) !== null && toNumber(row.bill_depth_mm) !== null,
      );
    const width = 900;
    const height = 420;
    const margin = { left: 66, right: 150, top: 18, bottom: 56 };
    const plotWidth = width - margin.left - margin.right;
    const plotHeight = height - margin.top - margin.bottom;
    const xMin = 32;
    const xMax = 60;
    const yMin = 13;
    const yMax = 21.5;
    const sx = (value) =>
      margin.left + ((value - xMin) / (xMax - xMin)) * plotWidth;
    const sy = (value) =>
      margin.top + plotHeight - ((value - yMin) / (yMax - yMin)) * plotHeight;

    let out = svgOpen(width, height);
    out += `<rect width="${width}" height="${height}" fill="#ffffff"/>`;
    out += `<rect x="${margin.left}" y="${margin.top}" width="${plotWidth}" height="${plotHeight}" fill="${PLOT_BG}"/>`;
    for (const tick of [35, 40, 45, 50, 55, 60]) {
      const x = sx(tick);
      out += `<line x1="${x.toFixed(1)}" y1="${margin.top}" x2="${x.toFixed(1)}" y2="${margin.top + plotHeight}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(x, margin.top + plotHeight + 18, String(tick), ' text-anchor="middle"');
    }
    for (const tick of [14, 16, 18, 20]) {
      const y = sy(tick);
      out += `<line x1="${margin.left}" y1="${y.toFixed(1)}" x2="${margin.left + plotWidth}" y2="${y.toFixed(1)}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(margin.left - 8, y + 4, String(tick), ' text-anchor="end"');
    }
    out += axisText(
      margin.left + plotWidth / 2,
      height - 14,
      "bill_length_mm",
      ' text-anchor="middle"',
    );
    out += `<text x="16" y="${(margin.top + plotHeight / 2).toFixed(1)}" fill="${AXIS_TEXT}" text-anchor="middle" transform="rotate(-90 16 ${(margin.top + plotHeight / 2).toFixed(1)})">bill_depth_mm</text>`;

    for (const row of data) {
      const species = row.species;
      const billLength = row.bill_length_mm;
      const billDepth = row.bill_depth_mm;
      const selected = state.species.has(species);
      const dimmed = state.species.size > 0 && !selected;
      const opacity = dimmed ? 0.14 : selected ? 1 : 0.82;
      const action = selected ? "click to remove species filter" : "click to add species filter";
      const label = `${species}: bill length ${billLength.toFixed(1)} mm, bill depth ${billDepth.toFixed(1)} mm — ${action}`;
      out +=
        `<circle cx="${sx(billLength).toFixed(1)}" cy="${sy(billDepth).toFixed(1)}" r="4.5" ` +
        `fill="${speciesColor(species)}" fill-opacity="${opacity}" class="dash-offline-point${selected ? " dash-offline-selected" : ""}" ` +
        `data-species="${escapeXml(species)}" tabindex="0" role="button" aria-pressed="${selected}" aria-label="${escapeXml(label)}">` +
        `<title>${escapeXml(label)}</title></circle>`;
    }

    const legendX = margin.left + plotWidth + 24;
    out += axisText(legendX, 52, "species");
    SPECIES_ORDER.forEach((species, index) => {
      const y = 76 + index * 26;
      const dim = state.species.size > 0 && !state.species.has(species);
      out += `<circle cx="${legendX + 7}" cy="${y - 4}" r="5" fill="${speciesColor(species)}"${dim ? ' fill-opacity="0.25"' : ""}/>`;
      out += `<text x="${legendX + 20}" y="${y}" fill="${AXIS_TEXT}"${dim ? ' fill-opacity="0.45"' : ""}>${escapeXml(species)}</text>`;
    });
    out += "</svg>";
    host.innerHTML = out;

    for (const point of host.querySelectorAll("circle[data-species]")) {
      const species = point.getAttribute("data-species");
      bindActivate(point, () => {
        toggleValue(state.species, species);
        renderAll();
      });
    }
  }

  // ---------------------------------------------------------------------
  // Island stacked bars: source of island_pick (self: highlight)
  // ---------------------------------------------------------------------
  function renderIslandBar() {
    const host = component("island_bar");
    if (!host) return;
    // Source component: filtered only by the other selection (species).
    const data = rows.filter((row) => matchesFilters(row, { island: false }));
    const counts = new Map(
      ISLAND_ORDER.map((island) => [island, Object.fromEntries(SPECIES_ORDER.map((species) => [species, 0]))]),
    );
    for (const row of data) {
      const forIsland = counts.get(row.island);
      if (!forIsland) continue;
      if (row.species in forIsland) forIsland[row.species] += 1;
    }
    const totals = ISLAND_ORDER.map((island) =>
      SPECIES_ORDER.reduce((sum, species) => sum + counts.get(island)[species], 0),
    );
    const axis = niceAxis(Math.max(1, ...totals), 4);
    const width = 900;
    const height = 420;
    const margin = { left: 66, right: 150, top: 18, bottom: 56 };
    const plotWidth = width - margin.left - margin.right;
    const plotHeight = height - margin.top - margin.bottom;
    const band = plotWidth / ISLAND_ORDER.length;
    const barWidth = Math.min(140, band * 0.6);
    const yFor = (value) => margin.top + plotHeight - (value / axis.max) * plotHeight;

    let out = svgOpen(width, height);
    out += `<rect width="${width}" height="${height}" fill="#ffffff"/>`;
    out += `<rect x="${margin.left}" y="${margin.top}" width="${plotWidth}" height="${plotHeight}" fill="${PLOT_BG}"/>`;
    for (const tick of axis.ticks) {
      const y = yFor(tick);
      out += `<line x1="${margin.left}" y1="${y.toFixed(1)}" x2="${margin.left + plotWidth}" y2="${y.toFixed(1)}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(margin.left - 8, y + 4, formatInt(tick), ' text-anchor="end"');
    }
    out += axisText(margin.left + plotWidth / 2, height - 14, "island", ' text-anchor="middle"');
    out += `<text x="16" y="${(margin.top + plotHeight / 2).toFixed(1)}" fill="${AXIS_TEXT}" text-anchor="middle" transform="rotate(-90 16 ${(margin.top + plotHeight / 2).toFixed(1)})">penguins</text>`;

    ISLAND_ORDER.forEach((island, islandIndex) => {
      const center = margin.left + band * (islandIndex + 0.5);
      const x = center - barWidth / 2;
      let cumulative = 0;
      const islandSelected = state.island.has(island);
      const islandDimmed = state.island.size > 0 && !islandSelected;
      for (const species of SPECIES_ORDER) {
        const count = counts.get(island)[species];
        if (!count) continue;
        const yTop = yFor(cumulative + count);
        const yBottom = yFor(cumulative);
        cumulative += count;
        const action = islandSelected ? "click to remove island filter" : "click to add island filter";
        const label = `${island} · ${species}: ${count} penguins — ${action}`;
        out +=
          `<rect x="${x.toFixed(1)}" y="${yTop.toFixed(1)}" width="${barWidth.toFixed(1)}" height="${Math.max(0, yBottom - yTop).toFixed(1)}" ` +
          `fill="${speciesColor(species)}" fill-opacity="${islandDimmed ? 0.2 : 0.9}" class="dash-offline-bar${islandSelected ? " dash-offline-selected" : ""}" ` +
          `data-island="${escapeXml(island)}" tabindex="0" role="button" aria-pressed="${islandSelected}" aria-label="${escapeXml(label)}">` +
          `<title>${escapeXml(label)}</title></rect>`;
      }
      out += axisText(center, height - 36, island, ' text-anchor="middle"');
      out += axisText(center, height - 20, String(totals[islandIndex]), ' text-anchor="middle"');
    });

    const legendX = margin.left + plotWidth + 24;
    out += axisText(legendX, 52, "species");
    SPECIES_ORDER.forEach((species, index) => {
      const y = 76 + index * 26;
      const dim = state.species.size > 0 && !state.species.has(species);
      out += `<rect x="${legendX}" y="${y - 10}" width="12" height="12" fill="${speciesColor(species)}"${dim ? ' fill-opacity="0.25"' : ""}/>`;
      out += `<text x="${legendX + 20}" y="${y}" fill="${AXIS_TEXT}"${dim ? ' fill-opacity="0.45"' : ""}>${escapeXml(species)}</text>`;
    });
    out += "</svg>";
    host.innerHTML = out;

    for (const bar of host.querySelectorAll("rect[data-island]")) {
      const island = bar.getAttribute("data-island");
      bindActivate(bar, () => {
        toggleValue(state.island, island);
        renderAll();
      });
    }
  }

  // ---------------------------------------------------------------------
  // Body mass by species boxplot (filtered by both selections)
  // ---------------------------------------------------------------------
  function quantile(sorted, fraction) {
    const position = fraction * (sorted.length - 1);
    const lower = Math.floor(position);
    const upper = Math.ceil(position);
    if (lower === upper) return sorted[lower];
    return sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower);
  }
  function boxStats(values) {
    const sorted = [...values].sort((left, right) => left - right);
    const count = sorted.length;
    const q1 = quantile(sorted, 0.25);
    const median = quantile(sorted, 0.5);
    const q3 = quantile(sorted, 0.75);
    const iqr = q3 - q1;
    const lower = Math.max(sorted[0], q1 - 1.5 * iqr);
    const upper = Math.min(sorted[count - 1], q3 + 1.5 * iqr);
    const outliers = sorted.filter((value) => value < lower || value > upper);
    return { count, q1, median, q3, lower, upper, outliers };
  }
  function renderMassBox(filtered) {
    const host = component("mass_box");
    if (!host) return;
    const groups = SPECIES_ORDER.map((species) => {
      const values = filtered
        .filter((row) => row.species === species)
        .map((row) => toNumber(row.body_mass_g))
        .filter((value) => value !== null);
      return { species, values };
    }).filter((group) => group.values.length > 0);
    if (!groups.length) {
      emptyChart(host, "No penguins match these filters.");
      return;
    }
    const width = 900;
    const height = 420;
    const margin = { left: 86, right: 32, top: 24, bottom: 62 };
    const plotWidth = width - margin.left - margin.right;
    const plotHeight = height - margin.top - margin.bottom;
    const yMin = 2500;
    const yMax = 6500;
    const yTicks = [2500, 3000, 3500, 4000, 4500, 5000, 5500, 6000, 6500];
    const sy = (value) =>
      margin.top + plotHeight - ((value - yMin) / (yMax - yMin)) * plotHeight;
    const band = plotWidth / groups.length;
    const boxWidth = Math.min(120, band * 0.42);
    const stroke = "#333333";

    let out = svgOpen(width, height);
    out += `<rect width="${width}" height="${height}" fill="#ffffff"/>`;
    out += `<rect x="${margin.left}" y="${margin.top}" width="${plotWidth}" height="${plotHeight}" fill="${PLOT_BG}"/>`;
    for (const tick of yTicks) {
      const y = sy(tick);
      out += `<line x1="${margin.left}" y1="${y.toFixed(1)}" x2="${margin.left + plotWidth}" y2="${y.toFixed(1)}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(margin.left - 8, y + 4, formatInt(tick), ' text-anchor="end"');
    }
    out += axisText(margin.left + plotWidth / 2, height - 14, "species", ' text-anchor="middle"');
    out += `<text x="16" y="${(margin.top + plotHeight / 2).toFixed(1)}" fill="${AXIS_TEXT}" text-anchor="middle" transform="rotate(-90 16 ${(margin.top + plotHeight / 2).toFixed(1)})">body_mass_g</text>`;

    groups.forEach((group, index) => {
      const stats = boxStats(group.values);
      const center = margin.left + band * (index + 0.5);
      const color = speciesColor(group.species);
      const boxLeft = center - boxWidth / 2;
      const yQ1 = sy(stats.q1);
      const yQ3 = sy(stats.q3);
      const yLower = sy(stats.lower);
      const yUpper = sy(stats.upper);
      const yMedian = sy(stats.median);
      const summary = `${group.species}: n=${stats.count}, min=${formatInt(group.values.reduce((a, b) => Math.min(a, b)))}, Q1=${formatInt(stats.q1)}, median=${formatInt(stats.median)}, Q3=${formatInt(stats.q3)}, max=${formatInt(group.values.reduce((a, b) => Math.max(a, b)))}`;

      // Whisker stem and caps.
      out += `<line x1="${center.toFixed(1)}" y1="${yLower.toFixed(1)}" x2="${center.toFixed(1)}" y2="${yUpper.toFixed(1)}" stroke="${stroke}" stroke-width="1.6"/>`;
      const cap = boxWidth * 0.26;
      out += `<line x1="${(center - cap).toFixed(1)}" y1="${yLower.toFixed(1)}" x2="${(center + cap).toFixed(1)}" y2="${yLower.toFixed(1)}" stroke="${stroke}" stroke-width="1.6"/>`;
      out += `<line x1="${(center - cap).toFixed(1)}" y1="${yUpper.toFixed(1)}" x2="${(center + cap).toFixed(1)}" y2="${yUpper.toFixed(1)}" stroke="${stroke}" stroke-width="1.6"/>`;
      // Interquartile box.
      out += `<rect x="${boxLeft.toFixed(1)}" y="${yQ3.toFixed(1)}" width="${boxWidth.toFixed(1)}" height="${Math.max(1, yQ1 - yQ3).toFixed(1)}" fill="${color}" fill-opacity="0.65" stroke="${stroke}" stroke-width="1.3"><title>${escapeXml(summary)}</title></rect>`;
      // Median.
      out += `<line x1="${boxLeft.toFixed(1)}" y1="${yMedian.toFixed(1)}" x2="${(boxLeft + boxWidth).toFixed(1)}" y2="${yMedian.toFixed(1)}" stroke="${stroke}" stroke-width="2.8"/>`;
      // Outliers.
      for (const value of stats.outliers) {
        const label = `${group.species} outlier: ${formatInt(value)} g`;
        out += `<circle cx="${center.toFixed(1)}" cy="${sy(value).toFixed(1)}" r="4.2" fill="${color}" fill-opacity="0.85" stroke="${stroke}" stroke-width="0.9"><title>${escapeXml(label)}</title></circle>`;
      }
      out += axisText(center, margin.top + plotHeight + 22, group.species, ' text-anchor="middle"');
      out += axisText(center, margin.top + plotHeight + 40, `n = ${stats.count}`, ' text-anchor="middle" fill-opacity="0.75"');
    });
    out += "</svg>";
    host.innerHTML = out;
  }

  // ---------------------------------------------------------------------
  // Average flipper length by year and species (filtered by both selections)
  // ---------------------------------------------------------------------
  function renderYearTrend(filtered) {
    const host = component("year_trend");
    if (!host) return;
    const years = [2007, 2008, 2009];
    const data = filtered.filter(
      (row) => toNumber(row.flipper_length_mm) !== null && years.includes(Number(row.year)),
    );
    const series = [];
    for (const species of SPECIES_ORDER) {
      const points = [];
      for (const year of years) {
        const values = data
          .filter((row) => row.species === species && Number(row.year) === year)
          .map((row) => row.flipper_length_mm);
        if (values.length) {
          points.push({
            year,
            value: values.reduce((sum, value) => sum + value, 0) / values.length,
          });
        }
      }
      if (points.length) series.push({ species, points });
    }
    if (!series.length) {
      emptyChart(host, "No penguins match these filters.");
      return;
    }
    const yMin = 170;
    const yMax = 230;
    const width = 900;
    const height = 420;
    const margin = { left: 78, right: 150, top: 22, bottom: 56 };
    const plotWidth = width - margin.left - margin.right;
    const plotHeight = height - margin.top - margin.bottom;
    const sx = (year) =>
      margin.left + ((year - years[0]) / (years[years.length - 1] - years[0])) * plotWidth;
    const sy = (value) =>
      margin.top + plotHeight - ((value - yMin) / (yMax - yMin)) * plotHeight;

    let out = svgOpen(width, height);
    out += `<rect width="${width}" height="${height}" fill="#ffffff"/>`;
    out += `<rect x="${margin.left}" y="${margin.top}" width="${plotWidth}" height="${plotHeight}" fill="${PLOT_BG}"/>`;
    for (const tick of [180, 190, 200, 210, 220]) {
      const y = sy(tick);
      out += `<line x1="${margin.left}" y1="${y.toFixed(1)}" x2="${margin.left + plotWidth}" y2="${y.toFixed(1)}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(margin.left - 8, y + 4, String(tick), ' text-anchor="end"');
    }
    for (const year of years) {
      const x = sx(year);
      out += `<line x1="${x.toFixed(1)}" y1="${margin.top}" x2="${x.toFixed(1)}" y2="${margin.top + plotHeight}" stroke="${GRID}" stroke-width="0.6"/>`;
      out += axisText(x, margin.top + plotHeight + 20, String(year), ' text-anchor="middle"');
    }
    out += axisText(margin.left + plotWidth / 2, height - 14, "year", ' text-anchor="middle"');
    out += `<text x="16" y="${(margin.top + plotHeight / 2).toFixed(1)}" fill="${AXIS_TEXT}" text-anchor="middle" transform="rotate(-90 16 ${(margin.top + plotHeight / 2).toFixed(1)})">avg flipper (mm)</text>`;

    for (const { species, points } of series) {
      const color = speciesColor(species);
      const coords = points.map((point) => ({
        x: sx(point.year),
        y: sy(point.value),
        ...point,
      }));
      if (coords.length > 1) {
        out += `<path d="${coords
          .map((point, index) => `${index ? "L" : "M"}${point.x.toFixed(1)} ${point.y.toFixed(1)}`)
          .join(" ")}" fill="none" stroke="${color}" stroke-width="2.5"/>`;
      }
      for (const point of coords) {
        const label = `${species} ${point.year}: average flipper length ${point.value.toFixed(1)} mm`;
        out += `<circle cx="${point.x.toFixed(1)}" cy="${point.y.toFixed(1)}" r="4.5" fill="${color}"><title>${escapeXml(label)}</title></circle>`;
      }
    }

    const legendX = margin.left + plotWidth + 24;
    out += axisText(legendX, 52, "species");
    series.forEach(({ species }, index) => {
      const y = 76 + index * 26;
      out += `<circle cx="${legendX + 7}" cy="${y - 4}" r="5" fill="${speciesColor(species)}"/>`;
      out += axisText(legendX + 20, y, species);
    });
    out += "</svg>";
    host.innerHTML = out;
  }

  function renderAll() {
    syncSelectors();
    const filtered = rows.filter((row) => matchesFilters(row));
    renderToolbar(filtered.length);
    renderKpis(filtered);
    renderScatter();
    renderIslandBar();
    renderMassBox(filtered);
    renderYearTrend(filtered);
    renderSummaryTable(filtered);
    renderHeaviestTable(filtered);
  }

  setupToolbar();
  setupSelectors();
  renderAll();
})();
