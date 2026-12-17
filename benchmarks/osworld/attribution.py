"""Failure-mode attribution flywheel for OSWorld / OSWorld 2.1 runs on `da`.

Parses OSWorld evaluation result directories alongside `da` `steps.jsonl` /
`report.json` / `osworld_trace.json` trajectories, classifies failed tasks into
eight canonical failure buckets, computes pass rate, median/p95 step counts,
and hybrid tool mix (`shell` vs `browser` vs `desktop`), and writes JSON plus
Markdown attribution reports linking `da report` HTML deep links
(`#case=<slug>&step=last-error`).
"""

from __future__ import annotations

import argparse
import json
import math
import re
import statistics
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Mapping, Sequence

from .agent import has_post_mutation_verification

CANONICAL_BUCKETS: tuple[str, ...] = (
    "grounding_miss",
    "missing_primitive",
    "atspi_blind",
    "silent_save_failure",
    "planning_drift",
    "timeout_budget",
    "grader_mismatch",
    "environment_error",
)

BUCKET_REMEDIATION: dict[str, str] = {
    "grounding_miss": "Enable `--roi-zoom`, tune coordinate adapter / SoM badges, or prefer AT-SPI/OCR locators.",
    "missing_primitive": "Add missing `desktop.*` / `shell.*` step primitive or feature flag (`--features desktop,shell`).",
    "atspi_blind": "Route AT-SPI-blind surfaces (canvas/GTK/Qt) to `desktop_visual_zoom` + OCR/template locators.",
    "silent_save_failure": "Enable `--verify-before-done`, enforce `Ctrl+S` / `Ctrl+Shift+E` (GIMP export), and add disk checks.",
    "planning_drift": "Pin hard `--constraint` flags, tighten sliding-window compaction, and shorten action chunks.",
    "timeout_budget": "Raise `--max-steps` (up to 500 for OSWorld 2.1), route bulk file edits to `shell.exec`, and enable chunking.",
    "grader_mismatch": "Audit OSWorld evaluator expectation vs pinned constraints (exact path, encoding, sheet/formula cache).",
    "environment_error": "Verify VM `DISPLAY=:0`, X11/AT-SPI bus, Chrome CDP port 9222, and static `da` binary health via `da doctor`.",
}

_ENV_ERROR_TOKENS = (
    "cannot open display",
    "x11 connection",
    "failed to spawn",
    "connection refused",
    "broken pipe",
    "closed stdout",
    "vm disconnected",
    "no such file or directory: 'da'",
    "spawn_error",
    "cdp unreachable",
    "devtools endpoint",
    "d-bus",
    "dbus error",
    "transport is closed",
    "json-rpc response id mismatch",
    "json-rpc",
    "id_mismatch",
    "malformed mcp response",
    "mcp server",
)

_MISSING_PRIMITIVE_TOKENS = (
    "unknown step",
    "unregistered step",
    "not registered",
    "unknown tool",
    "unsupported primitive",
    "unsupported action",
    "not implemented on",
    "feature `shell`",
    "feature `desktop`",
    "no driver registered",
)

_ATSPI_BLIND_TOKENS = (
    "at-spi",
    "atspi",
    "accessibility tree empty",
    "empty accessibility tree",
    "a11y tree unavailable",
    "0 accessible",
    "no accessible elements",
    "atspi_blind",
)

_TIMEOUT_TOKENS = (
    "max_steps_exceeded",
    "timed out",
    "timeout",
    "deadline exceeded",
    "budget exhausted",
)
_TIMEOUT_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = tuple(
    (tok, re.compile(rf"\b{re.escape(tok)}\b")) for tok in _TIMEOUT_TOKENS
)

_GROUNDING_MISS_TOKENS = (
    "locator not found",
    "element not found",
    "could not locate",
    "locate failed",
    "no match found",
    "template not found",
    "ocr match not found",
    "out of viewport",
    "out of bounds",
    "coordinate out of range",
    "target not visible",
    "zero bounding box",
)

_SILENT_SAVE_TOKENS = (
    "unsaved changes",
    "missing output",
    "not saved",
    "saved as .xcf",
    "export failed",
    "file was not modified",
    "stale mtime",
)

_SAVE_KEY_HINTS = ("ctrl+s", "control+s", "ctrl+shift+e", "ctrl+shift+s", "export", "save")


def case_slug(name: str) -> str:
    """Derive a URL-safe ASCII slug identical to `src/report.rs::case_slug`."""
    chars: list[str] = []
    prev_dash = False
    for ch in name:
        if ch.isascii() and ch.isalnum():
            chars.append(ch.lower())
            prev_dash = False
        elif not prev_dash and chars:
            chars.append("-")
            prev_dash = True
    trimmed = "".join(chars).rstrip("-")
    if not trimmed:
        return "case"
    return trimmed[:64]


def failure_deep_link(case_name: str, report_html: str = "report.html") -> str:
    """Build a `da report` URL hash deep link jumping to the last failed step."""
    slug = case_slug(case_name)
    prefix = report_html.strip() if report_html else ""
    return f"{prefix}#case={slug}&step=last-error"


def categorize_tool_action(action: str) -> str:
    """Map a `da` step name into hybrid tool mix buckets (`shell`/`browser`/`desktop`/`model`/`other`)."""
    lowered = action.strip().lower()
    if lowered.startswith(("shell.", "cli.", "proc.")):
        return "shell"
    if lowered.startswith("browser."):
        return "browser"
    if lowered.startswith("desktop."):
        return "desktop"
    if lowered.startswith(("model.", "model/", "ai.")):
        return "model"
    return "other"


@dataclass
class TaskAttribution:
    """Attribution record for one evaluated OSWorld task."""

    task_id: str
    domain: str
    case_name: str
    case_slug: str
    passed: bool
    score: float
    step_count: int
    tool_counts: dict[str, int]
    bucket: str | None = None
    confidence: float = 1.0
    evidence: list[str] = field(default_factory=list)
    verification_executed: bool = False
    verification_gate_triggered: bool = False
    report_deep_link: str = ""
    task_dir: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "task_id": self.task_id,
            "domain": self.domain,
            "case_name": self.case_name,
            "case_slug": self.case_slug,
            "passed": self.passed,
            "score": self.score,
            "step_count": self.step_count,
            "tool_counts": dict(self.tool_counts),
            "bucket": self.bucket,
            "confidence": self.confidence,
            "evidence": list(self.evidence),
            "verification_executed": self.verification_executed,
            "verification_gate_triggered": self.verification_gate_triggered,
            "report_deep_link": self.report_deep_link,
            "task_dir": self.task_dir,
        }


@dataclass
class AttributionReport:
    """Aggregate OSWorld evaluation and failure-attribution report."""

    total_tasks: int
    passed_tasks: int
    failed_tasks: int
    pass_rate: float
    steps_median: float
    steps_p95: float
    steps_mean: float
    tool_mix: dict[str, Any]
    verification_stats: dict[str, Any]
    by_bucket: dict[str, dict[str, Any]]
    by_domain: dict[str, dict[str, Any]]
    tasks: list[TaskAttribution]
    report_html: str = "report.html"

    def to_dict(self) -> dict[str, Any]:
        return {
            "summary": {
                "total_tasks": self.total_tasks,
                "passed_tasks": self.passed_tasks,
                "failed_tasks": self.failed_tasks,
                "pass_rate": round(self.pass_rate, 6),
                "steps_median": round(self.steps_median, 3),
                "steps_p95": round(self.steps_p95, 3),
                "steps_mean": round(self.steps_mean, 3),
            },
            "tool_mix": self.tool_mix,
            "verification_stats": self.verification_stats,
            "by_bucket": self.by_bucket,
            "by_domain": self.by_domain,
            "report_html": self.report_html,
            "tasks": [t.to_dict() for t in self.tasks],
        }


def _step_error_texts(step: Mapping[str, Any]) -> list[str]:
    found: list[str] = []
    err = step.get("error")
    if isinstance(err, Mapping):
        msg = err.get("message")
        if isinstance(msg, str) and msg.strip():
            found.append(msg.strip())
    elif isinstance(err, str) and err.strip():
        found.append(err.strip())
    res = step.get("result")
    if isinstance(res, Mapping):
        res_err = res.get("error")
        if isinstance(res_err, str) and res_err.strip():
            found.append(res_err.strip())
    return found


def _collect_top_level_errors(
    trace: Mapping[str, Any] | None,
    report: Mapping[str, Any] | None,
) -> list[str]:
    errors: list[str] = []
    if trace and isinstance(trace.get("error"), str) and trace["error"].strip():
        errors.append(trace["error"].strip())
    if report:
        rep_err = report.get("error")
        if isinstance(rep_err, Mapping) and isinstance(rep_err.get("message"), str) and rep_err["message"].strip():
            errors.append(rep_err["message"].strip())
        elif isinstance(rep_err, str) and rep_err.strip():
            errors.append(rep_err.strip())
    return errors


def _collect_error_texts(
    steps: Sequence[Mapping[str, Any]],
    trace: Mapping[str, Any] | None,
    report: Mapping[str, Any] | None,
) -> list[str]:
    errors: list[str] = []
    for step in steps:
        errors.extend(_step_error_texts(step))
    errors.extend(_collect_top_level_errors(trace, report))
    return errors


def _collect_unrecovered_errors(
    steps: Sequence[Mapping[str, Any]],
    trace: Mapping[str, Any] | None,
    report: Mapping[str, Any] | None,
    trace_status: str,
) -> list[str]:
    """Return errors that were NOT recovered before a clean `done` completion.

    Non-fatal bootstrap warnings or transient earlier step errors that were
    followed by passing execution steps and a clean `status="done"` completion
    must not hijack attribution into `timeout_budget` or `environment_error`.
    """
    top_level = _collect_top_level_errors(trace, report)
    if top_level or trace_status not in ("done", "passed"):
        return _collect_error_texts(steps, trace, report)

    last_passed_idx = -1
    for idx, step in enumerate(steps):
        if str(step.get("status") or "passed").lower() == "passed":
            last_passed_idx = idx
    if last_passed_idx == -1:
        return _collect_error_texts(steps, trace, report)

    trailing: list[str] = []
    for step in steps[last_passed_idx + 1 :]:
        trailing.extend(_step_error_texts(step))
    return trailing


def _has_save_action(steps: Sequence[Mapping[str, Any]]) -> bool:
    for step in steps:
        action = str(step.get("action") or step.get("name") or "").lower()
        args = step.get("raw_args") or step.get("args") or {}
        args_text = json.dumps(args, ensure_ascii=False).lower() if isinstance(args, Mapping) else str(args).lower()
        if action == "desktop.press" and any(hint in args_text for hint in _SAVE_KEY_HINTS):
            return True
        if action in ("desktop.click", "browser.click") and any(w in args_text for w in ("save", "export")):
            return True
    return False


def _has_desktop_mutation(steps: Sequence[Mapping[str, Any]]) -> bool:
    mutating_desktop = {
        "desktop.click",
        "desktop.type",
        "desktop.press",
        "desktop.drag",
        "desktop.set_clipboard",
    }
    return any(
        str(step.get("action") or step.get("name") or "").lower() in mutating_desktop
        for step in steps
    )


def _detect_action_loop(steps: Sequence[Mapping[str, Any]]) -> str | None:
    """Detect repeated identical steps or short 2-step oscillations indicating planning drift."""
    sigs: list[str] = []
    for step in steps:
        action = str(step.get("action") or step.get("name") or "").lower()
        if action.startswith(("model.", "model/")):
            continue
        args = step.get("raw_args") or step.get("args") or {}
        sig = f"{action}:{json.dumps(args, sort_keys=True, ensure_ascii=False)}"
        sigs.append(sig)

    if len(sigs) < 3:
        return None
    # 3+ identical actions in a row.
    run = 1
    for idx in range(1, len(sigs)):
        if sigs[idx] == sigs[idx - 1]:
            run += 1
            if run >= 3:
                return f"repeated identical action {run} times ({sigs[idx][:80]})"
        else:
            run = 1

    # 2-step oscillation A -> B -> A -> B -> A -> B.
    if len(sigs) >= 6:
        for idx in range(len(sigs) - 5):
            a, b = sigs[idx], sigs[idx + 1]
            if a != b and sigs[idx : idx + 6] == [a, b, a, b, a, b]:
                return f"alternating 2-step loop detected between {a[:40]} and {b[:40]}"

    # High frequency of one exact step across the trajectory.
    counts = Counter(sigs)
    most_common_sig, freq = counts.most_common(1)[0]
    if freq >= 5 and freq / max(1, len(sigs)) >= 0.45:
        return f"action dominated trajectory ({freq}/{len(sigs)} steps: {most_common_sig[:60]})"
    return None


def classify_task_failure(
    steps: Sequence[Mapping[str, Any]],
    *,
    trace: Mapping[str, Any] | None = None,
    report: Mapping[str, Any] | None = None,
    score: float = 0.0,
    domain: str = "",
) -> tuple[str, float, list[str]]:
    """Classify a failed OSWorld task into one of `CANONICAL_BUCKETS`.

    Returns `(bucket, confidence, evidence_lines)`.
    """
    trace_status = str((trace or {}).get("status") or (report or {}).get("status") or "").lower()
    errors = _collect_unrecovered_errors(steps, trace, report, trace_status)
    combined_errors = "\n".join(errors).lower()
    verified = has_post_mutation_verification(steps)

    # 1. Environment / infrastructure errors.
    env_hits = [tok for tok in _ENV_ERROR_TOKENS if tok in combined_errors]
    if env_hits:
        return (
            "environment_error",
            0.95,
            [f"infrastructure error signal: {', '.join(env_hits[:3])}", errors[0][:180]],
        )
    if not steps and (trace_status == "error" or errors):
        return (
            "environment_error",
            0.85,
            ["zero executed steps before failure", *(errors[:1])],
        )

    # 2. Missing primitive / unregistered step.
    prim_hits = [tok for tok in _MISSING_PRIMITIVE_TOKENS if tok in combined_errors]
    if prim_hits:
        return (
            "missing_primitive",
            0.95,
            [f"missing driver/step primitive signal: {', '.join(prim_hits[:3])}", errors[0][:180]],
        )

    # 3. AT-SPI2 / accessibility tree blindness.
    atspi_hits = [tok for tok in _ATSPI_BLIND_TOKENS if tok in combined_errors]
    obs_atspi = (((trace or {}).get("osworld") or {}).get("obs") or {}).get("atspi_node_count")
    if atspi_hits or (obs_atspi == 0 and any(e for e in errors)):
        ev = [f"accessibility blindness signal: {', '.join(atspi_hits[:3]) or 'atspi_node_count=0'}"]
        if errors:
            ev.append(errors[0][:180])
        return ("atspi_blind", 0.90, ev)

    # 4. Timeout / step-budget exhaustion (word-boundary match so schema hints
    # listing `timeout_ms` never false-positive as timeout errors).
    timeout_hits = [tok for tok, pat in _TIMEOUT_PATTERNS if pat.search(combined_errors)]
    if trace_status == "max_steps_exceeded" or timeout_hits:
        ev = [f"budget/timeout status={trace_status or 'timeout'}"]
        if timeout_hits:
            ev.append(f"matched tokens: {', '.join(timeout_hits[:3])}")
        if errors:
            ev.append(errors[0][:180])
        return ("timeout_budget", 0.92, ev)

    # 5. Visual / locator grounding misses.
    grounding_hits = [tok for tok in _GROUNDING_MISS_TOKENS if tok in combined_errors]
    locate_errors = sum(
        1
        for s in steps
        if str(s.get("action") or s.get("name") or "").lower()
        in ("model.locate", "desktop.click", "desktop.drag", "browser.click")
        and str(s.get("status") or "passed") in ("failed", "error")
    )
    if grounding_hits or locate_errors >= 2:
        ev = []
        if grounding_hits:
            ev.append(f"grounding error signal: {', '.join(grounding_hits[:3])}")
        if locate_errors:
            ev.append(f"{locate_errors} failed visual/locator action steps")
        if errors:
            ev.append(errors[0][:180])
        return ("grounding_miss", 0.88, ev)

    # 6. Silent save / export failure on GUI editing apps.
    save_err_hits = [tok for tok in _SILENT_SAVE_TOKENS if tok in combined_errors]
    if save_err_hits:
        return (
            "silent_save_failure",
            0.90,
            [f"save/export failure signal: {', '.join(save_err_hits[:3])}", errors[0][:180]],
        )
    if (
        _has_desktop_mutation(steps)
        and trace_status in ("done", "passed", "")
        and not verified
        and not _has_save_action(steps)
    ):
        return (
            "silent_save_failure",
            0.80,
            [
                "desktop mutations ran and agent reported done without save/export shortcut or post-mutation verification",
                f"domain={domain or 'unknown'}",
            ],
        )

    # 7. Planning drift (loops, oscillations, false infeasible).
    loop_reason = _detect_action_loop(steps)
    if loop_reason:
        return ("planning_drift", 0.86, [loop_reason])
    if trace_status == "infeasible":
        return (
            "planning_drift",
            0.78,
            ["agent declared task infeasible but OSWorld evaluator scored 0.0"],
        )

    # 8. Grader mismatch (agent finished cleanly AND verified post-mutation state, yet score < threshold).
    if trace_status in ("done", "passed", "") and not errors and (verified or _has_save_action(steps)):
        return (
            "grader_mismatch",
            0.82,
            [
                "agent finished cleanly with verification/save steps and zero step errors, yet evaluator returned failure",
                f"score={score}",
            ],
        )

    # Fallback: errors without specific signature or unverified drift.
    if errors:
        return ("planning_drift", 0.60, [f"unclassified execution error: {errors[0][:180]}"])
    return (
        "planning_drift",
        0.55,
        ["task failed evaluator without explicit error or post-mutation verification"],
    )


def _read_json_file(path: Path) -> dict[str, Any] | None:
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else None
    except (OSError, json.JSONDecodeError):
        return None


def _read_steps_jsonl(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        return []
    records: list[dict[str, Any]] = []
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict):
            records.append(obj)
    return records


def _extract_steps_from_report(report: Mapping[str, Any] | None) -> list[dict[str, Any]]:
    if not report:
        return []
    raw_steps = report.get("steps")
    if not isinstance(raw_steps, list):
        return []
    out: list[dict[str, Any]] = []
    for idx, item in enumerate(raw_steps, start=1):
        if isinstance(item, Mapping):
            err = item.get("error")
            err_text = err.get("message") if isinstance(err, Mapping) else err
            out.append(
                {
                    "index": idx,
                    "action": item.get("name") or item.get("action") or "step",
                    "raw_args": item.get("args") or item.get("raw_args") or {},
                    "status": item.get("status") or "passed",
                    "error": err_text,
                    "duration_ms": item.get("duration_ms", 0),
                    "result": item.get("result"),
                }
            )
    return out


def _read_task_score(
    task_dir: Path,
    task_id: str,
    scores_map: Mapping[str, float] | None,
    report: Mapping[str, Any] | None,
    trace: Mapping[str, Any] | None,
) -> float:
    if scores_map is not None:
        if task_id in scores_map:
            return float(scores_map[task_id])
        rel_key = f"{task_dir.parent.name}/{task_id}"
        if rel_key in scores_map:
            return float(scores_map[rel_key])

    for fname in ("result.txt", "score.txt"):
        score_file = task_dir / fname
        if score_file.is_file():
            raw = score_file.read_text(encoding="utf-8", errors="replace").strip()
            try:
                return float(raw)
            except ValueError:
                lowered = raw.lower()
                if lowered in ("true", "pass", "passed"):
                    return 1.0
                if lowered in ("false", "fail", "failed"):
                    return 0.0

    eval_json = _read_json_file(task_dir / "eval_result.json")
    if eval_json is not None:
        if isinstance(eval_json.get("score"), (int, float)):
            return float(eval_json["score"])
        if isinstance(eval_json.get("passed"), bool):
            return 1.0 if eval_json["passed"] else 0.0

    if report and isinstance(report.get("status"), str):
        return 1.0 if report["status"].lower() == "passed" else 0.0
    if trace and isinstance(trace.get("status"), str):
        return 1.0 if trace["status"].lower() == "done" and not trace.get("error") else 0.0
    return 0.0


def _discover_task_dirs(results_dir: Path) -> list[Path]:
    """Discover task artifact directories under `results_dir` (nested `<domain>/<task>` or flat)."""
    marker_files = (
        "steps.jsonl",
        "report.json",
        "osworld_trace.json",
        "result.txt",
        "score.txt",
        "eval_result.json",
        "state.json",
    )

    def is_task_dir(path: Path) -> bool:
        return path.is_dir() and any((path / name).is_file() for name in marker_files)

    if is_task_dir(results_dir):
        return [results_dir]

    discovered: list[Path] = []
    if not results_dir.is_dir():
        return discovered

    for child in sorted(results_dir.iterdir(), key=lambda p: p.name):
        if not child.is_dir():
            continue
        if is_task_dir(child):
            discovered.append(child)
            continue
        for grandchild in sorted(child.iterdir(), key=lambda p: p.name):
            if is_task_dir(grandchild):
                discovered.append(grandchild)
    return discovered


def _percentile(values: Sequence[int | float], pct: float) -> float:
    """Compute nearest-rank percentile deterministically using stdlib only."""
    if not values:
        return 0.0
    ordered = sorted(float(v) for v in values)
    rank = max(1, math.ceil((pct / 100.0) * len(ordered)))
    return ordered[min(rank - 1, len(ordered) - 1)]


def analyze_results_dir(
    results_dir: str | Path,
    *,
    scores: Mapping[str, float] | None = None,
    report_html: str = "report.html",
    pass_threshold: float = 1.0,
) -> AttributionReport:
    """Analyze an OSWorld evaluation directory + `da` trajectories into an `AttributionReport`."""
    root = Path(results_dir)
    task_dirs = _discover_task_dirs(root)

    attributions: list[TaskAttribution] = []
    total_tool_counts: Counter[str] = Counter()
    step_counts: list[int] = []
    verified_tasks = 0
    gate_triggered_tasks = 0

    for task_dir in task_dirs:
        meta = _read_json_file(task_dir / "meta.json")
        report = _read_json_file(task_dir / "report.json")
        trace = _read_json_file(task_dir / "osworld_trace.json")
        steps = _read_steps_jsonl(task_dir / "steps.jsonl")
        if not steps:
            steps = _extract_steps_from_report(report)

        inferred_domain = task_dir.parent.name if task_dir.parent != root else "general"
        inferred_task_id = task_dir.name
        if task_dir.parent == root and "__" in task_dir.name:
            split_dom, split_tid = task_dir.name.split("__", 1)
            if split_dom and split_tid:
                inferred_domain = split_dom
                inferred_task_id = split_tid

        task_id = str(
            (trace or {}).get("task_id")
            or (meta or {}).get("task_id")
            or inferred_task_id
        )
        domain = str(
            (trace or {}).get("domain")
            or (meta or {}).get("domain")
            or inferred_domain
        )
        case_name = str(
            (meta or {}).get("case_name")
            or (report or {}).get("name")
            or (f"{domain}/{task_id}" if domain else task_id)
        )
        slug = case_slug(case_name)
        score = _read_task_score(task_dir, task_id, scores, report, trace)
        passed = score >= pass_threshold

        per_task_tools: Counter[str] = Counter()
        exec_step_count = 0
        for step in steps:
            action = str(step.get("action") or step.get("name") or "")
            category = categorize_tool_action(action)
            per_task_tools[category] += 1
            total_tool_counts[category] += 1
            if category != "model":
                exec_step_count += 1
        step_counts.append(exec_step_count)

        ver_exec = bool(
            (trace or {}).get("has_post_mutation_verification")
            or has_post_mutation_verification(steps)
        )
        gate_trig = bool((trace or {}).get("verification_gate_triggered"))
        if not gate_trig:
            for step in steps:
                res = step.get("result")
                if isinstance(res, Mapping) and res.get("verification_gate_triggered"):
                    gate_trig = True
                    break
        if ver_exec:
            verified_tasks += 1
        if gate_trig:
            gate_triggered_tasks += 1

        bucket: str | None = None
        confidence = 1.0
        evidence: list[str] = []
        if not passed:
            bucket, confidence, evidence = classify_task_failure(
                steps,
                trace=trace,
                report=report,
                score=score,
                domain=domain,
            )

        attributions.append(
            TaskAttribution(
                task_id=task_id,
                domain=domain,
                case_name=case_name,
                case_slug=slug,
                passed=passed,
                score=score,
                step_count=exec_step_count,
                tool_counts={
                    cat: per_task_tools.get(cat, 0)
                    for cat in ("shell", "browser", "desktop", "model", "other")
                },
                bucket=bucket,
                confidence=confidence,
                evidence=evidence,
                verification_executed=ver_exec,
                verification_gate_triggered=gate_trig,
                report_deep_link=failure_deep_link(case_name, report_html),
                task_dir=str(task_dir),
            )
        )

    total = len(attributions)
    passed_count = sum(1 for t in attributions if t.passed)
    failed_count = total - passed_count
    pass_rate = (passed_count / total) if total > 0 else 0.0

    steps_median = float(statistics.median(step_counts)) if step_counts else 0.0
    steps_p95 = _percentile(step_counts, 95.0)
    steps_mean = float(statistics.mean(step_counts)) if step_counts else 0.0

    exec_total = sum(total_tool_counts[c] for c in ("shell", "browser", "desktop", "other"))
    tool_mix = {
        "counts": {
            cat: total_tool_counts.get(cat, 0)
            for cat in ("shell", "browser", "desktop", "model", "other")
        },
        "execution_total": exec_total,
        "execution_pct": {
            cat: round((total_tool_counts.get(cat, 0) / exec_total) * 100.0, 2) if exec_total else 0.0
            for cat in ("shell", "browser", "desktop", "other")
        },
    }

    verification_stats = {
        "tasks_with_verification": verified_tasks,
        "verification_rate": round((verified_tasks / total), 4) if total else 0.0,
        "verification_gate_triggered": gate_triggered_tasks,
    }

    by_bucket: dict[str, dict[str, Any]] = {}
    for bucket_name in CANONICAL_BUCKETS:
        bucket_tasks = [t for t in attributions if t.bucket == bucket_name]
        by_bucket[bucket_name] = {
            "count": len(bucket_tasks),
            "pct_of_failures": round((len(bucket_tasks) / failed_count) * 100.0, 2) if failed_count else 0.0,
            "remediation": BUCKET_REMEDIATION[bucket_name],
            "task_ids": [t.task_id for t in bucket_tasks],
        }

    by_domain: dict[str, dict[str, Any]] = {}
    domains = sorted({t.domain for t in attributions})
    for dom in domains:
        dom_tasks = [t for t in attributions if t.domain == dom]
        dom_passed = sum(1 for t in dom_tasks if t.passed)
        dom_failed = len(dom_tasks) - dom_passed
        dom_buckets = Counter(t.bucket for t in dom_tasks if t.bucket is not None)
        top_bucket = dom_buckets.most_common(1)[0][0] if dom_buckets else None
        by_domain[dom] = {
            "total": len(dom_tasks),
            "passed": dom_passed,
            "failed": dom_failed,
            "pass_rate": round(dom_passed / len(dom_tasks), 4) if dom_tasks else 0.0,
            "top_bucket": top_bucket,
        }

    return AttributionReport(
        total_tasks=total,
        passed_tasks=passed_count,
        failed_tasks=failed_count,
        pass_rate=pass_rate,
        steps_median=steps_median,
        steps_p95=steps_p95,
        steps_mean=steps_mean,
        tool_mix=tool_mix,
        verification_stats=verification_stats,
        by_bucket=by_bucket,
        by_domain=by_domain,
        tasks=attributions,
        report_html=report_html,
    )


def render_markdown_report(report: AttributionReport) -> str:
    """Render an `AttributionReport` as a GitHub-flavored Markdown dashboard."""
    pct = report.tool_mix["execution_pct"]
    counts = report.tool_mix["counts"]
    lines: list[str] = [
        "# OSWorld Hybrid Failure Attribution Report",
        "",
        "## Summary",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Total tasks | {report.total_tasks} |",
        f"| Passed | {report.passed_tasks} ({report.pass_rate * 100.0:.1f}%) |",
        f"| Failed | {report.failed_tasks} |",
        f"| Steps (median / p95 / mean) | {report.steps_median:.1f} / {report.steps_p95:.1f} / {report.steps_mean:.1f} |",
        f"| Hybrid tool mix (shell / browser / desktop / other) | "
        f"{pct['shell']:.1f}% ({counts['shell']}) / "
        f"{pct['browser']:.1f}% ({counts['browser']}) / "
        f"{pct['desktop']:.1f}% ({counts['desktop']}) / "
        f"{pct['other']:.1f}% ({counts['other']}) |",
        f"| Post-mutation verification rate | "
        f"{report.verification_stats['tasks_with_verification']}/{report.total_tasks} "
        f"({report.verification_stats['verification_rate'] * 100.0:.1f}%, "
        f"gate triggered: {report.verification_stats['verification_gate_triggered']}) |",
        "",
        "## Failure Buckets",
        "",
        "| Bucket | Failed Tasks | Share of Failures | Recommended Action |",
        "| --- | ---: | ---: | --- |",
    ]
    sorted_buckets = sorted(
        CANONICAL_BUCKETS,
        key=lambda b: (-report.by_bucket[b]["count"], CANONICAL_BUCKETS.index(b)),
    )
    for bucket in sorted_buckets:
        entry = report.by_bucket[bucket]
        lines.append(
            f"| `{bucket}` | {entry['count']} | {entry['pct_of_failures']:.1f}% | {entry['remediation']} |"
        )

    if report.by_domain:
        lines.extend(
            [
                "",
                "## Per-Domain Breakdown",
                "",
                "| Domain | Passed / Total | Pass Rate | Top Failure Bucket |",
                "| --- | ---: | ---: | --- |",
            ]
        )
        for dom, info in report.by_domain.items():
            top = f"`{info['top_bucket']}`" if info["top_bucket"] else "-"
            lines.append(
                f"| `{dom}` | {info['passed']}/{info['total']} | {info['pass_rate'] * 100.0:.1f}% | {top} |"
            )

    failed_tasks = [t for t in report.tasks if not t.passed]
    if failed_tasks:
        lines.extend(
            [
                "",
                "## Failed Tasks & `da report` Deep Links",
                "",
                "| Task | Domain | Bucket | Steps | Diagnostic Evidence | Report |",
                "| --- | --- | --- | ---: | --- | --- |",
            ]
        )
        for task in failed_tasks:
            ev = "; ".join(task.evidence[:2]).replace("|", "\\|").replace("\n", " ")
            lines.append(
                f"| `{task.task_id}` | `{task.domain}` | `{task.bucket}` | {task.step_count} | "
                f"{ev} | [inspect]({task.report_deep_link}) |"
            )
    else:
        lines.extend(["", "## Failed Tasks & `da report` Deep Links", "", "None."])

    return "\n".join(lines) + "\n"


def _build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python -m benchmarks.osworld.attribution",
        description="Analyze OSWorld evaluation results and `da` trajectories into canonical failure buckets.",
    )
    parser.add_argument(
        "--results-dir",
        required=True,
        help="OSWorld results directory containing per-task subdirectories (`steps.jsonl` / `report.json` / `result.txt`).",
    )
    parser.add_argument(
        "--scores",
        help="Optional JSON file mapping `task_id` (or `domain/task_id`) to numeric score.",
    )
    parser.add_argument(
        "--report-html",
        default="report.html",
        help="Relative path or URL to the generated `da report` HTML file for `#case=...&step=last-error` deep links.",
    )
    parser.add_argument(
        "--pass-threshold",
        type=float,
        default=1.0,
        help="Minimum numeric score considered passed (default: 1.0).",
    )
    parser.add_argument(
        "--out-json",
        help="Write structured JSON attribution report to this path.",
    )
    parser.add_argument(
        "--out-md",
        help="Write Markdown attribution report to this path.",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entry point for the OSWorld failure attribution flywheel."""
    args = _build_arg_parser().parse_args(argv)
    scores_map: dict[str, float] | None = None
    if args.scores:
        raw_scores = json.loads(Path(args.scores).read_text(encoding="utf-8"))
        if not isinstance(raw_scores, dict):
            raise SystemExit("`--scores` JSON must be an object mapping task_id to numeric score")
        scores_map = {str(k): float(v) for k, v in raw_scores.items()}

    report = analyze_results_dir(
        args.results_dir,
        scores=scores_map,
        report_html=args.report_html,
        pass_threshold=args.pass_threshold,
    )
    markdown = render_markdown_report(report)

    if args.out_json:
        out_json = Path(args.out_json)
        out_json.parent.mkdir(parents=True, exist_ok=True)
        out_json.write_text(
            json.dumps(report.to_dict(), indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
            newline="\n",
        )
    if args.out_md:
        out_md = Path(args.out_md)
        out_md.parent.mkdir(parents=True, exist_ok=True)
        out_md.write_text(markdown, encoding="utf-8", newline="\n")
    if not args.out_json and not args.out_md:
        sys.stdout.write(markdown)
    return 0


if __name__ == "__main__":  # pragma: no cover
    raise SystemExit(main())
