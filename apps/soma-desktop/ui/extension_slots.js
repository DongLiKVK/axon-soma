(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, $, showToast } = UI;

  const SETTINGS_PREFIX = "soma.ext.settings.";
  const MAX_CARD_ITEMS = 8;
  const MAX_SETTINGS_FIELDS = 16;

  let lastSlotEpoch = null;
  let renderedOnce = false;

  function makeNode(tag, attrs, children) {
    if (typeof el === "function") return el(tag, attrs, children);
    const node = document.createElement(tag);
    if (attrs && typeof attrs === "object") {
      for (const [k, v] of Object.entries(attrs)) {
        if (v === null || v === undefined) continue;
        if (k === "className") node.className = v;
        else if (k === "text") node.textContent = String(v);
        else node.setAttribute(k, String(v));
      }
    }
    if (Array.isArray(children)) {
      for (const c of children) {
        if (c) node.appendChild(c);
      }
    }
    return node;
  }

  function byId(id) {
    return typeof $ === "function" ? $(id) : document.getElementById(id);
  }

  function readExtSettings(extId) {
    try {
      const raw = window.localStorage.getItem(SETTINGS_PREFIX + extId);
      if (!raw) return {};
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
    } catch {
      return {};
    }
  }

  function writeExtSetting(extId, key, value) {
    const next = readExtSettings(extId);
    next[key] = value;
    try {
      window.localStorage.setItem(SETTINGS_PREFIX + extId, JSON.stringify(next));
    } catch {
      // ignore storage quota or privacy-mode errors
    }
    if (typeof UI.scheduleUiPrefsSync === "function") {
      UI.scheduleUiPrefsSync({ extension_settings: { [extId]: next } });
    }
  }

  function hydrateExtensionSettings(extMap) {
    if (!extMap || typeof extMap !== "object" || Array.isArray(extMap)) return;
    let changed = false;
    for (const [extId, settings] of Object.entries(extMap)) {
      if (!extId || !settings || typeof settings !== "object" || Array.isArray(settings)) continue;
      const merged = { ...readExtSettings(extId), ...settings };
      try {
        window.localStorage.setItem(SETTINGS_PREFIX + extId, JSON.stringify(merged));
        changed = true;
      } catch {
        // ignore storage quota or privacy-mode errors
      }
    }
    if (changed) {
      renderedOnce = false;
      lastSlotEpoch = null;
    }
  }

  function insertIntoComposer(text, label) {
    const input = byId("studio-input");
    if (!input) return;
    const snippet = String(text || "").trim();
    if (!snippet) return;
    const current = String(input.value || "");
    if (!current.trim()) {
      input.value = snippet;
    } else {
      const sep = current.endsWith("\n") || current.endsWith(" ") ? "" : "\n";
      input.value = `${current}${sep}${snippet}`;
    }
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.focus();
    if (typeof showToast === "function" && label) {
      showToast(`已插入扩展操作：${label}`);
    }
  }

  function renderComposerSlot(entry) {
    const slot = entry.slot || {};
    const insertText = slot.composer_template || slot.slash_command || "";
    const parts = [makeNode("span", { className: "ext-slot-chip-label", text: slot.title || slot.id || "" })];
    if (slot.badge) {
      parts.push(makeNode("span", { className: "ext-slot-badge", text: slot.badge }));
    }
    const btn = makeNode(
      "button",
      {
        type: "button",
        className: "ext-slot-chip",
        title: slot.description || `${entry.extension_name || entry.extension_id} · ${slot.id || ""}`,
      },
      parts
    );
    btn.dataset.extId = String(entry.extension_id || "");
    btn.dataset.slotId = String(slot.id || "");
    btn.disabled = !insertText;
    btn.addEventListener("click", () => {
      insertIntoComposer(insertText, slot.title || slot.id);
    });
    return btn;
  }

  function renderCompanionCardSlot(entry) {
    const slot = entry.slot || {};
    const headRight = [];
    if (slot.badge) {
      headRight.push(makeNode("span", { className: "badge badge-subtle", text: slot.badge }));
    }
    const head = makeNode("div", { className: "ext-slot-card-head" }, [
      makeNode("div", { className: "ext-slot-card-title", text: slot.title || slot.id || "" }),
      ...headRight,
    ]);
    const children = [
      head,
      makeNode("div", {
        className: "ext-slot-card-source mono",
        text: `${entry.extension_name || entry.extension_id} · ${entry.extension_id}`,
      }),
    ];
    if (slot.description) {
      children.push(makeNode("div", { className: "ext-slot-card-desc", text: slot.description }));
    }
    const items = Array.isArray(slot.items) ? slot.items.slice(0, MAX_CARD_ITEMS) : [];
    if (items.length) {
      const list = makeNode("dl", { className: "ext-slot-kv-list" });
      for (const item of items) {
        if (!item) continue;
        list.appendChild(
          makeNode("div", { className: "ext-slot-kv-row" }, [
            makeNode("dt", { className: "ext-slot-kv-label", text: item.label || "" }),
            makeNode("dd", { className: "ext-slot-kv-value mono", text: item.value || "" }),
          ])
        );
      }
      children.push(list);
    }
    const card = makeNode("article", { className: "ext-slot-card" }, children);
    card.dataset.extId = String(entry.extension_id || "");
    card.dataset.slotId = String(slot.id || "");
    return card;
  }

  function renderSettingControl(extId, field, stored) {
    const key = String(field.key || "");
    const domId = `ext-setting-${extId}-${key}`.replace(/[^a-zA-Z0-9_-]/g, "_");
    const hasStored = Object.prototype.hasOwnProperty.call(stored, key);
    const current = hasStored ? stored[key] : field.default_value;

    if (field.kind === "toggle") {
      const input = makeNode("input", { type: "checkbox", id: domId, className: "ext-slot-checkbox" });
      input.checked = current === true || current === "true" || current === "1";
      input.addEventListener("change", () => {
        writeExtSetting(extId, key, Boolean(input.checked));
      });
      return makeNode("label", { className: "ext-slot-toggle-row", for: domId }, [
        makeNode("span", { className: "ext-slot-field-label", text: field.label || key }),
        input,
      ]);
    }

    if (field.kind === "select") {
      const select = makeNode("select", { id: domId, className: "ext-slot-select" });
      const options = Array.isArray(field.options) ? field.options : [];
      for (const optVal of options) {
        const opt = makeNode("option", { value: String(optVal), text: String(optVal) });
        if (current !== undefined && current !== null && String(current) === String(optVal)) {
          opt.selected = true;
        }
        select.appendChild(opt);
      }
      select.addEventListener("change", () => {
        writeExtSetting(extId, key, select.value);
      });
      return makeNode("div", { className: "ext-slot-field" }, [
        makeNode("label", { className: "ext-slot-field-label", for: domId, text: field.label || key }),
        select,
      ]);
    }

    const input = makeNode("input", {
      type: "text",
      id: domId,
      className: "ext-slot-input",
    });
    input.value = current !== undefined && current !== null ? String(current) : "";
    input.addEventListener("change", () => {
      writeExtSetting(extId, key, input.value);
    });
    return makeNode("div", { className: "ext-slot-field" }, [
      makeNode("label", { className: "ext-slot-field-label", for: domId, text: field.label || key }),
      input,
    ]);
  }

  function renderSettingsSlot(entry) {
    const extId = String(entry.extension_id || "");
    const slot = entry.slot || {};
    const stored = readExtSettings(extId);
    const children = [
      makeNode("div", { className: "ext-slot-section-title", text: slot.title || slot.id || "" }),
      makeNode("div", {
        className: "ext-slot-card-source mono",
        text: `${entry.extension_name || extId}`,
      }),
    ];
    if (slot.description) {
      children.push(makeNode("div", { className: "ext-slot-card-desc", text: slot.description }));
    }
    const fields = Array.isArray(slot.fields) ? slot.fields.slice(0, MAX_SETTINGS_FIELDS) : [];
    for (const field of fields) {
      if (!field || !field.key) continue;
      children.push(renderSettingControl(extId, field, stored));
    }
    const section = makeNode("section", { className: "ext-slot-section" }, children);
    section.dataset.extId = extId;
    section.dataset.slotId = String(slot.id || "");
    return section;
  }

  function renderExtensionSlots(overview) {
    const composerHost = byId("composer-ext-slots");
    const companionHost = byId("companion-ext-slots");
    const settingsHost = byId("settings-ext-slots");
    if (!composerHost && !companionHost && !settingsHost) return;

    const epoch =
      overview && typeof overview.slot_epoch === "number" ? overview.slot_epoch : null;
    if (renderedOnce && epoch !== null && epoch === lastSlotEpoch) {
      return;
    }

    const slots =
      overview && Array.isArray(overview.active_ui_slots) ? overview.active_ui_slots : [];
    const composerNodes = [];
    const companionNodes = [];
    const settingsNodes = [];

    for (const entry of slots) {
      if (!entry || !entry.slot) continue;
      const target = entry.slot.target;
      if (target === "composer.action") composerNodes.push(renderComposerSlot(entry));
      else if (target === "companion.card") companionNodes.push(renderCompanionCardSlot(entry));
      else if (target === "settings.section") settingsNodes.push(renderSettingsSlot(entry));
    }

    if (composerHost) composerHost.replaceChildren(...composerNodes);
    if (companionHost) companionHost.replaceChildren(...companionNodes);
    if (settingsHost) settingsHost.replaceChildren(...settingsNodes);

    lastSlotEpoch = epoch;
    renderedOnce = true;
  }

  function initExtensionSlots() {
    lastSlotEpoch = null;
    renderedOnce = false;
  }

  Object.assign(UI, {
    initExtensionSlots,
    renderExtensionSlots,
    hydrateExtensionSettings,
  });
})();
