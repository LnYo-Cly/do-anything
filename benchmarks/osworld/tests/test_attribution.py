"""Offline unit tests for `benchmarks.osworld.attribution` (failure flywheel)."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from benchmarks.osworld.attribution import (
    CANONICAL_BUCKETS,
    analyze_results_dir,
    case_slug,
    classify_task_failure,
    main as attribution_main,
    render_markdown_report,
)


def _write_task(
    root: Path,
    domain: str,
    task_id: str,
    *,
    score: float,
    steps: list[dict[str, Any]],
    trace: dict[str, Any] | None = None,
    use_report_json_only: bool = False,
) -> Path:
    task_dir = root / domain / task_id
    task_dir.mkdir(parents=True, exist_ok=True)
    (task_dir / "result.txt").write_text(f"{score}\n", encoding="utf-8", newline="\n")
    case_name = f"{domain}/{task_id}"
    (task_dir / "meta.json").write_text(
        json.dumps({"case_name": case_name, "task_id": task_id, "domain": domain}) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    if trace is not None:
        (task_dir / "osworld_trace.json").write_text(
            json.dumps(trace) + "\n",
            encoding="utf-8",
            newline="\n",
        )
    if use_report_json_only:
        report_steps = [
            {
                "name": s["action"],
                "status": s.get("status", "passed"),
                "args": s.get("raw_args", {}),
                "error": {"message": s["error"]} if s.get("error") else None,
            }
            for s in steps
        ]
        (task_dir / "report.json").write_text(
            json.dumps({"name": case_name, "status": "passed" if score >= 1.0 else "failed", "steps": report_steps})
            + "\n",
            encoding="utf-8",
            newline="\n",
        )
    else:
        with (task_dir / "steps.jsonl").open("w", encoding="utf-8", newline="\n") as fh:
            for idx, s in enumerate(steps, start=1):
                rec = {"index": idx, **s}
                fh.write(json.dumps(rec) + "\n")
    return task_dir


class TestCaseSlugParity(unittest.TestCase):
    def test_case_slug_matches_rust_report_slug_contract(self) -> None:
        self.assertEqual(case_slug("libreoffice_calc/Task 01!"), "libreoffice-calc-task-01")
        self.assertEqual(case_slug("___"), "case")
        self.assertEqual(case_slug("A" * 80), "a" * 64)
        self.assertEqual(case_slug("chrome/bookmark-save_02"), "chrome-bookmark-save-02")


class TestFailureClassification(unittest.TestCase):
    def test_classifies_all_eight_canonical_buckets(self) -> None:
        cases: list[tuple[str, list[dict[str, Any]], dict[str, Any]]] = [
            (
                "grounding_miss",
                [
                    {
                        "action": "desktop.click",
                        "status": "error",
                        "error": "locator not found: OCR match not found for Export",
                    }
                ],
                {"status": "error"},
            ),
            (
                "missing_primitive",
                [
                    {
                        "action": "desktop.drag",
                        "status": "error",
                        "error": "unknown step `desktop.drag`: not registered in build",
                    }
                ],
                {"status": "error"},
            ),
            (
                "atspi_blind",
                [
                    {
                        "action": "desktop.read",
                        "status": "error",
                        "error": "AT-SPI2 returned empty accessibility tree (0 accessible elements)",
                    }
                ],
                {"status": "error"},
            ),
            (
                "silent_save_failure",
                [
                    {"action": "desktop.click", "raw_args": {"at": {"x": 100, "y": 200}}, "status": "passed"},
                    {"action": "desktop.type", "raw_args": {"text": "=SUM(A1:A5)"}, "status": "passed"},
                ],
                {"status": "done"},
            ),
            (
                "planning_drift",
                [
                    {"action": "desktop.click", "raw_args": {"at": {"x": 10, "y": 10}}, "status": "passed"},
                    {"action": "desktop.click", "raw_args": {"at": {"x": 10, "y": 10}}, "status": "passed"},
                    {"action": "desktop.click", "raw_args": {"at": {"x": 10, "y": 10}}, "status": "passed"},
                    {"action": "desktop.press", "raw_args": {"key": "Ctrl+S"}, "status": "passed"},
                ],
                {"status": "done"},
            ),
            (
                "timeout_budget",
                [{"action": "desktop.scroll", "status": "passed"}],
                {"status": "max_steps_exceeded"},
            ),
            (
                "grader_mismatch",
                [
                    {"action": "desktop.type", "raw_args": {"text": "hello"}, "status": "passed"},
                    {"action": "desktop.press", "raw_args": {"key": "Ctrl+S"}, "status": "passed"},
                    {"action": "shell.exec", "raw_args": {"command": "cat /tmp/out.txt"}, "status": "passed"},
                ],
                {"status": "done", "has_post_mutation_verification": True},
            ),
            (
                "environment_error",
                [
                    {
                        "action": "desktop.attach",
                        "status": "error",
                        "error": "cannot open display :0; X11 connection refused",
                    }
                ],
                {"status": "error"},
            ),
        ]

        seen_buckets: set[str] = set()
        for expected_bucket, steps, trace in cases:
            bucket, confidence, evidence = classify_task_failure(steps, trace=trace, score=0.0)
            self.assertEqual(bucket, expected_bucket, f"expected {expected_bucket}, got {bucket} ({evidence})")
            self.assertGreater(confidence, 0.5)
            self.assertTrue(evidence)
            seen_buckets.add(bucket)

        self.assertEqual(seen_buckets, set(CANONICAL_BUCKETS))

    def test_classifies_jsonrpc_id_mismatch_as_environment_error(self) -> None:
        bucket, confidence, evidence = classify_task_failure(
            [
                {
                    "action": "model.act",
                    "status": "error",
                    "error": "JSON-RPC response id mismatch for `tools/call`: expected 24, got 22",
                }
            ],
            trace={
                "status": "error",
                "error": "JSON-RPC response id mismatch for `tools/call`: expected 24, got 22",
            },
            score=0.0,
        )
        self.assertEqual(bucket, "environment_error")
        self.assertGreaterEqual(confidence, 0.9)
        self.assertTrue(any("json-rpc" in line.lower() for line in evidence))

        # MCP request timeout remains `timeout_budget`, not `environment_error`.
        t_bucket, _, _ = classify_task_failure(
            [
                {
                    "action": "model.act",
                    "status": "error",
                    "error": "MCP request `tools/call` timed out after 360.00s",
                }
            ],
            trace={
                "status": "error",
                "error": "MCP request `tools/call` timed out after 360.00s",
            },
            score=0.0,
        )
        self.assertEqual(t_bucket, "timeout_budget")

    def test_recovered_bootstrap_timeout_on_done_task_classifies_as_grader_mismatch(self) -> None:
        steps = [
            {
                "action": "desktop.attach",
                "status": "error",
                "error": "AT-SPI2 initial query timeout (non-fatal bootstrap)",
            },
            {
                "action": "shell.exec",
                "raw_args": {"command": "python3 -c \"open('/tmp/out.json','w').write('{}')\""},
                "status": "passed",
            },
            {
                "action": "shell.exec",
                "raw_args": {"command": "cat /tmp/out.json"},
                "status": "passed",
            },
            {
                "action": "model.act",
                "status": "passed",
                "result": {"status": "done", "steps_taken": 2},
            },
        ]
        bucket, _, _ = classify_task_failure(
            steps,
            trace={
                "status": "done",
                "error": None,
                "has_post_mutation_verification": True,
            },
            score=0.0,
            domain="os",
        )
        self.assertEqual(bucket, "grader_mismatch")

    def test_timeout_ms_schema_hint_does_not_false_positive_as_timeout_budget(self) -> None:
        bucket, _, _ = classify_task_failure(
            [
                {
                    "action": "desktop.launch",
                    "status": "error",
                    "error": "`desktop.launch` invalid arguments: unknown field `app`, expected one of `command`, `args`, `timeout_ms`",
                }
            ],
            trace={"status": "error", "error": "verification failed"},
            score=0.0,
        )
        self.assertNotEqual(bucket, "timeout_budget")


class TestAttributionPipelineAndCli(unittest.TestCase):
    def test_analyze_directory_metrics_tool_mix_and_markdown_deep_links(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            # 1. Passed shell + browser task (4 execution steps).
            _write_task(
                root,
                "chrome",
                "task_pass_1",
                score=1.0,
                steps=[
                    {"action": "browser.open", "raw_args": {"url": "about:blank", "connect": "auto"}, "status": "passed"},
                    {"action": "browser.click", "raw_args": {"text": "Bookmark"}, "status": "passed"},
                    {"action": "browser.read", "raw_args": {"text": "Saved"}, "status": "passed"},
                    {"action": "shell.exec", "raw_args": {"command": "ls ~/.config/google-chrome"}, "status": "passed"},
                    {"action": "model.act", "status": "passed", "result": {"verification_gate_triggered": True}},
                ],
                trace={"status": "done", "verification_gate_triggered": True},
            )
            # 2. Failed GIMP silent save task (2 execution steps, report.json only).
            _write_task(
                root,
                "gimp",
                "task_fail_save",
                score=0.0,
                steps=[
                    {"action": "desktop.drag", "raw_args": {}, "status": "passed"},
                    {"action": "desktop.click", "raw_args": {"at": {"x": 50, "y": 50}}, "status": "passed"},
                ],
                trace={"status": "done"},
                use_report_json_only=True,
            )
            # 3. Failed timeout task (6 execution steps).
            _write_task(
                root,
                "libreoffice_calc",
                "task_fail_timeout",
                score=0.0,
                steps=[
                    {"action": "desktop.click", "status": "passed"},
                    {"action": "desktop.type", "status": "passed"},
                    {"action": "desktop.scroll", "status": "passed"},
                    {"action": "desktop.click", "status": "passed"},
                    {"action": "desktop.click", "status": "passed"},
                    {"action": "shell.exec", "raw_args": {"command": "ls"}, "status": "passed"},
                ],
                trace={"status": "max_steps_exceeded"},
            )

            report = analyze_results_dir(root, report_html="out/report.html")
            self.assertEqual(report.total_tasks, 3)
            self.assertEqual(report.passed_tasks, 1)
            self.assertEqual(report.failed_tasks, 2)
            self.assertAlmostEqual(report.pass_rate, 1.0 / 3.0, places=4)
            # Step counts: [4, 2, 6] -> median 4.0, p95 6.0.
            self.assertEqual(report.steps_median, 4.0)
            self.assertEqual(report.steps_p95, 6.0)
            # Tool mix counts: shell=2, browser=3, desktop=7, model=1 (excluded from execution_total=12).
            self.assertEqual(report.tool_mix["counts"]["shell"], 2)
            self.assertEqual(report.tool_mix["counts"]["browser"], 3)
            self.assertEqual(report.tool_mix["counts"]["desktop"], 7)
            self.assertEqual(report.tool_mix["execution_total"], 12)
            self.assertEqual(report.by_bucket["silent_save_failure"]["count"], 1)
            self.assertEqual(report.by_bucket["timeout_budget"]["count"], 1)
            self.assertEqual(report.verification_stats["verification_gate_triggered"], 1)

            md = render_markdown_report(report)
            self.assertIn("out/report.html#case=gimp-task-fail-save&step=last-error", md)
            self.assertIn("out/report.html#case=libreoffice-calc-task-fail-timeout&step=last-error", md)
            self.assertIn("`silent_save_failure`", md)
            self.assertIn("`timeout_budget`", md)

            # End-to-end CLI invocation writing JSON + Markdown files.
            out_json = root / "attr.json"
            out_md = root / "attr.md"
            rc = attribution_main(
                [
                    "--results-dir",
                    str(root),
                    "--report-html",
                    "report.html",
                    "--out-json",
                    str(out_json),
                    "--out-md",
                    str(out_md),
                ]
            )
            self.assertEqual(rc, 0)
            parsed = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(parsed["summary"]["total_tasks"], 3)
            self.assertIn("OSWorld Hybrid Failure Attribution Report", out_md.read_text(encoding="utf-8"))

    def test_empty_directory_and_corrupted_jsonl_line_resilience(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            empty_report = analyze_results_dir(root)
            self.assertEqual(empty_report.total_tasks, 0)
            self.assertEqual(empty_report.pass_rate, 0.0)

            task_dir = root / "os" / "corrupt_jsonl"
            task_dir.mkdir(parents=True)
            (task_dir / "result.txt").write_text("0.0\n", encoding="utf-8")
            (task_dir / "steps.jsonl").write_text(
                "{not-json}\n" + json.dumps({"action": "shell.exec", "status": "error", "error": "timed out"}) + "\n",
                encoding="utf-8",
            )
            rep = analyze_results_dir(root)
            self.assertEqual(rep.total_tasks, 1)
            self.assertEqual(rep.tasks[0].bucket, "timeout_budget")

    def test_supports_one_level_domain_double_underscore_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            flat_dir = root / "gimp__export_07"
            flat_dir.mkdir(parents=True)
            (flat_dir / "result.txt").write_text("0.0\n", encoding="utf-8")
            (flat_dir / "steps.jsonl").write_text(
                json.dumps({"index": 1, "action": "desktop.drag", "status": "passed"}) + "\n",
                encoding="utf-8",
            )
            rep = analyze_results_dir(root)
            self.assertEqual(rep.total_tasks, 1)
            self.assertEqual(rep.tasks[0].domain, "gimp")
            self.assertEqual(rep.tasks[0].task_id, "export_07")
            self.assertEqual(rep.tasks[0].bucket, "silent_save_failure")


if __name__ == "__main__":
    unittest.main()
