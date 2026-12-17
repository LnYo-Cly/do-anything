"""Offline unit tests for `benchmarks.osworld.transport` (MCP & CLI clients)."""

from __future__ import annotations

import json
import sys
import unittest
from typing import Any

from benchmarks.osworld.transport import (
    CliCommandResult,
    DaMcpClient,
    DaProtocolError,
    DaSessionClient,
    DaTimeoutError,
    DaToolError,
    InMemoryCliRunner,
    InMemoryMcpTransport,
    SubprocessMcpTransport,
)


def _ok_tool_response(req_id: int, payload: dict[str, Any], *, structured: bool = True) -> dict[str, Any]:
    result: dict[str, Any] = {
        "content": [{"type": "text", "text": json.dumps(payload)}],
        "isError": False,
    }
    if structured:
        result["structuredContent"] = payload
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


class TestDaMcpClient(unittest.TestCase):
    def test_initialize_list_tools_and_hybrid_act_happy_path(self) -> None:
        def handler(msg: dict[str, Any]) -> dict[str, Any]:
            req_id = msg["id"]
            method = msg["method"]
            if method == "initialize":
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "serverInfo": {"name": "da", "version": "0.4.0"},
                    },
                }
            if method == "tools/list":
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"tools": [{"name": "session_start"}, {"name": "step"}, {"name": "act"}]},
                }
            if method == "tools/call":
                name = msg["params"]["name"]
                args = msg["params"]["arguments"]
                if name == "session_start":
                    return _ok_tool_response(req_id, {"session_id": "sess_001"})
                if name == "step":
                    return _ok_tool_response(req_id, {"status": "passed", "action": args["use"]})
                if name == "act":
                    return _ok_tool_response(
                        req_id,
                        {
                            "status": "done",
                            "steps_taken": 2,
                            "verification_gate_triggered": True,
                            "executed_steps": [
                                {"action": "shell.exec", "status": "passed", "raw_args": {"command": "ls"}},
                            ],
                        },
                    )
                if name == "session_stop":
                    return _ok_tool_response(req_id, {"stopped": True})
            raise AssertionError(f"unexpected RPC: {msg}")

        transport = InMemoryMcpTransport(handler)
        with DaMcpClient(transport) as client:
            info = client.initialize()
            self.assertEqual(info["serverInfo"]["name"], "da")
            self.assertEqual(len(transport.sent_notifications), 1)
            self.assertEqual(transport.sent_notifications[0]["method"], "notifications/initialized")

            tools = client.list_tools()
            self.assertEqual([t["name"] for t in tools], ["session_start", "step", "act"])

            sid = client.session_start(model="openai::gpt-4o", model_coord_mode="auto")
            self.assertEqual(sid, "sess_001")

            step_res = client.step(sid, "desktop.attach", {"screen": True})
            self.assertEqual(step_res.payload["status"], "passed")

            act_res = client.act(
                sid,
                "Save workbook",
                max_steps=500,
                hybrid=True,
                constraints=["Target path: /tmp/out.xlsx"],
                verify_before_done=True,
                allow_unmasked=True,
                roi_zoom=True,
                screenshot=True,
            )
            self.assertEqual(act_res.payload["status"], "done")
            self.assertTrue(act_res.payload["verification_gate_triggered"])

            act_sent = transport.sent_requests[-1]["params"]["arguments"]
            self.assertTrue(act_sent["hybrid"])
            self.assertTrue(act_sent["verify_before_done"])
            self.assertTrue(act_sent["allow_unmasked"])
            self.assertTrue(act_sent["roi_zoom"])
            self.assertEqual(act_sent["max_steps"], 500)
            self.assertEqual(act_sent["constraints"], ["Target path: /tmp/out.xlsx"])

            stop_res = client.session_stop(sid)
            self.assertTrue(stop_res.payload["stopped"])
        self.assertTrue(transport.closed)

    def test_falls_back_to_content_text_when_structured_content_absent(self) -> None:
        transport = InMemoryMcpTransport(
            responses=[_ok_tool_response(1, {"session_id": "sess_text"}, structured=False)]
        )
        client = DaMcpClient(transport)
        self.assertEqual(client.session_start(), "sess_text")

    def test_mcp_tool_error_raises_da_tool_error_with_payload(self) -> None:
        err_payload = {
            "error": {"kind": "invalid_input", "message": "unknown step `desktop.teleport`"},
            "schema": {"type": "object"},
        }
        transport = InMemoryMcpTransport(
            responses=[
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "content": [{"type": "text", "text": json.dumps(err_payload)}],
                        "structuredContent": err_payload,
                        "isError": True,
                    },
                }
            ]
        )
        client = DaMcpClient(transport)
        with self.assertRaises(DaToolError) as ctx:
            client.step("s1", "desktop.teleport", {})
        self.assertIn("unknown step", ctx.exception.message)
        self.assertEqual(ctx.exception.payload["schema"], {"type": "object"})

    def test_jsonrpc_error_object_raises_da_tool_error(self) -> None:
        transport = InMemoryMcpTransport(
            responses=[
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": {"code": -32602, "message": "unknown tool `bogus`"},
                }
            ]
        )
        client = DaMcpClient(transport)
        with self.assertRaises(DaToolError) as ctx:
            client.call_tool("bogus", {})
        self.assertEqual(ctx.exception.code, -32602)
        self.assertIn("unknown tool", ctx.exception.message)

    def test_malformed_json_and_id_mismatch_and_missing_result_raise_protocol_error(self) -> None:
        # 1. Invalid JSON text.
        client_bad_json = DaMcpClient(InMemoryMcpTransport(responses=["{not valid json"]))
        with self.assertRaises(DaProtocolError):
            client_bad_json.ping()

        # 2. Mismatched JSON-RPC ID.
        client_bad_id = DaMcpClient(
            InMemoryMcpTransport(responses=[{"jsonrpc": "2.0", "id": 999, "result": {}}])
        )
        with self.assertRaises(DaProtocolError) as ctx:
            client_bad_id.ping()
        self.assertEqual(ctx.exception.code, "id_mismatch")

        # 3. Missing result and error keys.
        client_missing = DaMcpClient(InMemoryMcpTransport(responses=[{"jsonrpc": "2.0", "id": 1}]))
        with self.assertRaises(DaProtocolError) as ctx2:
            client_missing.ping()
        self.assertEqual(ctx2.exception.code, "missing_result")

    def test_subprocess_mcp_transport_lines_and_content_length_and_timeout(self) -> None:
        # Minimal stdlib Python JSON-RPC echo server exercising real pipes on Windows & Linux.
        echo_script = (
            "import json, sys, time\n"
            "buf = sys.stdin.buffer\n"
            "out = sys.stdout.buffer\n"
            "while True:\n"
            "    line = buf.readline()\n"
            "    if not line:\n"
            "        break\n"
            "    text = line.decode('utf-8').strip()\n"
            "    if not text:\n"
            "        continue\n"
            "    framed = False\n"
            "    if text.lower().startswith('content-length:'):\n"
            "        framed = True\n"
            "        length = int(text.split(':', 1)[1].strip())\n"
            "        while buf.readline().strip():\n"
            "            pass\n"
            "        body = buf.read(length).decode('utf-8')\n"
            "    else:\n"
            "        body = text\n"
            "    req = json.loads(body)\n"
            "    if 'id' not in req:\n"
            "        continue\n"
            "    if req.get('method') == 'slow':\n"
            "        time.sleep(1.5)\n"
            "    resp = json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': {'echo': req['method']}}).encode('utf-8')\n"
            "    if framed:\n"
            "        out.write(f'Content-Length: {len(resp)}\\r\\n\\r\\n'.encode('ascii') + resp)\n"
            "    else:\n"
            "        out.write(resp + b'\\n')\n"
            "    out.flush()\n"
        )
        for framing in ("lines", "content-length"):
            transport = SubprocessMcpTransport(
                [sys.executable, "-u", "-c", echo_script],
                framing=framing,
                default_timeout_s=5.0,
            )
            with DaMcpClient(transport, default_timeout_s=5.0) as client:
                res = client.ping()
                self.assertEqual(res["echo"], "ping")

        # Timeout test against the same local subprocess.
        slow_transport = SubprocessMcpTransport(
            [sys.executable, "-u", "-c", echo_script],
            framing="lines",
            default_timeout_s=5.0,
        )
        with DaMcpClient(slow_transport, default_timeout_s=0.15) as client:
            with self.assertRaises(DaTimeoutError):
                client._rpc("slow", {}, timeout_s=0.15)
            self.assertTrue(client.is_desynced)

    def test_subprocess_mcp_transport_drains_late_timed_out_reply_and_skips_notifications(self) -> None:
        server_script = (
            "import json, sys, time\n"
            "out = sys.stdout.buffer\n"
            "for raw in sys.stdin.buffer:\n"
            "    text = raw.decode('utf-8').strip()\n"
            "    if not text:\n"
            "        continue\n"
            "    req = json.loads(text)\n"
            "    if 'id' not in req:\n"
            "        continue\n"
            "    if req.get('method') == 'slow':\n"
            "        time.sleep(0.35)\n"
            "        # Emit a server notification before the late reply.\n"
            "        out.write(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/message', 'params': {'msg': 'hi'}}).encode() + b'\\n')\n"
            "    resp = json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': {'echo': req['method']}}).encode()\n"
            "    out.write(resp + b'\\n')\n"
            "    out.flush()\n"
        )
        transport = SubprocessMcpTransport(
            [sys.executable, "-u", "-c", server_script],
            framing="lines",
            default_timeout_s=5.0,
        )
        with DaMcpClient(transport, default_timeout_s=5.0) as client:
            with self.assertRaises(DaTimeoutError):
                client._rpc("slow", {}, timeout_s=0.10)
            self.assertTrue(client.is_desynced)
            # Subsequent request drains the late reply for `slow` + notification and matches its own id.
            res = client.ping(timeout_s=3.0)
            self.assertEqual(res["echo"], "ping")
            self.assertFalse(client.is_desynced)


class TestDaSessionClient(unittest.TestCase):
    def test_cli_flags_and_json_round_trip(self) -> None:
        runner = InMemoryCliRunner(
            results=[
                CliCommandResult(("da",), 0, json.dumps({"session_id": "cli_sess_1"}), ""),
                CliCommandResult(("da",), 0, json.dumps({"status": "passed"}), ""),
                CliCommandResult(
                    ("da",),
                    0,
                    json.dumps({"status": "done", "steps_taken": 3, "verification_gate_triggered": True}),
                    "",
                ),
                CliCommandResult(("da",), 0, json.dumps({"stopped": True}), ""),
                CliCommandResult(("da",), 0, json.dumps({"cases": 2, "failed": 1}), ""),
            ]
        )
        client = DaSessionClient(da_bin="da", sessions_dir="tmp_sessions", runner=runner)

        sid = client.session_start(model="openai::gpt-4o")
        self.assertEqual(sid, "cli_sess_1")

        client.step(sid, "shell.exec", {"command": "pwd"})
        act_res = client.act(
            sid,
            "Verify spreadsheet",
            max_steps=300,
            hybrid=True,
            constraints=["Target path: /tmp/book.xlsx", "Required output format: XLSX"],
            verify_before_done=True,
            allow_unmasked=True,
            roi_zoom=True,
            screenshot=True,
        )
        self.assertEqual(act_res.payload["status"], "done")
        client.session_stop(sid)
        client.report("results_dir", out_html="report.html", summary_md="summary.md")

        act_cmd = runner.commands[2]
        self.assertIn("--hybrid", act_cmd)
        self.assertIn("--verify-before-done", act_cmd)
        self.assertIn("--allow-unmasked", act_cmd)
        self.assertIn("--roi-zoom", act_cmd)
        self.assertIn("--max-steps", act_cmd)
        self.assertIn("300", act_cmd)
        self.assertEqual(act_cmd.count("--constraint"), 2)

        report_cmd = runner.commands[4]
        self.assertIn("report", report_cmd)
        self.assertIn("-o", report_cmd)
        self.assertNotIn("--out", report_cmd)
        self.assertIn("--summary-md", report_cmd)

    def test_cli_error_and_malformed_stdout_handling(self) -> None:
        bad_json_runner = InMemoryCliRunner(
            results=[CliCommandResult(("da",), 0, "not-json", "")]
        )
        client = DaSessionClient(runner=bad_json_runner)
        with self.assertRaises(DaProtocolError):
            client.session_start()

        nonzero_runner = InMemoryCliRunner(
            results=[
                CliCommandResult(
                    ("da",),
                    2,
                    json.dumps({"error": {"message": "unknown flag --bad"}}),
                    "usage error",
                )
            ]
        )
        client2 = DaSessionClient(runner=nonzero_runner)
        with self.assertRaises(DaToolError) as ctx:
            client2.session_start()
        self.assertEqual(ctx.exception.returncode, 2)
        self.assertIn("unknown flag", ctx.exception.message)


if __name__ == "__main__":
    unittest.main()
