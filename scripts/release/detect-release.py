#!/usr/bin/env python3
"""Deterministic release planner for do-anything (`da`).

Features:
- Path-scoped commit detection so pure docs, tests, examples, skills, or CI-only
  changes never trigger an empty binary release.
- Pragmatic SemVer classification:
  - Routine releases (including ordinary `feat:` commits and incremental slices)
    default to `patch`.
  - Localized breaking changes (`!:` or `BREAKING CHANGE:`) route to `minor` and
    are surfaced prominently under `### Breaking Changes` / `### 破坏性变更`.
  - Explicit `[minor]` / `[milestone]` markers route to `minor`.
  - Optional OpenAI-compatible LLM classifier (`RELEASE_AI_API_KEY`) generates
    bilingual EN + ZH release notes and may promote to `minor` only when
    certifying `is_milestone=true` + `bump="minor"` (never auto-`major`).
  - Explicit `[major]` / `[release major]` maps to `major`, clamped to `minor`
    while on `0.x` (only an explicit manual version override can promote `0.x`
    to `1.0.0`).
- `[skip release]` / `[release skip]` opt-out support.
- Dedicated `notes` command for tagged/explicit releases and `is-newest` helper
  to prevent out-of-order Latest release overwrites.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence, Set, Tuple

SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?$")
SKIP_MARKER_RE = re.compile(r"\[(?:skip\s+release|release\s+skip)\]", re.IGNORECASE)
MINOR_MARKER_RE = re.compile(r"\[(?:minor|milestone|release\s+minor)\]", re.IGNORECASE)
MAJOR_MARKER_RE = re.compile(r"\[(?:major|release\s+major)\]", re.IGNORECASE)
CONVENTIONAL_RE = re.compile(
    r"^(?P<type>[a-zA-Z]+)(?:\((?P<scope>[^)]+)\))?(?P<bang>!)?:\s*(?P<desc>.+)$"
)
BREAKING_BODY_RE = re.compile(r"^BREAKING[ -]CHANGE:\s*", re.MULTILINE)
SECTION_RE = re.compile(r"^\s*\[([^\]]+)\]\s*$")
VERSION_LINE_RE = re.compile(r'^\s*version\s*=\s*"([^"]+)"')

# Runtime, build manifest, extension, plugin, and installer surfaces that change
# what end users download or run. Pure docs, tests, examples, skills, CI workflows,
# and release tooling are excluded so they never cut empty binary releases.
RELEASE_PREFIXES: Tuple[str, ...] = (
    "src/",
    "extensions/",
    "plugins/",
)

RELEASE_EXACT_FILES: Set[str] = {
    "Cargo.toml",
    "Cargo.lock",
    "install.sh",
    "install.ps1",
}

# Match inline code spans (`...`) OR bare @mentions (such as `@role` or scoped
# package names like `@playwright/test`) outside email addresses so GitHub
# Releases never interprets them as @user pings or false Contributors.
INLINE_CODE_OR_MENTION_RE = re.compile(
    r"(`[^`]+`)|(?<![\w`])(@[A-Za-z0-9_][A-Za-z0-9_.-]*(?:/[A-Za-z0-9_.-]+)?)"
)

DEFAULT_AI_BASE_URL = "https://api.deepseek.com/v1"
DEFAULT_AI_MODEL = "deepseek-chat"


@dataclass(frozen=True)
class CommitInfo:
    sha: str
    subject: str
    body: str
    files: Tuple[str, ...]


@dataclass(frozen=True)
class ReleasePlan:
    should_release: bool
    reason: str
    base_tag: str
    base_sha: str
    head_sha: str
    current_version: str
    next_version: str
    tag: str
    bump: str
    bump_source: str
    qualifying_commits: Tuple[CommitInfo, ...]
    notes_markdown: str


def run_git(repo: Path, args: Sequence[str], check: bool = True) -> str:
    proc = subprocess.run(
        ["git", "-c", "core.quotePath=false", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if check and proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
    return proc.stdout


def parse_semver(version: str) -> Optional[Tuple[int, int, int]]:
    m = re.match(r"^(\d+)\.(\d+)\.(\d+)$", version.strip())
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def parse_semver_base(version: str) -> Optional[Tuple[int, int, int]]:
    """Parse X.Y.Z base triple even if a prerelease suffix (e.g. -rc.1) is attached."""
    m = SEMVER_RE.match(version.strip())
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def format_semver(parts: Tuple[int, int, int]) -> str:
    return f"{parts[0]}.{parts[1]}.{parts[2]}"


def apply_bump(current: Tuple[int, int, int], bump: str) -> Tuple[int, int, int]:
    major, minor, patch = current
    if bump == "major":
        # SemVer 0.x guardrail: never auto-promote 0.x to 1.0.0; bump minor instead.
        if major == 0:
            return (0, minor + 1, 0)
        return (major + 1, 0, 0)
    if bump == "minor":
        return (major, minor + 1, 0)
    return (major, minor, patch + 1)


def read_cargo_version(repo: Path) -> str:
    """Read `[package].version` from Cargo.toml, falling back to `0.1.0`."""
    toml_path = repo / "Cargo.toml"
    if not toml_path.exists():
        return "0.1.0"
    in_package = False
    for line in toml_path.read_text(encoding="utf-8").splitlines():
        sec = SECTION_RE.match(line)
        if sec:
            in_package = sec.group(1).strip() == "package"
            continue
        if in_package:
            m = VERSION_LINE_RE.match(line)
            if m:
                return m.group(1).strip()
    return "0.1.0"


def is_doc_only_path(path: str) -> bool:
    lower = path.lower()
    return lower.endswith(".md") or lower.endswith(".mdx")


def path_matches_release(path: str) -> bool:
    norm = path.replace("\\", "/").lstrip("./")
    if not norm or is_doc_only_path(norm):
        return False
    if norm in RELEASE_EXACT_FILES:
        return True
    return any(norm.startswith(prefix) for prefix in RELEASE_PREFIXES)


def find_latest_tag(
    tags: Iterable[str],
    before_version: Optional[Tuple[int, int, int]] = None,
    exclude_tag: str = "",
) -> Tuple[str, Tuple[int, int, int]]:
    best_tag = ""
    best_ver: Tuple[int, int, int] = (0, 0, 0)
    for raw in tags:
        t = raw.strip()
        if not t.startswith("v") or (exclude_tag and t == exclude_tag):
            continue
        ver = parse_semver(t[1:])
        if ver is None:
            continue
        if before_version is not None and ver >= before_version:
            continue
        if not best_tag or ver > best_ver:
            best_tag = t
            best_ver = ver
    return (best_tag, best_ver)


def parse_git_log_with_files(raw: str) -> List[CommitInfo]:
    commits: List[CommitInfo] = []
    record_sep = "\x1e"
    field_sep = "\x1f"
    for chunk in raw.split(record_sep):
        chunk = chunk.strip()
        if not chunk:
            continue
        parts = chunk.split(field_sep)
        if len(parts) < 3:
            continue
        sha = parts[0].strip()
        subject = parts[1].strip()
        if len(parts) >= 4:
            body = parts[2].strip()
            file_block = parts[3]
        else:
            body = ""
            file_block = parts[2]
        files = tuple(line.strip() for line in file_block.splitlines() if line.strip())
        commits.append(CommitInfo(sha=sha, subject=subject, body=body, files=files))
    return commits


def classify_commits_deterministic(commits: Sequence[CommitInfo]) -> Tuple[str, bool, bool, str]:
    """Return `(bump, has_explicit_major, has_explicit_minor, reason)`.

    Pragmatic SemVer policy:
    - `major` is strictly reserved for explicit `[major]` / `[release major]` markers
      (or manual workflow_dispatch version overrides), never triggered automatically.
    - Localized breaking changes (`!:` or `BREAKING CHANGE:`) route to `minor` and are
      surfaced prominently under `### Breaking Changes` at the top of Release Notes.
    - Explicit `[minor]` / `[milestone]` markers also promote to `minor`.
    - All other routine releases (including ordinary `feat:` commits and incremental
      slices) default to `patch`, unless the AI classifier certifies `is_milestone=true`.
    """
    has_explicit_major = False
    has_breaking = False
    has_explicit_minor = False
    for c in commits:
        m = CONVENTIONAL_RE.match(c.subject)
        full_text = f"{c.subject}\n{c.body}"
        if MAJOR_MARKER_RE.search(full_text):
            has_explicit_major = True
        if (m and m.group("bang")) or BREAKING_BODY_RE.search(c.body):
            has_breaking = True
            has_explicit_minor = True
        if MINOR_MARKER_RE.search(full_text):
            has_explicit_minor = True

    if has_explicit_major:
        return ("major", True, has_explicit_minor, "explicit [major] marker detected")
    if has_breaking:
        return ("minor", False, True, "localized breaking change routed to minor")
    if has_explicit_minor:
        return ("minor", False, True, "explicit [minor]/[milestone] marker detected")
    return ("patch", False, False, "patch-default policy")


def sanitize_github_mentions(text: str) -> str:
    """Wrap bare `@tokens` (e.g. `@role`, `@playwright/test`) in inline code backticks."""
    def _replace(match: re.Match[str]) -> str:
        if match.group(1) is not None:
            return match.group(1)
        return f"`{match.group(2)}`"

    return INLINE_CODE_OR_MENTION_RE.sub(_replace, text)


def build_deterministic_notes(
    version: str,
    base_tag: str,
    commits: Sequence[CommitInfo],
) -> str:
    breaking: List[str] = []
    features: List[str] = []
    improvements: List[str] = []
    fixes: List[str] = []

    for c in commits:
        short = c.sha[:8]
        m = CONVENTIONAL_RE.match(c.subject)
        is_breaking = bool((m and m.group("bang")) or BREAKING_BODY_RE.search(c.body))
        if m:
            ctype = m.group("type").lower()
            scope = m.group("scope")
            desc = sanitize_github_mentions(m.group("desc").strip())
            entry = f"- **{scope}**: {desc} (`{short}`)" if scope else f"- {desc} (`{short}`)"
            if is_breaking:
                breaking.append(entry)
            elif ctype == "feat":
                features.append(entry)
            elif ctype == "fix":
                fixes.append(entry)
            else:
                improvements.append(entry)
        else:
            subject_safe = sanitize_github_mentions(c.subject)
            entry = f"- {subject_safe} (`{short}`)"
            if is_breaking:
                breaking.append(entry)
            else:
                improvements.append(entry)

    header = f"## v{version}"
    if base_tag:
        header += f" (since `{base_tag}`)"

    sections: List[str] = [header, ""]
    if breaking:
        sections.extend(["### Breaking Changes", *breaking, ""])
    if features:
        sections.extend(["### New Features", *features, ""])
    if improvements:
        sections.extend(["### Improvements", *improvements, ""])
    if fixes:
        sections.extend(["### Bug Fixes", *fixes, ""])
    if not (breaking or features or improvements or fixes):
        sections.extend(["### Changes", "- Maintenance release", ""])

    return "\n".join(sections).strip() + "\n"


def resolve_ai_chat_completions_url(raw_base_url: Optional[str]) -> str:
    """Normalize RELEASE_AI_BASE_URL (including empty GitHub Actions vars) to a chat completions endpoint."""
    base = (raw_base_url or "").strip().rstrip("/") or DEFAULT_AI_BASE_URL
    if base.endswith("/chat/completions"):
        return base
    return f"{base}/chat/completions"


def _render_bilingual_ai_notes(parsed: Dict[str, object]) -> Optional[str]:
    en = parsed.get("en")
    zh = parsed.get("zh")
    if not isinstance(en, dict):
        return None

    def render_section(obj: Dict[str, object], titles: Tuple[str, str, str, str]) -> List[str]:
        out: List[str] = []
        for key, heading in zip(("breaking", "features", "improvements", "fixes"), titles):
            items = obj.get(key)
            if isinstance(items, list):
                cleaned = [
                    sanitize_github_mentions(str(x).strip().lstrip("- ").strip())
                    for x in items
                    if str(x).strip()
                ]
                if cleaned:
                    out.append(f"### {heading}")
                    out.extend(f"- {item}" for item in cleaned)
                    out.append("")
        return out

    en_lines = render_section(en, ("Breaking Changes", "New Features", "Improvements", "Bug Fixes"))
    if not en_lines:
        return None

    lines = list(en_lines)
    if isinstance(zh, dict):
        zh_lines = render_section(zh, ("破坏性变更", "新功能", "改进", "错误修复"))
        if zh_lines:
            lines.append("<!-- lang:zh -->")
            lines.extend(zh_lines)

    return "\n".join(lines).strip() + "\n"


def maybe_classify_with_ai(
    current_version: str,
    commits: Sequence[CommitInfo],
    deterministic_bump: str,
    has_explicit_major: bool,
    diff_stat: str,
    has_explicit_minor: bool = False,
) -> Optional[Tuple[str, str, Optional[str]]]:
    """Optional OpenAI-compatible LLM milestone classifier + bilingual notes generator.

    Activated only when RELEASE_AI_API_KEY is present. Defaults to `patch` unless an
    explicit marker is present or the model certifies `is_milestone=true` for a major
    user-facing milestone. Returns `(bump, reason, optional_notes_markdown)` or None.
    """
    del deterministic_bump  # Guardrails derive directly from explicit flags and AI output.
    api_key = (os.environ.get("RELEASE_AI_API_KEY") or "").strip()
    if not api_key:
        return None

    endpoint_url = resolve_ai_chat_completions_url(os.environ.get("RELEASE_AI_BASE_URL"))
    model = (os.environ.get("RELEASE_AI_MODEL") or "").strip() or DEFAULT_AI_MODEL
    timeout_raw = (os.environ.get("RELEASE_AI_TIMEOUT_SECONDS") or "").strip()
    timeout_s = float(timeout_raw) if timeout_raw else 25.0

    commit_lines = [
        f"- {c.sha[:8]} {c.subject}" + (f" | {c.body[:160]}" if c.body else "")
        for c in commits[:80]
    ]
    prompt = (
        "You are a conservative release manager for the do-anything (`da`) Rust CLI project.\n"
        f"Current version: {current_version}\n"
        f"Commits since last release ({len(commits)} total, showing up to 80):\n"
        f"{chr(10).join(commit_lines)}\n\n"
        f"Diff stat:\n{diff_stat[:2500]}\n\n"
        "Respond with strict JSON only (no markdown fences) containing:\n"
        '{\n'
        '  "bump": "patch" | "minor",\n'
        '  "is_milestone": true | false,\n'
        '  "reason": "one-line explanation",\n'
        '  "en": {"breaking": ["..."], "features": ["..."], "improvements": ["..."], "fixes": ["..."]},\n'
        '  "zh": {"breaking": ["..."], "features": ["..."], "improvements": ["..."], "fixes": ["..."]}\n'
        '}\n'
        "Version bump rules (STRICT — Pragmatic SemVer, default to 'patch'):\n"
        "- NEVER propose 'major' (major bumps are strictly manual via explicit [major] markers).\n"
        "- Default to 'patch' with is_milestone=false for 90%+ of releases: bug fixes, refactors, "
        "performance tweaks, dependency bumps, single new flags/commands, helper APIs, incremental "
        "slices, and ordinary feat(...) commits.\n"
        "- Set is_milestone=true and bump='minor' ONLY when this release ships a truly major, "
        "complete user-facing milestone (e.g. launching a major new automation driver, protocol, "
        "interactive playground, or flagship end-to-end capability — NOT a routine feature PR) "
        "OR contains a localized breaking CLI/YAML change (`!:` / `BREAKING CHANGE:`).\n"
        "- Put any breaking CLI/YAML/API changes into the 'breaking' array (empty list if none).\n"
        "- Group related commits cleanly into concise, accurate bullets grounded strictly in the "
        "listed commits. Wrap any `@tokens` or scoped package names in backticks."
    )

    payload = json.dumps(
        {
            "model": model,
            "temperature": 0.1,
            "messages": [
                {"role": "system", "content": "Return valid JSON only."},
                {"role": "user", "content": prompt},
            ],
        }
    ).encode("utf-8")

    req = urllib.request.Request(
        endpoint_url,
        data=payload,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
            "User-Agent": "do-anything-release-planner/1.0",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout_s) as resp:
            data = json.loads(resp.read().decode("utf-8", errors="replace"))
        content = data["choices"][0]["message"]["content"].strip()
        if content.startswith("```"):
            content = re.sub(r"^```(?:json)?\s*", "", content)
            content = re.sub(r"\s*```$", "", content)
        parsed = json.loads(content)
    except (urllib.error.URLError, TimeoutError, KeyError, IndexError, ValueError, json.JSONDecodeError) as exc:
        # Never echo raw exception strings (which may include private relay URLs/hosts) into public logs.
        if isinstance(exc, urllib.error.HTTPError):
            detail = f"HTTP {exc.code}"
        else:
            detail = type(exc).__name__
        print(
            f"::warning::RELEASE_AI classification failed ({detail}); falling back to Conventional Commits",
            file=sys.stderr,
        )
        return None

    ai_bump = str(parsed.get("bump", "")).strip().lower()
    if ai_bump not in ("patch", "minor", "major"):
        print(f"::warning::RELEASE_AI returned invalid bump '{ai_bump}'; falling back", file=sys.stderr)
        return None

    is_milestone = parsed.get("is_milestone") is True

    # Safety guardrails:
    # 1. Never downgrade an explicit [major] marker.
    # 2. Never allow AI to invent a major bump without an explicit [major] marker.
    # 3. Never downgrade an explicit [minor]/[milestone]/breaking marker.
    # 4. Require explicit is_milestone=true for AI-driven minor promotion (otherwise clamp to patch).
    if has_explicit_major:
        ai_bump = "major"
    else:
        if ai_bump == "major":
            ai_bump = "minor" if (has_explicit_minor or is_milestone) else "patch"
        if has_explicit_minor and ai_bump == "patch":
            ai_bump = "minor"
        elif ai_bump == "minor" and not (has_explicit_minor or is_milestone):
            ai_bump = "patch"

    reason = f"ai: {str(parsed.get('reason', 'classified')).strip()}"
    notes = _render_bilingual_ai_notes(parsed)
    return (ai_bump, reason, notes)


def _collect_qualifying_commits(
    repo: Path,
    base_sha: str,
    head_sha: str,
) -> Tuple[List[CommitInfo], List[CommitInfo]]:
    rev_range = f"{base_sha}..{head_sha}" if base_sha else head_sha
    raw_log = run_git(
        repo,
        [
            "log",
            "--no-merges",
            "--name-only",
            "--pretty=format:%x1e%H%x1f%s%x1f%b%x1f",
            rev_range,
        ],
    )
    commits = parse_git_log_with_files(raw_log)
    qualifying: List[CommitInfo] = []
    non_skipped: List[CommitInfo] = []
    for c in commits:
        if any(path_matches_release(f) for f in c.files):
            qualifying.append(c)
            if not SKIP_MARKER_RE.search(f"{c.subject}\n{c.body}"):
                non_skipped.append(c)
    return (qualifying, non_skipped)


def generate_notes_for_tag(
    repo: Path,
    target_tag: str,
    head_ref: str = "HEAD",
) -> str:
    """Generate categorized release notes for a specific target tag (even if already tagged on HEAD)."""
    clean_tag = target_tag.strip()
    if clean_tag.startswith("refs/tags/"):
        clean_tag = clean_tag[len("refs/tags/"):]
    version = clean_tag[1:] if clean_tag.startswith("v") else clean_tag
    clean_tag = f"v{version}"

    target_ver = parse_semver_base(version)
    if target_ver is None:
        raise ValueError(f"Invalid target tag/version: {target_tag!r}")

    head_sha = run_git(repo, ["rev-parse", head_ref]).strip()
    all_tags = [t.strip() for t in run_git(repo, ["tag", "--list"]).splitlines() if t.strip()]

    prev_tag, prev_ver = find_latest_tag(
        all_tags,
        before_version=target_ver,
        exclude_tag=clean_tag,
    )
    base_sha = run_git(repo, ["merge-base", prev_tag, head_sha]).strip() if prev_tag else ""
    qualifying, non_skipped = _collect_qualifying_commits(repo, base_sha, head_sha)
    active = non_skipped if non_skipped else qualifying

    det_bump, has_explicit_major, has_explicit_minor, _ = classify_commits_deterministic(active)
    diff_stat = run_git(repo, ["diff", "--stat", base_sha, head_sha]) if base_sha else ""
    ai_result = maybe_classify_with_ai(
        current_version=format_semver(prev_ver),
        commits=active,
        deterministic_bump=det_bump,
        has_explicit_major=has_explicit_major,
        diff_stat=diff_stat,
        has_explicit_minor=has_explicit_minor,
    )
    if ai_result is not None and ai_result[2]:
        header = f"## {clean_tag}" + (f" (since `{prev_tag}`)" if prev_tag else "")
        return f"{header}\n\n{ai_result[2]}"
    return build_deterministic_notes(version, prev_tag, active)


def plan_release(
    repo: Path,
    head_ref: str = "HEAD",
    override_version: str = "",
    force: bool = False,
) -> ReleasePlan:
    cargo_version_raw = read_cargo_version(repo)
    head_sha = run_git(repo, ["rev-parse", head_ref]).strip()
    all_tags = [t.strip() for t in run_git(repo, ["tag", "--list"]).splitlines() if t.strip()]
    base_tag, base_ver = find_latest_tag(all_tags)

    base_sha = run_git(repo, ["merge-base", base_tag, head_sha]).strip() if base_tag else ""
    head_msg = run_git(repo, ["show", "-s", "--format=%B", head_sha])
    head_has_skip = bool(SKIP_MARKER_RE.search(head_msg))

    qualifying, non_skipped = _collect_qualifying_commits(repo, base_sha, head_sha)

    if base_sha:
        net_files = [
            f.strip()
            for f in run_git(repo, ["diff", "--name-only", base_sha, head_sha]).splitlines()
            if f.strip()
        ]
    else:
        net_files = [
            f.strip()
            for f in run_git(repo, ["ls-tree", "-r", "--name-only", head_sha]).splitlines()
            if f.strip()
        ]
    net_matches = [f for f in net_files if path_matches_release(f)]

    override = override_version.strip()
    if override.startswith("v"):
        override = override[1:]

    if override:
        if not SEMVER_RE.match(override):
            raise ValueError(f"Invalid override version: {override_version!r}")
        candidate_tag = f"v{override}"
        if candidate_tag in set(all_tags):
            raise ValueError(f"Tag {candidate_tag} already exists")
        notes = generate_notes_for_tag(repo, candidate_tag, head_ref=head_sha)
        return ReleasePlan(
            should_release=True,
            reason="manual_override_version",
            base_tag=base_tag,
            base_sha=base_sha,
            head_sha=head_sha,
            current_version=format_semver(base_ver) if base_tag else cargo_version_raw,
            next_version=override,
            tag=candidate_tag,
            bump="override",
            bump_source="manual",
            qualifying_commits=tuple(qualifying),
            notes_markdown=notes,
        )

    if not force:
        if not net_matches:
            return ReleasePlan(
                should_release=False,
                reason="no_matching_changes",
                base_tag=base_tag,
                base_sha=base_sha,
                head_sha=head_sha,
                current_version=format_semver(base_ver) if base_tag else cargo_version_raw,
                next_version="",
                tag="",
                bump="none",
                bump_source="none",
                qualifying_commits=(),
                notes_markdown="",
            )
        if (head_has_skip and not non_skipped) or (qualifying and not non_skipped):
            return ReleasePlan(
                should_release=False,
                reason="skip_release_marker",
                base_tag=base_tag,
                base_sha=base_sha,
                head_sha=head_sha,
                current_version=format_semver(base_ver) if base_tag else cargo_version_raw,
                next_version="",
                tag="",
                bump="none",
                bump_source="none",
                qualifying_commits=tuple(qualifying),
                notes_markdown="",
            )

    active_commits = non_skipped if non_skipped else qualifying
    det_bump, has_explicit_major, has_explicit_minor, det_reason = classify_commits_deterministic(
        active_commits
    )
    diff_stat = run_git(repo, ["diff", "--stat", base_sha, head_sha]) if base_sha else ""

    ai_result = maybe_classify_with_ai(
        current_version=format_semver(base_ver) if base_tag else cargo_version_raw,
        commits=active_commits,
        deterministic_bump=det_bump,
        has_explicit_major=has_explicit_major,
        diff_stat=diff_stat,
        has_explicit_minor=has_explicit_minor,
    )
    if ai_result is not None:
        bump, bump_source, ai_notes = ai_result
    else:
        bump, bump_source, ai_notes = det_bump, det_reason, None

    cargo_base = parse_semver(cargo_version_raw) or (0, 1, 0)
    if not base_tag:
        next_ver_tuple = cargo_base
    else:
        next_ver_tuple = apply_bump(base_ver, bump)
        if cargo_base > next_ver_tuple:
            next_ver_tuple = cargo_base
            bump_source = f"{bump_source} (honored higher Cargo.toml baseline {format_semver(cargo_base)})"

    next_ver = format_semver(next_ver_tuple)
    tag = f"v{next_ver}"

    tag_set = set(all_tags)
    while tag in tag_set:
        next_ver_tuple = (next_ver_tuple[0], next_ver_tuple[1], next_ver_tuple[2] + 1)
        next_ver = format_semver(next_ver_tuple)
        tag = f"v{next_ver}"

    if ai_notes:
        header = f"## {tag}" + (f" (since `{base_tag}`)" if base_tag else "")
        notes = f"{header}\n\n{ai_notes}"
    else:
        notes = build_deterministic_notes(next_ver, base_tag, active_commits)

    return ReleasePlan(
        should_release=True,
        reason="qualifying_changes" if not force else "forced_release",
        base_tag=base_tag,
        base_sha=base_sha,
        head_sha=head_sha,
        current_version=format_semver(base_ver) if base_tag else cargo_version_raw,
        next_version=next_ver,
        tag=tag,
        bump=bump,
        bump_source=bump_source,
        qualifying_commits=tuple(active_commits),
        notes_markdown=notes,
    )


def is_newest_tag(candidate_tag: str, existing_tags: Iterable[str]) -> bool:
    if not candidate_tag.startswith("v"):
        return False
    cand_ver = parse_semver(candidate_tag[1:])
    if cand_ver is None:
        return False
    for raw in existing_tags:
        t = raw.strip()
        if not t.startswith("v"):
            continue
        ver = parse_semver(t[1:])
        if ver is not None and ver > cand_ver:
            return False
    return True


def write_github_outputs(path: Path, values: Dict[str, str]) -> None:
    with path.open("a", encoding="utf-8", newline="\n") as fh:
        for k, v in values.items():
            clean_v = v.replace("\r", " ").replace("\n", " ")
            fh.write(f"{k}={clean_v}\n")


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="do-anything automated release planner")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_plan = sub.add_parser("plan", help="Compute whether a release is needed and its next version")
    p_plan.add_argument("--repo", default=".")
    p_plan.add_argument("--head", default="HEAD")
    p_plan.add_argument("--override-version", default="")
    p_plan.add_argument("--force", action="store_true")
    p_plan.add_argument("--notes-out", default="")
    p_plan.add_argument("--github-output", default="")
    p_plan.add_argument("--json", action="store_true")

    p_notes = sub.add_parser("notes", help="Generate release notes for an explicit or already-created tag")
    p_notes.add_argument("--tag", required=True, help="Target tag, e.g. v0.2.0")
    p_notes.add_argument("--repo", default=".")
    p_notes.add_argument("--head", default="HEAD")
    p_notes.add_argument("--notes-out", default="")

    p_newest = sub.add_parser("is-newest", help="Check if candidate tag is highest semver v* tag")
    p_newest.add_argument("--tag", required=True)
    p_newest.add_argument(
        "--existing-tags",
        default="",
        help="Comma or newline separated existing tags; reads stdin if '-'",
    )

    args = parser.parse_args(argv)

    if args.cmd == "is-newest":
        raw = sys.stdin.read() if args.existing_tags == "-" else args.existing_tags
        existing = [x.strip() for x in re.split(r"[\r\n,]+", raw) if x.strip()]
        result = is_newest_tag(args.tag, existing)
        print("true" if result else "false")
        return 0

    if args.cmd == "notes":
        md = generate_notes_for_tag(
            repo=Path(args.repo).resolve(),
            target_tag=args.tag,
            head_ref=args.head,
        )
        if args.notes_out:
            notes_path = Path(args.notes_out)
            notes_path.parent.mkdir(parents=True, exist_ok=True)
            notes_path.write_text(md, encoding="utf-8", newline="\n")
        else:
            print(md, end="")
        return 0

    plan = plan_release(
        repo=Path(args.repo).resolve(),
        head_ref=args.head,
        override_version=args.override_version,
        force=args.force,
    )

    if args.notes_out and plan.notes_markdown:
        notes_path = Path(args.notes_out)
        notes_path.parent.mkdir(parents=True, exist_ok=True)
        notes_path.write_text(plan.notes_markdown, encoding="utf-8", newline="\n")

    outputs = {
        "should_release": "true" if plan.should_release else "false",
        "reason": plan.reason,
        "base_tag": plan.base_tag,
        "base_sha": plan.base_sha,
        "head_sha": plan.head_sha,
        "current_version": plan.current_version,
        "version": plan.next_version,
        "tag": plan.tag,
        "bump": plan.bump,
        "bump_source": plan.bump_source,
        "commit_count": str(len(plan.qualifying_commits)),
    }

    if args.github_output:
        write_github_outputs(Path(args.github_output), outputs)

    if args.json:
        print(json.dumps({**outputs, "notes_markdown": plan.notes_markdown}, ensure_ascii=False, indent=2))
    else:
        for k, v in outputs.items():
            print(f"{k}={v}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
