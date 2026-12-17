"""OSWorld / OSWorld 2.1 agent adapter driving `do-anything` (`da`) in Hybrid mode.

Implements OSWorld's standard `reset(...)` and `predict(instruction, obs)` contract
over pluggable `DaMcpClient` or `DaSessionClient` transports, exporting per-task
`steps.jsonl`, `report.json`, `meta.json`, and `osworld_trace.json` artifacts
directly compatible with `da report` and `benchmarks/osworld/attribution.py`.
"""

from __future__ import annotations

import json
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Mapping, Sequence

from .routing import RoutingDecision, route_task
from .transport import (
    DaMcpClient,
    DaProtocolError,
    DaSessionClient,
    DaTimeoutError,
    DaTransportError,
    ToolCallResult,
    _extract_error_message,
)

# Read-only verification steps recognized by Stream 2's `--verify-before-done` gate.
VERIFICATION_STEP_ACTIONS: frozenset[str] = frozenset(
    {
        "cli.run",
        "shell.exec",
        "db.query",
        "desktop.read",
        "browser.read",
        "http.request",
        "desktop.read_clipboard",
        "browser.read_clipboard",
    }
)

# Non-mutating setup/observation actions excluded when detecting the last mutating step.
NON_MUTATING_ACTIONS: frozenset[str] = frozenset(
    {
        "desktop.attach",
        "desktop.list_windows",
        "desktop.screenshot",
        "desktop.read",
        "desktop.read_clipboard",
        "desktop.wait",
        "browser.open",
        "browser.read",
        "browser.read_clipboard",
        "browser.screenshot",
        "browser.wait",
        "snapshot",
        "model.act",
        "model/act",
        "model.locate",
        "model.judge",
        "model.extract",
        "ai.judge",
        "ai.extract",
    }
)


@dataclass(frozen=True)
class HybridAgentConfig:
    """Configuration for `DoAnythingHybridAgent` on OSWorld / OSWorld 2.1."""

    transport: str = "mcp"
    da_bin: str = "da"
    sessions_dir: str | None = None
    trajectory_dir: str | None = None
    model: str | None = None
    model_adapter: str | None = None
    model_endpoint: str | None = None
    model_api_key_env: str | None = None
    model_reasoning_effort: str | None = None
    model_hook: str | None = None
    model_hook_args: tuple[str, ...] = ()
    coord_mode: str = "auto"
    max_steps: int = 50
    step_per_predict: bool = False
    steps_per_predict: int = 5
    hybrid: bool = True
    verify_before_done: bool = True
    allow_unmasked: bool = True
    roi_zoom: bool = True
    screenshot: bool = True
    som: bool = False
    attach_desktop_screen: bool = True
    strict_desktop_attach: bool = False
    auto_attach_chrome_cdp: bool = True
    always_attach_chrome_cdp: bool = False
    chrome_cdp_connect: str = "auto"
    chrome_bootstrap_url: str = "about:blank"
    action_chunk_limit: int = 5
    extra_constraints: tuple[str, ...] = ()
    step_timeout_s: float = 120.0
    act_timeout_ms: int = 30_000
    done_on_max_steps: bool = True
    client_verify_fallback: bool = True
    keep_session_open: bool = False


@dataclass
class TaskRunSummary:
    """Structured telemetry produced for one OSWorld task run."""

    task_id: str
    domain: str
    instruction: str
    status: str
    osworld_action: str
    session_id: str | None = None
    steps_taken: int = 0
    steps: list[dict[str, Any]] = field(default_factory=list)
    routing: dict[str, Any] = field(default_factory=dict)
    constraints: list[str] = field(default_factory=list)
    verification_gate_triggered: bool = False
    client_verification_enforced: bool = False
    has_post_mutation_verification: bool = False
    chunk_events: list[dict[str, Any]] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    error: str | None = None
    duration_ms: int = 0
    usage: dict[str, Any] = field(default_factory=dict)
    artifact_dir: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "task_id": self.task_id,
            "domain": self.domain,
            "instruction": self.instruction,
            "status": self.status,
            "osworld_action": self.osworld_action,
            "session_id": self.session_id,
            "steps_taken": self.steps_taken,
            "routing": self.routing,
            "constraints": self.constraints,
            "verification_gate_triggered": self.verification_gate_triggered,
            "client_verification_enforced": self.client_verification_enforced,
            "has_post_mutation_verification": self.has_post_mutation_verification,
            "chunk_events": self.chunk_events,
            "warnings": self.warnings,
            "error": self.error,
            "duration_ms": self.duration_ms,
            "usage": self.usage,
            "artifact_dir": self.artifact_dir,
        }


def has_post_mutation_verification(steps: Sequence[Mapping[str, Any]]) -> bool:
    """Return True if at least one passed deterministic verification step ran after the last mutation."""
    last_mutation_idx = -1
    for idx, step in enumerate(steps):
        action = str(step.get("action") or step.get("name") or "")
        if not action or action in NON_MUTATING_ACTIONS:
            continue
        if action in VERIFICATION_STEP_ACTIONS:
            # `shell.exec` / `cli.run` can mutate or verify; treat shell commands with explicit
            # mutation indicators as mutating, otherwise check below.
            if _looks_like_mutating_shell(action, step):
                last_mutation_idx = idx
            continue
        last_mutation_idx = idx

    if last_mutation_idx == -1:
        # Pure shell/verification task: any passed verification step satisfies the check.
        return any(
            str(s.get("action") or s.get("name") or "") in VERIFICATION_STEP_ACTIONS
            and str(s.get("status") or "passed") == "passed"
            for s in steps
        )

    for step in steps[last_mutation_idx + 1 :]:
        action = str(step.get("action") or step.get("name") or "")
        status = str(step.get("status") or "passed")
        if action in VERIFICATION_STEP_ACTIONS and status == "passed":
            return True
    return False


def _looks_like_mutating_shell(action: str, step: Mapping[str, Any]) -> bool:
    if action not in ("shell.exec", "cli.run"):
        return False
    args = step.get("raw_args") or step.get("args") or {}
    if not isinstance(args, Mapping):
        return False
    raw_cmd = str(args.get("command") or args.get("cmd") or "")
    if not raw_cmd.strip():
        return False
    # Strip harmless fd redirections (`2>/dev/null`, `1>/dev/null`, `>/dev/null`, `2>&1`, `1>&2`)
    # before checking for shell file-output redirection.
    cleaned = raw_cmd.lower()
    for benign in ("2>/dev/null", "1>/dev/null", ">/dev/null", "2>&1", "1>&2"):
        cleaned = cleaned.replace(benign, " ")
    mutating_tokens = (
        "mv ",
        "cp ",
        "rm ",
        "mkdir ",
        "chmod ",
        "chown ",
        "sed -i",
        "tee ",
        " > ",
        " >> ",
        "touch ",
        "ln ",
        "unzip ",
        "tar -x",
        "tar -c",
        "git commit",
        "code --install-extension",
        "libreoffice --headless",
        "soffice --headless",
        "gsettings set ",
        "dconf write ",
        ".save(",
        ".write(",
        ".write_text(",
        ".write_bytes(",
        "os.replace(",
        "open(",
    )
    # Read-only python checks opening files in read mode are verification, not mutation.
    if (
        "open(" in cleaned
        and not any(
            m in cleaned
            for m in ("'w'", '"w"', "'wb'", '"wb"', "'a'", '"a"', "'ab'", '"ab"', "'x'", '"x"', "'r+'", '"r+"')
        )
    ):
        mutating_tokens = tuple(t for t in mutating_tokens if t != "open(")
    if "zipfile(" in cleaned and any(m in cleaned for m in ("'w'", '"w"', "'a'", '"a"')):
        return True
    return any(tok in cleaned for tok in mutating_tokens)


def normalize_step_record(step: Mapping[str, Any], index: int) -> dict[str, Any]:
    """Normalize a `da` step dict into the canonical `StepRecord` JSONL shape (`src/session/store.rs`)."""
    action = str(step.get("action") or step.get("name") or step.get("use") or "step")
    raw_args = step.get("raw_args")
    if raw_args is None:
        raw_args = step.get("args")
    if raw_args is None:
        raw_args = step.get("with")
    if raw_args is None:
        raw_args = {}

    status = str(step.get("status") or "passed")
    err = step.get("error")
    if isinstance(err, Mapping):
        err_text: str | None = str(err.get("message") or json.dumps(err))
    elif isinstance(err, str) and err:
        err_text = err
    else:
        err_text = None

    record: dict[str, Any] = {
        "index": int(step.get("index", index)),
        "action": action,
        "raw_args": raw_args,
        "status": status,
        "error": err_text,
        "started_at_ms": int(step.get("started_at_ms", 0)),
        "duration_ms": int(step.get("duration_ms", 0)),
        "result": step.get("result"),
    }
    for optional_key in (
        "used_ref",
        "synthesized_locator",
        "target_bounds",
        "model",
        "latency_ms",
        "usage",
        "trace_id",
        "confidence",
        "origin",
    ):
        if step.get(optional_key) is not None:
            record[optional_key] = step[optional_key]
    return record


def task_artifact_dirname(domain: str, task_id: str) -> str:
    """Return a sanitized 1-level directory name `<domain>__<task_id>` for `da report`.

    `src/report.rs::read_cases` scans immediate child directories for `meta.json`,
    so keeping each task one level below `trajectory_dir` makes
    `da report <trajectory_dir> -o report.html` work out of the box.
    """
    def sanitize(part: str) -> str:
        cleaned = "".join(
            ch if (ch.isascii() and (ch.isalnum() or ch in ("-", "_", "."))) else "_"
            for ch in part.strip()
        ).strip("._")
        return cleaned or "task"

    dom = sanitize(domain) if domain and domain.strip() else "general"
    tid = sanitize(task_id) if task_id and task_id.strip() else "unknown_task"
    return f"{dom}__{tid}"


def export_task_artifacts(task_dir: Path, summary: TaskRunSummary) -> Path:
    """Persist `steps.jsonl`, `report.json`, `osworld_trace.json`, and `meta.json` (last).

    The layout matches `src/report.rs::read_recorded_case` so running
    `da report <trajectory_root> -o report.html` renders every task cleanly.
    """
    task_dir.mkdir(parents=True, exist_ok=True)
    case_name = f"{summary.domain}/{summary.task_id}" if summary.domain else summary.task_id

    # 1. `steps.jsonl` matching `src/session/store.rs::StepRecord`.
    steps_path = task_dir / "steps.jsonl"
    with steps_path.open("w", encoding="utf-8", newline="\n") as handle:
        for idx, step in enumerate(summary.steps, start=1):
            rec = normalize_step_record(step, idx)
            handle.write(json.dumps(rec, ensure_ascii=False) + "\n")

    # 2. `report.json` matching `src/report.rs::read_recorded_case`.
    report_steps: list[dict[str, Any]] = []
    for idx, step in enumerate(summary.steps, start=1):
        rec = normalize_step_record(step, idx)
        rep_step: dict[str, Any] = {
            "name": rec["action"],
            "status": rec["status"],
            "duration_ms": rec["duration_ms"],
            "args": rec["raw_args"],
        }
        if rec["result"] is not None:
            rep_step["result"] = rec["result"]
        if rec["error"]:
            rep_step["error"] = {
                "kind": "assertion" if rec["status"] == "failed" else "execution",
                "message": rec["error"],
            }
        for key in ("target_bounds", "model", "latency_ms", "usage", "trace_id", "confidence"):
            if key in rec:
                rep_step[key] = rec[key]
        report_steps.append(rep_step)

    report_status = "passed" if summary.status == "done" and not summary.error else (
        "error" if summary.error else "failed"
    )
    report_doc: dict[str, Any] = {
        "name": case_name,
        "status": report_status,
        "duration_ms": summary.duration_ms,
        "steps": report_steps,
    }
    if summary.error:
        report_doc["error"] = {"kind": "execution", "message": summary.error}
    (task_dir / "report.json").write_text(
        json.dumps(report_doc, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )

    # 3. `osworld_trace.json` carrying hybrid routing, constraints, chunking, and verify stats.
    trace_doc = summary.to_dict()
    trace_doc["artifact_dir"] = str(task_dir)
    (task_dir / "osworld_trace.json").write_text(
        json.dumps(trace_doc, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )

    # 4. `meta.json` written LAST as `da report`'s atomic completeness marker.
    meta_doc = {
        "schema_version": 1,
        "kind": "exploration",
        "case_name": case_name,
        "status": report_status,
        "task_id": summary.task_id,
        "domain": summary.domain,
        "osworld_action": summary.osworld_action,
    }
    (task_dir / "meta.json").write_text(
        json.dumps(meta_doc, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    return task_dir


class DoAnythingHybridAgent:
    """OSWorld / OSWorld 2.1 agent driving `da` over MCP or CLI in Hybrid mode."""

    def __init__(
        self,
        config: HybridAgentConfig | None = None,
        *,
        client: DaMcpClient | DaSessionClient | None = None,
    ) -> None:
        self.config = config if config is not None else HybridAgentConfig()
        self._client = client
        self._owns_client = client is None
        self._mcp_initialized = False
        self._client_needs_restart = False

        self.task_config: dict[str, Any] = {}
        self.runtime_logger: Any = None
        self._session_id: str | None = None
        self._turn = 0
        self._total_steps = 0
        self._steps: list[dict[str, Any]] = []
        self._warnings: list[str] = []
        self._chunk_events: list[dict[str, Any]] = []
        self._usage: dict[str, int] = {}
        self._verification_gate_triggered = False
        self._client_verification_enforced = False
        self._routing: RoutingDecision | None = None
        self._started_at_ms: int = 0
        self.last_summary: TaskRunSummary | None = None

    def __enter__(self) -> DoAnythingHybridAgent:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _recycle_owned_client(self) -> None:
        """Close an owned MCP subprocess so the next task starts from a clean transport."""
        if self._owns_client and isinstance(self._client, DaMcpClient):
            try:
                self._client.close()
            except Exception:  # pragma: no cover - teardown safety guard
                pass
            self._client = None
            self._mcp_initialized = False
        self._client_needs_restart = False

    def close(self) -> None:
        """Stop any open `da` session and close an owned MCP transport."""
        self._stop_session_safely()
        self._recycle_owned_client()

    def reset(
        self,
        runtime_logger: Any = None,
        *,
        task_config: Mapping[str, Any] | None = None,
    ) -> None:
        """Reset agent state for a new OSWorld task.

        Accepts both OSWorld's `reset(runtime_logger)` call shape and explicit
        `reset(task_config=...)` (or positional `reset(task_config_dict)`).
        """
        self._stop_session_safely()
        if self._owns_client and (
            self._client_needs_restart or bool(getattr(self._client, "is_desynced", False))
        ):
            self._recycle_owned_client()
        if isinstance(runtime_logger, Mapping) and task_config is None:
            self.task_config = dict(runtime_logger)
            self.runtime_logger = None
        else:
            self.runtime_logger = runtime_logger
            self.task_config = dict(task_config) if task_config is not None else {}

        self._session_id = None
        self._turn = 0
        self._total_steps = 0
        self._steps = []
        self._warnings = []
        self._chunk_events = []
        self._usage = {}
        self._verification_gate_triggered = False
        self._client_verification_enforced = False
        self._routing = None
        self._started_at_ms = int(time.time() * 1000)
        self.last_summary = None

    def _get_client(self) -> DaMcpClient | DaSessionClient:
        if self._client is None:
            if self.config.transport == "mcp":
                self._client = DaMcpClient.from_subprocess(
                    da_bin=self.config.da_bin,
                    sessions_dir=self.config.sessions_dir,
                    model=self.config.model,
                    model_adapter=self.config.model_adapter,
                    model_endpoint=self.config.model_endpoint,
                    model_api_key_env=self.config.model_api_key_env,
                    model_hook=self.config.model_hook,
                    model_hook_args=self.config.model_hook_args,
                    model_coord_mode=self.config.coord_mode,
                    default_timeout_s=self.config.step_timeout_s,
                )
            elif self.config.transport == "cli":
                self._client = DaSessionClient(
                    da_bin=self.config.da_bin,
                    sessions_dir=self.config.sessions_dir,
                    default_timeout_s=self.config.step_timeout_s,
                )
            else:
                raise ValueError(
                    f"unsupported transport `{self.config.transport}`; expected `mcp` or `cli`"
                )
        if isinstance(self._client, DaMcpClient) and not self._mcp_initialized:
            self._client.initialize(timeout_s=self.config.step_timeout_s)
            self._mcp_initialized = True
        return self._client

    def _stop_session_safely(self) -> None:
        if self._client_needs_restart and self._owns_client:
            self._session_id = None
            self._recycle_owned_client()
            return
        if self._session_id is None or self.config.keep_session_open:
            return
        sid = self._session_id
        self._session_id = None
        if self._client is None:
            return
        try:
            self._client.session_stop(
                sid,
                timeout_s=min(self.config.step_timeout_s, 15.0),
                raise_on_tool_error=False,
            )
        except Exception as exc:  # pragma: no cover - teardown safety guard
            self._warnings.append(f"session_stop warning: {exc}")
            if self._owns_client and isinstance(self._client, DaMcpClient):
                self._recycle_owned_client()

    def _bootstrap_session(
        self,
        client: DaMcpClient | DaSessionClient,
        routing: RoutingDecision,
    ) -> str:
        if self._session_id is not None:
            return self._session_id

        start_kwargs: dict[str, Any] = {
            "model": self.config.model,
            "model_adapter": self.config.model_adapter,
            "model_endpoint": self.config.model_endpoint,
            "model_api_key_env": self.config.model_api_key_env,
            "model_reasoning_effort": self.config.model_reasoning_effort,
            "model_coord_mode": self.config.coord_mode,
            "model_hook": self.config.model_hook,
            "model_hook_args": self.config.model_hook_args or None,
            "timeout_s": self.config.step_timeout_s,
        }
        if isinstance(client, DaSessionClient):
            start_kwargs["model_hook_args"] = self.config.model_hook_args
        sid = client.session_start(**start_kwargs)
        self._session_id = sid

        if self.config.attach_desktop_screen:
            attach_args: dict[str, Any] = {"screen": True}
            if self.config.allow_unmasked:
                attach_args["mask_inputs"] = False
            self._bootstrap_step(
                client,
                sid,
                "desktop.attach",
                attach_args,
                fatal=self.config.strict_desktop_attach,
            )

        need_chrome = self.config.always_attach_chrome_cdp or (
            self.config.auto_attach_chrome_cdp
            and bool(routing.recommended_flags.get("attach_chrome_cdp", False))
        )
        if need_chrome:
            self._bootstrap_step(
                client,
                sid,
                "browser.open",
                {
                    "url": self.config.chrome_bootstrap_url,
                    "connect": self.config.chrome_cdp_connect,
                },
                fatal=False,
            )
        return sid

    def _bootstrap_step(
        self,
        client: DaMcpClient | DaSessionClient,
        session_id: str,
        use: str,
        with_args: dict[str, Any],
        *,
        fatal: bool,
    ) -> None:
        started_ms = int(time.time() * 1000)
        try:
            res = client.step(
                session_id,
                use,
                with_args,
                timeout_s=self.config.step_timeout_s,
                raise_on_tool_error=fatal,
            )
            step_status = "error" if res.is_error else "passed"
            err_msg = None if not res.is_error else str(res.payload.get("error") or res.payload)
            if res.is_error:
                self._warnings.append(f"non-fatal bootstrap `{use}` failed: {err_msg}")
            self._steps.append(
                {
                    "index": len(self._steps) + 1,
                    "action": use,
                    "raw_args": with_args,
                    "status": step_status,
                    "error": err_msg,
                    "started_at_ms": started_ms,
                    "duration_ms": res.duration_ms,
                    "result": res.payload,
                }
            )
        except DaTransportError as exc:
            if isinstance(exc, (DaTimeoutError, DaProtocolError)) or bool(
                getattr(self._client, "is_desynced", False)
            ):
                self._client_needs_restart = True
            self._steps.append(
                {
                    "index": len(self._steps) + 1,
                    "action": use,
                    "raw_args": with_args,
                    "status": "error",
                    "error": exc.message,
                    "started_at_ms": started_ms,
                    "duration_ms": 0,
                    "result": exc.payload,
                }
            )
            if fatal:
                raise
            self._warnings.append(f"non-fatal bootstrap `{use}` error: {exc.message}")

    def _build_goal(self, instruction: str, routing: RoutingDecision) -> str:
        parts = [instruction.strip()]
        if routing.playbooks:
            snippets = [
                pb.to_prompt_block(effective_route=routing.primary_route)
                for pb in routing.playbooks[:3]
            ]
            parts.append("Hybrid Routing Hints:\n" + "\n\n".join(snippets))
        if len(routing.playbooks) >= 2:
            parts.append(
                "Multi-app workflow: check `snapshot.active_surface` and `snapshot.other_surfaces` to coordinate "
                "browser (`browser.*`) and desktop (`desktop.*`) seamlessly; use `locate_click` (with optional "
                "`button`/`modifiers`) or `locate_drag` for visual controls."
            )
        if self.config.action_chunk_limit > 1:
            parts.append(
                f"Execution policy: prefer deterministic `shell.exec` / `browser.*` before pixel clicks; "
                f"batch up to {self.config.action_chunk_limit} safe sequential actions when unambiguous; "
                f"verify persisted output before returning done."
            )
        return "\n\n".join(parts)

    def _build_evidence(
        self,
        routing: RoutingDecision,
        obs: Mapping[str, Any] | None,
    ) -> dict[str, Any]:
        evidence = routing.to_evidence()
        task_meta = {
            "task_id": self._task_id(),
            "domain": self._domain(),
            "turn": self._turn,
            "action_chunk_limit": self.config.action_chunk_limit,
        }
        if obs:
            obs_summary: dict[str, Any] = {
                "has_screenshot": bool(obs.get("screenshot")),
                "has_accessibility_tree": bool(obs.get("accessibility_tree")),
            }
            if isinstance(obs.get("atspi_node_count"), int):
                obs_summary["atspi_node_count"] = obs["atspi_node_count"]
            if isinstance(obs.get("small_target_px"), (int, float)):
                obs_summary["small_target_px"] = obs["small_target_px"]
            terminal = obs.get("terminal")
            if isinstance(terminal, str) and terminal.strip():
                obs_summary["terminal_tail"] = terminal.strip()[-1000:]
            task_meta["obs"] = obs_summary
        evidence["osworld"] = task_meta
        return evidence

    def _merge_constraints(self, routing: RoutingDecision) -> list[str]:
        merged: list[str] = []
        seen: set[str] = set()
        for item in (*routing.constraints, *self.config.extra_constraints):
            cleaned = item.strip()
            if cleaned and cleaned.lower() not in seen:
                seen.add(cleaned.lower())
                merged.append(cleaned)
        return merged

    def _ingest_act_result(self, res: ToolCallResult) -> str:
        payload = res.payload
        if payload.get("verification_gate_triggered"):
            self._verification_gate_triggered = True

        chunk_stopped = payload.get("chunk_stopped_at")
        chunk_skipped = payload.get("chunk_remaining_skipped")
        if chunk_stopped is not None or chunk_skipped:
            self._chunk_events.append(
                {
                    "turn": self._turn,
                    "chunk_stopped_at": chunk_stopped,
                    "chunk_remaining_skipped": chunk_skipped,
                }
            )

        executed = payload.get("executed_steps") or payload.get("steps") or []
        if isinstance(executed, Sequence) and not isinstance(executed, (str, bytes)):
            for raw_step in executed:
                if isinstance(raw_step, Mapping):
                    rec = normalize_step_record(raw_step, len(self._steps) + 1)
                    self._steps.append(rec)
                    self._total_steps += 1
        elif isinstance(payload.get("steps_taken"), int):
            self._total_steps += int(payload["steps_taken"])

        # Also record one authoritative `model.act` diagnostic entry for `da report` telemetry.
        self._steps.append(
            {
                "index": len(self._steps) + 1,
                "action": "model.act",
                "raw_args": {"turn": self._turn, "hybrid": self.config.hybrid},
                "status": "error" if res.is_error else "passed",
                "error": str(payload.get("error")) if res.is_error and payload.get("error") else None,
                "started_at_ms": int(time.time() * 1000),
                "duration_ms": res.duration_ms,
                "result": {
                    "status": payload.get("status", "done"),
                    "steps_taken": payload.get("steps_taken", len(executed)),
                    "model_calls": payload.get("model_calls", 1),
                    "verification_gate_triggered": bool(payload.get("verification_gate_triggered", False)),
                },
                "model": payload.get("model") or self.config.model,
                "latency_ms": payload.get("latency_ms", res.duration_ms),
                "usage": payload.get("usage"),
            }
        )

        usage = payload.get("usage")
        if isinstance(usage, Mapping):
            for key, value in usage.items():
                if isinstance(value, int):
                    self._usage[key] = self._usage.get(key, 0) + value

        return str(payload.get("status") or ("error" if res.is_error else "done")).lower()

    def _task_id(self) -> str:
        for key in ("id", "task_id", "example_id"):
            val = self.task_config.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
        return "unknown_task"

    def _domain(self) -> str:
        for key in ("domain", "snapshot"):
            val = self.task_config.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
        if self._routing and self._routing.matched_apps:
            return self._routing.matched_apps[0]
        return "general"

    def _finalize_summary(
        self,
        instruction: str,
        status: str,
        osworld_action: str,
        error: str | None = None,
    ) -> TaskRunSummary:
        duration_ms = max(0, int(time.time() * 1000) - self._started_at_ms) if self._started_at_ms else 0
        routing_dict = self._routing.to_evidence()["routing"] if self._routing else {}
        constraints = self._merge_constraints(self._routing) if self._routing else list(self.config.extra_constraints)
        summary = TaskRunSummary(
            task_id=self._task_id(),
            domain=self._domain(),
            instruction=instruction,
            status=status,
            osworld_action=osworld_action,
            session_id=self._session_id,
            steps_taken=self._total_steps,
            steps=list(self._steps),
            routing=routing_dict,
            constraints=constraints,
            verification_gate_triggered=self._verification_gate_triggered,
            client_verification_enforced=self._client_verification_enforced,
            has_post_mutation_verification=has_post_mutation_verification(self._steps),
            chunk_events=list(self._chunk_events),
            warnings=list(self._warnings),
            error=error,
            duration_ms=duration_ms,
            usage=dict(self._usage),
        )
        if self.config.trajectory_dir:
            task_dir = Path(self.config.trajectory_dir) / task_artifact_dirname(
                summary.domain, summary.task_id
            )
            export_task_artifacts(task_dir, summary)
            summary.artifact_dir = str(task_dir)
        self.last_summary = summary
        return summary

    def predict(
        self,
        instruction: str,
        obs: Mapping[str, Any] | None = None,
    ) -> tuple[str, list[str]]:
        """Execute one OSWorld turn (or full autonomous hybrid run) via `da`.

        Returns `(response_json, actions)` where `actions` uses OSWorld's standard
        control tokens (`["DONE"]`, `["FAIL"]`, or `["WAIT"]`).
        """
        if self._started_at_ms == 0:
            self._started_at_ms = int(time.time() * 1000)
        self._turn += 1

        routing = route_task(instruction, task_config=self.task_config, obs=obs)
        self._routing = routing
        constraints = self._merge_constraints(routing)
        remaining_budget = max(1, self.config.max_steps - self._total_steps)
        turn_budget = (
            min(self.config.steps_per_predict, remaining_budget)
            if self.config.step_per_predict
            else remaining_budget
        )

        roi_zoom = bool(self.config.roi_zoom or routing.recommended_flags.get("roi_zoom", False))
        screenshot = bool(self.config.screenshot and routing.recommended_flags.get("screenshot", True))
        goal = self._build_goal(instruction, routing)
        evidence = self._build_evidence(routing, obs)

        terminal_status = "done"
        osworld_action = "DONE"
        error_text: str | None = None
        should_finish = True

        try:
            client = self._get_client()
            session_id = self._bootstrap_session(client, routing)
            act_res = client.act(
                session_id,
                goal,
                max_steps=turn_budget,
                hybrid=self.config.hybrid,
                constraints=constraints,
                verify_before_done=self.config.verify_before_done,
                allow_unmasked=self.config.allow_unmasked,
                roi_zoom=roi_zoom,
                screenshot=screenshot,
                som=self.config.som,
                coord_mode=self.config.coord_mode,
                evidence=evidence,
                timeout_ms=self.config.act_timeout_ms,
                timeout_s=self.config.step_timeout_s,
                raise_on_tool_error=False,
            )
            act_status = self._ingest_act_result(act_res)

            # Client-side verify-before-done fallback when server returned `done` without
            # running any deterministic read-only verification step after mutating steps.
            if (
                not act_res.is_error
                and act_status == "done"
                and self.config.verify_before_done
                and self.config.client_verify_fallback
                and not self._client_verification_enforced
                and not has_post_mutation_verification(self._steps)
            ):
                self._client_verification_enforced = True
                recipe_hints = "; ".join(
                    f"{r.name}: {r.description}" for r in routing.verification_recipes[:2]
                )
                verify_goal = (
                    "VERIFICATION REQUIRED before finishing: run at least one deterministic "
                    "read-only check (`shell.exec`, `desktop.read`, or `browser.read`) to confirm "
                    "every required file/setting/change is persisted on disk and satisfies all "
                    f"constraints. Suggested checks: {recipe_hints}"
                )
                verify_res = client.act(
                    session_id,
                    verify_goal,
                    max_steps=min(4, max(1, self.config.max_steps - self._total_steps)),
                    hybrid=self.config.hybrid,
                    constraints=constraints,
                    verify_before_done=False,
                    allow_unmasked=self.config.allow_unmasked,
                    roi_zoom=roi_zoom,
                    screenshot=screenshot,
                    som=self.config.som,
                    coord_mode=self.config.coord_mode,
                    evidence=evidence,
                    timeout_ms=self.config.act_timeout_ms,
                    timeout_s=self.config.step_timeout_s,
                    raise_on_tool_error=False,
                )
                act_res = verify_res
                act_status = self._ingest_act_result(verify_res)

            if act_status == "done" and not act_res.is_error:
                terminal_status = "done"
                osworld_action = "DONE"
                should_finish = True
            elif act_status == "infeasible":
                terminal_status = "infeasible"
                osworld_action = "FAIL"
                should_finish = True
            elif act_status == "max_steps_exceeded":
                if self.config.step_per_predict and self._total_steps < self.config.max_steps:
                    terminal_status = "in_progress"
                    osworld_action = "WAIT"
                    should_finish = False
                else:
                    terminal_status = "max_steps_exceeded"
                    osworld_action = "DONE" if self.config.done_on_max_steps else "FAIL"
                    should_finish = True
            elif act_res.is_error:
                terminal_status = "error"
                osworld_action = "FAIL"
                error_text = _extract_error_message(act_res.payload, "MCP tool `act` failed")
                should_finish = True
            else:
                terminal_status = act_status
                osworld_action = "FAIL"
                error_text = f"unexpected act status `{act_status}`"
                should_finish = True
        except DaTransportError as exc:
            if isinstance(exc, (DaTimeoutError, DaProtocolError)) or bool(
                getattr(self._client, "is_desynced", False)
            ):
                self._client_needs_restart = True
            terminal_status = "error"
            osworld_action = "FAIL"
            error_text = exc.message
            self._steps.append(
                {
                    "index": len(self._steps) + 1,
                    "action": "model.act",
                    "raw_args": {"turn": self._turn},
                    "status": "error",
                    "error": exc.message,
                    "started_at_ms": int(time.time() * 1000),
                    "duration_ms": 0,
                    "result": exc.to_dict(),
                }
            )
            should_finish = True
        finally:
            if should_finish:
                self._stop_session_safely()

        if should_finish:
            summary = self._finalize_summary(
                instruction,
                terminal_status,
                osworld_action,
                error=error_text,
            )
            return json.dumps(summary.to_dict(), ensure_ascii=False), [osworld_action]

        interim = {
            "task_id": self._task_id(),
            "domain": self._domain(),
            "turn": self._turn,
            "status": terminal_status,
            "steps_taken": self._total_steps,
            "osworld_action": osworld_action,
        }
        return json.dumps(interim, ensure_ascii=False), [osworld_action]
