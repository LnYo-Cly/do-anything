"""Pluggable stdio JSON-RPC 2.0 MCP and CLI transports for `do-anything` (`da`).

Supports both live subprocess execution (`da mcp` / `da --output json session`)
and deterministic in-memory transports for offline tests using only the Python 3
standard library.
"""

from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, BinaryIO, Callable, Mapping, Protocol, Sequence

DEFAULT_PROTOCOL_VERSION = "2025-06-18"
DEFAULT_REQUEST_TIMEOUT_S = 60.0
MAX_FRAME_BYTES = 16 * 1024 * 1024


class DaTransportError(RuntimeError):
    """Base error raised when communicating with `da` over MCP or CLI."""

    def __init__(
        self,
        message: str,
        *,
        code: int | str | None = None,
        payload: Any = None,
        stderr: str = "",
        returncode: int | None = None,
    ) -> None:
        super().__init__(message)
        self.message = message
        self.code = code
        self.payload = payload
        self.stderr = stderr
        self.returncode = returncode

    def to_dict(self) -> dict[str, Any]:
        """Serialize error details into a structured JSON-friendly mapping."""
        data: dict[str, Any] = {
            "error_type": type(self).__name__,
            "message": self.message,
        }
        if self.code is not None:
            data["code"] = self.code
        if self.payload is not None:
            data["payload"] = self.payload
        if self.stderr:
            data["stderr"] = self.stderr
        if self.returncode is not None:
            data["returncode"] = self.returncode
        return data


class DaTimeoutError(DaTransportError):
    """Raised when an MCP request or CLI invocation exceeds its deadline."""


class DaProtocolError(DaTransportError):
    """Raised on malformed JSON-RPC frames, bad JSON output, or mismatched IDs."""


class DaToolError(DaTransportError):
    """Raised when `da` returns a JSON-RPC error, MCP `isError: true`, or non-zero exit."""


@dataclass(frozen=True)
class ToolCallResult:
    """Normalized result returned by `da mcp` `tools/call` or `da session`."""

    tool: str
    payload: dict[str, Any]
    is_error: bool = False
    raw: dict[str, Any] = field(default_factory=dict)
    duration_ms: int = 0


@dataclass(frozen=True)
class CliCommandResult:
    """Result of one `da` CLI subprocess invocation."""

    argv: tuple[str, ...]
    returncode: int
    stdout: str
    stderr: str
    duration_ms: int = 0


class McpTransport(Protocol):
    """Abstract JSON-RPC 2.0 transport used by `DaMcpClient`."""

    def request(self, message: dict[str, Any], timeout_s: float | None = None) -> Any:
        """Send a JSON-RPC request and return the decoded response object."""

    def notify(self, message: dict[str, Any]) -> None:
        """Send a JSON-RPC notification (no response expected)."""

    def close(self) -> None:
        """Release underlying process or stream resources."""


class CliRunner(Protocol):
    """Abstract command runner used by `DaSessionClient`."""

    def run(
        self,
        argv: Sequence[str],
        *,
        timeout_s: float | None = None,
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> CliCommandResult:
        """Execute one CLI command and return stdout/stderr/returncode."""


def _encode_frame(message: dict[str, Any], framing: str) -> bytes:
    """Encode a JSON-RPC object using newline or `Content-Length` framing."""
    body = json.dumps(message, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    if framing == "lines":
        return body + b"\n"
    if framing == "content-length":
        header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
        return header + body
    raise ValueError(f"unsupported MCP framing `{framing}`; expected `lines` or `content-length`")


def _read_framed_message(stream: BinaryIO) -> tuple[str | None, str | None]:
    """Read one JSON-RPC message (lines or `Content-Length`) from a binary stream.

    Returns `(body_text, protocol_error)`. `(None, None)` signals clean EOF.
    """
    while True:
        raw_line = stream.readline()
        if not raw_line:
            return None, None
        try:
            line = raw_line.decode("utf-8")
        except UnicodeDecodeError as exc:
            return None, f"response stream contained invalid UTF-8: {exc}"
        trimmed = line.strip()
        if not trimmed:
            continue
        if trimmed.startswith("{") or trimmed.startswith("["):
            return trimmed, None

        lowered = trimmed.lower()
        if not (lowered.startswith("content-length:") or lowered.startswith("content-type:")):
            return None, f"unexpected non-JSON response header: `{trimmed}`"

        content_length: int | None = None
        header_line = trimmed
        while True:
            if ":" not in header_line:
                return None, f"malformed MIME header: `{header_line}`"
            name, value = header_line.split(":", 1)
            if name.strip().lower() == "content-length":
                try:
                    content_length = int(value.strip())
                except ValueError:
                    return None, f"invalid Content-Length value: `{value.strip()}`"
            next_line = stream.readline()
            if not next_line:
                return None, "unexpected EOF while reading Content-Length headers"
            try:
                decoded = next_line.decode("utf-8")
            except UnicodeDecodeError as exc:
                return None, f"header contained invalid UTF-8: {exc}"
            if not decoded.strip():
                break
            header_line = decoded.strip()

        if content_length is None:
            return None, "framed response omitted `Content-Length` header"
        if content_length < 0 or content_length > MAX_FRAME_BYTES:
            return None, f"framed response length {content_length} exceeds allowed limit"
        body_bytes = _read_exact(stream, content_length)
        if body_bytes is None:
            return None, "unexpected EOF before full Content-Length payload arrived"
        try:
            return body_bytes.decode("utf-8"), None
        except UnicodeDecodeError as exc:
            return None, f"framed payload contained invalid UTF-8: {exc}"


def _read_exact(stream: BinaryIO, length: int) -> bytes | None:
    """Read exactly `length` bytes from `stream`, or return `None` on premature EOF."""
    chunks: list[bytes] = []
    remaining = length
    while remaining > 0:
        chunk = stream.read(remaining)
        if not chunk:
            return None
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


class SubprocessMcpTransport:
    """Cross-platform stdio JSON-RPC 2.0 subprocess transport for `da mcp`.

    Uses a dedicated reader thread + queue so timeouts behave identically on
    Linux, macOS, and Windows (where `select` cannot wait on pipes).
    """

    def __init__(
        self,
        command: Sequence[str] | None = None,
        *,
        framing: str = "lines",
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
        default_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S,
    ) -> None:
        if framing not in ("lines", "content-length"):
            raise ValueError(f"unsupported framing `{framing}`")
        self._command = tuple(command) if command is not None else ("da", "mcp")
        self._framing = framing
        self._cwd = str(cwd) if cwd is not None else None
        self._env = dict(env) if env is not None else None
        self._default_timeout_s = default_timeout_s

        self._proc: subprocess.Popen[bytes] | None = None
        self._responses: queue.Queue[tuple[str, Any]] = queue.Queue()
        self._stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()
        self._io_lock = threading.Lock()
        self._closed = False
        self._desynced = False
        self._timed_out_ids: set[Any] = set()

    @property
    def is_desynced(self) -> bool:
        """Return True when a prior timeout or protocol/IO error left stdio state uncertain."""
        return self._desynced

    def _ensure_started(self) -> subprocess.Popen[bytes]:
        if self._closed:
            raise DaTransportError("MCP transport is closed")
        if self._proc is not None:
            return self._proc

        merged_env = os.environ.copy()
        if self._env:
            merged_env.update(self._env)
        try:
            proc = subprocess.Popen(
                list(self._command),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=self._cwd,
                env=merged_env,
                bufsize=0,
            )
        except OSError as exc:
            raise DaTransportError(
                f"failed to spawn MCP server `{self._command[0]}`: {exc}",
                code="spawn_error",
            ) from exc

        self._proc = proc
        threading.Thread(
            target=self._stdout_reader,
            args=(proc.stdout,),
            name="da-mcp-stdout",
            daemon=True,
        ).start()
        threading.Thread(
            target=self._stderr_reader,
            args=(proc.stderr,),
            name="da-mcp-stderr",
            daemon=True,
        ).start()
        return proc

    def _stdout_reader(self, stream: BinaryIO | None) -> None:
        if stream is None:
            self._responses.put(("eof", None))
            return
        try:
            while True:
                body, proto_err = _read_framed_message(stream)
                if proto_err is not None:
                    self._responses.put(("protocol_error", proto_err))
                    continue
                if body is None:
                    self._responses.put(("eof", None))
                    return
                self._responses.put(("message", body))
        except Exception as exc:  # pragma: no cover - defensive pipe guard
            self._responses.put(("io_error", str(exc)))

    def _stderr_reader(self, stream: BinaryIO | None) -> None:
        if stream is None:
            return
        try:
            for raw in iter(stream.readline, b""):
                text = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                with self._stderr_lock:
                    self._stderr_lines.append(text)
                    if len(self._stderr_lines) > 200:
                        del self._stderr_lines[:50]
        except Exception:  # pragma: no cover - defensive pipe guard
            return

    def recent_stderr(self) -> str:
        """Return recent diagnostic lines emitted by `da mcp` on stderr."""
        with self._stderr_lock:
            return "\n".join(self._stderr_lines)

    def _write_message(self, message: dict[str, Any]) -> None:
        proc = self._ensure_started()
        if proc.stdin is None:
            raise DaTransportError("MCP server stdin is unavailable", stderr=self.recent_stderr())
        payload = _encode_frame(message, self._framing)
        try:
            proc.stdin.write(payload)
            proc.stdin.flush()
        except OSError as exc:
            raise DaTransportError(
                f"failed writing JSON-RPC message to MCP server: {exc}",
                stderr=self.recent_stderr(),
            ) from exc

    def notify(self, message: dict[str, Any]) -> None:
        with self._io_lock:
            self._write_message(message)

    def request(self, message: dict[str, Any], timeout_s: float | None = None) -> Any:
        deadline_s = self._default_timeout_s if timeout_s is None else timeout_s
        if deadline_s <= 0:
            raise ValueError("timeout_s must be positive")
        req_id = message.get("id")
        end_time = time.monotonic() + deadline_s
        with self._io_lock:
            self._write_message(message)
            while True:
                remaining = end_time - time.monotonic()
                if remaining <= 0:
                    if req_id is not None:
                        self._timed_out_ids.add(req_id)
                    self._desynced = True
                    raise DaTimeoutError(
                        f"MCP request `{message.get('method', '')}` timed out after {deadline_s:.2f}s",
                        code="timeout",
                        stderr=self.recent_stderr(),
                    )
                try:
                    kind, value = self._responses.get(timeout=remaining)
                except queue.Empty as exc:
                    if req_id is not None:
                        self._timed_out_ids.add(req_id)
                    self._desynced = True
                    raise DaTimeoutError(
                        f"MCP request `{message.get('method', '')}` timed out after {deadline_s:.2f}s",
                        code="timeout",
                        stderr=self.recent_stderr(),
                    ) from exc

                if kind == "eof":
                    self._desynced = True
                    rc = self._proc.poll() if self._proc is not None else None
                    raise DaProtocolError(
                        "MCP server closed stdout before replying",
                        code="eof",
                        stderr=self.recent_stderr(),
                        returncode=rc,
                    )
                if kind == "protocol_error":
                    self._desynced = True
                    raise DaProtocolError(
                        f"malformed MCP response frame: {value}",
                        code="frame_error",
                        stderr=self.recent_stderr(),
                    )
                if kind == "io_error":
                    self._desynced = True
                    raise DaTransportError(
                        f"I/O error reading MCP response: {value}",
                        code="io_error",
                        stderr=self.recent_stderr(),
                    )
                try:
                    parsed = json.loads(value)
                except json.JSONDecodeError as exc:
                    self._desynced = True
                    raise DaProtocolError(
                        f"MCP server returned invalid JSON: {exc}",
                        code="parse_error",
                        payload=value,
                        stderr=self.recent_stderr(),
                    ) from exc

                if isinstance(parsed, dict):
                    # Ignore server-initiated JSON-RPC notifications (no `id` field).
                    if "id" not in parsed:
                        continue
                    # Drain stale late replies belonging to previously timed-out requests.
                    resp_id = parsed.get("id")
                    if req_id is not None and resp_id != req_id and resp_id in self._timed_out_ids:
                        self._timed_out_ids.discard(resp_id)
                        if not self._timed_out_ids:
                            self._desynced = False
                        continue
                return parsed

    def close(self) -> None:
        self._closed = True
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            proc.terminate()
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2.0)
        finally:
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass


class InMemoryMcpTransport:
    """Deterministic offline MCP transport for unit and integration tests.

    Accepts either a `handler(message)` callback or a scripted list of responses
    (dicts, raw JSON strings, or Exceptions to raise).
    """

    def __init__(
        self,
        handler: Callable[[dict[str, Any]], Any] | None = None,
        *,
        responses: Sequence[Any] | None = None,
    ) -> None:
        self._handler = handler
        self._responses = list(responses) if responses is not None else []
        self.sent_requests: list[dict[str, Any]] = []
        self.sent_notifications: list[dict[str, Any]] = []
        self.closed = False

    def request(self, message: dict[str, Any], timeout_s: float | None = None) -> Any:
        if self.closed:
            raise DaTransportError("in-memory MCP transport is closed")
        self.sent_requests.append(json.loads(json.dumps(message)))
        if self._handler is not None:
            outcome = self._handler(message)
        elif self._responses:
            outcome = self._responses.pop(0)
        else:
            raise DaProtocolError(
                f"no scripted response left for method `{message.get('method')}`",
                code="eof",
            )
        if isinstance(outcome, BaseException):
            raise outcome
        if isinstance(outcome, str):
            try:
                return json.loads(outcome)
            except json.JSONDecodeError as exc:
                raise DaProtocolError(
                    f"mock MCP response was invalid JSON: {exc}",
                    code="parse_error",
                    payload=outcome,
                ) from exc
        return outcome

    def notify(self, message: dict[str, Any]) -> None:
        if self.closed:
            raise DaTransportError("in-memory MCP transport is closed")
        self.sent_notifications.append(json.loads(json.dumps(message)))

    def close(self) -> None:
        self.closed = True


class DaMcpClient:
    """Typed JSON-RPC 2.0 client for `da mcp` (`src/mcp/tools.rs`)."""

    def __init__(
        self,
        transport: McpTransport,
        *,
        default_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S,
    ) -> None:
        self._transport = transport
        self._default_timeout_s = default_timeout_s
        self._next_id = 1
        self._initialized = False
        self.server_info: dict[str, Any] = {}

    @classmethod
    def from_subprocess(
        cls,
        da_bin: str = "da",
        *,
        sessions_dir: str | Path | None = None,
        idle_timeout_ms: int | None = None,
        model: str | None = None,
        model_adapter: str | None = None,
        model_endpoint: str | None = None,
        model_api_key_env: str | None = None,
        model_hook: str | None = None,
        model_hook_args: Sequence[str] = (),
        model_coord_mode: str | None = None,
        plugins: Sequence[str] = (),
        framing: str = "lines",
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
        default_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S,
    ) -> DaMcpClient:
        """Construct a client backed by a spawned `da mcp` subprocess."""
        cmd: list[str] = [da_bin]
        for plugin in plugins:
            cmd.extend(["--plugin", plugin])
        cmd.append("mcp")
        if sessions_dir is not None:
            cmd.extend(["--sessions-dir", str(sessions_dir)])
        if idle_timeout_ms is not None:
            cmd.extend(["--idle-timeout-ms", str(idle_timeout_ms)])
        if model is not None:
            cmd.extend(["--model", model])
        if model_adapter is not None:
            cmd.extend(["--model-adapter", model_adapter])
        if model_endpoint is not None:
            cmd.extend(["--model-endpoint", model_endpoint])
        if model_api_key_env is not None:
            cmd.extend(["--model-api-key-env", model_api_key_env])
        if model_hook is not None:
            cmd.extend(["--model-hook", model_hook])
        for arg in model_hook_args:
            cmd.extend(["--model-hook-arg", arg])
        if model_coord_mode is not None:
            cmd.extend(["--model-coord-mode", model_coord_mode])
        transport = SubprocessMcpTransport(
            cmd,
            framing=framing,
            cwd=cwd,
            env=env,
            default_timeout_s=default_timeout_s,
        )
        return cls(transport, default_timeout_s=default_timeout_s)

    def __enter__(self) -> DaMcpClient:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    @property
    def is_desynced(self) -> bool:
        """Return True if the underlying transport experienced a timeout or protocol error."""
        return bool(getattr(self._transport, "is_desynced", False))

    def close(self) -> None:
        """Close the underlying transport."""
        self._transport.close()

    def _rpc(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout_s: float | None = None,
    ) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        message: dict[str, Any] = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
        }
        if params is not None:
            message["params"] = params

        raw = self._transport.request(
            message,
            timeout_s=self._default_timeout_s if timeout_s is None else timeout_s,
        )
        if not isinstance(raw, dict):
            raise DaProtocolError(
                f"expected JSON-RPC object response for `{method}`, got {type(raw).__name__}",
                code="invalid_envelope",
                payload=raw,
            )
        if raw.get("id") != req_id:
            raise DaProtocolError(
                f"JSON-RPC response id mismatch for `{method}`: expected {req_id}, got {raw.get('id')!r}",
                code="id_mismatch",
                payload=raw,
            )
        if "error" in raw and raw["error"] is not None:
            err = raw["error"]
            if isinstance(err, dict):
                raise DaToolError(
                    str(err.get("message", f"JSON-RPC error calling `{method}`")),
                    code=err.get("code"),
                    payload=err,
                )
            raise DaProtocolError(
                f"malformed JSON-RPC error field for `{method}`",
                code="invalid_error",
                payload=raw,
            )
        if "result" not in raw:
            raise DaProtocolError(
                f"JSON-RPC response for `{method}` missing both `result` and `error`",
                code="missing_result",
                payload=raw,
            )
        result = raw["result"]
        if not isinstance(result, dict):
            raise DaProtocolError(
                f"expected object `result` for `{method}`, got {type(result).__name__}",
                code="invalid_result",
                payload=raw,
            )
        return result

    def initialize(
        self,
        *,
        client_name: str = "osworld-do-anything",
        client_version: str = "0.1.0",
        protocol_version: str = DEFAULT_PROTOCOL_VERSION,
        timeout_s: float | None = None,
    ) -> dict[str, Any]:
        """Perform the MCP `initialize` + `notifications/initialized` handshake."""
        result = self._rpc(
            "initialize",
            {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": client_name, "version": client_version},
            },
            timeout_s=timeout_s,
        )
        self._transport.notify({"jsonrpc": "2.0", "method": "notifications/initialized"})
        self._initialized = True
        self.server_info = result
        return result

    def ping(self, *, timeout_s: float | None = None) -> dict[str, Any]:
        """Send an MCP `ping` request."""
        return self._rpc("ping", {}, timeout_s=timeout_s)

    def list_tools(self, *, timeout_s: float | None = None) -> list[dict[str, Any]]:
        """Call `tools/list` and return tool definition objects."""
        result = self._rpc("tools/list", {}, timeout_s=timeout_s)
        tools = result.get("tools")
        if not isinstance(tools, list):
            raise DaProtocolError(
                "`tools/list` response missing list field `tools`",
                code="invalid_tools_list",
                payload=result,
            )
        return tools

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
        *,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Invoke a `da mcp` tool and decode `structuredContent` or text JSON."""
        started = time.monotonic()
        result = self._rpc(
            "tools/call",
            {"name": name, "arguments": arguments or {}},
            timeout_s=timeout_s,
        )
        duration_ms = int((time.monotonic() - started) * 1000)
        is_error = bool(result.get("isError", False))
        payload = _extract_mcp_payload(name, result)
        outcome = ToolCallResult(
            tool=name,
            payload=payload,
            is_error=is_error,
            raw=result,
            duration_ms=duration_ms,
        )
        if is_error and raise_on_tool_error:
            err_msg = _extract_error_message(payload, f"MCP tool `{name}` failed")
            raise DaToolError(err_msg, code="tool_error", payload=payload)
        return outcome

    def session_start(
        self,
        *,
        preview_frames: bool | None = None,
        model: str | None = None,
        model_adapter: str | None = None,
        model_endpoint: str | None = None,
        model_api_key_env: str | None = None,
        model_reasoning_effort: str | None = None,
        model_coord_mode: str | None = None,
        model_hook: str | None = None,
        model_hook_args: Sequence[str] | None = None,
        timeout_s: float | None = None,
    ) -> str:
        """Start an interactive `da` session and return its `session_id`."""
        args = _omit_none(
            {
                "preview_frames": preview_frames,
                "model": model,
                "model_adapter": model_adapter,
                "model_endpoint": model_endpoint,
                "model_api_key_env": model_api_key_env,
                "model_reasoning_effort": model_reasoning_effort,
                "model_coord_mode": model_coord_mode,
                "model_hook": model_hook,
                "model_hook_args": list(model_hook_args) if model_hook_args else None,
            }
        )
        res = self.call_tool("session_start", args, timeout_s=timeout_s)
        session_id = res.payload.get("session_id") or res.payload.get("id")
        if not isinstance(session_id, str) or not session_id:
            raise DaProtocolError(
                "`session_start` did not return a non-empty `session_id`",
                code="missing_session_id",
                payload=res.payload,
            )
        return session_id

    def step(
        self,
        session_id: str,
        use: str,
        with_args: dict[str, Any] | None = None,
        *,
        expect: Sequence[dict[str, Any]] | None = None,
        save: dict[str, str] | None = None,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Execute one deterministic step inside `session_id`."""
        args: dict[str, Any] = {"session_id": session_id, "use": use}
        if with_args is not None:
            args["with"] = with_args
        if expect is not None:
            args["expect"] = list(expect)
        if save is not None:
            args["save"] = dict(save)
        return self.call_tool(
            "step",
            args,
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )

    def snapshot(
        self,
        session_id: str,
        *,
        ref: str | None = None,
        max_depth: int | None = None,
        max_nodes: int | None = None,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Capture an accessibility snapshot without executing a mutating step."""
        args = _omit_none(
            {
                "session_id": session_id,
                "ref": ref,
                "max_depth": max_depth,
                "max_nodes": max_nodes,
            }
        )
        return self.call_tool("snapshot", args, timeout_s=timeout_s)

    def act(
        self,
        session_id: str,
        goal: str,
        *,
        max_steps: int | None = None,
        hybrid: bool | None = None,
        constraints: Sequence[str] | None = None,
        verify_before_done: bool | None = None,
        allow_unmasked: bool | None = None,
        roi_zoom: bool | None = None,
        screenshot: bool | None = None,
        som: bool | None = None,
        coord_mode: str | None = None,
        evidence: Any = None,
        model: str | None = None,
        adapter: str | None = None,
        endpoint: str | None = None,
        api_key_env: str | None = None,
        reasoning_effort: str | None = None,
        hook: str | None = None,
        hook_args: Sequence[str] | None = None,
        timeout_ms: int | None = None,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Invoke `da mcp` `act` with optional hybrid, verify, constraint, and zoom controls."""
        args = _omit_none(
            {
                "session_id": session_id,
                "goal": goal,
                "max_steps": max_steps,
                "hybrid": hybrid,
                "constraints": list(constraints) if constraints else None,
                "verify_before_done": verify_before_done,
                "allow_unmasked": allow_unmasked,
                "roi_zoom": roi_zoom,
                "screenshot": screenshot,
                "som": som,
                "coord_mode": coord_mode,
                "evidence": evidence,
                "model": model,
                "adapter": adapter,
                "endpoint": endpoint,
                "api_key_env": api_key_env,
                "reasoning_effort": reasoning_effort,
                "hook": hook,
                "hook_args": list(hook_args) if hook_args else None,
                "timeout_ms": timeout_ms,
            }
        )
        return self.call_tool(
            "act",
            args,
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )

    def locate(
        self,
        session_id: str,
        query: str,
        *,
        click: bool | None = None,
        deep_think: bool | None = None,
        som: bool | None = None,
        coord_mode: str | None = None,
        timeout_ms: int | None = None,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Invoke visual `locate` grounding inside `session_id`."""
        args = _omit_none(
            {
                "session_id": session_id,
                "query": query,
                "click": click,
                "deep_think": deep_think,
                "som": som,
                "coord_mode": coord_mode,
                "timeout_ms": timeout_ms,
            }
        )
        return self.call_tool("locate", args, timeout_s=timeout_s)

    def judge(
        self,
        session_id: str,
        rubric: str,
        *,
        evidence: Any = None,
        screenshot: bool | None = None,
        timeout_ms: int | None = None,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Invoke semantic `judge` evaluation over session evidence."""
        args = _omit_none(
            {
                "session_id": session_id,
                "rubric": rubric,
                "evidence": evidence,
                "screenshot": screenshot,
                "timeout_ms": timeout_ms,
            }
        )
        return self.call_tool("judge", args, timeout_s=timeout_s)

    def export(
        self,
        session_id: str,
        *,
        name: str | None = None,
        include_reads: bool | None = None,
        out: str | Path | None = None,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Export passed steps of `session_id` to deterministic YAML."""
        args = _omit_none(
            {
                "session_id": session_id,
                "name": name,
                "include_reads": include_reads,
                "out": str(out) if out is not None else None,
            }
        )
        return self.call_tool("export", args, timeout_s=timeout_s)

    def session_stop(
        self,
        session_id: str,
        *,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Close all live resources and clean up `session_id`."""
        return self.call_tool(
            "session_stop",
            {"session_id": session_id},
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )


class SubprocessCliRunner:
    """Real subprocess runner for `da --output json ...` invocations."""

    def run(
        self,
        argv: Sequence[str],
        *,
        timeout_s: float | None = None,
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> CliCommandResult:
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)
        started = time.monotonic()
        try:
            completed = subprocess.run(
                list(argv),
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout_s,
                cwd=str(cwd) if cwd is not None else None,
                env=merged_env,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            stderr_text = ""
            if isinstance(exc.stderr, bytes):
                stderr_text = exc.stderr.decode("utf-8", errors="replace")
            elif isinstance(exc.stderr, str):
                stderr_text = exc.stderr
            raise DaTimeoutError(
                f"command `{' '.join(argv[:4])}` timed out after {timeout_s}s",
                code="timeout",
                stderr=stderr_text,
            ) from exc
        except OSError as exc:
            raise DaTransportError(
                f"failed to execute `{argv[0]}`: {exc}",
                code="spawn_error",
            ) from exc
        duration_ms = int((time.monotonic() - started) * 1000)
        return CliCommandResult(
            argv=tuple(argv),
            returncode=completed.returncode,
            stdout=completed.stdout,
            stderr=completed.stderr,
            duration_ms=duration_ms,
        )


class InMemoryCliRunner:
    """Deterministic offline CLI runner for testing `DaSessionClient`."""

    def __init__(
        self,
        handler: Callable[[tuple[str, ...]], CliCommandResult] | None = None,
        *,
        results: Sequence[CliCommandResult | BaseException] | None = None,
    ) -> None:
        self._handler = handler
        self._results = list(results) if results is not None else []
        self.commands: list[tuple[str, ...]] = []

    def run(
        self,
        argv: Sequence[str],
        *,
        timeout_s: float | None = None,
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> CliCommandResult:
        cmd = tuple(argv)
        self.commands.append(cmd)
        if self._handler is not None:
            return self._handler(cmd)
        if self._results:
            outcome = self._results.pop(0)
            if isinstance(outcome, BaseException):
                raise outcome
            return outcome
        raise DaProtocolError(f"no scripted CLI result left for {cmd}", code="eof")


class DaSessionClient:
    """Typed CLI wrapper for `da --output json session ...` and `da report`."""

    def __init__(
        self,
        *,
        da_bin: str = "da",
        sessions_dir: str | Path | None = None,
        idle_timeout_ms: int | None = None,
        plugins: Sequence[str] = (),
        runner: CliRunner | None = None,
        default_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S,
        cwd: str | Path | None = None,
        env: Mapping[str, str] | None = None,
    ) -> None:
        self._da_bin = da_bin
        self._sessions_dir = str(sessions_dir) if sessions_dir is not None else None
        self._idle_timeout_ms = idle_timeout_ms
        self._plugins = tuple(plugins)
        self._runner: CliRunner = runner if runner is not None else SubprocessCliRunner()
        self._default_timeout_s = default_timeout_s
        self._cwd = cwd
        self._env = env

    def _base_session_argv(self) -> list[str]:
        argv: list[str] = [self._da_bin, "--output", "json"]
        for plugin in self._plugins:
            argv.extend(["--plugin", plugin])
        argv.append("session")
        if self._sessions_dir is not None:
            argv.extend(["--sessions-dir", self._sessions_dir])
        if self._idle_timeout_ms is not None:
            argv.extend(["--idle-timeout-ms", str(self._idle_timeout_ms)])
        return argv

    def _run_json(
        self,
        tool_name: str,
        argv: Sequence[str],
        *,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        res = self._runner.run(
            argv,
            timeout_s=self._default_timeout_s if timeout_s is None else timeout_s,
            cwd=self._cwd,
            env=self._env,
        )
        stdout = res.stdout.strip()
        payload: dict[str, Any] = {}
        if stdout:
            try:
                parsed = json.loads(stdout)
            except json.JSONDecodeError as exc:
                if res.returncode != 0:
                    raise DaToolError(
                        res.stderr.strip() or f"`da` exited with code {res.returncode}",
                        code=res.returncode,
                        stderr=res.stderr,
                        returncode=res.returncode,
                    ) from exc
                raise DaProtocolError(
                    f"`da` returned invalid JSON on stdout: {exc}",
                    code="parse_error",
                    payload=stdout,
                    stderr=res.stderr,
                    returncode=res.returncode,
                ) from exc
            if not isinstance(parsed, dict):
                raise DaProtocolError(
                    f"expected JSON object from `da`, got {type(parsed).__name__}",
                    code="invalid_json",
                    payload=parsed,
                    stderr=res.stderr,
                    returncode=res.returncode,
                )
            payload = parsed

        is_error = res.returncode != 0
        outcome = ToolCallResult(
            tool=tool_name,
            payload=payload,
            is_error=is_error,
            raw={"returncode": res.returncode, "stderr": res.stderr},
            duration_ms=res.duration_ms,
        )
        if is_error and raise_on_tool_error:
            default_msg = res.stderr.strip() or f"`da` `{tool_name}` exited with code {res.returncode}"
            err_msg = _extract_error_message(payload, default_msg)
            raise DaToolError(
                err_msg,
                code=res.returncode,
                payload=payload or None,
                stderr=res.stderr,
                returncode=res.returncode,
            )
        return outcome

    def session_start(
        self,
        *,
        preview_frames: bool = False,
        model: str | None = None,
        model_adapter: str | None = None,
        model_endpoint: str | None = None,
        model_api_key_env: str | None = None,
        model_reasoning_effort: str | None = None,
        model_coord_mode: str | None = None,
        model_hook: str | None = None,
        model_hook_args: Sequence[str] = (),
        timeout_s: float | None = None,
    ) -> str:
        """Run `da --output json session start` and return `session_id`."""
        argv = self._base_session_argv() + ["start"]
        if preview_frames:
            argv.append("--preview-frames")
        if model is not None:
            argv.extend(["--model", model])
        if model_adapter is not None:
            argv.extend(["--model-adapter", model_adapter])
        if model_endpoint is not None:
            argv.extend(["--model-endpoint", model_endpoint])
        if model_api_key_env is not None:
            argv.extend(["--model-api-key-env", model_api_key_env])
        if model_reasoning_effort is not None:
            argv.extend(["--model-reasoning-effort", model_reasoning_effort])
        if model_coord_mode is not None:
            argv.extend(["--model-coord-mode", model_coord_mode])
        if model_hook is not None:
            argv.extend(["--model-hook", model_hook])
        for arg in model_hook_args:
            argv.extend(["--model-hook-arg", arg])

        res = self._run_json("session_start", argv, timeout_s=timeout_s)
        session_id = res.payload.get("session_id") or res.payload.get("id")
        if not isinstance(session_id, str) or not session_id:
            raise DaProtocolError(
                "`da session start` did not return a non-empty `session_id`",
                code="missing_session_id",
                payload=res.payload,
            )
        return session_id

    def step(
        self,
        session_id: str,
        use: str,
        with_args: dict[str, Any] | None = None,
        *,
        save: dict[str, str] | None = None,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Run `da --output json session step <id> --use <step> --with <json>`."""
        argv = self._base_session_argv() + ["step", session_id, "--use", use]
        if with_args is not None:
            argv.extend(["--with", json.dumps(with_args, separators=(",", ":"))])
        if save:
            for key, jsonpath in save.items():
                argv.extend(["--save", f"{key}={jsonpath}"])
        return self._run_json(
            "step",
            argv,
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )

    def snapshot(
        self,
        session_id: str,
        *,
        ref: str | None = None,
        max_depth: int | None = None,
        max_nodes: int | None = None,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Run `da --output json session snapshot <id>`."""
        argv = self._base_session_argv() + ["snapshot", session_id]
        if ref is not None:
            argv.extend(["--ref", ref])
        if max_depth is not None:
            argv.extend(["--max-depth", str(max_depth)])
        if max_nodes is not None:
            argv.extend(["--max-nodes", str(max_nodes)])
        return self._run_json("snapshot", argv, timeout_s=timeout_s)

    def act(
        self,
        session_id: str,
        goal: str,
        *,
        max_steps: int | None = None,
        hybrid: bool = False,
        constraints: Sequence[str] = (),
        verify_before_done: bool = False,
        allow_unmasked: bool = False,
        roi_zoom: bool = False,
        screenshot: bool = False,
        som: bool = False,
        coord_mode: str | None = None,
        evidence: Any = None,
        model: str | None = None,
        adapter: str | None = None,
        endpoint: str | None = None,
        api_key_env: str | None = None,
        reasoning_effort: str | None = None,
        hook: str | None = None,
        hook_args: Sequence[str] = (),
        timeout_ms: int | None = None,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Run `da --output json session act <id>` with hybrid OSWorld flags."""
        argv = self._base_session_argv() + ["act", session_id, "--goal", goal]
        if max_steps is not None:
            argv.extend(["--max-steps", str(max_steps)])
        if hybrid:
            argv.append("--hybrid")
        for constraint in constraints:
            argv.extend(["--constraint", constraint])
        if verify_before_done:
            argv.append("--verify-before-done")
        if allow_unmasked:
            argv.append("--allow-unmasked")
        if roi_zoom:
            argv.append("--roi-zoom")
        if screenshot:
            argv.append("--screenshot")
        if som:
            argv.append("--som")
        if coord_mode is not None:
            argv.extend(["--coord-mode", coord_mode])
        if evidence is not None:
            argv.extend(["--evidence", json.dumps(evidence, separators=(",", ":"))])
        if model is not None:
            argv.extend(["--model", model])
        if adapter is not None:
            argv.extend(["--adapter", adapter])
        if endpoint is not None:
            argv.extend(["--endpoint", endpoint])
        if api_key_env is not None:
            argv.extend(["--api-key-env", api_key_env])
        if reasoning_effort is not None:
            argv.extend(["--reasoning-effort", reasoning_effort])
        if hook is not None:
            argv.extend(["--hook", hook])
        for arg in hook_args:
            argv.extend(["--hook-arg", arg])
        if timeout_ms is not None:
            argv.extend(["--timeout-ms", str(timeout_ms)])
        return self._run_json(
            "act",
            argv,
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )

    def session_stop(
        self,
        session_id: str,
        *,
        timeout_s: float | None = None,
        raise_on_tool_error: bool = True,
    ) -> ToolCallResult:
        """Run `da --output json session stop <id>`."""
        argv = self._base_session_argv() + ["stop", session_id]
        return self._run_json(
            "session_stop",
            argv,
            timeout_s=timeout_s,
            raise_on_tool_error=raise_on_tool_error,
        )

    def report(
        self,
        record_dir: str | Path,
        *,
        out_html: str | Path,
        summary_md: str | Path | None = None,
        shareable: bool = False,
        timeout_s: float | None = None,
    ) -> ToolCallResult:
        """Run `da --output json report <record_dir> -o <out_html>`."""
        argv = [
            self._da_bin,
            "--output",
            "json",
            "report",
            str(record_dir),
            "-o",
            str(out_html),
        ]
        if summary_md is not None:
            argv.extend(["--summary-md", str(summary_md)])
        if shareable:
            argv.append("--shareable")
        return self._run_json("report", argv, timeout_s=timeout_s)


def _omit_none(mapping: dict[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in mapping.items() if value is not None}


def _extract_mcp_payload(tool_name: str, result: dict[str, Any]) -> dict[str, Any]:
    """Extract structured JSON from an MCP `CallToolResult`.

    Prefers `structuredContent` (always emitted by `da mcp`), falling back to
    parsing the first text item in `content` as JSON.
    """
    structured = result.get("structuredContent")
    if isinstance(structured, dict):
        return structured

    content = result.get("content")
    if isinstance(content, list):
        for item in content:
            if isinstance(item, dict) and item.get("type") == "text":
                text = item.get("text")
                if isinstance(text, str) and text.strip():
                    try:
                        parsed = json.loads(text)
                    except json.JSONDecodeError:
                        return {"text": text}
                    if isinstance(parsed, dict):
                        return parsed
                    return {"value": parsed}
    raise DaProtocolError(
        f"MCP tool `{tool_name}` response missing both `structuredContent` and JSON `content`",
        code="missing_payload",
        payload=result,
    )


def _extract_error_message(payload: dict[str, Any], fallback: str) -> str:
    err = payload.get("error")
    if isinstance(err, dict) and isinstance(err.get("message"), str) and err["message"].strip():
        return err["message"].strip()
    if isinstance(err, str) and err.strip():
        return err.strip()
    for key in ("message", "reason", "detail", "text"):
        val = payload.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    status = payload.get("status")
    if isinstance(status, str) and status.strip():
        return f"{fallback} (status={status.strip()})"
    return fallback
