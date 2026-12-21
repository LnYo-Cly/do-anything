//! `da record` and `da update`.

use super::*;

pub(crate) fn dispatch_record(
    default_output: OutputFormat,
    // `registry` is only consumed when the `desktop` feature is compiled in; kept unconditionally to keep one dispatch signature.
    #[allow(unused_variables)] registry: &Registry,
    args: RecordArgs,
) -> ExitCode {
    let has_from_events = args.from_events.is_some();
    let has_contexts = !args.context.is_empty();
    let has_browser = args.url.is_some() || has_contexts;
    let has_desktop = args.desktop_live
        || !args.desktop.is_empty()
        || args.desktop_title.is_some()
        || args.desktop_process.is_some();
    let is_mixed_live = has_browser && args.desktop_live;

    if !has_from_events && !has_browser && !has_desktop {
        return usage_error(
            "choose one recording source: `--url <URL>`, `--context <NAME>=<SPEC>`, `--from-events <FILE>`, `--desktop-live` (optionally combined with `--url`/`--context` for unified mixed recording), or `--desktop <CMD>` / `--desktop-title <TEXT>`",
        );
    }
    if has_from_events && (has_browser || has_desktop) {
        return usage_error(
            "cannot combine `--from-events` with live browser (`--url`/`--context`) or desktop (`--desktop*`) flags",
        );
    }
    if has_browser && has_desktop && !args.desktop_live {
        return usage_error(
            "add `--desktop-live` to combine browser (`--url`/`--context`) with native desktop recording; legacy terminal-REPL `--desktop` cannot be combined with browser flags",
        );
    }
    if has_contexts && (args.url.is_some() || args.connect.is_some() || args.profile.is_some()) {
        return usage_error(
            "cannot combine `--context` with top-level `--url`, `--connect`, or `--profile`",
        );
    }
    if args.capture_network.is_some() && !has_browser {
        return usage_error(
            "`--capture-network` can only be used with browser or mixed recording (`--url` or `--context`)",
        );
    }

    let result: Result<record::RecordResult, String> = if let Some(events_path) = args.from_events {
        record::record_from_events_file(&events_path, args.name.as_deref(), args.out.as_deref())
    } else if is_mixed_live {
        let mut parsed_contexts = Vec::with_capacity(args.context.len());
        for raw in &args.context {
            match record::parse_context_spec(raw) {
                Ok(spec) => parsed_contexts.push(spec),
                Err(message) => return usage_error(&message),
            }
        }
        if !parsed_contexts.is_empty()
            && let Err(message) = record::validate_context_specs(&parsed_contexts)
        {
            return usage_error(&message);
        }
        let mut scope = record::desktop_live::DesktopScopeFilter::default();
        if args.desktop_title.is_some() || args.desktop_process.is_some() {
            scope
                .allow_targets
                .push(record::desktop_live::DesktopWindowTarget {
                    hwnd: None,
                    executable: args.desktop_process,
                    title_contains: args.desktop_title,
                });
        }
        record::mixed::record_mixed(&record::mixed::MixedRecordOptions {
            url: args.url.unwrap_or_default(),
            contexts: parsed_contexts,
            connect: args.connect,
            profile: args.profile,
            capture_network: args.capture_network,
            headless: args.headless,
            keep_open: args.keep_open,
            desktop_launch: args.desktop,
            desktop_scope: scope,
            case_name: args.name,
            out_path: args.out,
            max_events: args.max_events,
            timeout_ms: args.timeout_ms,
            quiet: default_output == OutputFormat::Json,
            ..record::mixed::MixedRecordOptions::default()
        })
    } else if has_browser {
        let mut parsed_contexts = Vec::with_capacity(args.context.len());
        for raw in &args.context {
            match record::parse_context_spec(raw) {
                Ok(spec) => parsed_contexts.push(spec),
                Err(message) => return usage_error(&message),
            }
        }
        if !parsed_contexts.is_empty()
            && let Err(message) = record::validate_context_specs(&parsed_contexts)
        {
            return usage_error(&message);
        }
        #[cfg(feature = "browser")]
        {
            record::browser::record_browser(&record::browser::BrowserRecordOptions {
                url: args.url.unwrap_or_default(),
                contexts: parsed_contexts,
                case_name: args.name,
                out_path: args.out,
                connect: args.connect,
                profile: args.profile,
                capture_network: args.capture_network,
                headless: args.headless,
                max_events: args.max_events,
                timeout_ms: args.timeout_ms,
                keep_open: args.keep_open,
                quiet: default_output == OutputFormat::Json,
                ..record::browser::BrowserRecordOptions::default()
            })
        }
        #[cfg(not(feature = "browser"))]
        {
            let _ = parsed_contexts;
            Err("browser recording requires the `browser` feature in this build".to_string())
        }
    } else if args.desktop_live {
        let mut scope = record::desktop_live::DesktopScopeFilter::default();
        if args.desktop_title.is_some() || args.desktop_process.is_some() {
            scope
                .allow_targets
                .push(record::desktop_live::DesktopWindowTarget {
                    hwnd: None,
                    executable: args.desktop_process,
                    title_contains: args.desktop_title,
                });
        }
        record::desktop_live::record_desktop_live(&record::desktop_live::DesktopLiveOptions {
            launch_command: args.desktop,
            scope,
            case_name: args.name,
            out_path: args.out,
            max_events: args.max_events,
            timeout_ms: args.timeout_ms,
            quiet: default_output == OutputFormat::Json,
            ..record::desktop_live::DesktopLiveOptions::default()
        })
    } else {
        #[cfg(feature = "desktop")]
        {
            record::desktop::record_desktop(
                registry,
                &record::desktop::DesktopRecordOptions {
                    command: args.desktop,
                    title_contains: args.desktop_title,
                    process_name: args.desktop_process,
                    case_name: args.name,
                    out_path: args.out,
                    quiet: default_output == OutputFormat::Json,
                },
            )
        }
        #[cfg(not(feature = "desktop"))]
        {
            Err("desktop recording requires the `desktop` feature in this build".to_string())
        }
    };

    match result {
        Ok(recorded) => {
            match default_output {
                OutputFormat::Json => {
                    let mut payload = serde_json::json!({
                        "ok": true,
                        "case_name": recorded.case_name,
                        "raw_events": recorded.raw_events,
                        "step_count": recorded.step_count,
                        "output_path": recorded.output_path,
                        "required_env_vars": recorded.required_env_vars,
                        "yaml": recorded.yaml,
                    });
                    if let Some(net_path) = &recorded.network_capture_path
                        && let Some(obj) = payload.as_object_mut()
                    {
                        obj.insert(
                            "network_capture_path".to_string(),
                            serde_json::json!(net_path),
                        );
                        obj.insert(
                            "captured_requests".to_string(),
                            serde_json::json!(recorded.captured_requests),
                        );
                    }
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    if let Some(path) = &recorded.output_path {
                        let _ = write_stdout(&format!(
                            "Recorded {} step(s) (from {} event(s)) -> {}\n",
                            recorded.step_count,
                            recorded.raw_events,
                            path.display()
                        ));
                        if let Some(net_path) = &recorded.network_capture_path {
                            let _ = write_stdout(&format!(
                                "Captured {} network request(s) -> {}\n",
                                recorded.captured_requests,
                                net_path.display()
                            ));
                        }
                        if !recorded.required_env_vars.is_empty() {
                            let _ = write_stdout(&format!(
                                "Masked secrets via env vars: {}\n",
                                recorded.required_env_vars.join(", ")
                            ));
                        }
                    } else {
                        let _ = write_stdout(&recorded.yaml);
                    }
                }
            }
            DaExitCode::Success.into()
        }
        Err(message) => {
            match default_output {
                OutputFormat::Json => {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": message,
                    });
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stderr(&format!("da record: {message}\n"));
                }
            }
            DaExitCode::Environment.into()
        }
    }
}

pub(crate) fn dispatch_update(default_output: OutputFormat, args: UpdateArgs) -> ExitCode {
    let mut options = UpdateOptions {
        check_only: args.check,
        version: args.version,
        force: args.force,
        ..UpdateOptions::default()
    };
    if let Some(download_url) = args.download_url {
        options.download_url = download_url;
    }
    if let Some(releases_url) = args.releases_url {
        options.releases_url = releases_url;
    }

    match update::run_update(&options) {
        Ok(outcome) => {
            match default_output {
                OutputFormat::Json => {
                    let line =
                        serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stdout(&format!("{}\n", outcome.message));
                }
            }
            DaExitCode::Success.into()
        }
        Err(error) => {
            match default_output {
                OutputFormat::Json => {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": {
                            "kind": error.kind.as_str(),
                            "message": error.message,
                        }
                    });
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stderr(&format!("da update: {}\n", error.message));
                }
            }
            error.exit_code().into()
        }
    }
}
