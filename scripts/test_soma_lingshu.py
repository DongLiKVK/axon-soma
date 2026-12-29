#!/usr/bin/env python3
"""Offline unit and subprocess tests for scripts/soma_lingshu.py."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "soma_lingshu.py"
sys.path.insert(0, str(SCRIPT_PATH.parent))
import soma_lingshu  # noqa: E402


MOCK_MCP_SERVER_CODE = textwrap.dedent(
    """\
    import json
    import os
    import sys
    from pathlib import Path

    log_path = Path(__file__).parents[2] / "mcp_log.jsonl"
    mode = (log_path.parent / "mode").read_text()
    recorded = {
        "env": {
            "MDCG_HARNESS": os.environ.get("MDCG_HARNESS"),
            "USERPROFILE": os.environ.get("USERPROFILE"),
            "MDCG_ROOT": os.environ.get("MDCG_ROOT"),
        },
        "requests": [],
    }

    for raw in sys.stdin.buffer.read().decode("utf-8").splitlines():
        if not raw.strip():
            continue
        msg = json.loads(raw)
        recorded["requests"].append(msg)
        method = msg.get("method")
        req_id = msg.get("id")
        if method == "initialize":
            resp = {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}
            sys.stdout.buffer.write((json.dumps(resp) + "\\n").encode("utf-8"))
        elif method == "tools/call":
            if mode == "read":
                body = {"results": [{"usable": True, "node": {
                    "id": "mem_001", "content": "测试关键词只读结果",
                    "frontmatter": {"session": "codex:one", "harness": "codex", "sensitivity": "internal"}
                }}]}
            elif mode == "accept":
                body = {"ok": True, "committed": True, "id": f"mem-{req_id}", "verdict": {"state": "ACCEPT"}}
            elif mode == "accept_no_verdict":
                body = {"ok": True, "id": f"mem-{req_id}"}
            elif mode == "ok_false":
                body = {"ok": False, "committed": True, "id": f"mem-{req_id}", "verdict": {"state": "ACCEPT"}}
            elif mode == "committed_false":
                body = {"ok": True, "committed": False, "id": f"mem-{req_id}", "verdict": {"state": "ACCEPT"}}
            elif mode == "no_id":
                body = {"ok": True, "committed": True, "id": "", "verdict": {"state": "ACCEPT"}}
            elif mode == "verdict_reject":
                body = {"ok": True, "committed": True, "id": f"mem-{req_id}", "verdict": {"state": "REJECT"}}
            else:
                body = {"ok": False}
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": json.dumps(body, ensure_ascii=False)}]},
            }
            sys.stdout.buffer.write((json.dumps(resp, ensure_ascii=False) + "\\n").encode("utf-8"))

    sys.stdout.buffer.flush()
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(recorded, ensure_ascii=False) + "\\n")
    """
)


def _create_mock_mcp_pkg(root: Path) -> Path:
    pkg = root / "md_cg"
    pkg.mkdir(parents=True, exist_ok=True)
    (pkg / "__init__.py").write_text("", encoding="utf-8")
    (pkg / "mcp_server.py").write_text(MOCK_MCP_SERVER_CODE, encoding="utf-8")
    return root


class SomaLingshuTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.ws = Path(self._tmp.name) / "ws"
        self.ws.mkdir()
        self.mock_root = Path(self._tmp.name) / "mock_pkg"
        _create_mock_mcp_pkg(self.mock_root)
        self.log_path = Path(self._tmp.name) / "mcp_log.jsonl"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_cli(self, *args: str, env: dict | None = None, input_bytes: bytes | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, "-X", "utf8", str(SCRIPT_PATH), *args],
            cwd=str(self.ws),
            env=env,
            input=input_bytes,
            capture_output=True,
            timeout=15,
            check=False,
        )

    def test_help_usage(self) -> None:
        res = self._run_cli("--help")
        self.assertEqual(res.returncode, 0)
        out = res.stdout.decode("utf-8")
        self.assertIn("install", out)
        self.assertIn("hook", out)
        self.assertIn("sync", out)

    def test_install_idempotent_preserves_state_and_rejects_diff_manifest(self) -> None:
        state_file = self.ws / ".soma" / "extensions" / "_state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(json.dumps({"other_ext": False, "keep_me": True}), encoding="utf-8")

        res1 = self._run_cli("install")
        self.assertEqual(res1.returncode, 0, res1.stderr.decode("utf-8", errors="replace"))

        manifest_path = self.ws / ".soma" / "extensions" / "lingshu" / "soma-extension.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        self.assertEqual(manifest["manifest_version"], 1)
        self.assertEqual(manifest["id"], "lingshu")
        self.assertEqual(manifest["required_capabilities"], ["hooks.v2"])
        self.assertEqual(len(manifest["hooks"]), 2)
        self.assertEqual([h["event"] for h in manifest["hooks"]], ["stop", "user_prompt_submit"])
        for hook in manifest["hooks"]:
            self.assertTrue(os.path.isabs(hook["command"]))
            self.assertEqual(hook["args"][:4], ["-I", "-B", "-X", "utf8"])
            self.assertEqual(hook["args"][4], str(SCRIPT_PATH.resolve()))
            self.assertEqual(hook["args"][5], "hook")
            self.assertIs(hook["fail_closed"], False)

        state = json.loads(state_file.read_text(encoding="utf-8"))
        self.assertEqual(state, {"other_ext": False, "keep_me": True, "lingshu": True})

        # Idempotent second install succeeds
        res2 = self._run_cli("install")
        self.assertEqual(res2.returncode, 0)

        # Modified manifest must be refused without overwriting
        tampered = dict(manifest)
        tampered["version"] = "9.9.9"
        manifest_path.write_text(json.dumps(tampered), encoding="utf-8")
        res3 = self._run_cli("install")
        self.assertNotEqual(res3.returncode, 0)
        self.assertEqual(json.loads(manifest_path.read_text(encoding="utf-8"))["version"], "9.9.9")

    def test_install_rejects_symlink(self) -> None:
        outside = Path(self._tmp.name) / "outside"
        outside.mkdir()
        soma_dir = self.ws / ".soma"
        try:
            os.symlink(outside, soma_dir, target_is_directory=True)
        except (OSError, NotImplementedError):
            with mock.patch.object(Path, "is_symlink", return_value=True):
                with self.assertRaises(ValueError):
                    soma_lingshu.cmd_install(self.ws)
            return
        res = self._run_cli("install")
        self.assertNotEqual(res.returncode, 0)

    def test_hook_via_manifest_command_utf8_chinese_and_filtering(self) -> None:
        self.assertEqual(self._run_cli("install").returncode, 0)
        manifest = json.loads(
            (self.ws / ".soma" / "extensions" / "lingshu" / "soma-extension.json").read_text(encoding="utf-8")
        )
        hook_cmd = [manifest["hooks"][1]["command"], *manifest["hooks"][1]["args"]]

        def run_manifest_hook(payload_obj: dict) -> subprocess.CompletedProcess:
            raw = (json.dumps(payload_obj, ensure_ascii=False) + "\n").encode("utf-8")
            return subprocess.run(hook_cmd, cwd=str(self.ws), input=raw, capture_output=True, timeout=15, check=False)

        # 1. Valid user_prompt_submit with UTF-8 Chinese prefix
        r1 = run_manifest_hook({"event": "user_prompt_submit", "session_id": "sess-01", "content": "灵枢记住 默认使用离线验证流程"})
        self.assertEqual(r1.returncode, 0)
        self.assertEqual(r1.stdout.decode("utf-8").strip(), "{}")

        # 2. Valid stop event (compacted accepted but not recorded)
        r2 = run_manifest_hook({"event": "stop", "session_id": "sess-01", "turn_index": 7, "compacted": True})
        self.assertEqual(r2.returncode, 0)
        self.assertEqual(r2.stdout.decode("utf-8").strip(), "{}")

        # 3. Ignored normal prompt (without prefix)
        r3 = run_manifest_hook({"event": "user_prompt_submit", "session_id": "sess-01", "content": "普通聊天消息不应采集"})
        self.assertEqual(r3.stdout.decode("utf-8").strip(), "{}")

        # 4. Rejected extra field, bool turn_index, multiline note, and secret adjacent to Chinese
        bad_payloads = [
            {"event": "stop", "session_id": "sess-01", "turn_index": 1, "compacted": False, "extra": "nope"},
            {"event": "stop", "session_id": "sess-01", "turn_index": True, "compacted": False},
            {"event": "user_prompt_submit", "session_id": "sess-01", "content": "灵枢记住 第一行\n第二行"},
            {"event": "user_prompt_submit", "session_id": "sess-01", "content": "灵枢记住 我的密钥是" + "sk" + "-1234567890abcdef1234"},
            {"event": "user_prompt_submit", "session_id": "sess-01", "content": "灵枢记住 " + "ghp" + "_1234567890abcdef123456"},
            {"event": "user_prompt_submit", "session_id": "sess-01", "content": "灵枢记住 " + "字" * 205},
        ]
        for bad in bad_payloads:
            rb = run_manifest_hook(bad)
            self.assertEqual(rb.stdout.decode("utf-8").strip(), "{}")

        outbox = self.ws / ".soma" / "lingshu" / "outbox"
        files = sorted(outbox.glob("*.json"))
        self.assertEqual(len(files), 2)
        records = [json.loads(f.read_text(encoding="utf-8")) for f in files]
        kinds = {r["kind"]: r for r in records}
        self.assertEqual(kinds["note"], {"schema_version": 1, "kind": "note", "session_id": "sess-01", "note": "默认使用离线验证流程"})
        self.assertEqual(kinds["stop"], {"schema_version": 1, "kind": "stop", "session_id": "sess-01", "turn_index": 7})

    def test_outbox_strict_revalidation(self) -> None:
        outbox = self.ws / ".soma" / "lingshu" / "outbox"
        outbox.mkdir(parents=True)
        # Valid file
        (outbox / "01_valid.json").write_text(
            json.dumps({"schema_version": 1, "kind": "stop", "session_id": "s1", "turn_index": 2}), encoding="utf-8"
        )
        # Extra field
        (outbox / "02_extra.json").write_text(
            json.dumps({"schema_version": 1, "kind": "stop", "session_id": "s1", "turn_index": 2, "x": 1}), encoding="utf-8"
        )
        # Oversized
        (outbox / "03_huge.json").write_text(
            json.dumps({"schema_version": 1, "kind": "note", "session_id": "s1", "note": "a" * 3000}), encoding="utf-8"
        )
        # Secret in outbox (Chinese adjacent to sk-)
        (outbox / "04_secret.json").write_text(
            json.dumps({"schema_version": 1, "kind": "note", "session_id": "s1", "note": "密文" + "sk" + "-proj-abcdef1234567890"}),
            encoding="utf-8",
        )
        # Path traversal session_id
        (outbox / "05_traversal.json").write_text(
            json.dumps({"schema_version": 1, "kind": "stop", "session_id": "../escape", "turn_index": 1}), encoding="utf-8"
        )
        # Symlink in outbox
        outside_file = Path(self._tmp.name) / "outside.json"
        outside_file.write_text(
            json.dumps({"schema_version": 1, "kind": "stop", "session_id": "s9", "turn_index": 9}), encoding="utf-8"
        )
        try:
            os.symlink(outside_file, outbox / "06_link.json")
        except (OSError, NotImplementedError):
            pass

        _, valid = soma_lingshu._load_valid_outbox(self.ws)
        self.assertEqual(len(valid), 1)
        self.assertEqual(valid[0][0].name, "01_valid.json")

    def _sync_env(self, mode: str) -> dict[str, str]:
        env = os.environ.copy()
        env["PYTHONPATH"] = str(self.mock_root)
        (self.log_path.parent / "mode").write_text(mode)
        env["USERPROFILE"] = "/fake/userprofile/soma_test"
        env["MDCG_ROOT"] = str(Path(self._tmp.name) / "mdcg_root")
        env["MDCG_HARNESS"] = "other"
        return env

    def _seed_outbox(self) -> Path:
        outbox = self.ws / ".soma" / "lingshu" / "outbox"
        outbox.mkdir(parents=True, exist_ok=True)
        f = outbox / "item1.json"
        f.write_text(
            json.dumps({"schema_version": 1, "kind": "note", "session_id": "demo-42", "note": "保持离线可测"}, ensure_ascii=False),
            encoding="utf-8",
        )
        return f

    def test_sync_once_success_env_and_content_lines(self) -> None:
        item = self._seed_outbox()
        res = self._run_cli("sync", env=self._sync_env("accept"))
        self.assertEqual(res.returncode, 0, res.stderr.decode("utf-8", errors="replace"))
        self.assertFalse(item.exists())

        entry = json.loads(self.log_path.read_text(encoding="utf-8").splitlines()[-1])
        self.assertEqual(entry["env"]["MDCG_HARNESS"], "soma")
        self.assertEqual(entry["env"]["USERPROFILE"], "/fake/userprofile/soma_test")
        self.assertEqual([r["method"] for r in entry["requests"]], ["initialize", "notifications/initialized", "tools/call"])
        call = entry["requests"][2]["params"]
        self.assertEqual(call["name"], "cg")
        args = call["arguments"]
        self.assertEqual(args["op"], "write")
        self.assertEqual(args["layer"], "contextual")
        self.assertIs(args["dedupe"], True)
        self.assertEqual(args["session"], "soma:axon-soma:demo-42")
        self.assertEqual(args["content_kind"], "text")
        content = args["content"]
        self.assertIn("soma:axon-soma:demo-42", content)
        self.assertIn("保持离线可测", content)
        for prefix in ("# 功能名：", "# 生效条件：", "# 子功能：", "# 执行：", "# 验证方式：", "# 不适用条件："):
            self.assertTrue(any(line.startswith(prefix) for line in content.splitlines()), f"missing {prefix}")

    def test_sync_retains_queue_on_all_failure_modes(self) -> None:
        for mode in ("ok_false", "committed_false", "no_id", "verdict_reject"):
            with self.subTest(mode=mode):
                item = self._seed_outbox()
                res = self._run_cli("sync", env=self._sync_env(mode))
                self.assertEqual(res.returncode, 0)
                self.assertTrue(item.exists(), f"queue file should be retained for {mode}")

        # Accepted when verdict is absent
        item = self._seed_outbox()
        res = self._run_cli("sync", env=self._sync_env("accept_no_verdict"))
        self.assertEqual(res.returncode, 0)
        self.assertFalse(item.exists())

    def test_rejects_invalid_query_or_credential(self):
        for message in ["灵枢会话 codex:s1", "灵枢检索  ", "灵枢会话 ../bad 参数\n继续",
                        "灵枢检索 mdcg1.example", "灵枢记住 password=a", "灵枢检索 " + "字"*201]:
            event = dict(event="user_prompt_submit", session_id="s1", content=message)
            self.assertIsNone(soma_lingshu.parse_hook_payload(json.dumps(event).encode()), message)
        for payload in [dict(kind="write", session=None, query="测试"),
                        dict(kind="read", session=None, query="测试", op="write")]:
            with self.assertRaises(ValueError):
                soma_lingshu._search(payload)

    def test_only_matching_safe_results_reach_context(self):
        def hit(sid="codex:one", sensitivity="internal", text="测试", usable=True):
            meta = dict(session=sid, harness="codex", sensitivity=sensitivity)
            return dict(usable=usable, node=dict(frontmatter=meta, content=text, id="mem_1"))

        results = [hit("codex:two"), hit(None), hit(sensitivity="private"), hit(sensitivity=None),
                   hit(usable=False), hit(text="测试 token=secret"), hit(text="测试 mdcg1.example"),
                   hit(text="无关结果"), {}, None]
        fmt = soma_lingshu._format_hits
        self.assertIn("未命中", fmt(dict(results=results), "测试", "codex:one"))
        results.extend([hit(text="字" * 345 + "测试" + "字" * 200)] * 10)
        ctx = fmt(dict(results=results), "测试", "codex:one")
        self.assertLessEqual(len(ctx.encode()), 3900)
        self.assertIn("测试", ctx)
        self.assertLessEqual(ctx.count("mem_1"), 4)
        self.assertNotIn("codex:two", ctx)
        self.assertNotIn("secret", ctx)
        with self.assertRaises(ValueError):
            fmt({"ok": False, "results": []}, "测试", None)

    def test_hook_workspace_binding_and_unavailable(self):
        event = dict(event="user_prompt_submit", session_id="s1", content="灵枢检索 关键词")
        raw = json.dumps(event).encode()
        res = self._run_cli("hook", str(self.ws.parent), input_bytes=raw)
        self.assertEqual(json.loads(res.stdout), {})
        res = self._run_cli("hook", str(self.ws), input_bytes=raw)
        self.assertIn("不可用", json.loads(res.stdout)["additional_context"])
        self.assertFalse((self.ws / ".soma").exists())

    @unittest.skipUnless(sys.platform == "win32", "Windows named pipes")
    def test_hook_to_companion_readonly(self):
        env = self._sync_env("read")
        proc = subprocess.Popen([sys.executable, "-I", "-B", str(SCRIPT_PATH), "serve"],
                                cwd=self.ws, env=env)
        def query(message):
            raw = json.dumps(dict(event="user_prompt_submit", session_id="s1", content=message)).encode()
            res = self._run_cli("hook", str(self.ws), input_bytes=raw)
            return json.loads(res.stdout)["additional_context"]

        try:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                ctx = query("灵枢会话 codex:two 关键词")
                if "不可用" not in ctx:
                    break
                time.sleep(0.05)
            self.assertIn("未命中", ctx)
            self.assertIn("mem_001", query("灵枢会话 codex:one 关键词"))
            self.assertIn("只读结果", query("灵枢检索 关键词"))
            entries = [json.loads(s)["requests"][2]["params"]["arguments"]
                       for s in self.log_path.read_text(encoding="utf-8").splitlines()]
            self.assertEqual([e["op"] for e in entries], ["read"] * 3)
            self.assertEqual([e.get("session") for e in entries], ["codex:two", "codex:one", None])
            self.assertFalse((self.ws / ".soma").exists())
        finally:
            proc.terminate()
            proc.wait(timeout=5)

    def test_sync_watch_mode(self) -> None:
        proc = subprocess.Popen(
            [sys.executable, "-X", "utf8", str(SCRIPT_PATH), "sync", "--watch", "--interval", "0.05"],
            cwd=str(self.ws),
            env=self._sync_env("accept"),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            time.sleep(0.15)
            item = self._seed_outbox()
            deadline = time.time() + 5.0
            while item.exists() and time.time() < deadline:
                time.sleep(0.05)
            self.assertFalse(item.exists(), "watch mode did not drain outbox item")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

        self.assertTrue(self.log_path.exists())
        entry = json.loads(self.log_path.read_text(encoding="utf-8").splitlines()[-1])
        self.assertEqual(entry["env"]["MDCG_HARNESS"], "soma")
        self.assertEqual(entry["env"]["USERPROFILE"], "/fake/userprofile/soma_test")


if __name__ == "__main__":
    unittest.main()
