//! Interactive terminal recorder for native desktop windows (`da record --desktop`).

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::core::registry::Registry;
use crate::core::session::Sessions;

use super::{
    RecordResult, RecordedDesktopLocator, RecordedDesktopWithin, RecordedEvent,
    synthesize_recording, write_yaml_output,
};

/// Options for interactive native desktop recording.
#[derive(Debug, Clone, Default)]
pub struct DesktopRecordOptions {
    pub command: Vec<String>,
    pub title_contains: Option<String>,
    pub process_name: Option<String>,
    pub case_name: Option<String>,
    pub out_path: Option<PathBuf>,
    pub quiet: bool,
}

/// Launches or attaches to a native desktop window and runs a line-oriented
/// recording loop (`snap`, `click <ref|ocr:...|image:...>`, `type <target> <text>`,
/// `secret <target> <ENV_VAR>`, `press <key>`, `wait <ocr:...|image:...>`, `done`).
pub fn record_desktop(
    registry: &Registry,
    options: &DesktopRecordOptions,
) -> Result<RecordResult, String> {
    let mut sessions = Sessions::new();
    let mut events: Vec<RecordedEvent> = Vec::new();

    if let Some((program, extra_args)) = options.command.split_first() {
        let mut launch_args = json!({ "command": program });
        if !extra_args.is_empty() {
            launch_args["args"] = json!(extra_args);
        }
        if let Some(title) = options.title_contains.as_deref()
            && !title.trim().is_empty()
        {
            launch_args["window_title_contains"] = json!(title.trim());
        }
        run_desktop_step(registry, "desktop.launch", &launch_args, &mut sessions)?;
        events.push(RecordedEvent::DesktopLaunch {
            command: program.clone(),
            args: extra_args.to_vec(),
            window_title_contains: options.title_contains.clone(),
        });
    } else if options.title_contains.is_some() || options.process_name.is_some() {
        let mut attach_args = json!({});
        if let Some(title) = options.title_contains.as_deref()
            && !title.trim().is_empty()
        {
            attach_args["title_contains"] = json!(title.trim());
        }
        if let Some(exec_name) = options.process_name.as_deref()
            && !exec_name.trim().is_empty()
        {
            attach_args["executable"] = json!(exec_name.trim());
        }
        run_desktop_step(registry, "desktop.attach", &attach_args, &mut sessions)?;
        events.push(RecordedEvent::DesktopAttach {
            title_contains: options.title_contains.clone(),
            executable: options.process_name.clone(),
        });
    } else {
        return Err(
            "desktop recording requires `--desktop <CMD>`, `--desktop-title <TITLE>`, or `--desktop-process <NAME>`"
                .to_string(),
        );
    }

    if !options.quiet {
        let _ = writeln!(
            io::stderr(),
            "Desktop recorder ready. Commands: snap | click <ref|ocr:T|image:P> | type <target> <text> | secret <target> <ENV> | press <key> | wait <ocr:T|image:P> | done"
        );
    }

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        if !options.quiet {
            let _ = write!(io::stderr(), "record> ");
            let _ = io::stderr().flush();
        }
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                let _ = sessions.close_all();
                return Err(format!("could not read recorder input: {err}"));
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "done" | "quit" | "exit" | "q") {
            break;
        }
        if let Err(err) =
            handle_desktop_command(trimmed, registry, &mut sessions, &mut events, options.quiet)
        {
            let _ = writeln!(io::stderr(), "  error: {err}");
        }
    }

    let _ = sessions.close_all();

    let default_name = options
        .out_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Recorded Desktop Flow");
    let mut result = synthesize_recording(
        options.case_name.as_deref().unwrap_or(default_name),
        &events,
    )?;
    if let Some(dest) = options.out_path.as_deref() {
        write_yaml_output(dest, &result.yaml)?;
        result.output_path = Some(dest.to_path_buf());
    }
    Ok(result)
}

fn handle_desktop_command(
    line: &str,
    registry: &Registry,
    sessions: &mut Sessions,
    events: &mut Vec<RecordedEvent>,
    quiet: bool,
) -> Result<(), String> {
    let mut parts = line.splitn(3, char::is_whitespace);
    let verb = parts.next().unwrap_or("");
    match verb {
        "snap" | "snapshot" => {
            let (_kind, snap) = sessions
                .collect_snapshot(None, None, None)?
                .ok_or_else(|| "no active desktop session".to_string())?;
            if !quiet {
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    serde_json::to_string_pretty(&snap).unwrap_or_default()
                );
            }
            Ok(())
        }
        "click" => {
            let target = line
                .strip_prefix("click")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage: click <ref | ocr:<text> | image:<path>>".to_string())?;
            let (step_args, rec_loc) = resolve_desktop_target(target, sessions)?;
            run_desktop_step(registry, "desktop.click", &step_args, sessions)?;
            events.push(RecordedEvent::DesktopClick {
                locator: rec_loc,
                button: None,
            });
            Ok(())
        }
        "type" => {
            let target = parts
                .next()
                .ok_or_else(|| "usage: type <ref | ocr:<text>> <text>".to_string())?;
            let text = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage: type <ref | ocr:<text>> <text>".to_string())?;
            let (mut step_args, rec_loc) = resolve_desktop_target(target, sessions)?;
            step_args["text"] = json!(text);
            run_desktop_step(registry, "desktop.type", &step_args, sessions)?;
            events.push(RecordedEvent::DesktopType {
                locator: rec_loc,
                text: text.to_string(),
                sensitive: false,
                secret_hint: None,
                value_hash: None,
            });
            Ok(())
        }
        "secret" => {
            let target = parts
                .next()
                .ok_or_else(|| "usage: secret <ref | ocr:<text>> <ENV_VAR>".to_string())?;
            let env_var = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage: secret <ref | ocr:<text>> <ENV_VAR>".to_string())?;
            let (_, rec_loc) = resolve_desktop_target(target, sessions)?;
            events.push(RecordedEvent::DesktopType {
                locator: rec_loc,
                text: String::new(),
                sensitive: true,
                secret_hint: Some(env_var.to_string()),
                value_hash: None,
            });
            Ok(())
        }
        "press" => {
            let key = line
                .strip_prefix("press")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage: press <key>".to_string())?;
            run_desktop_step(registry, "desktop.press", &json!({ "key": key }), sessions)?;
            events.push(RecordedEvent::DesktopPress {
                key: key.to_string(),
            });
            Ok(())
        }
        "wait" => {
            let target = line
                .strip_prefix("wait")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage: wait <ref | ocr:<text> | image:<path>>".to_string())?;
            let (step_args, rec_loc) = resolve_desktop_target(target, sessions)?;
            run_desktop_step(registry, "desktop.wait", &step_args, sessions)?;
            events.push(RecordedEvent::DesktopWait {
                locator: rec_loc,
                state: None,
            });
            Ok(())
        }
        _ => Err(format!("unknown recorder command `{verb}`")),
    }
}

fn resolve_desktop_target(
    target: &str,
    sessions: &mut Sessions,
) -> Result<(Value, RecordedDesktopLocator), String> {
    if let Some(ocr_text) = target.strip_prefix("ocr:") {
        let text = ocr_text.trim();
        if text.is_empty() {
            return Err("ocr: target requires non-empty text".to_string());
        }
        return Ok((
            json!({ "ocr": { "text": text } }),
            RecordedDesktopLocator {
                ocr: Some(text.to_string()),
                ..Default::default()
            },
        ));
    }
    if let Some(img_path) = target.strip_prefix("image:") {
        let path = img_path.trim();
        if path.is_empty() {
            return Err("image: target requires a PNG path".to_string());
        }
        return Ok((
            json!({ "image": { "path": path } }),
            RecordedDesktopLocator {
                image: Some(path.to_string()),
                ..Default::default()
            },
        ));
    }

    let (_kind, synth) = sessions
        .synthesize_ref(Some("desktop"), target)?
        .ok_or_else(|| format!("could not synthesize deterministic locator for ref `{target}`"))?;
    let within = synth
        .locator
        .get("within")
        .and_then(Value::as_object)
        .map(|w| RecordedDesktopWithin {
            automation_id: w
                .get("automation_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            role: w.get("role").and_then(Value::as_str).map(str::to_string),
            name: w.get("name").and_then(Value::as_str).map(str::to_string),
            text: w.get("text").and_then(Value::as_str).map(str::to_string),
            class_name: w
                .get("class_name")
                .and_then(Value::as_str)
                .map(str::to_string),
            nth: w.get("nth").and_then(Value::as_u64),
        });
    let rec = RecordedDesktopLocator {
        automation_id: synth
            .locator
            .get("automation_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        role: synth
            .locator
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_string),
        name: synth
            .locator
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        text: synth
            .locator
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        class_name: synth
            .locator
            .get("class_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        within,
        nth: synth.locator.get("nth").and_then(Value::as_u64),
        ocr: None,
        image: None,
    };
    Ok((synth.locator, rec))
}

fn run_desktop_step(
    registry: &Registry,
    action: &str,
    args: &Value,
    sessions: &mut Sessions,
) -> Result<Value, String> {
    let step = registry
        .get(action)
        .ok_or_else(|| format!("step `{action}` is not registered in this build"))?;
    step.validate(args)?;
    step.run(args, sessions)
        .map_err(|err| format!("{action} failed: {}", err.message()))
}
