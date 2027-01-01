// Run offline with node --test apps/soma-desktop/e2e/permission_modes.test.mjs
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createContext, runInContext } from "node:vm";

function harness() {
  const row = (session_id, permission_mode = "safe_auto") => ({ session_id, permission_mode });
  const state = {
    activeSessionId: "a", selectionSeq: 1, sessions: [row("a"), row("b")],
    activeDetail: { summary: row("a") }, pendingApprovals: new Map([["old", {}]]),
  };
  const meta = { a: { permissionMode: "safe_auto" }, b: { permissionMode: "safe_auto" } };
  const label = {};
  const UI = {
    state, getSessionMeta: (id) => meta[id], showToast() {},
    $: (id) => id === "topbar-permission-pill-label" ? label : null,
    API: {
      setPermissionMode: async (id, mode) => row(id, mode),
      resumeSession: async (id) => ({ summary: row(id, meta[id].permissionMode) }),
    },
    recordRuntimeError(_, error) { throw error; },
  };
  const context = createContext({
    window: { SomaUI: UI }, document: { readyState: "loading", addEventListener() {}, querySelectorAll: () => [] },
    setTimeout: () => 1,
  });
  for (const name of ["render_chat", "session_permissions", "session_controller", "command_palette", "events"]) {
    const path = new URL("../ui/" + name + ".js", import.meta.url);
    runInContext(readFileSync(path, "utf8"), context, { filename: name });
  }
  UI.appendFeed = () => {};
  UI.renderHeaderAndRibbon = ({ summary }) => UI.updateSessionPermission(summary.session_id, summary.permission_mode);
  return { UI, state, row, meta, label };
}

test("a delayed list and a delayed detail never reset the selected permission", async () => {
  const { UI, state, row, meta, label } = harness();
  const list = Promise.withResolvers();
  const detail = Promise.withResolvers();
  UI.API.listSessions = () => list.promise;
  const resume = UI.API.resumeSession;
  UI.API.resumeSession = () => detail.promise;
  const inflight = [UI.refreshSessions(), UI.refreshActiveDetail()];
  UI.API.resumeSession = resume;
  assert.equal(await UI.switchPermissionModeRemote("full_auto"), true);
  list.resolve([row("a"), row("b")]);
  detail.resolve({ summary: row("a") });
  await Promise.all(inflight);
  assert.equal(state.sessions[0].permission_mode, "full_auto");
  assert.equal(state.activeDetail.summary.permission_mode, "full_auto");
  assert.equal(meta.a.permissionMode, "full_auto");
  assert.equal(label.textContent, "沙箱全自动");
  assert.equal(state.lastNonPlanPermissionMode, "safe_auto");
  assert.equal(state.pendingApprovals.size, 1);
});

test("permission events update only their own session and failed changes stay unselected", async () => {
  const { UI, state, meta, label } = harness();
  UI.handleBridgeEvent({ type: "permission_mode_switched", session_id: "a", permission_mode: "auto_edit" });
  UI.handleBridgeEvent({ type: "permission_mode_switched", session_id: "b", permission_mode: "full_auto" });
  UI.API.setPermissionMode = async () => { throw new Error("disabled"); };
  assert.equal(await UI.switchPermissionModeRemote("full_auto"), false);
  assert.equal(label.textContent, "自动编辑");
  assert.equal(meta.a.permissionMode, "auto_edit");
  assert.equal(state.sessions[0].permission_mode, "auto_edit");
  assert.equal(state.sessions[1].permission_mode, "full_auto");
});

test("new conversations wait for saved defaults and leave existing session permissions alone", async () => {
  const writes = [];
  const pending = Promise.withResolvers();
  let mode = "safe_auto";
  const context = createContext({
    window: {},
    fetch: async (path, request) => {
      const body = request.body && JSON.parse(request.body);
      if (request.method === "POST") writes.push([path, body]);
      let data;
      if (path === "/desktop/ui-prefs") {
        if (body) {
          await pending.promise;
          mode = body.default_permission_mode;
        }
        data = { ok: true, default_permission_mode: mode };
      } else {
        assert.equal(path, "/v1/sessions");
        data = { session_id: body.session_id, permission_mode: body.initial_permission_mode };
      }
      return { ok: true, text: async () => JSON.stringify(data) };
    },
  });
  runInContext(readFileSync(new URL("../ui/api.js", import.meta.url), "utf8"), context);
  const api = context.window.SomaAPI;
  const existing = await api.createSession({ session_id: "existing" });
  const saving = api.saveDefaultPermission("full_auto");
  const creating = api.createSession({ session_id: "fresh" });
  assert.equal(writes.length, 2);
  pending.resolve();
  await saving;
  assert.equal((await creating).permission_mode, "full_auto");
  assert.equal(existing.permission_mode, "safe_auto");
  mode = "ask_all";
  assert.equal((await api.createSession({ session_id: "other-workspace" })).permission_mode, "ask_all");
  assert.deepEqual(writes.map(([path]) => path), [
    "/v1/sessions", "/desktop/ui-prefs", "/v1/sessions", "/v1/sessions",
  ]);
});

test("an explicit permission keeps a blank chat through cleanup and stale refresh", async () => {
  const { UI, state, row, meta } = harness();
  const id = "chat-123";
  state.activeSessionId = id;
  meta[id] = {};
  state.sessions = [row(id)];
  assert.equal(UI.isEmptyQuickSessionSummary(state.sessions[0]), true);
  const list = Promise.withResolvers();
  UI.API.listSessions = () => list.promise;
  const pending = UI.refreshSessions();
  UI.API.setPermissionMode = async (_, mode) => ({ ...row(id, mode), permission_customized: true });
  assert.equal(await UI.switchPermissionModeRemote("ask_all"), true);
  list.resolve([row(id)]);
  await pending;
  assert.equal(state.sessions[0].permission_mode, "ask_all");
  assert.equal(UI.isEmptyQuickSessionSummary(state.sessions[0]), false);
});
