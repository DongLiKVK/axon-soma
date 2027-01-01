(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, $, showToast } = UI;

  // Responses issued before a mode change must not restore an old permission.
  let permissionRevision = 0;
  function updateSessionPermission(id, mode, customized = false) {
    if (!id || !mode) return;
    const meta = UI.getSessionMeta(id);
    const row = UI.state.sessions.find((s) => s.session_id === id);
    if (customized || meta.permissionMode !== mode || (row && row.permission_mode !== mode)) {
      meta.permissionRevision = ++permissionRevision;
    }
    if (customized) {
      meta.permissionCustomized = true;
      if (row) row.permission_customized = true;
    }
    meta.permissionMode = mode;
    if (row) row.permission_mode = mode;
    const summary = UI.state.activeDetail?.summary;
    if (summary?.session_id === id) {
      summary.permission_mode = mode;
      if (customized) summary.permission_customized = true;
    }
    if (id === UI.state.activeSessionId) UI.syncPermissionUi(mode);
  }

  function preserveNewerPermission(summary, revision) {
    const meta = UI.getSessionMeta(summary.session_id);
    if (meta.permissionRevision > revision) {
      summary.permission_mode = meta.permissionMode;
      if (meta.permissionCustomized) summary.permission_customized = true;
    }
  }

  function reconcilePermissions(list, revision) {
    for (const row of list) {
      preserveNewerPermission(row, revision);
      if (row.permission_mode && row.session_id === UI.state.activeSessionId) {
        updateSessionPermission(row.session_id, row.permission_mode);
      }
    }
  }

  function bindDefaultPermissionDrawer() {
    const drawer = $("default-permission-drawer");
    const options = $("default-permission-options");
    const error = $("default-permission-error");
    let revision = 0;
    let saving = false;

    function render(mode) {
      state.defaultPermissionMode = mode;
      $("default-permission-label").textContent = UI.formatPermissionLabel(mode);
      for (const button of options.children) {
        const active = button.dataset.defaultMode === mode;
        button.classList.toggle("is-active", active);
        button.setAttribute("aria-pressed", String(active));
      }
    }

    async function choose(mode) {
      if (saving) return;
      revision += 1;
      saving = true;
      error.textContent = "";
      for (const button of options.children) button.disabled = true;
      try {
        render(await API.saveDefaultPermission(mode));
        if (drawer.matches(":popover-open")) drawer.hidePopover();
        showToast("新对话默认权限已设为「" + UI.formatPermissionLabel(mode) + "」");
      } catch (err) {
        error.textContent = "保存失败，请重试。" + err.message;
      } finally {
        saving = false;
        for (const button of options.children) button.disabled = false;
      }
    }

    for (const source of document.querySelectorAll("#permission-quick-popover [data-perm-mode]")) {
      const mode = source.dataset.permMode;
      const button = source.cloneNode(true);
      button.removeAttribute("data-perm-mode");
      button.dataset.defaultMode = mode;
      if (mode === "full_auto") {
        button.querySelector(".perm-option-desc").textContent =
          "自动编辑并在沙箱内执行前台命令。越界或隔离不可用时阻断。";
      }
      button.addEventListener("click", () => choose(mode));
      options.appendChild(button);
    }
    UI.renderDefaultPermission = render;
    $("settings-popover").addEventListener("toggle", async event => {
      if (event.newState !== "open" || saving) return;
      const request = ++revision;
      try {
        const mode = await API.readDefaultPermission();
        if (request === revision) {
          render(mode);
          error.textContent = "";
        }
      } catch (err) {
        if (request === revision) error.textContent = "读取默认权限失败。" + err.message;
      }
    });
  }

  Object.assign(UI, {
    permissionRevision: () => permissionRevision,
    updateSessionPermission,
    preserveNewerPermission,
    reconcilePermissions,
    bindDefaultPermissionDrawer,
  });
})();
