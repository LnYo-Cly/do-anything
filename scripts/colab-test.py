#!/usr/bin/env python3
"""Offload heavy, full-matrix, Linux-native, and browser tests to Google Colab.

Uses only the Python 3 standard library and drives the local `colab` CLI
(`google-colab-cli`). Provisions a fresh Colab VM (CPU by default, optional GPU),
uploads a clean repository archive, installs required Ubuntu/Rust tooling,
streams test output live, and unconditionally terminates the VM on exit unless
`--keep` is explicitly supplied.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Sequence

DEFAULT_SESSION_PREFIX = "da-colab"
DEFAULT_TIMEOUT_S = 600
RESULT_MARKER_PREFIX = "COLAB_RESULT_JSON="
EXCLUDED_TOP_DIRS = {
    ".git",
    ".da",
    ".harness",
    ".worktrees",
    "harness",
    "target",
    "tmp",
    "__pycache__",
}


def detect_windows_proxy() -> str | None:
    """Return `http://<host:port>` from Windows Internet Settings when enabled."""
    if platform.system() != "Windows":
        return None
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ) as key:
            enabled, _ = winreg.QueryValueEx(key, "ProxyEnable")
            if not enabled:
                return None
            server, _ = winreg.QueryValueEx(key, "ProxyServer")
            server = str(server).strip()
            if not server:
                return None
            if "=" in server:
                # Handle per-protocol proxy strings like "http=127.0.0.1:8080;https=127.0.0.1:8080"
                parts = dict(
                    item.split("=", 1) for item in server.split(";") if "=" in item
                )
                server = parts.get("https") or parts.get("http") or ""
            if not server:
                return None
            if "://" not in server:
                return f"http://{server}"
            return server
    except OSError:
        return None


def build_colab_env(base_env: dict[str, str] | None = None, proxy: str | None = None) -> dict[str, str]:
    """Build subprocess env for `colab` CLI, inheriting or auto-detecting proxy."""
    env = dict(os.environ if base_env is None else base_env)
    resolved_proxy = proxy
    if not resolved_proxy and not env.get("HTTPS_PROXY") and not env.get("https_proxy"):
        resolved_proxy = detect_windows_proxy()
    if resolved_proxy:
        env.setdefault("HTTP_PROXY", resolved_proxy)
        env.setdefault("HTTPS_PROXY", resolved_proxy)
    return env


def preset_commands(preset: str, custom_cmd: str | None = None, with_browser: bool = False) -> tuple[list[str], list[tuple[str, str]]]:
    """Return `(apt_packages, [(label, bash_command), ...])` for a test preset."""
    base_apt = ["build-essential", "pkg-config"]
    linux_desktop_apt = [
        "xvfb",
        "at-spi2-core",
        "dbus-x11",
        "xclip",
        "python3-gi",
        "gir1.2-gtk-3.0",
    ]

    if preset == "linux-desktop":
        return (
            base_apt + linux_desktop_apt,
            [
                ("fmt", "cargo fmt --check"),
                ("clippy-desktop-shell", "cargo clippy --all-targets --features desktop,shell -- -D warnings"),
                ("clippy-no-default-desktop", "cargo clippy --all-targets --no-default-features --features desktop -- -D warnings"),
                ("clippy-no-default-shell", "cargo clippy --all-targets --no-default-features --features shell -- -D warnings"),
                ("test-lib-desktop-shell", "cargo test --features desktop,shell --lib"),
                (
                    "test-linux-desktop-and-drivers",
                    "xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- "
                    "cargo test --features desktop,shell "
                    "--test architecture --test schema --test desktop --test it_drivers "
                    "-- --test-threads=1",
                ),
                (
                    "test-sessions-hybrid-and-mcp",
                    "cargo test --features desktop,shell --test it_sessions -- session_hybrid:: mcp:: --test-threads=1",
                ),
                ("test-python-osworld", "python3 -m unittest discover -s benchmarks/osworld/tests -v"),
            ],
        )

    if preset == "browser":
        return (
            base_apt + ["ca-certificates", "fonts-liberation", "libnss3", "libgbm1", "libasound2t64"],
            [
                (
                    "ensure-chrome",
                    "if ! command -v google-chrome >/dev/null 2>&1 && ! command -v chromium >/dev/null 2>&1 && ! command -v chromium-browser >/dev/null 2>&1; then "
                    "wget -q -O /tmp/chrome.deb https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb && "
                    "apt-get install -y -qq /tmp/chrome.deb && rm -f /tmp/chrome.deb; fi && "
                    "(google-chrome --version || chromium --version || chromium-browser --version)",
                ),
                (
                    "test-browser",
                    "DA_TEST_BROWSER=1 RUST_TEST_THREADS=2 "
                    "DA_BROWSER_NAVIGATION_TIMEOUT_MS=90000 DA_BROWSER_LAUNCH_TIMEOUT_MS=90000 "
                    "cargo test --test browser",
                ),
                (
                    "test-browser-sessions",
                    "DA_TEST_BROWSER=1 RUST_TEST_THREADS=2 "
                    "DA_BROWSER_NAVIGATION_TIMEOUT_MS=90000 DA_BROWSER_LAUNCH_TIMEOUT_MS=90000 "
                    "cargo test --test it_sessions",
                ),
            ],
        )

    if preset == "full-matrix":
        steps = [
            ("fmt", "cargo fmt --check"),
            ("clippy-default", "cargo clippy --all-targets -- -D warnings"),
            ("clippy-no-default", "cargo clippy --all-targets --no-default-features -- -D warnings"),
            ("clippy-all-opt-in", "cargo clippy --all-targets --features desktop,shell,mysql,redis,android -- -D warnings"),
            ("test-no-default", "cargo test --no-default-features --lib --test architecture --test schema"),
            ("test-lib-all", "cargo test --features desktop,shell --lib"),
            ("test-core", "cargo test --test architecture --test schema --test it_core"),
            (
                "test-drivers-linux",
                "xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- "
                "cargo test --features desktop,shell --test desktop --test it_drivers -- --test-threads=1",
            ),
            ("test-sessions", "RUST_TEST_THREADS=2 cargo test --features desktop,shell --test it_sessions"),
            ("test-doctests", "cargo test --doc"),
            ("test-python-osworld", "python3 -m unittest discover -s benchmarks/osworld/tests -v"),
            ("test-python-colab-script", "python3 -m unittest scripts/test_colab_test.py -v"),
            ("test-python-release-scripts", "python3 -m unittest discover -s scripts/release -p 'test_*.py' -v"),
        ]
        apt = base_apt + linux_desktop_apt
        if with_browser:
            browser_apt, browser_steps = preset_commands("browser")
            apt = sorted(set(apt + browser_apt))
            steps.extend(browser_steps)
        return apt, steps

    if preset == "osworld":
        return (
            base_apt + linux_desktop_apt,
            [
                ("test-python-osworld", "python3 -m unittest discover -s benchmarks/osworld/tests -v"),
                ("build-da-linux", "cargo build --features desktop,shell --bin da"),
                (
                    "live-linux-mcp-smoke",
                    "xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- python3 -c \""
                    "import json, os, sys, tempfile; from pathlib import Path; "
                    "sys.path.insert(0, str(Path.cwd())); "
                    "from benchmarks.osworld.transport import DaMcpClient; "
                    "da_bin = str(Path.cwd() / 'target/debug/da'); "
                    "td = tempfile.mkdtemp(); "
                    "c = DaMcpClient.from_subprocess(da_bin, sessions_dir=td, model_hook=sys.executable, default_timeout_s=30.0); "
                    "init = c.initialize(); tools = c.list_tools(); sid = c.session_start(); "
                    "c.step(sid, 'shell.exec', {'command': 'cd /tmp && export DA_SMOKE=ok'}); "
                    "sh2 = c.step(sid, 'shell.exec', {'command': 'pwd && printenv DA_SMOKE'}); "
                    "att = c.step(sid, 'desktop.attach', {'screen': True, 'mask_inputs': False}); "
                    "shot_path = os.path.join(td, 'screen.png'); "
                    "c.step(sid, 'desktop.screenshot', {'path': shot_path, 'mask_inputs': False}); "
                    "c.step(sid, 'desktop.set_clipboard', {'text': 'colab-smoke'}); "
                    "cb = c.step(sid, 'desktop.read_clipboard', {}); "
                    "st = c.call_tool('session_stop', {'session_id': sid}); c.close(); "
                    "sh_out = (sh2.payload.get('step', {}).get('result') or sh2.payload.get('result') or {}).get('stdout', '').strip(); "
                    "cb_txt = (cb.payload.get('step', {}).get('result') or cb.payload.get('result') or {}).get('text', ''); "
                    "summary = {'tools': len(tools), 'shell_out': sh_out, 'png_bytes': os.path.getsize(shot_path), 'clipboard': cb_txt, 'stopped': st.payload.get('ok')}; "
                    "print('LIVE_LINUX_E2E=' + json.dumps(summary)); "
                    "assert '/tmp' in sh_out and 'ok' in sh_out, summary; "
                    "assert summary['png_bytes'] > 100 and cb_txt == 'colab-smoke' and summary['stopped'] is True, summary\"",
                ),
            ],
        )

    if preset == "custom":
        if not custom_cmd or not custom_cmd.strip():
            raise ValueError("`--preset custom` requires a non-empty `--cmd`")
        return base_apt + linux_desktop_apt, [("custom", custom_cmd.strip())]

    raise ValueError(f"unsupported preset `{preset}`")


def generate_remote_script(
    apt_packages: Sequence[str],
    steps: Sequence[tuple[str, str]],
    *,
    archive_remote_path: str = "/content/da-repo.tar.gz",
    work_dir: str = "/content/do-anything",
) -> str:
    """Generate a self-contained Python script executed on the Colab VM."""
    apt_literal = json.dumps(" ".join(apt_packages))
    steps_literal = json.dumps(list(steps), indent=2)
    return f"""import json
import os
import subprocess
import sys
import time
from pathlib import Path

WORK_DIR = Path({work_dir!r})
TAR_PATH = Path({archive_remote_path!r})
APT_PACKAGES = {apt_literal}
STEPS = {steps_literal}


def run_cmd(label: str, cmd: str, cwd: Path | None = None, env: dict | None = None) -> dict:
    print(f"\\n==================== [{{label}}] ====================", flush=True)
    print(f"$ {{cmd}}", flush=True)
    t0 = time.time()
    proc = subprocess.Popen(
        ["bash", "-lc", cmd],
        cwd=str(cwd) if cwd else None,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        bufsize=1,
    )
    assert proc.stdout is not None
    for line in proc.stdout:
        print(line, end="", flush=True)
    rc = proc.wait()
    dt = round(time.time() - t0, 2)
    print(f"[{{label}}] exit={{rc}} elapsed={{dt}}s", flush=True)
    return {{"label": label, "exit_code": rc, "elapsed_s": dt}}


def main() -> int:
    if WORK_DIR.exists():
        run_cmd("clean-workdir", f"rm -rf {{WORK_DIR}}")
    WORK_DIR.mkdir(parents=True, exist_ok=True)
    unpack = run_cmd("unpack-source", f"tar -xzf {{TAR_PATH}} -C {{WORK_DIR}}")
    if unpack["exit_code"] != 0:
        return unpack["exit_code"]

    if APT_PACKAGES:
        apt = run_cmd(
            "apt-install-deps",
            "export DEBIAN_FRONTEND=noninteractive && apt-get update -qq && "
            f"apt-get install -y -qq --no-install-recommends {{APT_PACKAGES}}",
        )
        if apt["exit_code"] != 0:
            return apt["exit_code"]

    rust = run_cmd(
        "install-rust",
        "if ! command -v cargo >/dev/null 2>&1; then "
        "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | "
        "sh -s -- -y --default-toolchain stable --component clippy,rustfmt; "
        "fi && source $HOME/.cargo/env && rustc -vV && cargo --version",
    )
    if rust["exit_code"] != 0:
        return rust["exit_code"]

    env = os.environ.copy()
    env["PATH"] = f"{{os.path.expanduser('~')}}/.cargo/bin:{{env.get('PATH', '')}}"
    env["CARGO_PROFILE_DEV_DEBUG"] = "0"
    env["CARGO_INCREMENTAL"] = "0"
    env["RUST_BACKTRACE"] = "1"

    results = []
    failures = []
    for label, cmd in STEPS:
        rec = run_cmd(label, cmd, cwd=WORK_DIR, env=env)
        results.append(rec)
        if rec["exit_code"] != 0:
            failures.append(rec)
            if label.startswith("clippy-") or label == "fmt":
                break

    exit_code = 1 if failures else 0
    print("\\n==================== COLAB SUMMARY ====================", flush=True)
    print(json.dumps({{"results": results, "failed_count": len(failures)}}, indent=2), flush=True)
    print(f"{RESULT_MARKER_PREFIX}{{json.dumps({{'exit_code': exit_code, 'failed_count': len(failures)}})}}", flush=True)
    if exit_code != 0:
        raise RuntimeError(f"colab suite failed ({{len(failures)}} failing step(s))")
    return 0


if __name__ == "__main__":
    main()
"""


def pack_repository(repo_root: Path, archive_path: Path, *, include_dirty: bool = False) -> Path:
    """Create a clean tar.gz archive of the repository without build artifacts or secrets."""
    if not include_dirty:
        proc = subprocess.run(
            ["git", "archive", "--format=tar.gz", "-o", str(archive_path), "HEAD"],
            cwd=str(repo_root),
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"git archive failed: {proc.stderr.strip()}")
        return archive_path

    # Dirty mode: include tracked + non-ignored untracked files, excluding heavy/private dirs.
    proc = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
        cwd=str(repo_root),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {proc.stderr.decode('utf-8', 'replace')}")

    with tarfile.open(archive_path, "w:gz") as tar:
        for raw_rel in proc.stdout.split(b"\0"):
            if not raw_rel:
                continue
            rel = raw_rel.decode("utf-8")
            parts = Path(rel).parts
            if not parts or parts[0] in EXCLUDED_TOP_DIRS:
                continue
            full = repo_root / rel
            if full.is_file():
                tar.add(full, arcname=rel)
    return archive_path


def parse_colab_result_exit_code(output_lines: Sequence[str]) -> int | None:
    """Extract the remote suite exit code from `COLAB_RESULT_JSON=...` lines."""
    parsed_code: int | None = None
    for raw in output_lines:
        line = raw.strip()
        if not line.startswith(RESULT_MARKER_PREFIX):
            continue
        payload_str = line[len(RESULT_MARKER_PREFIX) :].strip()
        try:
            payload = json.loads(payload_str)
        except json.JSONDecodeError:
            continue
        if isinstance(payload, dict) and isinstance(payload.get("exit_code"), int):
            parsed_code = int(payload["exit_code"])
    return parsed_code


def run_colab_cli(
    args: Sequence[str],
    env: dict[str, str],
    *,
    stream: bool = False,
    expect_result_marker: bool = False,
    timeout_s: int | None = 120,
) -> int:
    """Invoke the `colab` CLI, streaming output when requested."""
    cmd = ["colab", *args]
    if stream:
        proc = subprocess.Popen(
            cmd,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            bufsize=1,
            errors="replace",
        )
        assert proc.stdout is not None
        captured: list[str] = []
        for line in proc.stdout:
            print(line, end="", flush=True)
            if RESULT_MARKER_PREFIX in line:
                captured.append(line)
        rc = proc.wait()
        if expect_result_marker:
            remote_rc = parse_colab_result_exit_code(captured)
            if remote_rc is None:
                return rc if rc != 0 else 1
            if remote_rc != 0:
                return remote_rc
        return rc
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        print(f"[colab-test] `colab {' '.join(args)}` timed out after {timeout_s}s", file=sys.stderr, flush=True)
        return 124
    if proc.stdout:
        print(proc.stdout, end="", flush=True)
    return proc.returncode


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Offload do-anything heavy/Linux/browser/OSWorld tests to Google Colab.",
    )
    parser.add_argument(
        "--preset",
        choices=["linux-desktop", "browser", "full-matrix", "osworld", "custom"],
        default="linux-desktop",
        help="Verification preset to run on Colab Ubuntu VM (default: linux-desktop).",
    )
    parser.add_argument("--cmd", help="Bash command to execute when `--preset custom` is selected.")
    parser.add_argument(
        "--with-browser",
        action="store_true",
        help="Also install Chrome and run browser suites when using `--preset full-matrix`.",
    )
    parser.add_argument("--gpu", help="Optional Colab GPU tier (e.g. T4, L4, A100); omit for CPU VM.")
    parser.add_argument(
        "--session",
        help="Explicit Colab session name (defaults to `da-colab-<preset>-<timestamp>`).",
    )
    parser.add_argument(
        "--dirty",
        action="store_true",
        help="Archive current working tree files instead of `git archive HEAD`.",
    )
    parser.add_argument(
        "--keep",
        action="store_true",
        help="Keep the Colab VM running after completion (default: always stop on exit).",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=DEFAULT_TIMEOUT_S,
        help=f"Per-exec silence timeout passed to `colab exec` in seconds (default: {DEFAULT_TIMEOUT_S}).",
    )
    parser.add_argument("--proxy", help="Explicit HTTP/HTTPS proxy URL (auto-detected on Windows when unset).")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the resolved preset plan and exit without contacting Colab.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    apt_packages, steps = preset_commands(args.preset, args.cmd, with_browser=args.with_browser)
    session = args.session or f"{DEFAULT_SESSION_PREFIX}-{args.preset}-{int(time.time()) % 100000}"
    repo_root = Path(__file__).resolve().parent.parent

    if args.dry_run:
        print(
            json.dumps(
                {
                    "preset": args.preset,
                    "session": session,
                    "gpu": args.gpu,
                    "dirty": args.dirty,
                    "keep": args.keep,
                    "timeout_s": args.timeout,
                    "apt_packages": apt_packages,
                    "steps": [{"label": label, "cmd": cmd} for label, cmd in steps],
                },
                indent=2,
            )
        )
        return 0

    env = build_colab_env(proxy=args.proxy)
    with tempfile.TemporaryDirectory(prefix="da-colab-") as tmp:
        tmp_dir = Path(tmp)
        archive_path = pack_repository(repo_root, tmp_dir / "da-repo.tar.gz", include_dirty=args.dirty)
        remote_script = tmp_dir / "run_colab_suite.py"
        remote_script.write_text(generate_remote_script(apt_packages, steps), encoding="utf-8", newline="\n")

        print(f"[colab-test] packed {archive_path.stat().st_size} bytes (dirty={args.dirty})", flush=True)
        new_args = ["new", "-s", session]
        if args.gpu:
            new_args.extend(["--gpu", args.gpu])

        provisioned = False
        exit_code = 1
        try:
            rc = run_colab_cli(new_args, env)
            if rc != 0:
                print(f"[colab-test] failed to provision session `{session}` (exit {rc})", file=sys.stderr)
                return rc
            provisioned = True

            rc = run_colab_cli(["upload", "-s", session, str(archive_path), "/content/da-repo.tar.gz"], env)
            if rc != 0:
                print(f"[colab-test] failed to upload archive (exit {rc})", file=sys.stderr)
                return rc

            exit_code = run_colab_cli(
                ["exec", "-s", session, "--timeout", str(args.timeout), "-f", str(remote_script)],
                env,
                stream=True,
                expect_result_marker=True,
            )
            return exit_code
        finally:
            if provisioned and not args.keep:
                print(f"\n[colab-test] stopping session `{session}`...", flush=True)
                run_colab_cli(["stop", "-s", session], env, timeout_s=45)
                run_colab_cli(["usage"], env, timeout_s=30)


if __name__ == "__main__":
    sys.exit(main())
