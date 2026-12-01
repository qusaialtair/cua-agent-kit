"""Small JSON-RPC client for ``cua-driver mcp`` used by the eval harness.

The client intentionally uses a private stdio MCP runtime instead of the shared
cua-driver daemon. That keeps evals independent of the daemon version or state
on the host machine. It implements only the MCP pieces the harness needs:
initialize, notifications/initialized, and tools/call.
"""

from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any


class McpTransportError(RuntimeError):
    """The MCP process or protocol failed before a tool result was available."""


@dataclass
class McpServerInfo:
    name: str = ""
    version: str = ""
    protocol_version: str = ""


class McpClient:
    """One-line-delimited JSON-RPC MCP client over stdio."""

    def __init__(self, executable: str | Path) -> None:
        self.executable = str(executable)
        self.process: subprocess.Popen[str] | None = None
        self.server_info = McpServerInfo()
        self._messages: queue.Queue[tuple[str, str]] = queue.Queue()
        self._next_id = 0
        self._stderr_lines: list[str] = []
        self._request_bytes = 0
        self._response_bytes = 0
        self._response_messages = 0

    def start(self) -> None:
        if self.process is not None:
            return
        try:
            env = dict(os.environ)
            # The eval harness drives a forked local build, not upstream's
            # release/telemetry channel. Both Hermes Agent and OpenBot make the
            # same downstream privacy choice before spawning cua-driver.
            env.setdefault("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            env.setdefault("CUA_DRIVER_RS_UPDATE_CHECK", "0")
            self.process = subprocess.Popen(
                [self.executable, "mcp"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                bufsize=1,
                env=env,
            )
        except OSError as exc:
            raise McpTransportError(f"could not start {self.executable}: {exc}") from exc

        assert self.process.stdout is not None
        assert self.process.stderr is not None
        threading.Thread(target=self._reader, args=(self.process.stdout, "out"), daemon=True).start()
        threading.Thread(target=self._reader, args=(self.process.stderr, "err"), daemon=True).start()

        result = self._request(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "cua-agent-kit-evals", "version": "0.1.0"},
            },
            timeout=20,
        )
        server = result.get("serverInfo") or {}
        self.server_info = McpServerInfo(
            name=str(server.get("name") or ""),
            version=str(server.get("version") or ""),
            protocol_version=str(result.get("protocolVersion") or ""),
        )
        self._notify("notifications/initialized", {})

    def _reader(self, stream: Any, label: str) -> None:
        while True:
            line = stream.readline()
            if not line:
                return
            self._messages.put((label, line))

    def reset_wire_stats(self) -> None:
        """Start measuring JSON-RPC wire cost for one logical episode."""
        self._request_bytes = 0
        self._response_bytes = 0
        self._response_messages = 0

    def wire_stats(self) -> dict[str, int]:
        """Bytes/messages since ``reset_wire_stats``.

        Response bytes count every stdout line the private MCP runtime sent while
        waiting for the measured calls. That is intentionally conservative: any
        interleaved notification is part of the transport cost the agent pays.
        """
        return {
            "request_bytes": self._request_bytes,
            "response_bytes": self._response_bytes,
            "response_messages": self._response_messages,
            "total_bytes": self._request_bytes + self._response_bytes,
        }

    def _send(self, payload: dict[str, Any]) -> None:
        proc = self.process
        if proc is None or proc.stdin is None or proc.poll() is not None:
            raise McpTransportError("cua-driver MCP process is not running")
        encoded = json.dumps(payload, separators=(",", ":")) + "\n"
        self._request_bytes += len(encoded.encode("utf-8"))
        try:
            proc.stdin.write(encoded)
            proc.stdin.flush()
        except (BrokenPipeError, OSError) as exc:
            raise McpTransportError(f"could not write to cua-driver MCP process: {exc}") from exc

    def _wait_response(self, request_id: int, timeout: float) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        held: list[tuple[str, str]] = []
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise McpTransportError(f"timed out waiting for MCP response id {request_id}")
                try:
                    label, line = self._messages.get(timeout=min(0.25, remaining))
                except queue.Empty:
                    proc = self.process
                    if proc is not None and proc.poll() is not None:
                        stderr = "".join(self._stderr_lines[-10:]).strip()
                        raise McpTransportError(f"cua-driver MCP process exited with {proc.returncode}: {stderr}")
                    continue
                if label == "err":
                    self._stderr_lines.append(line)
                    continue
                self._response_bytes += len(line.encode("utf-8"))
                self._response_messages += 1
                try:
                    message = json.loads(line)
                except json.JSONDecodeError:
                    held.append((label, line))
                    continue
                if message.get("id") == request_id:
                    return message
                # MCP notifications and responses to timed-out probes are irrelevant here.
                # Keep them only until this response arrives so no valid concurrent response
                # is silently swallowed if the driver ever sends one.
                held.append((label, line))
        finally:
            for item in held:
                self._messages.put(item)

    def _request(self, method: str, params: dict[str, Any], timeout: float = 30) -> dict[str, Any]:
        self._next_id += 1
        request_id = self._next_id
        self._send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        response = self._wait_response(request_id, timeout)
        if "error" in response:
            raise McpTransportError(json.dumps(response["error"], ensure_ascii=False))
        return response.get("result") or {}

    def _notify(self, method: str, params: dict[str, Any]) -> None:
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def call(self, tool: str, arguments: dict[str, Any] | None = None, timeout: float = 30) -> dict[str, Any]:
        """Call one MCP tool and return its result object, including tool-level errors."""
        return self._request("tools/call", {"name": tool, "arguments": arguments or {}}, timeout=timeout)

    def close(self) -> None:
        proc = self.process
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                proc.terminate()
                proc.wait(timeout=3)
            except (OSError, subprocess.TimeoutExpired):
                try:
                    proc.kill()
                except OSError:
                    pass
        self.process = None

    def __enter__(self) -> McpClient:
        self.start()
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.close()


def structured(result: dict[str, Any]) -> dict[str, Any]:
    value = result.get("structuredContent")
    return value if isinstance(value, dict) else {}


def content_text(result: dict[str, Any]) -> str:
    parts: list[str] = []
    for item in result.get("content") or []:
        if isinstance(item, dict) and item.get("type") == "text":
            parts.append(str(item.get("text") or ""))
    return "\n".join(part for part in parts if part)


def tool_error_text(result: dict[str, Any]) -> str:
    """Return a compact, non-secret tool-error summary."""
    sc = structured(result)
    refusal = sc.get("refusal") if isinstance(sc.get("refusal"), dict) else {}
    pieces: list[str] = []
    for value in (
        refusal.get("code"),
        refusal.get("message"),
        sc.get("code"),
        sc.get("message"),
        sc.get("hint"),
    ):
        if value and str(value) not in pieces:
            pieces.append(str(value))
    if not pieces:
        text = content_text(result).strip().replace("\n", " | ")
        if text:
            pieces.append(text)
    if not pieces:
        pieces.append("tool returned isError without diagnostic text")
    summary = "; ".join(pieces)
    return summary[:700]


def tool_ok(result: dict[str, Any]) -> bool:
    return not bool(result.get("isError"))
