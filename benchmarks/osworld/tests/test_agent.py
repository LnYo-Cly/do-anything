"""Offline unit tests for `benchmarks.osworld.agent` (`DoAnythingHybridAgent`)."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from benchmarks.osworld.agent import (
    DoAnythingHybridAgent,
    HybridAgentConfig,
    has_post_mutation_verification,
)
from benchmarks.osworld.attribution import analyze_results_dir
from benchmarks.osworld.transport import (
    CliCommandResult,
    DaMcpClient,
    DaSessionClient,
    DaTimeoutError,
    InMemoryCliRunner,
    InMemoryMcpTransport,
)


def _mcp_ok(req_id: int, payload: dict[str, Any], *, is_error: bool = False) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "content": [{"type": "text", "text": json.dumps(payload)}],
            "structuredContent": payload,
            "isError": is_error,
        },
    }


class TestDoAnythingHybridAgent(unittest.TestCase):
    def test_autonomous_hybrid_run_mcp_exports_da_report_compatible_artifacts(self) -> None:
        tool_calls: list[tuple[str, dict[str, Any]]] = []

        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            req_id = msg["id"]
            if msg["method"] == "initialize":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}}
            if msg["method"] == "tools/call":
                name = msg["params"]["name"]
                args = msg["params"]["arguments"]
                tool_calls.append((name, args))
                if name == "session_start":
                    return _mcp_ok(req_id, {"session_id": "sess_osw_1"})
                if name == "step":
                    return _mcp_ok(req_id, {"status": "passed", "action": args["use"]})
                if name == "act":
                    return _mcp_ok(
                        req_id,
                        {
                            "status": "done",
                            "steps_taken": 3,
                            "verification_gate_triggered": True,
                            "chunk_stopped_at": None,
                            "executed_steps": [
                                {
                                    "action": "desktop.click",
                                    "raw_args": {"at": {"x": 200, "y": 150}},
                                    "status": "passed",
                                    "duration_ms": 40,
                                },
                                {
                                    "action": "desktop.press",
                                    "raw_args": {"key": "Ctrl+S"},
                                    "status": "passed",
                                    "duration_ms": 20,
                                },
                                {
                                    "action": "shell.exec",
                                    "raw_args": {"command": "python3 -c \"import os; print(os.path.getsize('/tmp/book.xlsx'))\""},
                                    "status": "passed",
                                    "duration_ms": 55,
                                    "result": {"exit_code": 0, "stdout": "8192"},
                                },
                            ],
                            "usage": {"prompt_tokens": 500, "completion_tokens": 120},
                        },
                    )
                if name == "session_stop":
                    return _mcp_ok(req_id, {"stopped": True})
            raise AssertionError(f"unexpected message: {msg}")

        with tempfile.TemporaryDirectory() as tmpdir:
            client = DaMcpClient(InMemoryMcpTransport(handler))
            agent = DoAnythingHybridAgent(
                HybridAgentConfig(
                    trajectory_dir=tmpdir,
                    max_steps=50,
                    hybrid=True,
                    verify_before_done=True,
                    allow_unmasked=True,
                    roi_zoom=True,
                ),
                client=client,
            )
            agent.reset(task_config={"id": "calc_01", "snapshot": "libreoffice_calc"})
            response_text, actions = agent.predict(
                'Update formula in /tmp/book.xlsx and save as "Summary".',
                {"screenshot": b"\x89PNG...", "accessibility_tree": "<desktop><frame/></desktop>"},
            )

            self.assertEqual(actions, ["DONE"])
            summary = json.loads(response_text)
            self.assertEqual(summary["status"], "done")
            self.assertTrue(summary["verification_gate_triggered"])
            self.assertFalse(summary["client_verification_enforced"])
            self.assertTrue(summary["has_post_mutation_verification"])

            # Verify exact MCP call sequence & hybrid flags.
            names = [name for name, _ in tool_calls]
            self.assertEqual(names, ["session_start", "step", "act", "session_stop"])
            self.assertEqual(tool_calls[1][1]["use"], "desktop.attach")
            self.assertEqual(tool_calls[1][1]["with"], {"screen": True, "mask_inputs": False})
            act_args = tool_calls[2][1]
            self.assertTrue(act_args["hybrid"])
            self.assertTrue(act_args["verify_before_done"])
            self.assertTrue(act_args["allow_unmasked"])
            self.assertTrue(act_args["roi_zoom"])
            self.assertTrue(any("/tmp/book.xlsx" in c for c in act_args["constraints"]))

            # Verify 1-level `da report` compatible artifacts on disk (`<trajectory_dir>/<domain>__<task_id>/`).
            task_dir = Path(tmpdir) / "libreoffice_calc__calc_01"
            self.assertEqual(task_dir.parent, Path(tmpdir))
            self.assertTrue((task_dir / "steps.jsonl").is_file())
            self.assertTrue((task_dir / "report.json").is_file())
            self.assertTrue((task_dir / "osworld_trace.json").is_file())
            self.assertTrue((task_dir / "meta.json").is_file())
            meta = json.loads((task_dir / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(meta["case_name"], "libreoffice_calc/calc_01")
            self.assertEqual(meta["domain"], "libreoffice_calc")
            self.assertEqual(meta["task_id"], "calc_01")
            self.assertEqual(meta["status"], "passed")

            # Confirm `attribution.py` ingests exported artifacts cleanly.
            (task_dir / "result.txt").write_text("1.0\n", encoding="utf-8")
            attr = analyze_results_dir(tmpdir)
            self.assertEqual(attr.total_tasks, 1)
            self.assertEqual(attr.passed_tasks, 1)

    def test_client_side_verify_before_done_enforces_verification_when_missing(self) -> None:
        act_calls: list[dict[str, Any]] = []

        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            req_id = msg["id"]
            if msg["method"] == "initialize":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}}
            if msg["method"] == "tools/call":
                name = msg["params"]["name"]
                args = msg["params"]["arguments"]
                if name == "session_start":
                    return _mcp_ok(req_id, {"session_id": "sess_verify"})
                if name == "step":
                    return _mcp_ok(req_id, {"status": "passed"})
                if name == "act":
                    act_calls.append(args)
                    if len(act_calls) == 1:
                        # First act returns `done` after a mutating click with NO verification!
                        return _mcp_ok(
                            req_id,
                            {
                                "status": "done",
                                "steps_taken": 1,
                                "executed_steps": [
                                    {"action": "desktop.drag", "raw_args": {}, "status": "passed"},
                                ],
                            },
                        )
                    # Second act executes read-only verification check.
                    return _mcp_ok(
                        req_id,
                        {
                            "status": "done",
                            "steps_taken": 1,
                            "executed_steps": [
                                {
                                    "action": "shell.exec",
                                    "raw_args": {"command": "python3 -c \"import os; assert os.path.isfile('/tmp/out.png')\""},
                                    "status": "passed",
                                }
                            ],
                        },
                    )
                if name == "session_stop":
                    return _mcp_ok(req_id, {"stopped": True})
            raise AssertionError(f"unexpected message: {msg}")

        agent = DoAnythingHybridAgent(
            HybridAgentConfig(verify_before_done=True, client_verify_fallback=True),
            client=DaMcpClient(InMemoryMcpTransport(handler)),
        )
        agent.reset({"id": "gimp_01", "snapshot": "gimp"})
        resp_text, actions = agent.predict("Crop image in GIMP and export to /tmp/out.png", {})

        self.assertEqual(actions, ["DONE"])
        self.assertEqual(len(act_calls), 2)
        self.assertIn("VERIFICATION REQUIRED", act_calls[1]["goal"])
        summary = json.loads(resp_text)
        self.assertTrue(summary["client_verification_enforced"])
        self.assertTrue(summary["has_post_mutation_verification"])

    def test_step_per_predict_mode_yields_wait_then_done_and_records_chunk_stop(self) -> None:
        turn_idx = 0

        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            nonlocal turn_idx
            req_id = msg["id"]
            if msg["method"] == "initialize":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}}
            if msg["method"] == "tools/call":
                name = msg["params"]["name"]
                if name == "session_start":
                    return _mcp_ok(req_id, {"session_id": "sess_step"})
                if name == "step":
                    return _mcp_ok(req_id, {"status": "passed"})
                if name == "act":
                    turn_idx += 1
                    if turn_idx == 1:
                        return _mcp_ok(
                            req_id,
                            {
                                "status": "max_steps_exceeded",
                                "steps_taken": 2,
                                "chunk_stopped_at": 1,
                                "chunk_remaining_skipped": 2,
                                "executed_steps": [
                                    {"action": "desktop.click", "raw_args": {}, "status": "passed"},
                                    {"action": "desktop.click", "raw_args": {}, "status": "error", "error": "modal"},
                                ],
                            },
                        )
                    return _mcp_ok(
                        req_id,
                        {
                            "status": "done",
                            "steps_taken": 1,
                            "executed_steps": [
                                {"action": "shell.exec", "raw_args": {"command": "ls /tmp/a.txt"}, "status": "passed"},
                            ],
                        },
                    )
                if name == "session_stop":
                    return _mcp_ok(req_id, {"stopped": True})
            raise AssertionError(f"unexpected message: {msg}")

        agent = DoAnythingHybridAgent(
            HybridAgentConfig(
                step_per_predict=True,
                steps_per_predict=5,
                max_steps=20,
            ),
            client=DaMcpClient(InMemoryMcpTransport(handler)),
        )
        # Also exercise OSWorld's positional `runtime_logger` reset signature.
        agent.reset(object(), task_config={"id": "long_01", "domain": "os"})

        resp1, act1 = agent.predict("Long task on /tmp/a.txt", {})
        self.assertEqual(act1, ["WAIT"])
        self.assertEqual(json.loads(resp1)["status"], "in_progress")

        resp2, act2 = agent.predict("Long task on /tmp/a.txt", {})
        self.assertEqual(act2, ["DONE"])
        summary = json.loads(resp2)
        self.assertEqual(len(summary["chunk_events"]), 1)
        self.assertEqual(summary["chunk_events"][0]["chunk_stopped_at"], 1)

    def test_chrome_bootstrap_failure_is_non_fatal_and_transport_error_stops_session(self) -> None:
        stopped_sessions: list[str] = []
        browser_open_args: list[dict[str, Any]] = []

        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            req_id = msg["id"]
            if msg["method"] == "initialize":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}}
            if msg["method"] == "tools/call":
                name = msg["params"]["name"]
                args = msg["params"]["arguments"]
                if name == "session_start":
                    return _mcp_ok(req_id, {"session_id": "sess_err"})
                if name == "step" and args["use"] == "browser.open":
                    browser_open_args.append(args["with"])
                    return _mcp_ok(req_id, {"error": "CDP 9222 connection refused"}, is_error=True)
                if name == "step":
                    return _mcp_ok(req_id, {"status": "passed"})
                if name == "act":
                    raise DaTimeoutError("act timed out", code="timeout")
                if name == "session_stop":
                    stopped_sessions.append(args["session_id"])
                    return _mcp_ok(req_id, {"stopped": True})
            raise AssertionError(f"unexpected message: {msg}")

        agent = DoAnythingHybridAgent(
            HybridAgentConfig(auto_attach_chrome_cdp=True),
            client=DaMcpClient(InMemoryMcpTransport(handler)),
        )
        agent.reset({"id": "chrome_01", "snapshot": "chrome"})
        resp_text, actions = agent.predict("Open https://example.org in Chrome", {})

        self.assertEqual(actions, ["FAIL"])
        self.assertEqual(stopped_sessions, ["sess_err"])
        self.assertEqual(browser_open_args, [{"url": "about:blank", "connect": "auto"}])
        summary = json.loads(resp_text)
        self.assertEqual(summary["status"], "error")
        self.assertTrue(any("browser.open" in w for w in summary["warnings"]))

    def test_cli_transport_mode_and_infeasible_returns_fail(self) -> None:
        runner = InMemoryCliRunner(
            results=[
                CliCommandResult(("da",), 0, json.dumps({"session_id": "cli_s1"}), ""),
                CliCommandResult(("da",), 0, json.dumps({"status": "passed"}), ""),
                CliCommandResult(("da",), 0, json.dumps({"status": "infeasible", "steps_taken": 1}), ""),
                CliCommandResult(("da",), 0, json.dumps({"stopped": True}), ""),
            ]
        )
        agent = DoAnythingHybridAgent(
            HybridAgentConfig(transport="cli", max_steps=20),
            client=DaSessionClient(runner=runner),
        )
        agent.reset({"id": "infeas_01", "domain": "os"})
        _, actions = agent.predict("Do impossible task", {})
        self.assertEqual(actions, ["FAIL"])
        self.assertIn("--hybrid", runner.commands[2])
        self.assertIn("--verify-before-done", runner.commands[2])

    def test_masked_default_preserved_when_allow_unmasked_false(self) -> None:
        attach_payloads: list[dict[str, Any]] = []

        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            req_id = msg["id"]
            if msg["method"] == "initialize":
                return {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}}
            if msg["method"] == "tools/call":
                name = msg["params"]["name"]
                args = msg["params"]["arguments"]
                if name == "session_start":
                    return _mcp_ok(req_id, {"session_id": "sess_masked"})
                if name == "step":
                    if args["use"] == "desktop.attach":
                        attach_payloads.append(args["with"])
                    return _mcp_ok(req_id, {"status": "passed"})
                if name == "act":
                    return _mcp_ok(
                        req_id,
                        {
                            "status": "done",
                            "steps_taken": 1,
                            "executed_steps": [
                                {"action": "shell.exec", "raw_args": {"command": "ls"}, "status": "passed"},
                            ],
                        },
                    )
                if name == "session_stop":
                    return _mcp_ok(req_id, {"stopped": True})
            raise AssertionError(f"unexpected message: {msg}")

        agent = DoAnythingHybridAgent(
            HybridAgentConfig(allow_unmasked=False),
            client=DaMcpClient(InMemoryMcpTransport(handler)),
        )
        agent.reset({"id": "masked_01", "domain": "os"})
        _, actions = agent.predict("List files", {})
        self.assertEqual(actions, ["DONE"])
        self.assertEqual(attach_payloads, [{"screen": True}])

    def test_has_post_mutation_verification_distinguishes_mutating_vs_readonly_shell(self) -> None:
        only_mutating = [
            {"action": "shell.exec", "raw_args": {"command": "mv /tmp/a /tmp/b"}, "status": "passed"},
        ]
        self.assertFalse(has_post_mutation_verification(only_mutating))

        verified = [
            {"action": "shell.exec", "raw_args": {"command": "mv /tmp/a /tmp/b"}, "status": "passed"},
            {"action": "shell.exec", "raw_args": {"command": "ls -la /tmp/b"}, "status": "passed"},
        ]
        self.assertTrue(has_post_mutation_verification(verified))


if __name__ == "__main__":
    unittest.main()
