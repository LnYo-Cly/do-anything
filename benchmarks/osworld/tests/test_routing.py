"""Offline unit tests for `benchmarks.osworld.routing`."""

from __future__ import annotations

import shlex
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

from benchmarks.osworld.routing import (
    APP_PLAYBOOKS,
    RouteTier,
    extract_constraints,
    get_playbook,
    route_task,
)


class TestHybridRoutingPolicy(unittest.TestCase):
    def test_routes_shell_tasks_to_shell_tier(self) -> None:
        decision = route_task(
            "Use bash to rename all .log files in /home/user/logs and chmod 644 on archive.tar.gz",
            task_config={"domain": "os"},
        )
        self.assertEqual(decision.primary_route, RouteTier.SHELL)
        self.assertIn("ubuntu_files", decision.matched_apps)
        self.assertTrue(decision.recommended_flags["hybrid"])
        self.assertTrue(decision.recommended_flags["verify_before_done"])

    def test_routes_chrome_web_tasks_to_browser_cdp(self) -> None:
        decision = route_task(
            "Open https://example.org in Chrome, bookmark the page, and check browser history.",
            task_config={"snapshot": "chrome"},
            obs={"chrome_cdp_available": True},
        )
        self.assertEqual(decision.primary_route, RouteTier.BROWSER_CDP)
        self.assertIn("chrome", decision.matched_apps)
        self.assertTrue(decision.recommended_flags["attach_chrome_cdp"])
        self.assertEqual(decision.recommended_flags["chrome_cdp_connect"], "auto")

    def test_routes_libreoffice_writer_and_thunderbird_to_desktop_semantic(self) -> None:
        writer_dec = route_task(
            "In LibreOffice Writer, change the heading font size to 18pt in report.docx and save.",
            task_config={"snapshot": "libreoffice_writer"},
        )
        self.assertEqual(writer_dec.primary_route, RouteTier.DESKTOP_SEMANTIC)
        self.assertIn("libreoffice_writer", writer_dec.matched_apps)

        mail_dec = route_task(
            "Open Thunderbird, create a mail filter for inbox messages, and save a draft reply.",
            task_config={"snapshot": "thunderbird"},
        )
        self.assertEqual(mail_dec.primary_route, RouteTier.DESKTOP_SEMANTIC)
        self.assertIn("thunderbird", mail_dec.matched_apps)

    def test_routes_non_visual_libreoffice_writer_text_and_pdf_to_shell(self) -> None:
        shell_writer = route_task(
            "Update LibreOffice Writer document /tmp/t5/draft_memo.odt so Status: DRAFT becomes Status: APPROVED "
            "and export a PDF copy to /tmp/t5/release_memo.pdf.",
            task_config={"domain": "libreoffice_writer"},
        )
        self.assertEqual(shell_writer.primary_route, RouteTier.SHELL)
        self.assertIn("libreoffice_writer", shell_writer.matched_apps)
        self.assertFalse(shell_writer.recommended_flags["screenshot"])
        # Effective route must propagate into both the prompt block and evidence payload.
        prompt_block = shell_writer.playbooks[0].to_prompt_block(effective_route=shell_writer.primary_route)
        self.assertIn("route=shell fallback=desktop_semantic", prompt_block)
        self.assertIn("Steps: shell.exec,", prompt_block)
        evidence_pb = shell_writer.to_evidence()["playbooks"][0]
        self.assertEqual(evidence_pb["primary_route"], "shell")
        self.assertEqual(evidence_pb["recommended_steps"][0], "shell.exec")

        # Visual styling Writer tasks remain on desktop_semantic with screenshot enabled.
        visual_writer = route_task(
            "In LibreOffice Writer, change the heading font size to 18pt and make it bold in report.docx.",
            task_config={"domain": "libreoffice_writer"},
        )
        self.assertEqual(visual_writer.primary_route, RouteTier.DESKTOP_SEMANTIC)
        self.assertTrue(visual_writer.recommended_flags["screenshot"])

        # Pure multi-shell file tasks (CSV -> JSON) keep screenshot disabled, whereas
        # cross-app browser + spreadsheet tasks keep screenshot enabled.
        multi_shell = route_task(
            "Read /tmp/sales.csv and write totals to /tmp/report.json.",
            task_config={"domain": "os"},
        )
        self.assertEqual(multi_shell.primary_route, RouteTier.SHELL)
        self.assertFalse(multi_shell.recommended_flags["screenshot"])

        cross_app = route_task(
            "Open http://127.0.0.1/metrics in Chrome and write /tmp/latency.xlsx.",
            task_config={"domain": "multi_app"},
        )
        self.assertTrue(cross_app.recommended_flags["screenshot"])

    def test_routes_gimp_and_small_icons_to_desktop_visual_zoom(self) -> None:
        gimp_dec = route_task(
            "In GIMP, crop the canvas around the logo and export the image as PNG to /home/user/Desktop/logo.png.",
            task_config={"snapshot": "gimp"},
        )
        self.assertEqual(gimp_dec.primary_route, RouteTier.DESKTOP_VISUAL_ZOOM)
        self.assertIn("gimp", gimp_dec.matched_apps)
        self.assertTrue(gimp_dec.recommended_flags["roi_zoom"])

        # Small icon (<20px) + empty AT-SPI tree escalates even a non-GIMP UI task to visual zoom.
        small_icon_dec = route_task(
            "Click the toolbar icon in the presentation slide editor.",
            task_config={"snapshot": "libreoffice_impress"},
            obs={"small_target_px": 14, "accessibility_tree": ""},
        )
        self.assertEqual(small_icon_dec.primary_route, RouteTier.DESKTOP_VISUAL_ZOOM)
        self.assertTrue(small_icon_dec.recommended_flags["roi_zoom"])

    def test_routes_vscode_and_calc_formula_tasks_with_playbooks(self) -> None:
        vscode_dec = route_task(
            "Enable autosave in VS Code settings.json and verify installed extensions.",
            task_config={"related_apps": ["vs_code"]},
        )
        self.assertEqual(vscode_dec.primary_route, RouteTier.SHELL)
        self.assertIn("vscode", vscode_dec.matched_apps)

        calc_dec = route_task(
            "Add a SUM formula in column D of /home/user/Desktop/budget.xlsx and save.",
            task_config={"snapshot": "libreoffice_calc"},
        )
        self.assertEqual(calc_dec.primary_route, RouteTier.SHELL)
        self.assertIn("libreoffice_calc", calc_dec.matched_apps)
        self.assertTrue(any(r.name == "calc_formula_and_save_check" for r in calc_dec.verification_recipes))

    def test_all_required_playbooks_have_recipes_and_prompt_blocks(self) -> None:
        expected_apps = (
            "libreoffice_calc",
            "libreoffice_writer",
            "libreoffice_impress",
            "gimp",
            "vscode",
            "chrome",
            "thunderbird",
            "ubuntu_files",
            "vlc",
        )
        for app_id in expected_apps:
            pb = get_playbook(app_id)
            self.assertIsNotNone(pb, f"missing playbook {app_id}")
            assert pb is not None
            self.assertTrue(pb.verification_recipes, f"playbook {app_id} lacks verification recipes")
            prompt = pb.to_prompt_block()
            self.assertIn(pb.display_name, prompt)
            self.assertIn("Verify", prompt)
        self.assertGreaterEqual(len(APP_PLAYBOOKS), len(expected_apps))

    def test_verification_recipes_execute_cleanly_on_synthetic_fixtures(self) -> None:
        def run_recipe(app_id: str, target: Path | None = None) -> str:
            pb = get_playbook(app_id)
            assert pb is not None
            template = pb.verification_recipes[0].command_template
            tokens = shlex.split(template)
            # Recipe starts with `python3 -c <code> [<TARGET_PATH>]`.
            self.assertEqual(tokens[0], "python3")
            self.assertEqual(tokens[1], "-c")
            argv = [sys.executable, "-c", tokens[2]]
            if target is not None:
                argv.append(str(target))
            proc = subprocess.run(argv, capture_output=True, text=True, check=False, timeout=10)
            self.assertEqual(proc.returncode, 0, f"{app_id} recipe failed: {proc.stderr}")
            return proc.stdout

        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)

            # 1. LibreOffice Calc .xlsx with a formula tag.
            xlsx_path = root / "budget.xlsx"
            with zipfile.ZipFile(xlsx_path, "w") as zf:
                zf.writestr(
                    "xl/worksheets/sheet1.xml",
                    '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
                    "<sheetData><row><c><f>SUM(A1:A5)</f></c></row></sheetData></worksheet>",
                )
            calc_out = run_recipe("libreoffice_calc", xlsx_path)
            self.assertIn("SUM(A1:A5)", calc_out)

            # 2. LibreOffice Writer .docx.
            docx_path = root / "doc.docx"
            with zipfile.ZipFile(docx_path, "w") as zf:
                zf.writestr("word/document.xml", "<w:document xmlns:w='urn:w'><w:t>Hello Writer</w:t></w:document>")
            writer_out = run_recipe("libreoffice_writer", docx_path)
            self.assertIn("Hello Writer", writer_out)

            # 3. LibreOffice Impress .pptx.
            pptx_path = root / "deck.pptx"
            with zipfile.ZipFile(pptx_path, "w") as zf:
                zf.writestr("ppt/slides/slide1.xml", "<p:sld xmlns:p='urn:p'><p:t>Slide One</p:t></p:sld>")
            impress_out = run_recipe("libreoffice_impress", pptx_path)
            self.assertIn("Slide One", impress_out)

            # 4. GIMP exported PNG header (magic + IHDR width/height).
            png_path = root / "logo.png"
            png_header = b"\x89PNG\r\n\x1a\n" + struct.pack(">I", 13) + b"IHDR" + struct.pack(">II", 320, 240) + b"\x08\x06\x00\x00\x00"
            png_path.write_bytes(png_header)
            gimp_out = run_recipe("gimp", png_path)
            self.assertIn("'format': 'png'", gimp_out)
            self.assertIn("(320, 240)", gimp_out)

            # 5. Ubuntu files path & mode check.
            txt_path = root / "notes.txt"
            txt_path.write_text("ok\n", encoding="utf-8")
            files_out = run_recipe("ubuntu_files", txt_path)
            self.assertIn("'is_file': True", files_out)

            # 6. Profile checks that inspect home safely without requiring target arg.
            run_recipe("vscode")
            run_recipe("chrome")
            run_recipe("thunderbird")
            run_recipe("vlc")

    def test_routes_vlc_and_multi_app_playbooks(self) -> None:
        vlc_dec = route_task(
            "In VLC media player, disable hardware decoding in ~/.config/vlc/vlcrc and adjust playback slider.",
            task_config={"snapshot": "vlc"},
        )
        self.assertIn("vlc", vlc_dec.matched_apps)
        self.assertTrue(any(r.name == "vlc_config_check" for r in vlc_dec.verification_recipes))

        multi = route_task(
            "Download sales.csv from https://example.org in Chrome, convert it into /tmp/q4.xlsx, "
            "and archive the result to /tmp/q4.zip.",
            task_config={"domain": "multi_apps"},
        )
        self.assertIn("chrome", multi.matched_apps)
        self.assertIn("libreoffice_calc", multi.matched_apps)
        self.assertIn("ubuntu_files", multi.matched_apps)
        self.assertTrue(multi.recommended_flags["attach_chrome_cdp"])
        self.assertTrue(multi.recommended_flags["screenshot"])


class TestConstraintExtractor(unittest.TestCase):
    def test_extracts_paths_filenames_formats_quotes_and_guards(self) -> None:
        instruction = (
            'Export the chart from /home/user/Desktop/q4_sales.xlsx as PDF to ~/Documents/q4_report.pdf, '
            'rename the sheet to "Total Revenue", and do not modify original_backup.csv.'
        )
        constraints = extract_constraints(instruction)
        joined = "\n".join(constraints)
        self.assertIn("/home/user/Desktop/q4_sales.xlsx", joined)
        self.assertIn("~/Documents/q4_report.pdf", joined)
        self.assertIn("Required output format: PDF", joined)
        self.assertIn("Exact string: Total Revenue", joined)
        self.assertIn("do not modify original_backup.csv", joined.lower())
        # Deduplicated and bounded.
        self.assertEqual(len(constraints), len({c.lower() for c in constraints}))

    def test_respects_max_constraints_and_task_config_extras(self) -> None:
        constraints = extract_constraints(
            'Save "Alpha", "Beta", "Gamma", "Delta" to /tmp/a.txt',
            task_config={"constraints": ["Must preserve UTF-8 BOM"]},
            max_constraints=3,
        )
        self.assertEqual(len(constraints), 3)

        all_constraints = extract_constraints(
            "Edit file /tmp/a.txt",
            task_config={"constraints": ["Must preserve UTF-8 BOM"]},
        )
        self.assertIn("Must preserve UTF-8 BOM", all_constraints)


if __name__ == "__main__":
    unittest.main()
