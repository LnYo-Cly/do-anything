//! `da session`, its daemon and its preview bridge.

use super::*;

pub(crate) fn run_session(
    format: OutputFormat,
    registry: &Registry,
    sessions_dir: Option<PathBuf>,
    idle_timeout_ms: Option<u64>,
    daemon: Option<&str>,
    session_plugins: &[String],
    action: SessionCommand,
) -> ExitCode {
    let sessions_dir = sessions_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR));
    let mut print_raw_yaml = false;

    #[allow(unused_variables)]
    let daemon_target = daemon.map(str::to_string).or_else(|| {
        std::env::var("DA_SESSION_DAEMON")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    let request = match action {
        #[cfg(feature = "live-preview")]
        SessionCommand::Daemon(args) => {
            return run_session_daemon(
                format,
                registry,
                sessions_dir,
                idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
                args.port,
                session_plugins,
            );
        }
        SessionCommand::Start(args) => {
            let args = *args;
            let parsed_observe = match session::parse_observe_specs(&args.observe, registry) {
                Ok(items) => items,
                Err(message) => return session_usage_error(format, &message),
            };
            let resolved_models = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            SessionRequest::Start {
                sessions_dir,
                idle_timeout_ms: idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
                observe: parsed_observe,
                model_hook: resolved_models.hook,
                model: resolved_models.model,
                plugins: session_plugins.to_vec(),
                preview_frames: args.preview_frames,
            }
        }
        SessionCommand::Pause { id, reason } => SessionRequest::Pause {
            sessions_dir,
            id,
            reason,
        },
        SessionCommand::Resume { id } => SessionRequest::Resume { sessions_dir, id },
        #[cfg(feature = "live-preview")]
        SessionCommand::PreviewBridge(args) => {
            return run_preview_bridge(sessions_dir, *args, format);
        }
        SessionCommand::Step(args) => {
            let args = *args;
            let step_input = match resolve_step_input(
                args.action,
                args.use_step,
                args.args,
                args.with,
                args.step,
                args.file,
                args.save,
            ) {
                Ok(input) => input,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Step {
                sessions_dir,
                id: args.id,
                base_directory,
                step: step_input,
            }
        }
        SessionCommand::Snapshot(args) => {
            let args = *args;
            SessionRequest::Snapshot {
                sessions_dir,
                id: args.id,
                scope_ref: args.scope_ref,
                max_depth: args.max_depth,
                max_nodes: args.max_nodes,
            }
        }
        SessionCommand::SelectRef(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            if (args.with.is_some() || !args.args.is_empty() || !args.save.is_empty())
                && args.act.is_none()
            {
                return session_usage_error(
                    format,
                    "`--with`, `--arg`, and `--save` on `select-ref` require `--act <STEP>`",
                );
            }
            let act_spec = args.act.map(|action| SelectRefAction {
                action,
                with_raw: args.with,
                args: args.args,
                save: args.save,
            });
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::SelectRef(SelectRefRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                scope_ref: args.scope_ref,
                max_depth: args.max_depth,
                max_nodes: args.max_nodes,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
                act: act_spec,
            })
        }
        SessionCommand::Locate(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Locate(LocateRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                coord_mode,
                deep_think: args.deep_think,
                som: args.som,
                timeout_ms,
                click: args.click,
            })
        }
        SessionCommand::Judge(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Judge(JudgeRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                rubric: args.rubric,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::Extract(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_schema = match parse_optional_session_json(args.schema, "--schema") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Extract(ExtractRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                schema: parsed_schema,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                save: args.save,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::Act(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            ActRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                goal: args.goal,
                max_steps: args.max_steps,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                som: args.som,
                coord_mode,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            }
            .with_options(ActOptions {
                hybrid: args.hybrid,
                constraints: args.constraints,
                verify_before_done: args.verify_before_done,
                mask_inputs: args.mask_inputs,
                allow_unmasked: args.allow_unmasked,
                roi_zoom: args.roi_zoom,
            })
        }
        SessionCommand::Replay(args) => {
            let args = *args;
            let on_failure = match ReplayOnFailure::parse(&args.on_failure) {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Replay(ReplayRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                case_path: args.case,
                vars: args.vars,
                vars_files: args.vars_files,
                from_step: args.from_step,
                until_step: args.until_step,
                on_failure,
                heal_max_steps: args.heal_max_steps,
                screenshot: args.screenshot,
                som: args.som,
                coord_mode,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::WaitFor(args) => {
            let args = *args;
            let resolved_models = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                assertion: args.assertion,
                timeout_ms: args.timeout_ms,
                interval_ms: args.interval_ms,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                call_timeout_ms: args.call_timeout_ms,
            })
        }
        SessionCommand::FreezeContext(args) => {
            let args = *args;
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::FreezeContext {
                sessions_dir,
                id: args.id,
                base_directory,
                screenshot: !args.no_screenshot,
            }
        }
        SessionCommand::UnfreezeContext { id } => {
            SessionRequest::UnfreezeContext { sessions_dir, id }
        }
        SessionCommand::Export(args) => {
            let args = *args;
            print_raw_yaml = args.yaml || (format == OutputFormat::Text && args.out.is_none());
            SessionRequest::Export {
                sessions_dir,
                id: args.id,
                options: ExportOptions {
                    case_name: args.name,
                    include_reads: args.include_reads,
                },
                out_path: args.out,
            }
        }
        SessionCommand::Stop { id } => SessionRequest::Stop { sessions_dir, id },
        SessionCommand::List => SessionRequest::List {
            sessions_dir,
            idle_override_ms: idle_timeout_ms,
        },
    };

    let response = match daemon_endpoint(&daemon_target) {
        #[cfg(feature = "live-preview")]
        Some(Ok(endpoint)) => match send_request_to_daemon(&endpoint, request, registry) {
            Ok(response) => response,
            Err(message) => return session_usage_error(format, &message),
        },
        Some(Err(message)) => return session_usage_error(format, &message),
        // Without `live-preview` the daemon endpoint always reports an error above,
        // so this arm is only reached for the standalone (no `--daemon`) path.
        _ => session::handle(request, registry),
    };
    if print_raw_yaml
        && response.exit_code == DaExitCode::Success
        && let Some(yaml) = &response.raw_yaml
    {
        let _ = write_stdout(yaml);
    } else if format == OutputFormat::Text
        && let Some(text) = &response.raw_text
    {
        let _ = write_stdout(text);
    } else if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{}\n", response.payload));
    } else {
        let rendered = serde_json::to_string_pretty(&response.payload)
            .unwrap_or_else(|_| response.payload.to_string());
        let _ = write_stdout(&format!("{rendered}\n"));
    }
    response.exit_code.into()
}

#[cfg(feature = "live-preview")]
pub(crate) fn daemon_endpoint(
    target: &Option<String>,
) -> Option<Result<daemon::DaemonEndpoint, String>> {
    target
        .as_deref()
        .map(|raw| daemon::DaemonEndpoint::parse(raw, None))
}

#[cfg(not(feature = "live-preview"))]
pub(crate) fn daemon_endpoint(target: &Option<String>) -> Option<Result<(), String>> {
    target.as_ref().map(|_| {
        Err(
            "this build was compiled without the `live-preview` feature; rebuild with `--features live-preview` to use `--daemon`"
                .to_string(),
        )
    })
}

#[cfg(feature = "live-preview")]
pub(crate) fn send_request_to_daemon(
    endpoint: &daemon::DaemonEndpoint,
    request: SessionRequest,
    registry: &Registry,
) -> Result<session::SessionResponse, String> {
    use serde_json::{Value, json};

    let (method, path, body) = match request {
        SessionRequest::Start {
            idle_timeout_ms,
            observe,
            model_hook,
            model,
            preview_frames,
            ..
        } => (
            "POST",
            "/start",
            json!({
                "idle_timeout_ms": idle_timeout_ms,
                "observe": observe,
                "model_hook": model_hook,
                "model": model,
                "preview_frames": preview_frames,
            }),
        ),
        SessionRequest::Step { id, step, .. } => (
            "POST",
            "/step",
            daemon::step_input_request(&id, step, registry)?,
        ),
        SessionRequest::Snapshot {
            id,
            scope_ref,
            max_depth,
            max_nodes,
            ..
        } => (
            "POST",
            "/snapshot",
            json!({
                "id": id,
                "ref": scope_ref,
                "max_depth": max_depth,
                "max_nodes": max_nodes,
            }),
        ),
        SessionRequest::Pause { id, reason, .. } => {
            ("POST", "/pause", json!({ "id": id, "reason": reason }))
        }
        SessionRequest::Resume { id, .. } => ("POST", "/resume", json!({ "id": id })),
        SessionRequest::Export {
            id,
            options,
            out_path,
            ..
        } => (
            "POST",
            "/export",
            json!({
                "id": id,
                "case_name": options.case_name,
                "include_reads": options.include_reads,
                "out": out_path.map(|path| {
                    let absolute = if path.is_absolute() {
                        path
                    } else {
                        std::env::current_dir()
                            .map(|cwd| cwd.join(&path))
                            .unwrap_or(path)
                    };
                    absolute.to_string_lossy().into_owned()
                }),
            }),
        ),
        SessionRequest::Stop { id, .. } => ("POST", "/stop", json!({ "id": id })),
        SessionRequest::List { .. } => ("GET", "/list", Value::Null),
        _ => {
            return Err(
                "`da session --daemon` supports start, step, snapshot, pause, resume, export, stop, and list; omit `--daemon` for this command"
                    .to_string(),
            );
        }
    };
    let body = if method == "GET" { None } else { Some(&body) };
    let reply = endpoint.request(method, path, body)?;
    let exit_code = match reply.exit_code {
        Some(0) => DaExitCode::Success,
        Some(1) => DaExitCode::TestFailure,
        Some(2) => DaExitCode::Usage,
        Some(3) => DaExitCode::InvalidCase,
        Some(4) => DaExitCode::Environment,
        Some(5) => DaExitCode::Timeout,
        Some(9) => DaExitCode::NotImplemented,
        Some(130) => DaExitCode::Interrupted,
        Some(_) | None if reply.is_success() => DaExitCode::Success,
        Some(_) | None => DaExitCode::Environment,
    };
    let raw_yaml = reply
        .payload
        .get("yaml")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(session::SessionResponse {
        exit_code,
        payload: reply.payload,
        raw_yaml,
        raw_text: None,
    })
}

#[cfg(feature = "live-preview")]
pub(crate) fn run_session_daemon(
    format: OutputFormat,
    registry: &Registry,
    sessions_dir: PathBuf,
    idle_timeout_ms: u64,
    port: u16,
    session_plugins: &[String],
) -> ExitCode {
    use do_anything::session::daemon::{DaemonConfig, SessionDaemon};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    let config = DaemonConfig {
        sessions_dir,
        idle_timeout_ms,
        port,
        plugins: session_plugins.to_vec(),
    };
    if let Err(message) = config.validate() {
        return session_usage_error(format, &message);
    }
    let mut daemon = match SessionDaemon::start(config, registry.clone()) {
        Ok(daemon) => daemon,
        Err(message) => {
            if format == OutputFormat::Json {
                let err =
                    json!({ "ok": false, "error": { "kind": "environment", "message": message } });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da session daemon: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };
    let announcement = daemon.announcement_json();
    let _ = write_stdout(&format!("{announcement}\n"));

    let stopped = Arc::new(AtomicBool::new(false));
    let ctrlc_flag = Arc::clone(&stopped);
    let _ = ctrlc::set_handler(move || {
        ctrlc_flag.store(true, Ordering::SeqCst);
    });
    let stdin_flag = Arc::clone(&stopped);
    let _ = std::thread::Builder::new()
        .name("da-session-daemon-stdin".to_string())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        stdin_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    while !stopped.load(Ordering::SeqCst) && !daemon.shutdown_requested() {
        std::thread::sleep(Duration::from_millis(25));
    }
    let report = daemon.shutdown();
    if !report.errors.is_empty() {
        for error in &report.errors {
            let _ = write_stderr(&format!("da session daemon: {error}\n"));
        }
        return DaExitCode::Environment.into();
    }
    DaExitCode::Success.into()
}

pub(crate) fn session_usage_error(format: OutputFormat, message: &str) -> ExitCode {
    if format == OutputFormat::Json {
        let err = serde_json::json!({
            "ok": false,
            "error": { "kind": "usage", "message": message }
        });
        let _ = write_stdout(&format!("{err}\n"));
    } else {
        let _ = write_stderr(&format!("error: {message}\n"));
    }
    DaExitCode::Usage.into()
}

#[cfg(feature = "live-preview")]
pub(crate) fn run_preview_bridge(
    sessions_dir: PathBuf,
    args: SessionPreviewBridgeArgs,
    format: OutputFormat,
) -> ExitCode {
    use do_anything::session::live_preview::{BridgeConfig, LivePreviewBridge};

    let config = BridgeConfig {
        sessions_dir,
        session_id: args.id,
        port: args.port,
        format: args.format,
        quality: args.quality,
        max_width: args.max_width,
        max_height: args.max_height,
    };
    if let Err(message) = config.validate() {
        return session_usage_error(format, &message);
    }
    let mut bridge = match LivePreviewBridge::start(config) {
        Ok(bridge) => bridge,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("error: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };
    let announcement = bridge.announcement_json();
    let _ = write_stdout(&format!("{announcement}\n"));
    // Keep serving until the parent host closes stdin (or the process receives SIGINT/SIGTERM).
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    bridge.shutdown();
    DaExitCode::Success.into()
}
