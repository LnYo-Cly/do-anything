# `do-anything` OSWorld & OSWorld 2.1 Hybrid Benchmark Harness

Stdlib-only Python 3 benchmark adapter, deterministic hybrid routing policy, app
skill playbooks, and failure-mode attribution flywheel for evaluating
`do-anything` (`da`) on **OSWorld-Verified** (369 tasks) and **OSWorld 2.1**
(108 long-horizon tasks).

Architecture blueprint: [`docs/plans/2026-12-15-osworld-hybrid-roadmap.md`](../../docs/plans/2026-12-15-osworld-hybrid-roadmap.md).

## Zero-Dependency Design

Every module under `benchmarks/osworld/` uses the **Python 3 standard library
only** (`unittest`, `json`, `subprocess`, `dataclasses`, `pathlib`, `argparse`,
`re`, `queue`, `threading`, `statistics`). No `pip install` is required on the
host runner or inside the Ubuntu benchmark VM.

| Module | Purpose |
| --- | --- |
| `transport.py` | Pluggable stdio JSON-RPC 2.0 `DaMcpClient` (`da mcp`) and CLI `DaSessionClient` (`da --output json session ...`), plus deterministic in-memory mocks. |
| `routing.py` | Four-tier Hybrid Routing Policy (`shell` -> `browser_cdp` -> `desktop_semantic` -> `desktop_visual_zoom`), 8 OSWorld app playbooks + read-only verification recipes, and hard constraint extractor (`--constraint`). |
| `agent.py` | `DoAnythingHybridAgent` implementing OSWorld's `reset(...)` / `predict(instruction, obs) -> (response, actions)` contract with `da report`-compatible artifact export. |
| `attribution.py` | Failure attribution analyzer classifying failed runs into 8 canonical buckets, computing pass rate, median/p95 steps, hybrid tool mix, and generating JSON + Markdown reports with `da report` HTML deep links. |
| `tests/` | Offline `unittest` suite exercising transports, routing, agent verification guards, and attribution without network access or live VMs. |

---

## 1. Build a Static Linux `da` Binary

Build `da` on Linux with both the native desktop driver (`AT-SPI2` + `X11`) and
the opt-in stateful shell driver (`--features desktop,shell`):

```sh
cargo build --release --features desktop,shell
```

For maximum portability across OSWorld Ubuntu VM images (avoiding glibc version
mismatches), build against a matching Linux container or musl toolchain when
available, and verify that `desktop.*` and `shell.*` steps are compiled in:

```sh
./target/release/da schema | grep -E 'desktop\.(scroll|drag|hover|set_clipboard|read_clipboard|list_windows|focus_window)|shell\.(exec|reset)'
```

---

## 2. Inject `da` into the OSWorld Ubuntu VM

Copy the Linux `da` binary into the OSWorld guest VM (via shared Docker volume,
QEMU/KVM mount, or `scp` during VM setup) at `/usr/local/bin/da`:

```sh
# Example: copy into a running OSWorld Docker/VM guest
docker cp target/release/da <osworld-container>:/usr/local/bin/da
docker exec <osworld-container> chmod +x /usr/local/bin/da
```

Verify desktop, AT-SPI2, and Chrome CDP readiness inside the guest:

```sh
DISPLAY=:0 /usr/local/bin/da doctor
curl -sf http://127.0.0.1:9222/json/version
```

OSWorld's standard Ubuntu VM image launches Google Chrome with
`--remote-debugging-port=9222`. `DoAnythingHybridAgent` automatically attaches
to Chrome via `browser.open { url: "about:blank", connect: "auto" }` whenever
browser/web cues or Chrome playbooks match, while attaching full-screen desktop
control via `desktop.attach { screen: true, mask_inputs: false }` (omitting
`mask_inputs` so default `true` stays active whenever `allow_unmasked=False`).

---

## 3. Wire `DoAnythingHybridAgent` into OSWorld

Import `DoAnythingHybridAgent` in your OSWorld evaluation entry point
(`run.py` / `lib_run_single.py`):

### OSWorld-Verified (369 tasks, standard step budget)

```python
from benchmarks.osworld import DoAnythingHybridAgent, HybridAgentConfig

agent = DoAnythingHybridAgent(
    HybridAgentConfig(
        transport="mcp",                 # or "cli" for `da --output json session`
        da_bin="/usr/local/bin/da",
        trajectory_dir="results/osworld_verified",
        model="openai::gpt-4o",          # or custom `--model` / `--model-hook`
        coord_mode="auto",
        max_steps=50,
        hybrid=True,
        verify_before_done=True,
        allow_unmasked=True,             # benchmark sandbox only
        roi_zoom=True,
        screenshot=True,
        attach_desktop_screen=True,
        auto_attach_chrome_cdp=True,
        chrome_cdp_connect="auto",
    )
)

agent.reset(task_config=task_config)
response, actions = agent.predict(instruction, obs)
```

### OSWorld 2.1 (108 long-horizon tasks, up to 500 steps)

```python
from benchmarks.osworld import DoAnythingHybridAgent, HybridAgentConfig

agent = DoAnythingHybridAgent(
    HybridAgentConfig(
        transport="mcp",
        da_bin="/usr/local/bin/da",
        trajectory_dir="results/osworld_2_1",
        model="openai::gpt-4o",
        max_steps=500,                   # Stream 2 raises MAX_ACT_MAX_STEPS to 500
        step_per_predict=False,          # set True to yield ["WAIT"] every N steps
        steps_per_predict=5,
        hybrid=True,
        verify_before_done=True,
        allow_unmasked=True,
        roi_zoom=True,
        action_chunk_limit=5,
        act_timeout_ms=60_000,
        step_timeout_s=300.0,
    )
)
```

After each task completes, OSWorld writes the evaluator score to
`<trajectory_dir>/<domain>__<task_id>/result.txt` (or a 2-level
`<results_dir>/<domain>/<task_id>/result.txt` layout, or a consolidated JSON
score map passed via `--scores`), while `DoAnythingHybridAgent` persists each
task in a 1-level directory (`<trajectory_dir>/<domain>__<task_id>/`) directly
consumable by `da report`:

- `steps.jsonl` (`da` `StepRecord` log)
- `report.json` (`da report` case record)
- `osworld_trace.json` (routing decision, constraints, verification gate & chunking stats)
- `meta.json` (written last as `da report`'s atomic completeness marker)

---

## 4. Generate Offline `da report` HTML Artifacts

Render every recorded task trajectory into one self-contained offline HTML
timeline with clickable `#case=<slug>&step=last-error` deep links:

```sh
da report results/osworld_verified \
  -o results/osworld_verified/report.html \
  --summary-md results/osworld_verified/summary.md
```

---

## 5. Run the Failure Attribution Flywheel

Classify every failed task into one of eight canonical buckets
(`grounding_miss`, `missing_primitive`, `atspi_blind`, `silent_save_failure`,
`planning_drift`, `timeout_budget`, `grader_mismatch`, `environment_error`),
compute hybrid tool mix (`shell` vs `browser` vs `desktop`), and link directly
into `report.html`:

```sh
python -m benchmarks.osworld.attribution \
  --results-dir results/osworld_verified \
  --report-html report.html \
  --out-json results/osworld_verified/attribution.json \
  --out-md results/osworld_verified/attribution.md
```

If scores are stored outside individual task directories, pass
`--scores scores.json` (`{"task_id": 1.0, ...}`).

### Iterative Flywheel Loop

1. Run a benchmark slice -> render `report.html` -> run `attribution.py`.
2. Pick the highest-volume bucket from `attribution.md` and click its
   `#case=<slug>&step=last-error` links in `report.html`.
3. Fix the root cause (routing rule, app verification recipe, `desktop.*` /
   `shell.*` primitive, or compaction/chunking threshold).
4. Re-run the affected slice and confirm the bucket shrinks without regressions.

---

## 6. Run Offline Verification Tests

Run the full stdlib test suite on Linux, macOS, or Windows with zero external
dependencies:

```sh
python -m unittest discover -s benchmarks/osworld/tests -v
```
