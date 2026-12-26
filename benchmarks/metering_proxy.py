#!/usr/bin/env python3
"""Pure Python 3 stdlib loopback HTTP/HTTPS transparent metering proxy.

Sits between benchmarked harnesses (Axon Soma, Claude Code, etc.) and an
upstream Anthropic/OpenAI-compatible gateway so both clients are measured by the
exact same wire-level byte & usage meter.

Security invariant: request/response authentication headers and sensitive query
parameters are NEVER stored in memory reports or written to disk.
"""

from __future__ import annotations

import http.client
import json
import ssl
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

METER_PREFIX = "/__soma_meter__/"
MAX_CAPTURE_BYTES = 8 * 1024 * 1024  # 8 MiB buffer cap for usage extraction

SENSITIVE_HEADER_NAMES = frozenset(
    {
        "authorization",
        "x-api-key",
        "api-key",
        "proxy-authorization",
        "cookie",
        "set-cookie",
    }
)

SENSITIVE_QUERY_KEYS = frozenset(
    {
        "key",
        "api_key",
        "apikey",
        "token",
        "access_token",
        "auth",
    }
)

_HOP_BY_HOP_REQ_HEADERS = frozenset(
    {
        "host",
        "connection",
        "keep-alive",
        "transfer-encoding",
        "proxy-connection",
        "upgrade",
        "content-length",
        "accept-encoding",
    }
)

_HOP_BY_HOP_RESP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "transfer-encoding",
        "proxy-connection",
        "upgrade",
        "content-length",
    }
)


def redact_url(raw_url: str) -> str:
    """Return URL with embedded userinfo and sensitive query parameter values stripped."""
    parts = urllib.parse.urlsplit(raw_url)
    host = parts.hostname or ""
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    netloc = f"{host}:{parts.port}" if parts.port is not None else host
    query = _sanitize_query(parts.query)
    return urllib.parse.urlunsplit((parts.scheme, netloc, parts.path, query, parts.fragment))


def _sanitize_query(query: str) -> str:
    if not query:
        return ""
    pairs = urllib.parse.parse_qsl(query, keep_blank_values=True)
    redacted: list[tuple[str, str]] = []
    for k, v in pairs:
        if k.lower() in SENSITIVE_QUERY_KEYS:
            redacted.append((k, "[REDACTED]"))
        else:
            redacted.append((k, v))
    return urllib.parse.urlencode(redacted, safe="[]")


def sanitize_path_for_log(path_and_query: str) -> str:
    """Strip sensitive query parameter values before logging or persisting a request path."""
    parts = urllib.parse.urlsplit(path_and_query)
    query = _sanitize_query(parts.query)
    return f"{parts.path}?{query}" if query else parts.path


def _extract_request_metrics(raw_body: bytes) -> dict[str, int]:
    """Compute wire request body bytes, system prompt bytes, and tools schema bytes."""
    total_bytes = len(raw_body)
    system_bytes = 0
    tools_bytes = 0
    if raw_body:
        try:
            obj = json.loads(raw_body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            obj = None
        if isinstance(obj, dict):
            if "system" in obj and obj["system"] is not None:
                system_bytes = len(
                    json.dumps(obj["system"], ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                )
            if "tools" in obj and obj["tools"] is not None:
                tools_bytes = len(
                    json.dumps(obj["tools"], ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                )
    return {
        "request_body_bytes": total_bytes,
        "system_prompt_bytes": system_bytes,
        "tools_schema_bytes": tools_bytes,
    }


def _empty_usage() -> dict[str, Any]:
    return {
        "saw_usage": False,
        "input_tokens": 0,
        "uncached_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "cache_creation_input_tokens": 0,
        "output_tokens": 0,
    }


def _merge_anthropic_usage(acc: dict[str, Any], usage: dict[str, Any]) -> None:
    acc["saw_usage"] = True
    if usage.get("input_tokens") is not None:
        acc["uncached_input_tokens"] = max(
            int(acc["uncached_input_tokens"]), int(usage.get("input_tokens") or 0)
        )
    if usage.get("cache_read_input_tokens") is not None:
        acc["cache_read_input_tokens"] = max(
            int(acc["cache_read_input_tokens"]), int(usage.get("cache_read_input_tokens") or 0)
        )
    if usage.get("cache_creation_input_tokens") is not None:
        acc["cache_creation_input_tokens"] = max(
            int(acc["cache_creation_input_tokens"]),
            int(usage.get("cache_creation_input_tokens") or 0),
        )
    if usage.get("output_tokens") is not None:
        acc["output_tokens"] = max(int(acc["output_tokens"]), int(usage.get("output_tokens") or 0))
    acc["input_tokens"] = (
        int(acc["uncached_input_tokens"])
        + int(acc["cache_read_input_tokens"])
        + int(acc["cache_creation_input_tokens"])
    )


def _merge_openai_usage(acc: dict[str, Any], usage: dict[str, Any]) -> None:
    acc["saw_usage"] = True
    total_in = int(usage.get("prompt_tokens") or 0)
    details = usage.get("prompt_tokens_details") or {}
    cache_read = int(details.get("cached_tokens") or 0) if isinstance(details, dict) else 0
    acc["input_tokens"] = max(int(acc["input_tokens"]), total_in)
    acc["cache_read_input_tokens"] = max(int(acc["cache_read_input_tokens"]), cache_read)
    acc["cache_creation_input_tokens"] = 0
    acc["uncached_input_tokens"] = max(0, int(acc["input_tokens"]) - int(acc["cache_read_input_tokens"]))
    acc["output_tokens"] = max(int(acc["output_tokens"]), int(usage.get("completion_tokens") or 0))


def _apply_usage_dict(acc: dict[str, Any], usage: dict[str, Any]) -> None:
    if any(
        k in usage
        for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
    ):
        _merge_anthropic_usage(acc, usage)
    elif "prompt_tokens" in usage or "completion_tokens" in usage:
        _merge_openai_usage(acc, usage)
    elif "output_tokens" in usage:
        _merge_anthropic_usage(acc, usage)


def parse_usage_from_response(content_type: str, raw_body: bytes) -> dict[str, Any]:
    """Extract normalized token usage from Anthropic/OpenAI SSE or JSON response bodies."""
    acc = _empty_usage()
    if not raw_body:
        return acc
    text = raw_body.decode("utf-8", errors="replace")
    ct_lower = (content_type or "").lower()

    if "text/event-stream" in ct_lower or text.lstrip().startswith(("event:", "data:")):
        current_event = ""
        for line in text.splitlines():
            stripped = line.strip()
            if not stripped:
                current_event = ""
                continue
            if stripped.startswith("event:"):
                current_event = stripped[len("event:") :].strip()
                continue
            if not stripped.startswith("data:"):
                continue
            data_str = stripped[len("data:") :].strip()
            if not data_str or data_str == "[DONE]":
                continue
            try:
                ev = json.loads(data_str)
            except json.JSONDecodeError:
                continue
            if not isinstance(ev, dict):
                continue
            ev_type = current_event or str(ev.get("type") or "")
            if ev_type == "message_start":
                msg = ev.get("message")
                if isinstance(msg, dict) and isinstance(msg.get("usage"), dict):
                    _apply_usage_dict(acc, msg["usage"])
            elif isinstance(ev.get("usage"), dict):
                _apply_usage_dict(acc, ev["usage"])
            elif isinstance(ev.get("message"), dict) and isinstance(ev["message"].get("usage"), dict):
                _apply_usage_dict(acc, ev["message"]["usage"])
        return acc

    try:
        obj = json.loads(text)
    except json.JSONDecodeError:
        return acc
    if isinstance(obj, dict) and isinstance(obj.get("usage"), dict):
        _apply_usage_dict(acc, obj["usage"])
    return acc


def _join_upstream_path(base_path: str, rel_path: str) -> str:
    base = base_path.rstrip("/")
    rel = rel_path if rel_path.startswith("/") else f"/{rel_path}"
    if not base or base == "/":
        return rel
    if rel == base or rel.startswith(f"{base}/"):
        return rel
    return f"{base}{rel}"


def _extract_session_and_path(raw_target: str) -> tuple[str, str]:
    parsed = urllib.parse.urlsplit(raw_target)
    path = parsed.path or "/"
    query = parsed.query
    session_key = "default"
    rest = path
    if path.startswith(METER_PREFIX):
        after = path[len(METER_PREFIX) :]
        if "/" in after:
            raw_key, tail = after.split("/", 1)
            session_key = urllib.parse.unquote(raw_key) or "default"
            rest = f"/{tail}"
        else:
            session_key = urllib.parse.unquote(after) or "default"
            rest = "/"
    return session_key, (f"{rest}?{query}" if query else rest)


class MeteringProxy:
    """Thread-safe loopback HTTP proxy forwarding to an HTTP/HTTPS upstream API gateway."""

    def __init__(self, upstream_base_url: str, *, timeout_secs: float = 120.0) -> None:
        parts = urllib.parse.urlsplit(upstream_base_url.strip())
        if parts.scheme not in ("http", "https") or not parts.hostname:
            raise ValueError(
                f"invalid upstream_base_url '{upstream_base_url}': expected http(s)://host[:port][/path]"
            )
        self.upstream_scheme = parts.scheme
        self.upstream_host = parts.hostname
        self.upstream_port = parts.port or (443 if parts.scheme == "https" else 80)
        self.upstream_base_path = parts.path.rstrip("/")
        self.upstream_redacted_url = redact_url(upstream_base_url)
        self.timeout_secs = float(timeout_secs)

        self._lock = threading.Lock()
        self._sessions: dict[str, list[dict[str, Any]]] = {}
        self._ssl_ctx = ssl.create_default_context() if self.upstream_scheme == "https" else None

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._make_handler())
        self._server.daemon_threads = True
        host, port = self._server.server_address
        self._host = str(host)
        self._port = int(port)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._started = False

    @property
    def base_url(self) -> str:
        return f"http://{self._host}:{self._port}"

    def session_url(self, session_key: str) -> str:
        quoted = urllib.parse.quote(session_key, safe="_-")
        return f"{self.base_url}{METER_PREFIX}{quoted}"

    def start(self) -> MeteringProxy:
        if not self._started:
            self._thread.start()
            self._started = True
        return self

    def close(self) -> None:
        if self._started:
            self._server.shutdown()
            self._server.server_close()
            self._started = False

    def __enter__(self) -> MeteringProxy:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _record_round(self, session_key: str, entry: dict[str, Any]) -> None:
        with self._lock:
            rounds = self._sessions.setdefault(session_key, [])
            entry["round_index"] = len(rounds) + 1
            rounds.append(entry)

    def _open_upstream(self) -> http.client.HTTPConnection:
        if self.upstream_scheme == "https":
            return http.client.HTTPSConnection(
                self.upstream_host,
                self.upstream_port,
                timeout=self.timeout_secs,
                context=self._ssl_ctx,
            )
        return http.client.HTTPConnection(
            self.upstream_host,
            self.upstream_port,
            timeout=self.timeout_secs,
        )

    def _upstream_host_header(self) -> str:
        host = (
            f"[{self.upstream_host}]"
            if ":" in self.upstream_host and not self.upstream_host.startswith("[")
            else self.upstream_host
        )
        default_port = 443 if self.upstream_scheme == "https" else 80
        return host if self.upstream_port == default_port else f"{host}:{self.upstream_port}"

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        proxy = self

        class ProxyHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _read_request_body(self) -> bytes:
                te = (self.headers.get("Transfer-Encoding") or "").lower()
                if "chunked" in te:
                    chunks: list[bytes] = []
                    while True:
                        size_line = self.rfile.readline()
                        if not size_line:
                            break
                        size_str = size_line.split(b";", 1)[0].strip()
                        try:
                            size = int(size_str, 16)
                        except ValueError:
                            break
                        if size == 0:
                            # Consume trailing CRLF after last chunk.
                            _ = self.rfile.readline()
                            break
                        chunks.append(self.rfile.read(size))
                        _ = self.rfile.readline()
                    return b"".join(chunks)
                raw_len = self.headers.get("Content-Length")
                if not raw_len:
                    return b""
                try:
                    length = int(raw_len)
                except ValueError:
                    return b""
                return self.rfile.read(max(0, length)) if length > 0 else b""

            def _handle_forward(self) -> None:
                started = time.monotonic()
                session_key, rel_target = _extract_session_and_path(self.path)
                rel_parts = urllib.parse.urlsplit(rel_target)
                upstream_path = _join_upstream_path(proxy.upstream_base_path, rel_parts.path)
                upstream_target = f"{upstream_path}?{rel_parts.query}" if rel_parts.query else upstream_path
                raw_body = self._read_request_body()

                fwd_headers: dict[str, str] = {"Host": proxy._upstream_host_header()}
                for hk, hv in self.headers.items():
                    if hk.lower() in _HOP_BY_HOP_REQ_HEADERS:
                        continue
                    fwd_headers[hk] = hv
                if raw_body:
                    fwd_headers["Content-Length"] = str(len(raw_body))

                conn: http.client.HTTPConnection | None = None
                captured = bytearray()
                status_code = 502
                resp_content_type = ""
                try:
                    conn = proxy._open_upstream()
                    conn.request(self.command, upstream_target, body=raw_body or None, headers=fwd_headers)
                    resp = conn.getresponse()
                    status_code = resp.status
                    resp_content_type = resp.getheader("Content-Type") or ""
                    raw_cl = resp.getheader("Content-Length")
                    is_sse = "text/event-stream" in resp_content_type.lower()

                    if is_sse or raw_cl is None:
                        self.send_response(status_code, resp.reason)
                        for hk, hv in resp.getheaders():
                            if hk.lower() in _HOP_BY_HOP_RESP_HEADERS:
                                continue
                            self.send_header(hk, hv)
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.close_connection = True

                        while True:
                            chunk = resp.read1(8192) if hasattr(resp, "read1") else resp.read(4096)
                            if not chunk:
                                break
                            if len(captured) < MAX_CAPTURE_BYTES:
                                remain = MAX_CAPTURE_BYTES - len(captured)
                                captured.extend(chunk[:remain])
                            try:
                                self.wfile.write(chunk)
                                self.wfile.flush()
                            except (BrokenPipeError, ConnectionResetError):
                                break
                    else:
                        body_bytes = resp.read()
                        if len(body_bytes) <= MAX_CAPTURE_BYTES:
                            captured.extend(body_bytes)
                        else:
                            captured.extend(body_bytes[:MAX_CAPTURE_BYTES])
                        self.send_response(status_code, resp.reason)
                        for hk, hv in resp.getheaders():
                            if hk.lower() in _HOP_BY_HOP_RESP_HEADERS:
                                continue
                            self.send_header(hk, hv)
                        self.send_header("Content-Length", str(len(body_bytes)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.close_connection = True
                        if body_bytes:
                            self.wfile.write(body_bytes)
                            self.wfile.flush()
                except Exception as exc:  # noqa: BLE001
                    err_body = json.dumps({"error": {"type": "proxy_error", "message": str(exc)}}).encode("utf-8")
                    status_code = 502
                    resp_content_type = "application/json"
                    try:
                        self.send_response(502, "Bad Gateway")
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(err_body)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.close_connection = True
                        self.wfile.write(err_body)
                        self.wfile.flush()
                    except OSError:
                        pass
                finally:
                    if conn is not None:
                        try:
                            conn.close()
                        except Exception:  # noqa: BLE001
                            pass

                latency_ms = int((time.monotonic() - started) * 1000)
                if self.command == "POST":
                    req_m = _extract_request_metrics(raw_body)
                    usage = parse_usage_from_response(resp_content_type, bytes(captured))
                    # SECURITY: never store request/response headers or credentials.
                    proxy._record_round(
                        session_key,
                        {
                            "method": self.command,
                            "path": sanitize_path_for_log(upstream_target),
                            "request_body_bytes": req_m["request_body_bytes"],
                            "system_prompt_bytes": req_m["system_prompt_bytes"],
                            "tools_schema_bytes": req_m["tools_schema_bytes"],
                            "status_code": status_code,
                            "latency_ms": latency_ms,
                            "usage": usage,
                        },
                    )

            def do_POST(self) -> None:  # noqa: N802
                self._handle_forward()

            def do_GET(self) -> None:  # noqa: N802
                self._handle_forward()

            def do_PUT(self) -> None:  # noqa: N802
                self._handle_forward()

            def do_PATCH(self) -> None:  # noqa: N802
                self._handle_forward()

            def do_DELETE(self) -> None:  # noqa: N802
                self._handle_forward()

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        return ProxyHandler

    def get_session_metrics(self, session_key: str) -> dict[str, Any]:
        """Return aggregated sanitized wire-level metrics for a single session key."""
        with self._lock:
            rounds = [dict(r, usage=dict(r["usage"])) for r in self._sessions.get(session_key, [])]

        total_in = sum(int(r["usage"].get("input_tokens") or 0) for r in rounds)
        total_uncached = sum(int(r["usage"].get("uncached_input_tokens") or 0) for r in rounds)
        total_cache_read = sum(int(r["usage"].get("cache_read_input_tokens") or 0) for r in rounds)
        total_cache_create = sum(int(r["usage"].get("cache_creation_input_tokens") or 0) for r in rounds)
        total_out = sum(int(r["usage"].get("output_tokens") or 0) for r in rounds)
        saw_usage = any(bool(r["usage"].get("saw_usage")) for r in rounds)
        cache_hit = round(total_cache_read / total_in * 100.0, 2) if total_in > 0 else None

        first_round = rounds[0] if rounds else None
        return {
            "session_key": session_key,
            "upstream_url": self.upstream_redacted_url,
            "request_count": len(rounds),
            "per_round_request_bytes": [int(r["request_body_bytes"]) for r in rounds],
            "first_round_prompt_bytes": int(first_round["request_body_bytes"]) if first_round else None,
            "first_round_system_prompt_bytes": int(first_round["system_prompt_bytes"]) if first_round else None,
            "first_round_tools_schema_bytes": int(first_round["tools_schema_bytes"]) if first_round else None,
            "status_codes": [int(r["status_code"]) for r in rounds],
            "usage": {
                "saw_usage": saw_usage,
                "input_tokens": total_in,
                "uncached_input_tokens": total_uncached,
                "cache_read_input_tokens": total_cache_read,
                "cache_creation_input_tokens": total_cache_create,
                "output_tokens": total_out,
                "cache_hit_rate_pct": cache_hit,
            },
            "rounds": rounds,
        }

    def write_session_report(self, session_key: str, path: Path) -> dict[str, Any]:
        metrics = self.get_session_metrics(session_key)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        return metrics
