"""Deterministic hybrid routing policy, OSWorld app playbooks, and constraint extraction.

Classifies OSWorld / OSWorld 2.1 subtasks into `da`'s four execution tiers:
1. `shell` — file ops, config edits, batch transforms, scripts, and verification (`shell.exec`).
2. `browser_cdp` — Chrome web tasks attached over CDP port 9222 (`browser.open { url: "about:blank", connect: "auto" }`).
3. `desktop_semantic` — native Ubuntu apps via AT-SPI2, local OCR, and keyboard shortcuts (`desktop.*`).
4. `desktop_visual_zoom` — custom canvases, pixel tools, AT-SPI-blind views, and icons < 20px (`--roi-zoom`).
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Mapping, Sequence

SMALL_TARGET_THRESHOLD_PX = 20
SPARSE_ATSPI_NODE_THRESHOLD = 3
MAX_EXTRACTED_CONSTRAINTS = 12


class RouteTier(str, Enum):
    """Execution tier chosen by the deterministic hybrid router."""

    SHELL = "shell"
    BROWSER_CDP = "browser_cdp"
    DESKTOP_SEMANTIC = "desktop_semantic"
    DESKTOP_VISUAL_ZOOM = "desktop_visual_zoom"


@dataclass(frozen=True)
class VerificationRecipe:
    """Read-only verification command template tied to an OSWorld application."""

    name: str
    description: str
    driver: str
    command_template: str
    expected_signal: str

    def to_dict(self) -> dict[str, str]:
        return {
            "name": self.name,
            "description": self.description,
            "driver": self.driver,
            "command_template": self.command_template,
            "expected_signal": self.expected_signal,
        }


@dataclass(frozen=True)
class AppPlaybook:
    """Structured hybrid guidance and verification recipes for one OSWorld app."""

    app_id: str
    display_name: str
    primary_route: RouteTier
    fallback_route: RouteTier
    keywords: tuple[str, ...]
    file_extensions: tuple[str, ...]
    guidance: tuple[str, ...]
    recommended_steps: tuple[str, ...]
    verification_recipes: tuple[VerificationRecipe, ...]

    def _effective_route_and_steps(
        self, effective_route: RouteTier | None = None
    ) -> tuple[RouteTier, RouteTier, tuple[str, ...]]:
        primary = effective_route or self.primary_route
        fallback = self.fallback_route if primary == self.primary_route else self.primary_route
        steps = self.recommended_steps
        if primary == RouteTier.SHELL and "shell.exec" in steps and steps[0] != "shell.exec":
            steps = ("shell.exec", *(s for s in steps if s != "shell.exec"))
        return primary, fallback, steps

    def to_prompt_block(self, effective_route: RouteTier | None = None) -> str:
        """Render a concise prompt snippet suitable for `da session act` context."""
        primary, fallback, steps = self._effective_route_and_steps(effective_route)
        lines = [
            f"[{self.display_name}] route={primary.value} fallback={fallback.value}",
            "Steps: " + ", ".join(steps),
        ]
        for rule in self.guidance:
            lines.append(f"- {rule}")
        for recipe in self.verification_recipes:
            lines.append(f"- Verify ({recipe.name} via {recipe.driver}): {recipe.description}")
        return "\n".join(lines)

    def to_dict(self, effective_route: RouteTier | None = None) -> dict[str, Any]:
        primary, fallback, steps = self._effective_route_and_steps(effective_route)
        return {
            "app_id": self.app_id,
            "display_name": self.display_name,
            "primary_route": primary.value,
            "fallback_route": fallback.value,
            "recommended_steps": list(steps),
            "guidance": list(self.guidance),
            "verification_recipes": [r.to_dict() for r in self.verification_recipes],
        }


@dataclass(frozen=True)
class RoutingDecision:
    """Deterministic routing outcome, matched app playbooks, and recommended `da` flags."""

    primary_route: RouteTier
    fallback_routes: tuple[RouteTier, ...]
    matched_apps: tuple[str, ...]
    playbooks: tuple[AppPlaybook, ...]
    reasons: tuple[str, ...]
    recommended_flags: dict[str, Any] = field(default_factory=dict)
    verification_recipes: tuple[VerificationRecipe, ...] = ()
    constraints: tuple[str, ...] = ()

    def to_evidence(self) -> dict[str, Any]:
        """Serialize routing guidance into compact `da session act` `evidence`."""
        return {
            "routing": {
                "primary_route": self.primary_route.value,
                "fallback_routes": [r.value for r in self.fallback_routes],
                "matched_apps": list(self.matched_apps),
                "reasons": list(self.reasons),
            },
            "playbooks": [pb.to_dict(effective_route=self.primary_route) for pb in self.playbooks],
            "verification_recipes": [r.to_dict() for r in self.verification_recipes],
            "constraints": list(self.constraints),
        }


APP_PLAYBOOKS: dict[str, AppPlaybook] = {
    "libreoffice_calc": AppPlaybook(
        app_id="libreoffice_calc",
        display_name="LibreOffice Calc",
        primary_route=RouteTier.SHELL,
        fallback_route=RouteTier.DESKTOP_SEMANTIC,
        keywords=(
            "libreoffice calc",
            "spreadsheet",
            "workbook",
            "worksheet",
            "pivot table",
            "formula",
            "calc",
            "cell ",
            "column ",
            "row ",
        ),
        file_extensions=(".xlsx", ".ods", ".csv", ".xls"),
        guidance=(
            "Prefer `shell.exec` with Python (`openpyxl` or stdlib `zipfile`+XML) for bulk edits, "
            "formula authoring, and CSV/XLSX transformations when visual chart layout is not required.",
            "When editing in LibreOffice Calc UI, always focus the window, press `Ctrl+S` to save, "
            "and confirm no unsaved-changes dialog blocks disk flush before closing.",
            "Remember LibreOffice caches formula results only after recalculation or UI save; "
            "verify both `<f>` formula XML and saved file mtime/size on disk.",
        ),
        recommended_steps=(
            "shell.exec",
            "desktop.focus_window",
            "desktop.click",
            "desktop.type",
            "desktop.press",
            "desktop.scroll",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="calc_formula_and_save_check",
                description="Verify target .xlsx/.ods exists, is non-empty, and inspect sheet/formula XML.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os, sys, zipfile, xml.etree.ElementTree as ET; "
                    "p=sys.argv[1]; assert os.path.isfile(p) and os.path.getsize(p)>0, 'missing file'; "
                    "z=zipfile.ZipFile(p); names=z.namelist(); "
                    "xml_hits=[n for n in names if n.startswith('xl/worksheets/') or n=='content.xml']; "
                    "formulas=[]; "
                    "[formulas.extend(el.text or '' for el in ET.fromstring(z.read(n)).iter() if el.tag.endswith('}f') or el.tag=='f') for n in xml_hits]; "
                    "print({'path': p, 'size': os.path.getsize(p), 'sheets': xml_hits, 'formula_count': len(formulas), 'sample_formulas': formulas[:8]})\" "
                    "<TARGET_PATH>"
                ),
                expected_signal="exit_code == 0 with non-zero file size and expected sheet/formula entries",
            ),
        ),
    ),
    "libreoffice_writer": AppPlaybook(
        app_id="libreoffice_writer",
        display_name="LibreOffice Writer",
        primary_route=RouteTier.DESKTOP_SEMANTIC,
        fallback_route=RouteTier.SHELL,
        keywords=(
            "libreoffice writer",
            "word document",
            "writer",
            "paragraph",
            "heading",
            "font size",
            "page break",
            "line spacing",
            "export as pdf",
        ),
        file_extensions=(".docx", ".odt", ".rtf"),
        guidance=(
            "For pure text replacement or PDF export without visual layout/styling changes, prefer `shell.exec` "
            "directly (do NOT launch LibreOffice GUI): read all zip entries into memory first or write to a temp "
            "file and `os.replace` (never open the same `.odt`/`.docx` for read and `'w'` simultaneously), keep "
            "`.odt` `mimetype` first with `ZIP_STORED`, update `content.xml` / `word/document.xml`, then run "
            "`libreoffice --headless --convert-to pdf --outdir <dir> <input.odt>`. Note LibreOffice writes "
            "`<dir>/<input_stem>.pdf`, so rename/move it to the exact requested target PDF filename when they differ.",
            "Use `desktop.focus_window` + shortcuts (`Ctrl+A`, `Ctrl+H`, `Ctrl+S`, `Ctrl+Shift+S`) "
            "only for visual styling/formatting tasks (font size, headings, margins, spacing).",
            "Always press `Ctrl+S` (and dismiss format confirmation dialogs if `.docx`) when editing via UI.",
        ),
        recommended_steps=(
            "desktop.focus_window",
            "desktop.click",
            "desktop.type",
            "desktop.press",
            "desktop.scroll",
            "shell.exec",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="writer_document_xml_check",
                description="Inspect .docx `word/document.xml` or .odt `content.xml` (or PDF magic header) on disk.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os, sys, zipfile, xml.etree.ElementTree as ET; "
                    "p=sys.argv[1]; assert os.path.isfile(p) and os.path.getsize(p)>0; "
                    "raw=open(p,'rb').read(5); "
                    "print({'pdf': True, 'size': os.path.getsize(p)}) if raw==b'%PDF-' else "
                    "(lambda z: print({'size': os.path.getsize(p), 'text_preview': ''.join(ET.fromstring(z.read('word/document.xml' if 'word/document.xml' in z.namelist() else 'content.xml')).itertext())[:400]}))(zipfile.ZipFile(p))\" "
                    "<TARGET_PATH>"
                ),
                expected_signal="exit_code == 0 with expected document text or valid %PDF- header",
            ),
        ),
    ),
    "libreoffice_impress": AppPlaybook(
        app_id="libreoffice_impress",
        display_name="LibreOffice Impress",
        primary_route=RouteTier.DESKTOP_SEMANTIC,
        fallback_route=RouteTier.DESKTOP_VISUAL_ZOOM,
        keywords=(
            "libreoffice impress",
            "presentation",
            "slide",
            "slides",
            "impress",
            "master slide",
            "transition",
        ),
        file_extensions=(".pptx", ".odp"),
        guidance=(
            "Use `desktop.focus_window` and keyboard navigation (`PageDown`/`PageUp`, `Ctrl+S`) for slide edits; "
            "use `--roi-zoom` when aligning small slide toolbar icons or text boxes.",
            "Always save with `Ctrl+S` and confirm the persisted `.pptx`/`.odp` contains the updated slides.",
        ),
        recommended_steps=(
            "desktop.focus_window",
            "desktop.click",
            "desktop.drag",
            "desktop.type",
            "desktop.press",
            "shell.exec",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="impress_slides_xml_check",
                description="Verify slide count and slide text inside saved .pptx or .odp archive.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os, sys, zipfile, xml.etree.ElementTree as ET; "
                    "p=sys.argv[1]; z=zipfile.ZipFile(p); "
                    "slides=sorted(n for n in z.namelist() if n.startswith('ppt/slides/slide') and n.endswith('.xml')); "
                    "parts=slides if slides else (['content.xml'] if 'content.xml' in z.namelist() else []); "
                    "preview=' | '.join(''.join(ET.fromstring(z.read(n)).itertext())[:120] for n in parts[:5]); "
                    "print({'path': p, 'size': os.path.getsize(p), 'slide_files': len(slides), 'preview': preview})\" "
                    "<TARGET_PATH>"
                ),
                expected_signal="exit_code == 0 with expected slide count and slide text",
            ),
        ),
    ),
    "gimp": AppPlaybook(
        app_id="gimp",
        display_name="GIMP",
        primary_route=RouteTier.DESKTOP_VISUAL_ZOOM,
        fallback_route=RouteTier.SHELL,
        keywords=(
            "gimp",
            "canvas",
            "layer",
            "brush",
            "crop",
            "alpha channel",
            "transparent background",
            "brightness",
            "contrast",
            "colorize",
            "resize image",
            "rotate image",
            "export image",
        ),
        file_extensions=(".xcf", ".png", ".jpg", ".jpeg", ".webp", ".bmp", ".tiff"),
        guidance=(
            "For AT-SPI-blind canvases and small <20px toolbar icons, use visual action `{\"kind\":\"locate_click\",\"bbox\":[x1,y1,x2,y2],\"zoom\":true,\"target\":\"<icon name>\"}` "
            "(or `x`/`y` + `\"zoom\":true`, plus optional `\"button\":\"right\"|\"double\"`) instead of guessing raw pixel coordinates in `desktop.click { at }`, so CoordMode normalization and two-stage `--roi-zoom` crop refinement engage automatically.",
            "Use `{\"kind\":\"locate_drag\",\"from\":[x1,y1],\"to\":[x2,y2]}` (or `desktop.drag`) for selections, crops, gradients, and brush strokes; prefer shortcuts "
            "(`Shift+C` crop, `Shift+R` rotate, `Ctrl+Shift+E` Export As).",
            "CRITICAL SAVE GUARD: `Ctrl+S` in GIMP saves `.xcf` project files ONLY. Whenever the task requests "
            "`.png`/`.jpg`/`.webp`, you MUST export via `Ctrl+Shift+E` (Export As) or use `shell.exec` (PIL/ImageMagick) "
            "for deterministic pixel operations.",
        ),
        recommended_steps=(
            "locate_click",
            "locate_drag",
            "desktop.focus_window",
            "desktop.drag",
            "desktop.click",
            "desktop.hover",
            "desktop.press",
            "shell.exec",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="gimp_export_magic_and_dims_check",
                description="Verify exported image (or .xcf) exists, is non-empty, and matches format header bytes.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os, struct, sys; p=sys.argv[1]; "
                    "assert os.path.isfile(p) and os.path.getsize(p)>0, 'missing output'; "
                    "h=open(p,'rb').read(32); "
                    "fmt='png' if h.startswith(b'\\x89PNG') else ('jpeg' if h.startswith(b'\\xff\\xd8\\xff') else ('xcf' if h.startswith(b'gimp xcf') else 'other')); "
                    "dims=struct.unpack('>II', h[16:24]) if fmt=='png' else None; "
                    "print({'path': p, 'size': os.path.getsize(p), 'format': fmt, 'png_dims': dims})\" "
                    "<TARGET_PATH>"
                ),
                expected_signal="exit_code == 0 with format matching requested extension (not .xcf when .png/.jpg asked)",
            ),
        ),
    ),
    "vscode": AppPlaybook(
        app_id="vscode",
        display_name="VS Code",
        primary_route=RouteTier.SHELL,
        fallback_route=RouteTier.DESKTOP_SEMANTIC,
        keywords=(
            "vs code",
            "vscode",
            "visual studio code",
            "settings.json",
            "keybindings.json",
            "extension",
            "command palette",
            "workspace",
        ),
        file_extensions=(".json", ".py", ".js", ".ts", ".rs", ".md", ".yaml", ".yml", ".toml"),
        guidance=(
            "Prefer `shell.exec` to edit `~/.config/Code/User/settings.json`, `keybindings.json`, "
            "workspace source files, and install/inspect extensions (`code --list-extensions`, `code --install-extension`).",
            "Fallback to `desktop.focus_window` + `Ctrl+Shift+P` Command Palette only when UI-only state is required.",
        ),
        recommended_steps=(
            "shell.exec",
            "desktop.focus_window",
            "desktop.press",
            "desktop.type",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="vscode_settings_and_extensions_check",
                description="Validate VS Code JSON settings syntax and list installed extensions via shell.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import json, os; "
                    "p=os.path.expanduser('~/.config/Code/User/settings.json'); "
                    "data=json.load(open(p, encoding='utf-8')) if os.path.isfile(p) else {}; "
                    "print({'settings_exists': os.path.isfile(p), 'keys': sorted(data.keys())})\""
                ),
                expected_signal="exit_code == 0 with valid JSON and expected setting keys present",
            ),
        ),
    ),
    "chrome": AppPlaybook(
        app_id="chrome",
        display_name="Google Chrome (CDP 9222)",
        primary_route=RouteTier.BROWSER_CDP,
        fallback_route=RouteTier.DESKTOP_SEMANTIC,
        keywords=(
            "chrome",
            "chromium",
            "browser",
            "webpage",
            "website",
            "bookmark",
            "bookmarks",
            "history",
            "cookie",
            "cookies",
            "tab",
            "tabs",
            "url",
            "download",
            "http://",
            "https://",
        ),
        file_extensions=(".html", ".htm"),
        guidance=(
            "Attach to OSWorld's running Chrome instance on port 9222 using "
            "`browser.open { url: \"about:blank\", connect: \"auto\" }` "
            "instead of clicking Chrome pixels.",
            "Use `browser.*` DOM/a11y locators (`browser.click`, `browser.type`, `browser.read`, `browser.switch_tab`) "
            "for all page interactions, and `shell.exec` to inspect Chrome profile JSON/SQLite artifacts when verifying bookmarks/history/downloads.",
            "Exact argument names: `browser.open` `{ url }` (omitting `connect` reuses the connected Chrome session), "
            "`browser.type` `{ ref, text }` (auto-replaces input text; no `clear` field), "
            "`browser.switch_tab` `{ url_contains | title_contains | index }`, `browser.wait` `{ text | css | url_contains }`.",
        ),
        recommended_steps=(
            "browser.open",
            "browser.click",
            "browser.type",
            "browser.read",
            "browser.switch_tab",
            "browser.scroll",
            "shell.exec",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="chrome_profile_and_sqlite_check",
                description="Inspect Chrome Bookmarks/Preferences JSON and read-only SQLite copy of History/Downloads.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import json, os, shutil, sqlite3, tempfile; "
                    "prof=os.path.expanduser('~/.config/google-chrome/Default'); "
                    "bm=os.path.join(prof, 'Bookmarks'); "
                    "bm_ok=os.path.isfile(bm) and bool(json.load(open(bm, encoding='utf-8'))); "
                    "hist=os.path.join(prof, 'History'); rows=0; "
                    "tmp=tempfile.mkdtemp(); "
                    "(shutil.copy2(hist, os.path.join(tmp,'H')), None) if os.path.isfile(hist) else None; "
                    "rows=sqlite3.connect(os.path.join(tmp,'H')).execute('SELECT count(*) FROM urls').fetchone()[0] if os.path.isfile(os.path.join(tmp,'H')) else 0; "
                    "shutil.rmtree(tmp, ignore_errors=True); "
                    "print({'bookmarks_valid': bm_ok, 'history_url_count': rows})\""
                ),
                expected_signal="exit_code == 0 with valid Bookmarks JSON / expected SQLite rows or browser.read confirmation",
            ),
        ),
    ),
    "thunderbird": AppPlaybook(
        app_id="thunderbird",
        display_name="Mozilla Thunderbird",
        primary_route=RouteTier.DESKTOP_SEMANTIC,
        fallback_route=RouteTier.SHELL,
        keywords=(
            "thunderbird",
            "email",
            "e-mail",
            "inbox",
            "email draft",
            "draft reply",
            "draft message",
            "save a draft",
            "drafts",
            "attachment",
            "mail filter",
            "signature",
            "mail folder",
            "mbox",
        ),
        file_extensions=(".eml", ".mbox"),
        guidance=(
            "Use `desktop.focus_window` + shortcuts (`Ctrl+N` compose, `Ctrl+S` save draft, `Ctrl+Enter` send) "
            "for live mail flows, and `shell.exec` to inspect `~/.thunderbird/*.default*` (`prefs.js`, `msgFilterRules.dat`, mbox files).",
            "Verify email drafts/filters/saved attachments directly on disk in the Thunderbird profile or target directory.",
        ),
        recommended_steps=(
            "desktop.focus_window",
            "desktop.click",
            "desktop.type",
            "desktop.press",
            "shell.exec",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="thunderbird_profile_and_mbox_check",
                description="Inspect Thunderbird profile config (`prefs.js`, `msgFilterRules.dat`) and mbox directories.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import glob, os; "
                    "profs=glob.glob(os.path.expanduser('~/.thunderbird/*.default*')); "
                    "info=[{'profile': p, 'has_prefs': os.path.isfile(os.path.join(p,'prefs.js')), "
                    "'filters': glob.glob(os.path.join(p,'**','msgFilterRules.dat'), recursive=True)} for p in profs]; "
                    "print({'profiles': info})\""
                ),
                expected_signal="exit_code == 0 with expected profile prefs, filter rules, or mbox entry",
            ),
        ),
    ),
    "ubuntu_files": AppPlaybook(
        app_id="ubuntu_files",
        display_name="Ubuntu Files & OS Shell",
        primary_route=RouteTier.SHELL,
        fallback_route=RouteTier.DESKTOP_SEMANTIC,
        keywords=(
            "file manager",
            "nautilus",
            "rename",
            "move file",
            "copy file",
            "delete file",
            "permission",
            "chmod",
            "symlink",
            "archive",
            "unzip",
            "extract",
            "tar",
            "directory",
            "folder",
            "terminal",
            "bash",
            "cron",
            "environment variable",
            "bashrc",
        ),
        file_extensions=(".sh", ".zip", ".tar", ".gz", ".tgz", ".txt", ".log", ".conf", ".ini"),
        guidance=(
            "Execute file moves, renames, permissions, archive creation/extraction, and config edits directly via `shell.exec` "
            "for 100% deterministic accuracy and minimal step count.",
            "Only use `desktop.*` on Nautilus/Files when testing desktop UI bookmarks or drag-and-drop behavior.",
        ),
        recommended_steps=(
            "shell.exec",
            "cli.run",
            "desktop.list_windows",
            "desktop.focus_window",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="ubuntu_file_path_and_mode_check",
                description="Verify target path exists with expected type, byte size, and POSIX permissions.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os, stat, sys; p=os.path.expanduser(sys.argv[1]); "
                    "st=os.lstat(p); "
                    "print({'path': p, 'is_file': stat.S_ISREG(st.st_mode), 'is_dir': stat.S_ISDIR(st.st_mode), "
                    "'is_link': stat.S_ISLNK(st.st_mode), 'mode_oct': oct(stat.S_IMODE(st.st_mode)), 'size': st.st_size})\" "
                    "<TARGET_PATH>"
                ),
                expected_signal="exit_code == 0 with expected path existence, mode, and size",
            ),
        ),
    ),
    "vlc": AppPlaybook(
        app_id="vlc",
        display_name="VLC Media Player",
        primary_route=RouteTier.SHELL,
        fallback_route=RouteTier.DESKTOP_VISUAL_ZOOM,
        keywords=(
            "vlc",
            "vlcrc",
            "media player",
            "video player",
            "playback",
            "subtitle",
            "audio track",
            "playlist",
        ),
        file_extensions=(".mp4", ".mkv", ".avi", ".mp3", ".wav", ".m3u", ".xspf", ".srt"),
        guidance=(
            "Prefer `shell.exec` to edit `~/.config/vlc/vlcrc`, create/inspect playlists (`.m3u`/`.xspf`), "
            "or perform deterministic media conversion/trimming (`ffmpeg`/`cvlc`).",
            "When VLC is running and preferences must persist, update `~/.config/vlc/vlcrc` cleanly (or save via Tools -> Preferences -> Save) "
            "and verify the persisted key/value in `~/.config/vlc/vlcrc`.",
            "Use `locate_click` / `locate_drag` with `--roi-zoom` for small VLC timeline sliders or toolbar buttons.",
        ),
        recommended_steps=(
            "shell.exec",
            "locate_click",
            "locate_drag",
            "desktop.focus_window",
            "desktop.press",
        ),
        verification_recipes=(
            VerificationRecipe(
                name="vlc_config_check",
                description="Inspect ~/.config/vlc/vlcrc non-comment settings safely on disk.",
                driver="shell.exec",
                command_template=(
                    "python3 -c \"import os; p=os.path.expanduser('~/.config/vlc/vlcrc'); "
                    "lines=[ln.strip() for ln in open(p, encoding='utf-8', errors='replace') if ln.strip() and not ln.lstrip().startswith('#')] if os.path.isfile(p) else []; "
                    "print({'vlcrc_exists': os.path.isfile(p), 'active_entries': len(lines), 'sample': lines[:10]})\""
                ),
                expected_signal="exit_code == 0 with expected active vlcrc settings present",
            ),
        ),
    ),
}

_SHELL_STRONG_CUES = (
    "bash",
    "terminal",
    "command line",
    "shell",
    "script",
    "python",
    "chmod",
    "chown",
    "symlink",
    "symbolic link",
    "batch",
    "convert ",
    "rename all",
    "bulk ",
    "archive",
    "compress",
    "extract ",
    "unzip",
    "tar ",
    "settings.json",
    "keybindings.json",
    ".bashrc",
    "crontab",
    "cron ",
    "regex",
    "sed ",
    "awk ",
    "grep ",
    "git ",
    "environment variable",
)

_BROWSER_STRONG_CUES = (
    "http://",
    "https://",
    "chrome",
    "chromium",
    "browser",
    "webpage",
    "website",
    "web page",
    "bookmark",
    "bookmarks",
    "search engine",
    "incognito",
    "dev tools",
    "cookie",
    "tab ",
    "tabs",
    "amazon",
    "github.com",
    "wikipedia",
    "youtube",
    "shopping",
    "gitlab",
    "owncloud",
)

_VISUAL_ZOOM_STRONG_CUES = (
    "gimp",
    "canvas",
    "brush",
    "crop ",
    "draw ",
    "color picker",
    "eyedropper",
    "pixel",
    "small icon",
    "tiny icon",
    "toolbar icon",
    "colorize",
    "transparent background",
    "alpha channel",
    "layer mask",
    "vlc",
    "slider",
)

_DESKTOP_UI_STRONG_CUES = (
    "chart",
    "pie chart",
    "bar chart",
    "line chart",
    "highlight",
    "font color",
    "bold",
    "italic",
    "header",
    "footer",
    "slide",
    "transition",
    "animation",
    "thunderbird",
    "dialog",
    "menu bar",
    "libreoffice writer",
    "libreoffice impress",
    "theme",
    "wallpaper",
)

_WRITER_VISUAL_STYLE_CUES = (
    "font size",
    "font color",
    "font family",
    "bold",
    "italic",
    "underline",
    "heading",
    "line spacing",
    "page break",
    "margin",
    "header",
    "footer",
    "highlight",
    "indent",
    "alignment",
    "table of contents",
    "columns",
    "watermark",
    "track changes",
    "mail merge",
    "style ",
)

_PATH_RE = re.compile(
    r"(?:(?<=^)|(?<=[\s(\[\"'`]))((?:~|/(?:home|tmp|etc|var|opt|usr|mnt|media|root))/[A-Za-z0-9._/@+\-]+)"
)
_FILENAME_RE = re.compile(
    r"\b([A-Za-z0-9][A-Za-z0-9._\-]{0,80}\.(?:xlsx|ods|csv|docx|odt|pptx|odp|pdf|png|jpg|jpeg|webp|xcf|json|yaml|yml|toml|txt|md|py|sh|zip|tar\.gz|tgz|eml|conf|ini))\b",
    re.IGNORECASE,
)
_FORMAT_RE = re.compile(
    r"\b(?:save|export|convert|output|format)\b(?:[^,;\n.]|\.(?=\w)){0,80}?\b(?:as|to|into|in)\s+(?:a\s+|an\s+)?(PNG|JPEG|JPG|PDF|CSV|XLSX|ODS|DOCX|ODT|PPTX|ODP|JSON|YAML|XML|UTF-8|XCF|WEBP|ZIP|TAR\.GZ)\b",
    re.IGNORECASE,
)
_QUOTED_RE = re.compile(r"[\"']([^\"'\n]{2,64})[\"']|`([^`\n]{2,64})`")
_GUARD_RE = re.compile(
    r"\b((?:do not|don't|never)\s+(?:modify|delete|remove|overwrite|change)\s+(?:[^,;\n.]|\.(?=\w)){2,64}|keep\s+(?:the\s+)?original(?:[^,;\n.]|\.(?=\w)){0,40}|overwrite\s+(?:[^,;\n.]|\.(?=\w)){2,40})",
    re.IGNORECASE,
)

_SNAPSHOT_TO_APP: dict[str, str] = {
    "libreoffice_calc": "libreoffice_calc",
    "calc": "libreoffice_calc",
    "libreoffice_writer": "libreoffice_writer",
    "writer": "libreoffice_writer",
    "libreoffice_impress": "libreoffice_impress",
    "impress": "libreoffice_impress",
    "gimp": "gimp",
    "vs_code": "vscode",
    "vscode": "vscode",
    "code": "vscode",
    "chrome": "chrome",
    "chromium": "chrome",
    "thunderbird": "thunderbird",
    "os": "ubuntu_files",
    "ubuntu": "ubuntu_files",
    "files": "ubuntu_files",
    "nautilus": "ubuntu_files",
    "vlc": "vlc",
}


def get_playbook(app_id: str) -> AppPlaybook | None:
    """Look up an OSWorld app playbook by canonical `app_id`."""
    return APP_PLAYBOOKS.get(app_id)


def _match_apps(
    instruction: str,
    task_config: Mapping[str, Any] | None = None,
) -> list[str]:
    """Identify relevant OSWorld app playbooks in deterministic priority order."""
    lowered = instruction.lower()
    matched: list[str] = []

    def add(app_id: str) -> None:
        if app_id in APP_PLAYBOOKS and app_id not in matched:
            matched.append(app_id)

    if task_config:
        for key in ("snapshot", "domain"):
            val = task_config.get(key)
            if isinstance(val, str):
                mapped = _SNAPSHOT_TO_APP.get(val.strip().lower())
                if mapped:
                    add(mapped)
        related = task_config.get("related_apps")
        if isinstance(related, Sequence) and not isinstance(related, (str, bytes)):
            for item in related:
                if isinstance(item, str):
                    mapped = _SNAPSHOT_TO_APP.get(item.strip().lower())
                    if mapped:
                        add(mapped)

    for app_id, playbook in APP_PLAYBOOKS.items():
        if any(ext in lowered for ext in playbook.file_extensions):
            add(app_id)
        if any(kw in lowered for kw in playbook.keywords):
            add(app_id)

    return matched


def _count_atspi_nodes(obs: Mapping[str, Any] | None) -> int | None:
    """Estimate accessible node count from an OSWorld observation, if provided."""
    if not obs:
        return None
    explicit = obs.get("atspi_node_count")
    if isinstance(explicit, int):
        return explicit
    tree = obs.get("accessibility_tree")
    if isinstance(tree, str):
        stripped = tree.strip()
        if not stripped:
            return 0
        # OSWorld Linux AT-SPI trees are typically XML (`<desktop-frame ...>`) or line-based.
        tag_count = stripped.count("<")
        if tag_count > 0:
            # Exclude closing tags and XML declaration.
            open_tags = len(re.findall(r"<[A-Za-z][^/>]*", stripped))
            return open_tags
        return len([ln for ln in stripped.splitlines() if ln.strip()])
    if isinstance(tree, Sequence) and not isinstance(tree, (bytes, bytearray)):
        return len(tree)
    return None


def extract_constraints(
    instruction: str,
    task_config: Mapping[str, Any] | None = None,
    *,
    max_constraints: int = MAX_EXTRACTED_CONSTRAINTS,
) -> list[str]:
    """Extract hard output constraints from an OSWorld instruction for `--constraint`.

    Captures explicit file paths, filenames, target output formats, quoted target
    strings, and preservation/overwrite guards while keeping the list bounded and
    deterministic.
    """
    constraints: list[str] = []
    seen: set[str] = set()

    def push(text: str) -> None:
        cleaned = " ".join(text.strip().split())
        if not cleaned:
            return
        key = cleaned.lower()
        if key in seen:
            return
        seen.add(key)
        constraints.append(cleaned)

    for match in _PATH_RE.finditer(instruction):
        path = match.group(1).rstrip(".,;:)")
        push(f"Target path: {path}")

    for match in _FILENAME_RE.finditer(instruction):
        filename = match.group(1)
        if not any(filename.lower() in existing.lower() for existing in constraints):
            push(f"Target filename: {filename}")

    for match in _FORMAT_RE.finditer(instruction):
        fmt = match.group(1).upper()
        push(f"Required output format: {fmt}")

    for match in _GUARD_RE.finditer(instruction):
        push(f"Safety guard: {match.group(1).strip()}")

    for match in _QUOTED_RE.finditer(instruction):
        quoted = (match.group(1) or match.group(2) or "").strip()
        if len(quoted) >= 2 and not any(quoted.lower() in existing.lower() for existing in constraints):
            push(f"Exact string: {quoted}")

    if task_config:
        extra = task_config.get("constraints")
        if isinstance(extra, Sequence) and not isinstance(extra, (str, bytes)):
            for item in extra:
                if isinstance(item, str):
                    push(item)

    return constraints[:max_constraints]


def route_task(
    instruction: str,
    task_config: Mapping[str, Any] | None = None,
    obs: Mapping[str, Any] | None = None,
) -> RoutingDecision:
    """Classify an OSWorld task into deterministic hybrid execution routes and `da` flags."""
    lowered = instruction.lower()
    matched_apps = _match_apps(instruction, task_config)
    playbooks = tuple(APP_PLAYBOOKS[app_id] for app_id in matched_apps)
    reasons: list[str] = []

    scores: dict[RouteTier, int] = {
        RouteTier.SHELL: 0,
        RouteTier.BROWSER_CDP: 0,
        RouteTier.DESKTOP_SEMANTIC: 0,
        RouteTier.DESKTOP_VISUAL_ZOOM: 0,
    }

    for pb in playbooks:
        scores[pb.primary_route] += 3
        scores[pb.fallback_route] += 1
        reasons.append(f"matched app playbook `{pb.app_id}` (primary={pb.primary_route.value})")

    shell_hits = [cue for cue in _SHELL_STRONG_CUES if cue in lowered]
    if shell_hits:
        scores[RouteTier.SHELL] += 2 + min(len(shell_hits), 3)
        reasons.append(f"shell cues detected: {', '.join(shell_hits[:3])}")

    browser_hits = [cue for cue in _BROWSER_STRONG_CUES if cue in lowered]
    if browser_hits:
        scores[RouteTier.BROWSER_CDP] += 2 + min(len(browser_hits), 3)
        reasons.append(f"browser/web cues detected: {', '.join(browser_hits[:3])}")

    visual_hits = [cue for cue in _VISUAL_ZOOM_STRONG_CUES if cue in lowered]
    if visual_hits:
        scores[RouteTier.DESKTOP_VISUAL_ZOOM] += 3 + min(len(visual_hits), 3)
        reasons.append(f"visual/canvas cues detected: {', '.join(visual_hits[:3])}")

    desktop_ui_hits = [cue for cue in _DESKTOP_UI_STRONG_CUES if cue in lowered]
    if desktop_ui_hits:
        scores[RouteTier.DESKTOP_SEMANTIC] += 2 + min(len(desktop_ui_hits), 3)
        reasons.append(f"desktop UI cues detected: {', '.join(desktop_ui_hits[:3])}")

    # Non-visual LibreOffice Writer edits (text replacement / headless PDF export
    # without styling or layout cues) run faster and more reliably via shell.
    if (
        "libreoffice_writer" in matched_apps
        and not any(cue in lowered for cue in _WRITER_VISUAL_STYLE_CUES)
        and not visual_hits
        and not any(app in matched_apps for app in ("gimp", "libreoffice_impress", "thunderbird", "chrome"))
    ):
        scores[RouteTier.SHELL] += 6
        reasons.append(
            "libreoffice_writer task has no visual styling cues; routing text/PDF workflow to deterministic shell"
        )

    # Observation-driven signals (small icons < 20px, AT-SPI blindness, Chrome CDP readiness).
    small_target_px = obs.get("small_target_px") if obs else None
    if isinstance(small_target_px, (int, float)) and 0 < small_target_px < SMALL_TARGET_THRESHOLD_PX:
        scores[RouteTier.DESKTOP_VISUAL_ZOOM] += 5
        reasons.append(f"small target size ({small_target_px}px < {SMALL_TARGET_THRESHOLD_PX}px) requires ROI zoom")

    atspi_nodes = _count_atspi_nodes(obs)
    if atspi_nodes is not None and atspi_nodes < SPARSE_ATSPI_NODE_THRESHOLD:
        if scores[RouteTier.DESKTOP_SEMANTIC] > 0 or scores[RouteTier.DESKTOP_VISUAL_ZOOM] > 0:
            scores[RouteTier.DESKTOP_VISUAL_ZOOM] += 3
            reasons.append(f"AT-SPI tree sparse ({atspi_nodes} nodes); escalating to visual zoom")

    if obs and obs.get("chrome_cdp_available") is True and scores[RouteTier.BROWSER_CDP] > 0:
        scores[RouteTier.BROWSER_CDP] += 2
        reasons.append("Chrome CDP port 9222 reported available")

    # Deterministic tie-breaking preference: Shell -> Browser CDP -> Desktop Semantic -> Visual Zoom.
    tier_priority = (
        RouteTier.SHELL,
        RouteTier.BROWSER_CDP,
        RouteTier.DESKTOP_SEMANTIC,
        RouteTier.DESKTOP_VISUAL_ZOOM,
    )

    if all(score == 0 for score in scores.values()):
        primary = RouteTier.DESKTOP_SEMANTIC
        fallbacks = (RouteTier.SHELL, RouteTier.DESKTOP_VISUAL_ZOOM, RouteTier.BROWSER_CDP)
        reasons.append("no specialized cue matched; defaulting to hybrid desktop_semantic with shell fallback")
    else:
        ordered = sorted(
            tier_priority,
            key=lambda tier: (-scores[tier], tier_priority.index(tier)),
        )
        primary = ordered[0]
        fallbacks = tuple(ordered[1:])

    recipes: list[VerificationRecipe] = []
    seen_recipes: set[str] = set()
    for pb in playbooks:
        for recipe in pb.verification_recipes:
            if recipe.name not in seen_recipes:
                seen_recipes.add(recipe.name)
                recipes.append(recipe)
    if not recipes:
        default_recipe = APP_PLAYBOOKS["ubuntu_files"].verification_recipes[0]
        recipes.append(default_recipe)

    constraints = tuple(extract_constraints(instruction, task_config))
    need_roi_zoom = (
        primary == RouteTier.DESKTOP_VISUAL_ZOOM
        or scores[RouteTier.DESKTOP_VISUAL_ZOOM] >= 3
        or (isinstance(small_target_px, (int, float)) and 0 < small_target_px < SMALL_TARGET_THRESHOLD_PX)
    )
    need_chrome_cdp = primary == RouteTier.BROWSER_CDP or "chrome" in matched_apps
    recommended_flags: dict[str, Any] = {
        "hybrid": True,
        "verify_before_done": True,
        "allow_unmasked": True,
        "roi_zoom": need_roi_zoom,
        "screenshot": (
            primary != RouteTier.SHELL
            or need_roi_zoom
            or any(
                pb.primary_route != RouteTier.SHELL
                for pb in playbooks
                if pb.app_id != "libreoffice_writer"
            )
        ),
        "attach_desktop_screen": True,
        "attach_chrome_cdp": need_chrome_cdp,
        "chrome_cdp_connect": "auto",
    }

    return RoutingDecision(
        primary_route=primary,
        fallback_routes=fallbacks,
        matched_apps=tuple(matched_apps),
        playbooks=playbooks,
        reasons=tuple(reasons),
        recommended_flags=recommended_flags,
        verification_recipes=tuple(recipes),
        constraints=constraints,
    )
