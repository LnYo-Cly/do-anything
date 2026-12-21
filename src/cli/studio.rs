//! `da playground`, `da studio`, `da browser-bridge` and `da mcp`.

#[cfg(any(feature = "live-preview", feature = "mcp"))]
use super::*;

#[cfg(feature = "live-preview")]
pub(crate) fn dispatch_playground(
    format: OutputFormat,
    registry: &Registry,
    activated_plugins: &[String],
    args: PlaygroundArgs,
) -> ExitCode {
    use do_anything::playground::{PlaygroundConfig, PlaygroundServer};

    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config = PlaygroundConfig {
        sessions_dir: args
            .sessions_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR)),
        session_id: args.session,
        initial_url: args.url,
        connect: args.connect,
        headless: !args.headed,
        port: args.port,
        format: args.format,
        quality: args.quality,
        max_width: args.max_width,
        max_height: args.max_height,
        model_hook: resolved_models.hook,
        model: resolved_models.model,
        plugins: activated_plugins.to_vec(),
        base_directory,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }
    let mut server = match PlaygroundServer::start(config, registry.clone()) {
        Ok(server) => server,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da playground: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let announcement = server.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da playground listening on {}\n  Open UI:    {}\n  Session ID: {}\n  WebSocket:  {}\nPress Ctrl+C or close stdin to stop.\n",
            server.addr(),
            server.ui_url(),
            server.session_id(),
            server.ws_url(),
        ));
    }

    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    server.shutdown();
    DaExitCode::Success.into()
}

#[cfg(feature = "live-preview")]
pub(crate) fn dispatch_studio(
    format: OutputFormat,
    registry: &Registry,
    args: StudioArgs,
) -> ExitCode {
    use do_anything::studio::{StudioConfig, StudioServer, open_url_in_browser};
    use std::sync::atomic::{AtomicBool, Ordering};

    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    let workspace = args
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config = StudioConfig {
        workspace,
        initial_file: args.file,
        port: args.port,
        model_hook: resolved_models.hook,
        model: resolved_models.model,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }

    let mut server = match StudioServer::start(config, registry.clone()) {
        Ok(server) => server,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da studio: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let ui_url = server.ui_url();
    if !args.no_open {
        let _ = open_url_in_browser(&ui_url);
    }

    let announcement = server.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da studio listening on {}\n  Open UI:   {}\n  WebSocket: {}\nPress Ctrl+C or close stdin to stop.\n",
            server.addr(),
            ui_url,
            server.ws_url(),
        ));
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let ctrlc_flag = Arc::clone(&stopped);
    let _ = ctrlc::set_handler(move || {
        ctrlc_flag.store(true, Ordering::SeqCst);
    });

    let stdin_flag = Arc::clone(&stopped);
    let _ = std::thread::Builder::new()
        .name("da-studio-stdin".to_string())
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

    while !stopped.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(25));
    }
    server.shutdown();
    DaExitCode::Success.into()
}

#[cfg(feature = "live-preview")]
pub(crate) fn dispatch_browser_bridge(format: OutputFormat, args: BrowserBridgeArgs) -> ExitCode {
    use do_anything::browser_bridge::{BridgeServerConfig, BrowserBridgeServer};

    let config = BridgeServerConfig {
        port: args.port,
        token: args.token,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }
    let mut bridge = match BrowserBridgeServer::start(config) {
        Ok(bridge) => bridge,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da browser-bridge: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let announcement = bridge.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da browser-bridge listening on {}\n  Extension WS: {}\n  Pairing Token: {}\n  Connect URL:  {}\n  Env hint:     DA_BROWSER_CONNECT={}\nLoad `extensions/chrome-bridge/` in chrome://extensions, connect, then run `da`.\nPress Ctrl+C or close stdin to stop.\n",
            bridge.addr(),
            bridge.extension_ws_url(),
            bridge.token(),
            bridge.http_url(),
            bridge.http_url(),
        ));
    }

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

#[cfg(feature = "mcp")]
pub(crate) fn dispatch_mcp(
    registry: &Registry,
    activated_plugins: &[String],
    args: McpArgs,
) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    do_anything::mcp::serve(
        registry,
        do_anything::mcp::Options {
            sessions_dir: args
                .sessions_dir
                .unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR)),
            idle_timeout_ms: args.idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
            model_hook: resolved_models.hook,
            model: resolved_models.model,
            plugins: activated_plugins.to_vec(),
        },
    )
    .into()
}
