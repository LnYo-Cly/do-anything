//! Guards two architecture rules from `CONTRIBUTING.md`: the engine is
//! domain-neutral and never reaches into a driver, and production source
//! files stay small enough to read in one sitting.

use std::fs;
use std::path::{Path, PathBuf};

/// Largest production source file the project accepts from now on.
const MAX_PRODUCTION_LINES: usize = 800;

/// `src/main.rs` starts the process; every command lives in a `src/cli/`
/// module.
const MAX_MAIN_LINES: usize = 300;

/// The entry point, relative to the package root.
const MAIN_SOURCE: &str = "src/main.rs";

/// Files that were already over [`MAX_PRODUCTION_LINES`] when the size
/// ratchet landed, pinned to the production line count measured on that day.
/// Such a file may shrink; one more line fails the guard. Lower or delete an
/// entry as its file shrinks, and delete it once the file fits the ceiling.
const GRANDFATHERED: &[(&str, usize)] = &[
    ("src/browser_bridge.rs", 919),
    ("src/core/case.rs", 3495),
    ("src/core/data.rs", 1125),
    ("src/core/session.rs", 841),
    ("src/core/strength.rs", 1124),
    ("src/doctor.rs", 918),
    ("src/drivers/android/dump.rs", 861),
    ("src/drivers/android/mod.rs", 4194),
    ("src/drivers/browser/cdp.rs", 1289),
    ("src/drivers/browser/mod.rs", 15557),
    ("src/drivers/browser/snapshot.rs", 1883),
    ("src/drivers/browser/synthesis.rs", 893),
    ("src/drivers/desktop/linux.rs", 4187),
    ("src/drivers/desktop/macos.rs", 2974),
    ("src/drivers/desktop/mod.rs", 5254),
    ("src/drivers/desktop/windows.rs", 5427),
    ("src/drivers/proc.rs", 1577),
    ("src/drivers/shell.rs", 1804),
    ("src/drivers/vision/ocr.rs", 1001),
    ("src/drivers/vision/template.rs", 1034),
    ("src/mcp/tools.rs", 2070),
    ("src/optimize.rs", 2436),
    ("src/playground.rs", 1119),
    ("src/plugin/mod.rs", 807),
    ("src/record/browser.rs", 2647),
    ("src/record/desktop_live.rs", 3190),
    ("src/record/mixed.rs", 1497),
    ("src/record/mod.rs", 2299),
    ("src/repair.rs", 1902),
    ("src/report.rs", 4147),
    ("src/run_ai.rs", 1281),
    ("src/sdk.rs", 3460),
    ("src/session/daemon.rs", 1116),
    ("src/session/live_preview.rs", 1200),
    ("src/session/mod.rs", 8914),
    ("src/session/model_ai.rs", 1548),
    ("src/session/model_hook.rs", 2551),
    ("src/session/replay.rs", 918),
    ("src/session/store.rs", 1090),
    ("src/studio/mod.rs", 4865),
    ("src/update.rs", 1024),
    ("src/workspace.rs", 866),
];

fn rust_sources(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|error| {
        panic!("failed to list {}: {error}", dir.display());
    });
    for entry in entries {
        let entry = entry.expect("failed to read a source entry");
        let path = entry.path();
        if path.is_dir() {
            rust_sources(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn the_engine_does_not_reference_a_driver_or_a_concrete_domain() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("core");
    let mut files = Vec::new();
    rust_sources(&core, &mut files);
    assert!(
        !files.is_empty(),
        "expected sources under {}",
        core.display()
    );

    // Words that would mean the engine knows about a concrete test target.
    let forbidden = [
        "drivers", "http", "ureq", "schemars", "reqwest", "hyper", "tcp",
    ];

    for file in files {
        let source = fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", file.display()));
        let lowered = source.to_lowercase();
        for word in forbidden {
            assert!(
                !lowered.contains(word),
                "{} mentions `{word}`; the engine must stay domain-neutral",
                file.display()
            );
        }
    }
}

/// Whether the previous emitted character ends an identifier, which decides
/// whether a following `r` starts a raw string.
fn ends_identifier(previous: Option<&char>) -> bool {
    previous.is_some_and(|character| character.is_alphanumeric() || *character == '_')
}

/// Copies `source` with every comment and literal body blanked out, keeping
/// the line structure. Brace counting and attribute detection then only ever
/// see real code, so a `{` inside a test fixture string cannot swallow the
/// production code that follows it.
fn code_skeleton(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        let next = chars.get(index + 1).copied();

        if current == '/' && next == Some('/') {
            while index < chars.len() && chars[index] != '\n' {
                out.push(' ');
                index += 1;
            }
            continue;
        }

        if current == '/' && next == Some('*') {
            let mut depth = 0usize;
            while index < chars.len() {
                if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
                    depth += 1;
                    out.push(' ');
                    out.push(' ');
                    index += 2;
                    continue;
                }
                if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                    depth -= 1;
                    out.push(' ');
                    out.push(' ');
                    index += 2;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                out.push(if chars[index] == '\n' { '\n' } else { ' ' });
                index += 1;
            }
            continue;
        }

        if current == '"' {
            out.push(' ');
            index += 1;
            while index < chars.len() {
                let inner = chars[index];
                if inner == '\\' {
                    out.push(' ');
                    index += 1;
                    if index < chars.len() {
                        out.push(if chars[index] == '\n' { '\n' } else { ' ' });
                        index += 1;
                    }
                    continue;
                }
                out.push(if inner == '\n' { '\n' } else { ' ' });
                index += 1;
                if inner == '"' {
                    break;
                }
            }
            continue;
        }

        if current == 'r' && !ends_identifier(out.last()) {
            let mut hashes = 0usize;
            let mut cursor = index + 1;
            while chars.get(cursor) == Some(&'#') {
                hashes += 1;
                cursor += 1;
            }
            if chars.get(cursor) == Some(&'"') {
                let mut end = cursor + 1;
                while end < chars.len() {
                    if chars[end] == '"' {
                        let mut closing = 0usize;
                        while closing < hashes && chars.get(end + 1 + closing) == Some(&'#') {
                            closing += 1;
                        }
                        if closing == hashes {
                            end += 1 + hashes;
                            break;
                        }
                    }
                    end += 1;
                }
                let end = end.min(chars.len());
                while index < end {
                    out.push(if chars[index] == '\n' { '\n' } else { ' ' });
                    index += 1;
                }
                continue;
            }
        }

        if current == '\'' {
            if chars.get(index + 1) == Some(&'\\') {
                let mut cursor = index + 2;
                while cursor < chars.len() && chars[cursor] != '\'' {
                    cursor += 1;
                }
                let end = (cursor + 1).min(chars.len());
                while index < end {
                    out.push(if chars[index] == '\n' { '\n' } else { ' ' });
                    index += 1;
                }
                continue;
            }
            if chars.get(index + 2) == Some(&'\'') {
                out.push(' ');
                out.push(' ');
                out.push(' ');
                index += 3;
                continue;
            }
        }

        out.push(current);
        index += 1;
    }
    out.into_iter().collect()
}

fn track_braces(line: &str, depth: &mut i64, braced: &mut bool) {
    for character in line.chars() {
        match character {
            '{' => {
                *depth += 1;
                *braced = true;
            }
            '}' => *depth -= 1,
            _ => {}
        }
    }
}

fn test_region_ends(braced: bool, depth: i64, line: &str) -> bool {
    if braced {
        depth <= 0
    } else {
        line.trim_end().ends_with(';')
    }
}

/// Counts the lines a reviewer has to read to understand a file: everything
/// except the items gated by `#[cfg(test)]`.
fn production_lines(source: &str) -> usize {
    let skeleton = code_skeleton(source);
    let mut count = 0usize;
    let mut skipping = false;
    let mut depth = 0i64;
    let mut braced = false;
    for line in skeleton.lines() {
        let trimmed = line.trim();
        if !skipping && trimmed.starts_with("#[cfg(test)]") {
            skipping = true;
            depth = 0;
            braced = false;
            let rest = &trimmed["#[cfg(test)]".len()..];
            track_braces(rest, &mut depth, &mut braced);
            if test_region_ends(braced, depth, rest) {
                skipping = false;
            }
            continue;
        }
        if skipping {
            track_braces(trimmed, &mut depth, &mut braced);
            if test_region_ends(braced, depth, trimmed) {
                skipping = false;
            }
            continue;
        }
        count += 1;
    }
    count
}

/// A module file that only holds tests, declared as `#[cfg(test)] mod tests;`
/// by its parent.
fn is_test_only_module(path: &Path) -> bool {
    path.file_stem().is_some_and(|stem| stem == "tests")
}

fn grandfathered_ceiling(relative: &str) -> Option<usize> {
    GRANDFATHERED
        .iter()
        .find(|(path, _)| *path == relative)
        .map(|(_, ceiling)| *ceiling)
}

/// Returns why `relative` breaks the size ratchet, or `None` when it fits.
fn size_violation(relative: &str, production_lines: usize) -> Option<String> {
    let grandfathered = grandfathered_ceiling(relative);
    let ceiling = if relative == MAIN_SOURCE {
        MAX_MAIN_LINES
    } else {
        grandfathered.unwrap_or(MAX_PRODUCTION_LINES)
    };
    if production_lines <= ceiling {
        return None;
    }
    let kind = if grandfathered.is_some() {
        "grandfathered ceiling"
    } else {
        "ceiling"
    };
    Some(format!(
        "{relative} has {production_lines} production lines, over its {kind} of {ceiling}"
    ))
}

fn package_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[test]
fn production_sources_stay_within_the_size_ratchet() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = root.join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    assert!(
        !files.is_empty(),
        "expected sources under {}",
        src.display()
    );

    let mut violations = Vec::new();
    for file in files {
        if is_test_only_module(&file) {
            continue;
        }
        let relative = package_relative(root, &file);
        let source = fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", file.display()));
        if let Some(violation) = size_violation(&relative, production_lines(&source)) {
            violations.push(violation);
        }
    }

    assert!(
        violations.is_empty(),
        "source files outgrew the size ratchet:\n{}",
        violations.join("\n")
    );
}

#[test]
fn every_grandfathered_entry_names_an_existing_oversized_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (path, ceiling) in GRANDFATHERED {
        let file = root.join(path);
        assert!(
            file.is_file(),
            "{path} is grandfathered but no longer exists; delete the entry"
        );
        let source = fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", file.display()));
        assert!(
            production_lines(&source) >= MAX_PRODUCTION_LINES,
            "{path} now fits the {MAX_PRODUCTION_LINES}-line ceiling; delete its grandfathered entry"
        );
        assert!(
            *ceiling >= MAX_PRODUCTION_LINES,
            "{path} is pinned below the ceiling; delete its grandfathered entry"
        );
    }
}

#[test]
fn a_new_source_file_over_the_ceiling_is_rejected() {
    let source = synthetic_source(MAX_PRODUCTION_LINES + 1);
    assert_eq!(production_lines(&source), MAX_PRODUCTION_LINES + 1);
    assert!(
        size_violation("src/example/new_module.rs", MAX_PRODUCTION_LINES + 1).is_some(),
        "a new file one line over the ceiling must fail the ratchet"
    );
}

#[test]
fn a_source_file_at_the_ceiling_is_accepted() {
    let source = synthetic_source(MAX_PRODUCTION_LINES);
    assert_eq!(production_lines(&source), MAX_PRODUCTION_LINES);
    assert!(size_violation("src/example/new_module.rs", MAX_PRODUCTION_LINES).is_none());
}

#[test]
fn a_grandfathered_source_file_cannot_grow() {
    assert!(
        !GRANDFATHERED.is_empty(),
        "the ratchet expects the files that were oversized when it landed"
    );
    let (path, ceiling) = GRANDFATHERED[0];
    assert!(
        size_violation(path, ceiling).is_none(),
        "{path} must still fit its pinned ceiling"
    );
    assert!(
        size_violation(path, ceiling + 1).is_some(),
        "{path} must not grow past its pinned ceiling"
    );
}

#[test]
fn the_entry_point_stays_thin() {
    assert!(size_violation(MAIN_SOURCE, MAX_MAIN_LINES).is_none());
    assert!(size_violation(MAIN_SOURCE, MAX_MAIN_LINES + 1).is_some());
}

#[test]
fn test_code_does_not_count_towards_the_ceiling() {
    let mut source = String::from("fn main() {}\n");
    source.push_str("#[cfg(test)]\nmod tests {\n");
    for index in 0..2_000 {
        source.push_str(&format!("    const N{index}: u8 = 0;\n"));
    }
    source.push_str("}\n");
    assert_eq!(production_lines(&source), 1);
    assert!(size_violation("src/example/new_module.rs", production_lines(&source)).is_none());
}

#[test]
fn braces_inside_literals_do_not_end_a_test_region() {
    let source = concat!(
        "fn a() {}\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    const S: &str = \"{{{\";\n",
        "    const R: &str = r#\"}}}\"#;\n",
        "    // }\n",
        "}\n",
        "fn b() {}\n",
    );
    assert_eq!(production_lines(source), 2);
}

#[test]
fn a_test_only_module_file_is_never_counted() {
    assert!(is_test_only_module(Path::new("src/core/runner/tests.rs")));
    assert!(!is_test_only_module(Path::new("src/core/runner/mod.rs")));
}

fn synthetic_source(lines: usize) -> String {
    (0..lines)
        .map(|index| format!("fn item_{index}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n")
}
