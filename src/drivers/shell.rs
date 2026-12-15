//! Opt-in stateful `shell.*` steps (`shell.exec`, `shell.reset`) for sandboxed
//! automation workflows.
//!
//! Unlike `cli.run`, which intentionally starts a program directly without a
//! shell, `shell.exec` invokes the platform shell (`bash` / `/bin/sh` on Unix;
//! `pwsh` / `powershell` / `cmd` on Windows) so commands can use pipes,
//! redirects, globs, and chaining while persisting working directory (`cwd`)
//! and exported environment variable deltas across sequential steps in a
//! [`ShellSession`].
//!
//! State transitions (`cwd` and environment deltas) are captured through a
//! private per-invocation temporary state file cleaned up on drop rather than
//! stdout sentinel markers, so `stdout` and `stderr` remain completely free of
//! marker noise even when output is binary or truncated by `max_output_bytes`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Child;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use process_wrap::std::{ChildWrapper, CommandWrap, JobObject, KillOnDrop};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
#[cfg(not(windows))]
use wait_timeout::ChildExt;

use crate::core::paths;
use crate::core::registry::{
    Registry, SessionDefinition, StepDefinition, StepError, disallow_retry, no_lint_warnings,
};
use crate::core::session::{Evidence, Session, Sessions};

/// Session kind shared by `shell.*` steps.
pub const SESSION_KIND: &str = "shell";

/// Name of the shell execution step.
pub const EXEC_STEP_NAME: &str = "shell.exec";

/// Name of the shell state reset step.
pub const RESET_STEP_NAME: &str = "shell.reset";

/// All step names registered by this module.
pub const STEP_NAMES: [&str; 2] = [EXEC_STEP_NAME, RESET_STEP_NAME];

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;
const READ_CHUNK: usize = 8 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const QUICK_PIPE_SETTLE: Duration = Duration::from_millis(50);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HISTORY_ENTRIES: usize = 16;
const MAX_EVIDENCE_BYTES_PER_STREAM: usize = 65_536;

#[cfg(unix)]
const GRACEFUL_TERM_CAP: Duration = Duration::from_millis(250);
#[cfg(unix)]
const KILL_HELPER_TIMEOUT: Duration = Duration::from_secs(2);

const STATE_FILE_ENV_VAR: &str = "__DA_SHELL_STATE_FILE";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Registers the `shell.*` steps, detachable session handler, and argument
/// redactor.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    let exec_schema = serde_json::to_value(schema_for!(ShellExecArgs))
        .map_err(|error| format!("could not build the schema of `{EXEC_STEP_NAME}`: {error}"))?;
    let mut reset_schema = serde_json::to_value(schema_for!(ShellResetArgs))
        .map_err(|error| format!("could not build the schema of `{RESET_STEP_NAME}`: {error}"))?;
    if let Value::Object(entries) = &mut reset_schema {
        entries
            .entry("properties".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }

    registry.register_session(SessionDefinition {
        kind: SESSION_KIND,
        reattach: reattach_session,
        dispose_handle: dispose_session_handle,
    })?;

    registry.register(StepDefinition {
        name: EXEC_STEP_NAME,
        description: "Runs a shell command with session-persistent working directory and environment, returning `exit_code`, `stdout`, `stderr`, `cwd`, `truncated`, and `duration_ms`.",
        args_schema: exec_schema,
        validate: validate_exec,
        check_retry: disallow_retry,
        lint_warnings: no_lint_warnings,
        run: run_exec,
    })?;

    registry.register(StepDefinition {
        name: RESET_STEP_NAME,
        description: "Resets the shell session working directory and persisted environment back to initial defaults, returning `reset` and `cwd`.",
        args_schema: reset_schema,
        validate: validate_reset,
        check_retry: disallow_retry,
        lint_warnings: no_lint_warnings,
        run: run_reset,
    })?;

    registry.register_arg_redactor(EXEC_STEP_NAME, redact_exec_args)?;
    Ok(())
}

/// Arguments of `shell.exec`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShellExecArgs {
    /// Shell command string to execute (supports pipes, redirects, globs, and chaining).
    #[schemars(extend("minLength" = 1))]
    command: String,
    /// Optional working directory override for this command. Relative paths resolve
    /// against the current shell session directory without clobbering it.
    #[serde(default)]
    cwd: Option<PathBuf>,
    /// Optional per-call environment variable overrides added for this command.
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Optional UTF-8 text written to the command's standard input.
    #[serde(default)]
    stdin: Option<String>,
    /// Timeout for the command, in milliseconds. Defaults to 30000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// Maximum captured bytes per stream (`stdout` and `stderr` independently).
    /// Defaults to 65536.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_max_output_bytes")]
    max_output_bytes: usize,
    /// Optional shell executable override (for example `bash`, `/bin/sh`, `pwsh`,
    /// `powershell`, or `cmd`).
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    shell: Option<String>,
}

/// Arguments of `shell.reset`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShellResetArgs {}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_max_output_bytes() -> usize {
    DEFAULT_MAX_OUTPUT_BYTES
}

fn parse<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|error| format!("invalid arguments: {error}"))
}

fn check_exec(args: &ShellExecArgs) -> Result<(), String> {
    if args.command.is_empty() {
        return Err("invalid arguments: `command` must not be empty".to_string());
    }
    if args.timeout_ms == 0 {
        return Err("invalid arguments: `timeout_ms` must be at least 1".to_string());
    }
    if args.max_output_bytes == 0 {
        return Err("invalid arguments: `max_output_bytes` must be at least 1".to_string());
    }
    if let Some(shell) = &args.shell
        && shell.is_empty()
    {
        return Err("invalid arguments: `shell` must not be empty".to_string());
    }
    Ok(())
}

fn validate_exec(args: &Value) -> Result<(), String> {
    check_exec(&parse::<ShellExecArgs>(args)?)
}

fn validate_reset(args: &Value) -> Result<(), String> {
    let _: ShellResetArgs = parse(args)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ShellSessionHandle {
    initial_cwd: PathBuf,
    cwd: PathBuf,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    unset_env: BTreeSet<String>,
    #[serde(default)]
    shell_bin: Option<String>,
}

struct CommandLog {
    command_redacted: String,
    cwd: String,
    exit_code: Option<i32>,
    duration_ms: u64,
    truncated: bool,
    stdout: String,
    stderr: String,
}

/// Per-case / per-session persistent shell state (`cwd`, exported env deltas,
/// and cached default shell binary).
struct ShellSession {
    initial_cwd: PathBuf,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    unset_env: BTreeSet<String>,
    shell_bin: Option<String>,
    history: VecDeque<CommandLog>,
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

fn normalize_initial_cwd(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        fs::canonicalize(&path)
            .map(|canon| strip_windows_verbatim_prefix(&canon))
            .unwrap_or(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

impl ShellSession {
    fn new() -> Result<Self, String> {
        let initial_cwd = std::env::current_dir()
            .map(normalize_initial_cwd)
            .map_err(|error| format!("could not determine current working directory: {error}"))?;
        Ok(Self {
            cwd: initial_cwd.clone(),
            initial_cwd,
            env: BTreeMap::new(),
            unset_env: BTreeSet::new(),
            shell_bin: None,
            history: VecDeque::new(),
        })
    }

    fn reset(&mut self) -> PathBuf {
        self.cwd = self.initial_cwd.clone();
        self.env.clear();
        self.unset_env.clear();
        self.shell_bin = None;
        self.cwd.clone()
    }

    fn resolve_shell(&mut self, override_shell: Option<&str>) -> String {
        if let Some(explicit) = override_shell {
            return explicit.to_string();
        }
        if let Some(cached) = &self.shell_bin {
            return cached.clone();
        }
        let detected = detect_default_shell();
        self.shell_bin = Some(detected.clone());
        detected
    }

    fn record_history(&mut self, entry: CommandLog) {
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }

    fn apply_env_delta(&mut self, delta: &EnvDelta) {
        for (key, value) in &delta.set {
            remove_env_key(&mut self.env, key);
            remove_unset_key(&mut self.unset_env, key);
            self.env.insert(key.clone(), value.clone());
        }
        for key in &delta.unset {
            remove_env_key(&mut self.env, key);
            insert_unset_key(&mut self.unset_env, key);
        }
    }
}

impl Session for ShellSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if self.history.is_empty() {
            return Ok(Vec::new());
        }
        let mut log = String::new();
        for (index, entry) in self.history.iter().enumerate() {
            if index > 0 {
                log.push('\n');
            }
            let code = entry
                .exit_code
                .map_or_else(|| "signal".to_string(), |c| c.to_string());
            log.push_str(&format!(
                "--- shell.exec #{} (exit={}, duration={}ms, truncated={}, cwd={}) ---\n$ {}\n",
                index + 1,
                code,
                entry.duration_ms,
                entry.truncated,
                entry.cwd,
                entry.command_redacted
            ));
            if !entry.stdout.is_empty() {
                log.push_str("[stdout]\n");
                log.push_str(&entry.stdout);
                if !entry.stdout.ends_with('\n') {
                    log.push('\n');
                }
            }
            if !entry.stderr.is_empty() {
                log.push_str("[stderr]\n");
                log.push_str(&entry.stderr);
                if !entry.stderr.ends_with('\n') {
                    log.push('\n');
                }
            }
        }
        let file = Evidence::text("commands.log", log)
            .map_err(|error| format!("could not attach shell evidence: {error}"))?;
        Ok(vec![file])
    }

    fn detach(&mut self) -> Result<Option<Value>, String> {
        let handle = ShellSessionHandle {
            initial_cwd: self.initial_cwd.clone(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            unset_env: self.unset_env.clone(),
            shell_bin: self.shell_bin.clone(),
        };
        serde_json::to_value(handle)
            .map(Some)
            .map_err(|error| format!("failed to serialize shell session handle: {error}"))
    }
}

fn reattach_session(handle: &Value) -> Result<Box<dyn Session>, String> {
    let parsed: ShellSessionHandle = serde_json::from_value(handle.clone())
        .map_err(|error| format!("invalid shell session handle: {error}"))?;
    Ok(Box::new(ShellSession {
        initial_cwd: parsed.initial_cwd,
        cwd: parsed.cwd,
        env: parsed.env,
        unset_env: parsed.unset_env,
        shell_bin: parsed.shell_bin,
        history: VecDeque::new(),
    }))
}

fn dispose_session_handle(_handle: &Value) -> Result<(), String> {
    Ok(())
}

fn run_reset(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let _: ShellResetArgs = parse(args).map_err(StepError::InvalidArguments)?;
    let session = sessions
        .get_or_create::<ShellSession>(SESSION_KIND, ShellSession::new)
        .map_err(StepError::Environment)?;
    let cwd = session.reset();
    Ok(json!({
        "reset": true,
        "cwd": paths::display(&cwd),
    }))
}

fn run_exec(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ShellExecArgs = parse(args).map_err(StepError::InvalidArguments)?;
    check_exec(&args).map_err(StepError::InvalidArguments)?;

    let session = sessions
        .get_or_create::<ShellSession>(SESSION_KIND, ShellSession::new)
        .map_err(StepError::Environment)?;

    let start_cwd = match &args.cwd {
        Some(dir) if dir.is_absolute() => dir.clone(),
        Some(dir) => session.cwd.join(dir),
        None => session.cwd.clone(),
    };
    validate_cwd(&start_cwd)?;

    let shell_bin = session.resolve_shell(args.shell.as_deref());
    let flavor = detect_shell_flavor(&shell_bin);

    let launch_env = build_launch_env(&session.env, &session.unset_env, &args.env);
    let state_file = TempFile::create("state", "dat")?;
    let marker = next_marker();

    let (mut command, _batch_file) =
        build_shell_command(&shell_bin, flavor, &args.command, &marker)?;
    command
        .env_clear()
        .envs(&launch_env)
        .env(STATE_FILE_ENV_VAR, state_file.path())
        .current_dir(&start_cwd)
        .stdin(if args.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let started = Instant::now();
    let mut child = spawn_child(command, &shell_bin)?;
    let pid = child.id();
    let (stdin_pipe, stdout_pipe, stderr_pipe) = take_child_pipes(&mut child);

    let stdout_reader =
        stdout_pipe.map(|pipe| BoundedStreamReader::spawn(pipe, args.max_output_bytes));
    let stderr_reader =
        stderr_pipe.map(|pipe| BoundedStreamReader::spawn(pipe, args.max_output_bytes));

    if let (Some(input), Some(mut pipe)) = (&args.stdin, stdin_pipe) {
        let input = input.clone().into_bytes();
        thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }

    let timeout = Duration::from_millis(args.timeout_ms);
    let mut exit_status = match wait_for_leader(&mut child, timeout) {
        Ok(Some(status)) => Some(status),
        Ok(None) => {
            let mut killed_status = None;
            let _ = terminate_process_tree(&mut child, &mut killed_status, pid, KILL_TIMEOUT);
            let _ = stdout_reader.map(BoundedStreamReader::finish);
            let _ = stderr_reader.map(BoundedStreamReader::finish);
            return Err(StepError::Timeout(format!(
                "`{EXEC_STEP_NAME}` did not finish within {} ms and its process tree was terminated; increase `timeout_ms` or check that the command does not wait for input",
                args.timeout_ms
            )));
        }
        Err(error) => {
            let mut killed_status = None;
            let _ = terminate_process_tree(&mut child, &mut killed_status, pid, KILL_TIMEOUT);
            let _ = stdout_reader.map(BoundedStreamReader::finish);
            let _ = stderr_reader.map(BoundedStreamReader::finish);
            return Err(StepError::Environment(format!(
                "could not wait for shell `{shell_bin}`: {error}"
            )));
        }
    };

    // Give output reader threads a short window to observe natural pipe EOF.
    // If any backgrounded descendant still holds a pipe open or stays alive
    // after the shell exits, terminate the process tree so nothing leaks or
    // stalls the step.
    let pipes_closed = wait_for_readers_closed(
        stdout_reader.as_ref(),
        stderr_reader.as_ref(),
        QUICK_PIPE_SETTLE,
    );
    cleanup_post_exit_descendants(&mut child, &mut exit_status, pid, !pipes_closed);

    let stdout_capture = stdout_reader
        .map(BoundedStreamReader::finish)
        .unwrap_or_default();
    let stderr_capture = stderr_reader
        .map(BoundedStreamReader::finish)
        .unwrap_or_default();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let truncated = stdout_capture.truncated || stderr_capture.truncated;
    let stdout = decode_bounded_utf8(&stdout_capture.bytes, stdout_capture.truncated);
    let stderr = decode_bounded_utf8(&stderr_capture.bytes, stderr_capture.truncated);

    let captured_state = fs::read(state_file.path())
        .ok()
        .and_then(|bytes| parse_state_file(&bytes, &marker));

    let final_cwd = if let Some(state) = captured_state {
        session.apply_env_delta(&state.env_delta);
        let resolved_cwd = state.cwd.unwrap_or_else(|| start_cwd.clone());
        if args.cwd.is_none() {
            session.cwd = resolved_cwd.clone();
        }
        resolved_cwd
    } else {
        start_cwd
    };

    let exit_code = exit_status.and_then(|status| status.code());
    let cwd_display = paths::display(&final_cwd);

    // Avoid slicing raw captured streams in failure-bundle history: a slice
    // across a `${env:NAME}` secret could leave an unredacted fragment.
    let evidence_stdout = if stdout_capture.truncated
        || stdout.len() > MAX_EVIDENCE_BYTES_PER_STREAM
    {
        "[... stdout truncated or exceeded evidence limit; omitted to prevent secret fragmentation ...]"
            .to_string()
    } else {
        stdout.clone()
    };
    let evidence_stderr = if stderr_capture.truncated
        || stderr.len() > MAX_EVIDENCE_BYTES_PER_STREAM
    {
        "[... stderr truncated or exceeded evidence limit; omitted to prevent secret fragmentation ...]"
            .to_string()
    } else {
        stderr.clone()
    };
    session.record_history(CommandLog {
        command_redacted: redact_command_string(&args.command, false),
        cwd: cwd_display.clone(),
        exit_code,
        duration_ms,
        truncated,
        stdout: evidence_stdout,
        stderr: evidence_stderr,
    });

    let mut result = Map::new();
    result.insert(
        "exit_code".to_string(),
        match exit_code {
            Some(code) => json!(code),
            None => Value::Null,
        },
    );
    result.insert("stdout".to_string(), Value::String(stdout));
    result.insert("stderr".to_string(), Value::String(stderr));
    result.insert("cwd".to_string(), Value::String(cwd_display));
    result.insert("truncated".to_string(), Value::Bool(truncated));
    result.insert("duration_ms".to_string(), json!(duration_ms));
    Ok(Value::Object(result))
}

fn validate_cwd(dir: &Path) -> Result<(), StepError> {
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(StepError::Environment(format!(
            "`cwd` `{}` is not a directory",
            paths::display(dir)
        ))),
        Err(error) => Err(StepError::Environment(format!(
            "invalid `cwd` `{}`: {error}",
            paths::display(dir)
        ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellFlavor {
    Posix,
    PowerShell,
    Cmd,
}

fn detect_shell_flavor(shell_bin: &str) -> ShellFlavor {
    let file_name = shell_bin.rsplit(['/', '\\']).next().unwrap_or(shell_bin);
    let lower = file_name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "pwsh" | "powershell" => ShellFlavor::PowerShell,
        "cmd" => ShellFlavor::Cmd,
        _ => ShellFlavor::Posix,
    }
}

fn detect_default_shell() -> String {
    #[cfg(windows)]
    {
        for candidate in ["pwsh.exe", "powershell.exe", "cmd.exe"] {
            if let Some(found) = find_in_path(candidate) {
                return found.to_string_lossy().into_owned();
            }
        }
        "cmd.exe".to_string()
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = find_in_path("bash") {
            return found.to_string_lossy().into_owned();
        }
        for fixed in ["/bin/bash", "/usr/bin/bash", "/bin/sh"] {
            if Path::new(fixed).is_file() {
                return fixed.to_string();
            }
        }
        "/bin/sh".to_string()
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn next_marker() -> String {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("__DA_SHELL_MARK_{}_{}__", std::process::id(), seq)
}

fn build_shell_command(
    shell_bin: &str,
    flavor: ShellFlavor,
    user_command: &str,
    marker: &str,
) -> Result<(Command, Option<TempFile>), StepError> {
    match flavor {
        ShellFlavor::Posix => {
            let script = build_posix_wrapper(user_command, marker);
            let mut command = Command::new(shell_bin);
            command.args(["-c", &script]);
            Ok((command, None))
        }
        ShellFlavor::PowerShell => {
            let script = build_powershell_wrapper(user_command, marker);
            let mut command = Command::new(shell_bin);
            command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            Ok((command, None))
        }
        ShellFlavor::Cmd => {
            let batch_file = TempFile::create("cmd", "cmd")?;
            let batch_body = build_cmd_wrapper(user_command, marker);
            fs::write(batch_file.path(), batch_body.as_bytes()).map_err(|error| {
                StepError::Environment(format!("could not write temporary batch script: {error}"))
            })?;
            let mut command = Command::new(shell_bin);
            command.arg("/D").arg("/Q").arg("/C").arg(batch_file.path());
            Ok((command, Some(batch_file)))
        }
    }
}

fn build_posix_wrapper(user_command: &str, marker: &str) -> String {
    format!(
        "__da_sf=\"${STATE_FILE_ENV_VAR}\"\n\
         unset {STATE_FILE_ENV_VAR}\n\
         __da_env_bin=$(command -v env 2>/dev/null || printf '/usr/bin/env')\n\
         if [ -n \"$__da_sf\" ]; then\n\
           if \"$__da_env_bin\" -0 >/dev/null 2>&1; then\n\
             {{ printf '{marker}:PRE0\\000'; \"$__da_env_bin\" -0; }} > \"$__da_sf\" 2>/dev/null || true\n\
           else\n\
             {{ printf '{marker}:PRE\\n'; \"$__da_env_bin\"; }} > \"$__da_sf\" 2>/dev/null || true\n\
           fi\n\
         fi\n\
         __da_dump() {{\n\
           __da_ec=$?\n\
           set +e +u +a 2>/dev/null || true\n\
           trap - EXIT\n\
           if [ -n \"$__da_sf\" ]; then\n\
             if \"$__da_env_bin\" -0 >/dev/null 2>&1; then\n\
               {{ printf '{marker}:CWD\\000%s\\000{marker}:POST0\\000' \"$(pwd)\"; \"$__da_env_bin\" -0; }} >> \"$__da_sf\" 2>/dev/null || true\n\
             else\n\
               {{ printf '{marker}:CWD\\n%s\\n{marker}:POST\\n' \"$(pwd)\"; \"$__da_env_bin\"; }} >> \"$__da_sf\" 2>/dev/null || true\n\
             fi\n\
           fi\n\
           exit \"$__da_ec\"\n\
         }}\n\
         trap '__da_dump' EXIT\n\
         {user_command}\n"
    )
}

fn build_powershell_wrapper(user_command: &str, marker: &str) -> String {
    format!(
        "try {{ [Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false) }} catch {{}}\n\
         try {{ [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) }} catch {{}}\n\
         $OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n\
         $__da_sf = $env:{STATE_FILE_ENV_VAR}\n\
         Remove-Item Env:{STATE_FILE_ENV_VAR} -ErrorAction SilentlyContinue\n\
         $__da_cmp = if ($IsWindows -or $PSVersionTable.PSEdition -eq 'Desktop') {{ [System.StringComparer]::OrdinalIgnoreCase }} else {{ [System.StringComparer]::Ordinal }}\n\
         $__da_pre = [System.Collections.Generic.Dictionary[string,string]]::new($__da_cmp)\n\
         foreach ($__da_kv in [System.Environment]::GetEnvironmentVariables().GetEnumerator()) {{\n\
             $__da_pre[[string]$__da_kv.Key] = [string]$__da_kv.Value\n\
         }}\n\
         $__da_ec = 0\n\
         $global:LASTEXITCODE = $null\n\
         try {{\n\
             & {{\n\
         {user_command}\n\
             }}\n\
             if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{\n\
                 $__da_ec = [int]$LASTEXITCODE\n\
             }} elseif (-not $?) {{\n\
                 $__da_ec = 1\n\
             }}\n\
         }} catch {{\n\
             [Console]::Error.WriteLine($_.ToString())\n\
             $__da_ec = 1\n\
         }} finally {{\n\
             if ($__da_sf) {{\n\
                 $__da_ms = [System.IO.MemoryStream]::new()\n\
                 $__da_utf8 = [System.Text.UTF8Encoding]::new($false)\n\
                 $__da_w = {{\n\
                     param([string]$__da_s)\n\
                     $__da_b = $__da_utf8.GetBytes($__da_s)\n\
                     $__da_ms.Write($__da_b, 0, $__da_b.Length)\n\
                     $__da_ms.WriteByte(0)\n\
                 }}\n\
                 & $__da_w '{marker}:CWD'\n\
                 & $__da_w ((Get-Location).ProviderPath)\n\
                 & $__da_w '{marker}:SET'\n\
                 $__da_post = [System.Collections.Generic.Dictionary[string,string]]::new($__da_cmp)\n\
                 foreach ($__da_kv in [System.Environment]::GetEnvironmentVariables().GetEnumerator()) {{\n\
                     $__da_k = [string]$__da_kv.Key\n\
                     $__da_v = [string]$__da_kv.Value\n\
                     $__da_post[$__da_k] = $__da_v\n\
                     if (-not $__da_pre.ContainsKey($__da_k) -or ($__da_pre[$__da_k] -cne $__da_v)) {{\n\
                         & $__da_w (\"$__da_k=$__da_v\")\n\
                     }}\n\
                 }}\n\
                 & $__da_w '{marker}:UNSET'\n\
                 foreach ($__da_k in $__da_pre.Keys) {{\n\
                     if (-not $__da_post.ContainsKey($__da_k)) {{\n\
                         & $__da_w $__da_k\n\
                     }}\n\
                 }}\n\
                 [System.IO.File]::WriteAllBytes($__da_sf, $__da_ms.ToArray())\n\
                 $__da_ms.Dispose()\n\
             }}\n\
         }}\n\
         exit $__da_ec\n"
    )
}

fn build_cmd_wrapper(user_command: &str, marker: &str) -> String {
    let normalized = user_command.replace("\r\n", "\n").replace('\n', "\r\n");
    format!(
        "@echo off\r\n\
         set \"__DA_SF=%{STATE_FILE_ENV_VAR}%\"\r\n\
         set \"{STATE_FILE_ENV_VAR}=\"\r\n\
         if defined __DA_SF (\r\n\
           (\r\n\
             echo {marker}:PRE\r\n\
             set\r\n\
           ) > \"%__DA_SF%\" 2>nul\r\n\
         )\r\n\
         call :__da_user\r\n\
         set \"__DA_EC=%ERRORLEVEL%\"\r\n\
         if defined __DA_SF (\r\n\
           (\r\n\
             echo {marker}:CWD\r\n\
             cd\r\n\
             echo {marker}:POST\r\n\
             set\r\n\
           ) >> \"%__DA_SF%\" 2>nul\r\n\
         )\r\n\
         exit /b %__DA_EC%\r\n\
         :__da_user\r\n\
         {normalized}\r\n\
         exit /b %ERRORLEVEL%\r\n"
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
struct EnvDelta {
    set: BTreeMap<String, String>,
    unset: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct CapturedState {
    cwd: Option<PathBuf>,
    env_delta: EnvDelta,
}

fn parse_state_file(bytes: &[u8], marker: &str) -> Option<CapturedState> {
    if bytes.is_empty() {
        return None;
    }
    let cwd_nul = format!("{marker}:CWD\0");
    let pre0_nul = format!("{marker}:PRE0\0");
    if bytes.starts_with(pre0_nul.as_bytes()) || bytes.starts_with(cwd_nul.as_bytes()) {
        parse_nul_state_file(bytes, marker)
    } else {
        parse_line_state_file(bytes, marker)
    }
}

fn parse_nul_state_file(bytes: &[u8], marker: &str) -> Option<CapturedState> {
    let pre0_tag = format!("{marker}:PRE0");
    let cwd_tag = format!("{marker}:CWD");
    let post0_tag = format!("{marker}:POST0");
    let set_tag = format!("{marker}:SET");
    let unset_tag = format!("{marker}:UNSET");

    let records: Vec<String> = bytes
        .split(|&byte| byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();

    if records.first().map(String::as_str) == Some(cwd_tag.as_str()) {
        // Delta format emitted by PowerShell wrapper.
        let cwd_str = records.get(1)?;
        let cwd = if cwd_str.is_empty() {
            None
        } else {
            Some(PathBuf::from(cwd_str))
        };
        let mut delta = EnvDelta::default();
        let mut section: Option<&str> = None;
        for record in records.iter().skip(2) {
            if record == &set_tag {
                section = Some("SET");
                continue;
            }
            if record == &unset_tag {
                section = Some("UNSET");
                continue;
            }
            match section {
                Some("SET") => {
                    if let Some((key, value)) = record.split_once('=')
                        && !is_ignored_env_key(key)
                    {
                        delta.set.insert(key.to_string(), value.to_string());
                    }
                }
                Some("UNSET") if !record.is_empty() && !is_ignored_env_key(record) => {
                    delta.unset.insert(record.clone());
                }
                _ => {}
            }
        }
        return Some(CapturedState {
            cwd,
            env_delta: delta,
        });
    }

    if records.first().map(String::as_str) != Some(pre0_tag.as_str()) {
        return None;
    }

    let cwd_pos = records.iter().position(|record| record == &cwd_tag)?;
    let post_pos = records.iter().position(|record| record == &post0_tag)?;
    if post_pos <= cwd_pos + 1 {
        return None;
    }

    let pre = parse_kv_records(&records[1..cwd_pos]);
    let cwd_str = &records[cwd_pos + 1];
    let cwd = if cwd_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(cwd_str))
    };
    let post = parse_kv_records(&records[post_pos + 1..]);

    Some(CapturedState {
        cwd,
        env_delta: diff_env_maps(&pre, &post),
    })
}

fn parse_line_state_file(bytes: &[u8], marker: &str) -> Option<CapturedState> {
    let pre_tag = format!("{marker}:PRE");
    let cwd_tag = format!("{marker}:CWD");
    let post_tag = format!("{marker}:POST");

    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();

    let pre_pos = lines.iter().position(|&line| line == pre_tag)?;
    let cwd_pos = lines.iter().position(|&line| line == cwd_tag)?;
    let post_pos = lines.iter().position(|&line| line == post_tag)?;
    if !(pre_pos < cwd_pos && cwd_pos + 1 < post_pos) {
        return None;
    }

    let pre = parse_kv_lines(&lines[pre_pos + 1..cwd_pos]);
    let cwd_str = lines[cwd_pos + 1].trim();
    let cwd = if cwd_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(cwd_str))
    };
    let post = parse_kv_lines(&lines[post_pos + 1..]);

    Some(CapturedState {
        cwd,
        env_delta: diff_env_maps(&pre, &post),
    })
}

fn parse_kv_records(records: &[String]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for record in records {
        if let Some((key, value)) = record.split_once('=')
            && !key.is_empty()
            && !is_ignored_env_key(key)
        {
            map.insert(key.to_string(), value.to_string());
        }
    }
    map
}

fn parse_kv_lines(lines: &[&str]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once('=')
            && !key.is_empty()
            && !is_ignored_env_key(key)
        {
            map.insert(key.to_string(), value.to_string());
        }
    }
    map
}

fn canonical_env_key(key: &str) -> String {
    #[cfg(windows)]
    {
        key.to_ascii_uppercase()
    }
    #[cfg(not(windows))]
    {
        key.to_string()
    }
}

fn diff_env_maps(pre: &BTreeMap<String, String>, post: &BTreeMap<String, String>) -> EnvDelta {
    let mut pre_canon: BTreeMap<String, (&str, &str)> = BTreeMap::new();
    for (k, v) in pre {
        pre_canon.insert(canonical_env_key(k), (k.as_str(), v.as_str()));
    }
    let mut post_canon: BTreeMap<String, (&str, &str)> = BTreeMap::new();
    for (k, v) in post {
        post_canon.insert(canonical_env_key(k), (k.as_str(), v.as_str()));
    }

    let mut delta = EnvDelta::default();
    for (canon, (key, value)) in &post_canon {
        match pre_canon.get(canon) {
            Some((_, prev_value)) if prev_value == value => {}
            _ => {
                delta.set.insert((*key).to_string(), (*value).to_string());
            }
        }
    }
    for (canon, (key, _)) in &pre_canon {
        if !post_canon.contains_key(canon) {
            delta.unset.insert((*key).to_string());
        }
    }
    delta
}

fn is_ignored_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if upper.starts_with("__DA_") || upper == STATE_FILE_ENV_VAR {
        return true;
    }
    matches!(
        upper.as_str(),
        "PWD" | "OLDPWD" | "SHLVL" | "_" | "RANDOM" | "SECONDS" | "LINENO" | "LASTEXITCODE"
    )
}

fn remove_env_key(map: &mut BTreeMap<String, String>, key: &str) {
    let target = canonical_env_key(key);
    map.retain(|existing, _| canonical_env_key(existing) != target);
}

fn remove_unset_key(set: &mut BTreeSet<String>, key: &str) {
    let target = canonical_env_key(key);
    set.retain(|existing| canonical_env_key(existing) != target);
}

fn insert_unset_key(set: &mut BTreeSet<String>, key: &str) {
    remove_unset_key(set, key);
    set.insert(key.to_string());
}

fn build_launch_env(
    session_env: &BTreeMap<String, String>,
    session_unset: &BTreeSet<String>,
    call_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    for removed in session_unset {
        remove_env_key(&mut env, removed);
    }
    for (key, value) in session_env {
        remove_env_key(&mut env, key);
        env.insert(key.clone(), value.clone());
    }
    for (key, value) in call_env {
        remove_env_key(&mut env, key);
        env.insert(key.clone(), value.clone());
    }
    env
}

/// RAII temporary file removed automatically on drop.
struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn create(prefix: &str, ext: &str) -> Result<Self, StepError> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for _ in 0..16 {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("da-shell-{prefix}-{pid}-{seq}-{nanos}.{ext}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(_file) => return Ok(Self { path }),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(StepError::Environment(format!(
                        "could not create temporary shell state file: {error}"
                    )));
                }
            }
        }
        Err(StepError::Environment(
            "could not allocate a unique temporary shell state file".to_string(),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Default)]
struct BoundedCapture {
    bytes: Vec<u8>,
    truncated: bool,
    closed: bool,
}

/// Drains one child pipe on a background thread while retaining at most
/// `limit` bytes in memory so a noisy command can neither deadlock on a full
/// OS pipe nor exhaust memory.
struct BoundedStreamReader {
    state: Arc<Mutex<BoundedCapture>>,
    done: Receiver<()>,
    handle: Option<JoinHandle<()>>,
}

impl BoundedStreamReader {
    fn spawn<R: Read + Send + 'static>(mut pipe: R, limit: usize) -> Self {
        let state = Arc::new(Mutex::new(BoundedCapture::default()));
        let shared = Arc::clone(&state);
        let (sender, done) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut chunk = [0_u8; READ_CHUNK];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        if let Ok(mut guard) = shared.lock() {
                            let remaining = limit.saturating_sub(guard.bytes.len());
                            if remaining > 0 {
                                let take = remaining.min(read);
                                guard.bytes.extend_from_slice(&chunk[..take]);
                            }
                            if read > remaining {
                                guard.truncated = true;
                            }
                        } else {
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if let Ok(mut guard) = shared.lock() {
                guard.closed = true;
            }
            let _ = sender.send(());
        });
        Self {
            state,
            done,
            handle: Some(handle),
        }
    }

    fn is_closed(&self) -> bool {
        self.state.lock().is_ok_and(|guard| guard.closed)
    }

    fn finish(mut self) -> BoundedCapture {
        let closed = self.is_closed() || self.done.recv_timeout(DRAIN_TIMEOUT).is_ok();
        if closed && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        match self.state.lock() {
            Ok(guard) => BoundedCapture {
                bytes: guard.bytes.clone(),
                truncated: guard.truncated,
                closed: guard.closed,
            },
            Err(_) => BoundedCapture::default(),
        }
    }
}

fn wait_for_readers_closed(
    stdout: Option<&BoundedStreamReader>,
    stderr: Option<&BoundedStreamReader>,
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let out_closed = stdout.is_none_or(BoundedStreamReader::is_closed);
        let err_closed = stderr.is_none_or(BoundedStreamReader::is_closed);
        if out_closed && err_closed {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Converts captured bytes to UTF-8, trimming an incomplete trailing multi-byte
/// UTF-8 sequence when truncated at an arbitrary byte boundary.
fn decode_bounded_utf8(bytes: &[u8], truncated: bool) -> String {
    if !truncated {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_string(),
        Err(error) if error.error_len().is_none() => {
            // Incomplete multi-byte sequence at the truncation boundary.
            String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(windows)]
type ManagedChild = Box<dyn ChildWrapper>;
#[cfg(not(windows))]
type ManagedChild = Child;

#[cfg(windows)]
fn spawn_child(command: Command, shell_bin: &str) -> Result<ManagedChild, StepError> {
    // Wrap `KillOnDrop` before `JobObject` so `JobObjectChild` stays the
    // outermost wrapper: `child.try_wait()` tracks the whole Job Object while
    // `child.inner_mut().try_wait()` checks the root shell leader, and
    // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` tears down descendants on drop.
    let mut wrapped = CommandWrap::from(command);
    wrapped.wrap(KillOnDrop);
    wrapped.wrap(JobObject);
    wrapped
        .spawn()
        .map_err(|error| spawn_error(shell_bin, &error))
}

#[cfg(not(windows))]
fn spawn_child(mut command: Command, shell_bin: &str) -> Result<ManagedChild, StepError> {
    command
        .spawn()
        .map_err(|error| spawn_error(shell_bin, &error))
}

#[cfg(windows)]
fn take_child_pipes(
    child: &mut ManagedChild,
) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
    (
        child.stdin().take(),
        child.stdout().take(),
        child.stderr().take(),
    )
}

#[cfg(not(windows))]
fn take_child_pipes(
    child: &mut ManagedChild,
) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
    (child.stdin.take(), child.stdout.take(), child.stderr.take())
}

#[cfg(windows)]
fn wait_for_leader(
    child: &mut ManagedChild,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    let fast_until = Instant::now() + Duration::from_millis(50);
    loop {
        if let Some(status) = child.inner_mut().try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let step = if now < fast_until {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(10)
        };
        thread::sleep(step.min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(not(windows))]
fn wait_for_leader(
    child: &mut ManagedChild,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    child.wait_timeout(timeout)
}

fn cleanup_post_exit_descendants(
    child: &mut ManagedChild,
    exit_status: &mut Option<ExitStatus>,
    pid: u32,
    pipes_still_open: bool,
) {
    #[cfg(windows)]
    {
        let _ = pid;
        if pipes_still_open {
            let _ = terminate_windows_process_tree(child, exit_status, KILL_TIMEOUT);
        }
    }
    #[cfg(unix)]
    {
        if pipes_still_open || unix_process_group_alive(pid) {
            let _ = terminate_unix_process_group(child, exit_status, pid, KILL_TIMEOUT);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (child, exit_status, pid, pipes_still_open);
    }
}

fn terminate_process_tree(
    child: &mut ManagedChild,
    exit_status: &mut Option<ExitStatus>,
    pid: u32,
    timeout: Duration,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        terminate_unix_process_group(child, exit_status, pid, timeout)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        terminate_windows_process_tree(child, exit_status, timeout)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, timeout);
        if exit_status.is_none() {
            let _ = child.kill();
            *exit_status = child.wait().ok();
        }
        Ok(())
    }
}

#[cfg(windows)]
fn terminate_windows_process_tree(
    child: &mut ManagedChild,
    exit_status: &mut Option<ExitStatus>,
    timeout: Duration,
) -> Result<(), String> {
    if exit_status.is_none()
        && let Ok(Some(status)) = child.inner_mut().try_wait()
    {
        *exit_status = Some(status);
    }

    child
        .start_kill()
        .map_err(|error| format!("could not terminate Windows job object: {error}"))?;

    let budget = timeout.max(Duration::from_secs(5));
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if exit_status.is_none() {
                    *exit_status = Some(status);
                }
                return Ok(());
            }
            Ok(None) => {}
            Err(error) => {
                return Err(format!("could not poll Windows job object exit: {error}"));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Windows job object still had active processes after {} ms",
                budget.as_millis()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn terminate_unix_process_group(
    child: &mut Child,
    exit_status: &mut Option<ExitStatus>,
    pid: u32,
    timeout: Duration,
) -> Result<(), String> {
    let already_exited = exit_status.is_some()
        || matches!(child.try_wait(), Ok(Some(status)) if { *exit_status = Some(status); true });

    if !already_exited {
        let _ = signal_unix_process_group("TERM", pid);
        let grace_deadline = Instant::now() + timeout.min(GRACEFUL_TERM_CAP);
        while Instant::now() < grace_deadline {
            if let Ok(Some(status)) = child.try_wait() {
                *exit_status = Some(status);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    let _ = signal_unix_process_group("KILL", pid);
    if exit_status.is_none() {
        let _ = child.kill();
        *exit_status = child
            .wait()
            .map(Some)
            .map_err(|error| format!("could not wait for process exit: {error}"))?;
    }

    let wait_deadline = Instant::now() + timeout.min(KILL_HELPER_TIMEOUT);
    while unix_process_group_alive(pid) {
        if Instant::now() >= wait_deadline {
            return Err("process group survived SIGKILL".to_string());
        }
        let _ = signal_unix_process_group("KILL", pid);
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(unix)]
fn signal_unix_process_group(signal: &str, pgid: u32) -> std::io::Result<ExitStatus> {
    let pid_str = pgid.to_string();
    let group_status = Command::new("/bin/sh")
        .args([
            "-c",
            "kill -s \"$1\" -- -\"$2\" 2>/dev/null || /bin/kill -s \"$1\" -- -\"$2\" 2>/dev/null",
            "sh",
            signal,
            &pid_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let members = collect_unix_pgid_members(pgid);
    if !members.is_empty() {
        let member_args: Vec<String> = members.into_iter().map(|m| m.to_string()).collect();
        let bin = if Path::new("/bin/kill").is_file() {
            "/bin/kill"
        } else {
            "kill"
        };
        let _ = Command::new(bin)
            .arg("-s")
            .arg(signal)
            .args(&member_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    group_status
}

#[cfg(unix)]
fn parse_proc_stat_pgrp_and_state(stat_text: &str) -> Option<(u32, char)> {
    let (_, rest) = stat_text.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    Some((pgrp, state))
}

#[cfg(unix)]
fn is_dead_or_zombie_state(state: char) -> bool {
    matches!(state, 'Z' | 'X' | 'x')
}

#[cfg(unix)]
fn collect_unix_pgid_members(target_pgid: u32) -> Vec<u32> {
    let self_pid = std::process::id();
    let proc_root = Path::new("/proc");
    if proc_root.is_dir()
        && let Ok(entries) = fs::read_dir(proc_root)
    {
        let mut pids = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == 0 || pid == self_pid {
                continue;
            }
            if let Ok(stat) = fs::read_to_string(entry.path().join("stat"))
                && let Some((pgrp, state)) = parse_proc_stat_pgrp_and_state(&stat)
                && pgrp == target_pgid
                && !is_dead_or_zombie_state(state)
            {
                pids.push(pid);
            }
        }
        return pids;
    }

    let Ok(output) = Command::new("ps")
        .args(["-ww", "-A", "-o", "pid=,pgid=,stat="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut pids = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(pgid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(stat) = fields.next() else {
            continue;
        };
        if pid != 0
            && pid != self_pid
            && pgid == target_pgid
            && !stat.chars().next().is_some_and(is_dead_or_zombie_state)
        {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(unix)]
fn unix_process_group_alive(target_pgid: u32) -> bool {
    !collect_unix_pgid_members(target_pgid).is_empty()
}

fn spawn_error(shell_bin: &str, error: &std::io::Error) -> StepError {
    let hint = match error.kind() {
        ErrorKind::NotFound => {
            "check that the shell executable exists and is on `PATH`, or pass an absolute `shell` path"
        }
        ErrorKind::PermissionDenied => "check that the shell executable has execute permissions",
        _ => "check `shell`, `cwd`, and `env`",
    };
    StepError::Environment(format!(
        "could not start shell `{shell_bin}`: {error}; {hint}"
    ))
}

/// Redacts sensitive environment values and inline credentials inside
/// `shell.exec` arguments before they enter reports, terminals, bundles, or
/// session logs.
///
/// When `preserve_placeholders` is `true` (unexpanded session templates),
/// whole-string `${env:NAME}` and `${var}` placeholders remain intact for
/// deterministic `da session export`.
fn redact_exec_args(args: &Value, preserve_placeholders: bool) -> Value {
    let mut redacted = args.clone();
    let Some(root) = redacted.as_object_mut() else {
        return redacted;
    };
    if let Some(Value::Object(env_map)) = root.get_mut("env") {
        for (name, val) in env_map.iter_mut() {
            if is_sensitive_env_name(name) {
                mask_sensitive_value(val, preserve_placeholders);
            }
        }
    }
    if let Some(Value::String(command)) = root.get_mut("command") {
        *command = redact_command_string(command, preserve_placeholders);
    }
    if let Some(Value::String(stdin)) = root.get_mut("stdin") {
        *stdin = redact_command_string(stdin, preserve_placeholders);
    }
    redacted
}

fn is_sensitive_env_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "access_key",
        "private_key",
        "signing_key",
        "encryption_key",
        "auth",
        "credential",
        "cookie",
        "bearer",
        "jwt",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_template_placeholder(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    if inner.is_empty() || inner.contains(['{', '}']) {
        return false;
    }
    match inner.strip_prefix("env:") {
        Some(env_name) => {
            let mut chars = env_name.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        None => true,
    }
}

fn mask_sensitive_value(slot: &mut Value, preserve_placeholders: bool) {
    match slot {
        Value::String(s) if preserve_placeholders && is_template_placeholder(s) => {}
        _ => *slot = Value::String("***".to_string()),
    }
}

/// Scrubs common inline credential forms (`KEY=VALUE` for sensitive keys,
/// `Bearer <token>`, and `scheme://user:password@host`) in shell command text.
fn redact_command_string(text: &str, preserve_placeholders: bool) -> String {
    let step1 = redact_inline_env_assignments(text, preserve_placeholders);
    let step2 = redact_bearer_tokens(&step1, preserve_placeholders);
    redact_url_userinfo(&step2, preserve_placeholders)
}

fn redact_inline_env_assignments(text: &str, preserve_placeholders: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        if ch.is_ascii_alphabetic() || ch == '_' {
            let key_start = i;
            let mut key_end = i;
            while key_end < bytes.len()
                && (bytes[key_end].is_ascii_alphanumeric() || bytes[key_end] == b'_')
            {
                key_end += 1;
            }
            let key = &text[key_start..key_end];

            // Skip optional horizontal spaces around `=` (e.g. PowerShell `$env:API_KEY = 'val'`).
            let mut eq_pos = key_end;
            while eq_pos < bytes.len() && matches!(bytes[eq_pos], b' ' | b'\t') {
                eq_pos += 1;
            }
            if is_sensitive_env_name(key) && eq_pos < bytes.len() && bytes[eq_pos] == b'=' {
                let mut val_start = eq_pos + 1;
                while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                    val_start += 1;
                }
                let (val_end, raw_inner) = scan_shell_value(text, val_start);
                if val_end > val_start {
                    out.push_str(&text[key_start..val_start]);
                    if preserve_placeholders && is_template_placeholder(raw_inner) {
                        out.push_str(&text[val_start..val_end]);
                    } else {
                        out.push_str("***");
                    }
                    i = val_end;
                    continue;
                }
            }
            out.push_str(key);
            i = key_end;
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Scans one shell value token (single-quoted, double-quoted, or unquoted)
/// starting at `start`, returning `(end_index, unquoted_inner_slice)`.
fn scan_shell_value(text: &str, start: usize) -> (usize, &str) {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return (start, "");
    }
    match bytes[start] {
        b'\'' => {
            let mut j = start + 1;
            while j < bytes.len() && bytes[j] != b'\'' {
                j += 1;
            }
            let end = if j < bytes.len() { j + 1 } else { j };
            (end, &text[start + 1..j])
        }
        b'"' => {
            let mut j = start + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'"' {
                    break;
                }
                j += 1;
            }
            let end = if j < bytes.len() { j + 1 } else { j };
            (end, &text[start + 1..j])
        }
        _ => {
            let mut j = start;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')'
                )
            {
                j += 1;
            }
            (j, &text[start..j])
        }
    }
}

fn redact_bearer_tokens(text: &str, preserve_placeholders: bool) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = "bearer ";
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    let bytes = text.as_bytes();
    while let Some(rel) = lower[cursor..].find(needle) {
        let match_start = cursor + rel;
        if match_start > 0
            && (bytes[match_start - 1].is_ascii_alphanumeric() || bytes[match_start - 1] == b'_')
        {
            let next = match_start + needle.len();
            out.push_str(&text[cursor..next]);
            cursor = next;
            continue;
        }
        let tok_start = match_start + needle.len();
        out.push_str(&text[cursor..tok_start]);
        let mut tok_end = tok_start;
        while tok_end < bytes.len()
            && !matches!(
                bytes[tok_end],
                b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b';' | b'&' | b'|' | b')'
            )
        {
            tok_end += 1;
        }
        let token = &text[tok_start..tok_end];
        if token.is_empty() || (preserve_placeholders && is_template_placeholder(token)) {
            out.push_str(token);
        } else {
            out.push_str("***");
        }
        cursor = tok_end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn redact_url_userinfo(text: &str, preserve_placeholders: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    while let Some(rel) = text[cursor..].find("://") {
        let authority_start = cursor + rel + 3;
        out.push_str(&text[cursor..authority_start]);

        let rest = &text[authority_start..];
        let authority_end_rel = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ';' | '&' | '|')
            })
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end_rel];

        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            let host = &authority[at_pos..];
            if let Some(colon_pos) = userinfo.find(':') {
                let user = &userinfo[..colon_pos + 1];
                let pass = &userinfo[colon_pos + 1..];
                out.push_str(user);
                if pass.is_empty() || (preserve_placeholders && is_template_placeholder(pass)) {
                    out.push_str(pass);
                } else {
                    out.push_str("***");
                }
                out.push_str(host);
            } else {
                out.push_str(authority);
            }
        } else {
            out.push_str(authority);
        }
        cursor = authority_start + authority_end_rel;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_documented_contract() {
        let args: ShellExecArgs =
            parse(&json!({"command": "echo hi"})).expect("valid shell.exec args must parse");
        assert_eq!(args.command, "echo hi");
        assert!(args.cwd.is_none());
        assert!(args.env.is_empty());
        assert!(args.stdin.is_none());
        assert_eq!(args.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(args.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
        assert!(args.shell.is_none());
    }

    #[test]
    fn validates_exec_and_reset_arguments_strictly() {
        assert!(validate_exec(&json!({"command": "echo ok"})).is_ok());
        assert!(validate_exec(&json!({"command": ""})).is_err());
        assert!(validate_exec(&json!({"command": "echo ok", "timeout_ms": 0})).is_err());
        assert!(validate_exec(&json!({"command": "echo ok", "max_output_bytes": 0})).is_err());
        assert!(validate_exec(&json!({"command": "echo ok", "shell": ""})).is_err());
        assert!(validate_exec(&json!({"command": "echo ok", "extra": true})).is_err());

        assert!(validate_reset(&json!({})).is_ok());
        assert!(validate_reset(&json!({"extra": 1})).is_err());
    }

    #[test]
    fn detects_shell_flavors_across_platforms() {
        assert_eq!(detect_shell_flavor("bash"), ShellFlavor::Posix);
        assert_eq!(detect_shell_flavor("/bin/sh"), ShellFlavor::Posix);
        assert_eq!(detect_shell_flavor("/usr/bin/zsh"), ShellFlavor::Posix);
        assert_eq!(detect_shell_flavor("pwsh"), ShellFlavor::PowerShell);
        assert_eq!(
            detect_shell_flavor(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ShellFlavor::PowerShell
        );
        assert_eq!(
            detect_shell_flavor("powershell.exe"),
            ShellFlavor::PowerShell
        );
        assert_eq!(detect_shell_flavor("cmd"), ShellFlavor::Cmd);
        assert_eq!(detect_shell_flavor("CMD.EXE"), ShellFlavor::Cmd);
    }

    #[test]
    fn parses_nul_delta_and_snapshot_and_line_state_files() {
        let marker = "__DA_SHELL_MARK_1_1__";

        // 1) PowerShell delta format
        let delta_payload = format!(
            "{marker}:CWD\0/tmp/work\0{marker}:SET\0FOO=line1\nline2\0PWD=/ignored\0{marker}:UNSET\0OLD_VAR\0"
        );
        let parsed = parse_state_file(delta_payload.as_bytes(), marker)
            .expect("delta state file must parse");
        assert_eq!(parsed.cwd, Some(PathBuf::from("/tmp/work")));
        assert_eq!(
            parsed.env_delta.set.get("FOO").map(String::as_str),
            Some("line1\nline2")
        );
        assert!(!parsed.env_delta.set.contains_key("PWD"));
        assert!(parsed.env_delta.unset.contains("OLD_VAR"));

        // 2) POSIX NUL snapshot format
        let posix_payload = format!(
            "{marker}:PRE0\0KEEP=1\0DROP=gone\0SHLVL=1\0\
             {marker}:CWD\0/tmp/sub\0\
             {marker}:POST0\0KEEP=1\0ADDED=hello\nworld\0SHLVL=2\0"
        );
        let parsed = parse_state_file(posix_payload.as_bytes(), marker)
            .expect("posix nul state file must parse");
        assert_eq!(parsed.cwd, Some(PathBuf::from("/tmp/sub")));
        assert_eq!(
            parsed.env_delta.set.get("ADDED").map(String::as_str),
            Some("hello\nworld")
        );
        assert!(!parsed.env_delta.set.contains_key("KEEP"));
        assert!(!parsed.env_delta.set.contains_key("SHLVL"));
        assert!(parsed.env_delta.unset.contains("DROP"));

        // 3) Line-based snapshot format (`cmd.exe` / POSIX fallback)
        let line_payload = format!(
            "{marker}:PRE\r\nKEEP=1\r\nOLD=before\r\n__DA_SF=tmp\r\n\
             {marker}:CWD\r\nC:\\work\\sub\r\n\
             {marker}:POST\r\nKEEP=1\r\nNEW=after\r\n__DA_SF=tmp\r\n__DA_EC=0\r\n"
        );
        let parsed =
            parse_state_file(line_payload.as_bytes(), marker).expect("line state file must parse");
        assert_eq!(parsed.cwd, Some(PathBuf::from(r"C:\work\sub")));
        assert_eq!(
            parsed.env_delta.set.get("NEW").map(String::as_str),
            Some("after")
        );
        assert!(!parsed.env_delta.set.contains_key("__DA_EC"));
        assert!(parsed.env_delta.unset.contains("OLD"));
    }

    #[test]
    fn decode_bounded_utf8_trims_incomplete_trailing_sequence() {
        let text = "hello 你好";
        let bytes = text.as_bytes();
        // Cut right inside the 3-byte UTF-8 encoding of '你' (bytes 6..9).
        let cut = &bytes[..7];
        assert_eq!(decode_bounded_utf8(cut, true), "hello ");
        assert_eq!(decode_bounded_utf8(bytes, false), "hello 你好");
    }

    #[test]
    fn redact_exec_args_masks_sensitive_env_and_inline_secrets_and_preserves_placeholders() {
        let args = json!({
            "command": "export API_TOKEN=sk-secret123; $env:DB_PASSWORD = 'pw-456'; curl -H \"Authorization: Bearer tok_789\" https://alice:pass999@example.com/v1",
            "env": {
                "NORMAL_VAR": "visible",
                "GITHUB_TOKEN": "ghp_rawsecret",
                "API_KEY": "${env:MY_API_KEY}"
            }
        });

        let resolved = redact_exec_args(&args, false);
        assert_eq!(resolved["env"]["NORMAL_VAR"], "visible");
        assert_eq!(resolved["env"]["GITHUB_TOKEN"], "***");
        assert_eq!(resolved["env"]["API_KEY"], "***");
        let cmd = resolved["command"]
            .as_str()
            .expect("command must stay a string");
        assert!(!cmd.contains("sk-secret123"), "leaked token: {cmd}");
        assert!(!cmd.contains("pw-456"), "leaked password: {cmd}");
        assert!(!cmd.contains("tok_789"), "leaked bearer: {cmd}");
        assert!(!cmd.contains("pass999"), "leaked url password: {cmd}");
        assert!(
            cmd.contains("https://alice:***@example.com/v1"),
            "got: {cmd}"
        );

        let template_args = json!({
            "command": "export API_TOKEN=\"${env:API_TOKEN}\" && curl -H \"Authorization: Bearer ${token}\" https://alice:${env:DB_PASS}@example.com",
            "env": {
                "API_KEY": "${env:MY_API_KEY}",
                "DB_PASSWORD": "literal-password"
            }
        });
        let template_redacted = redact_exec_args(&template_args, true);
        assert_eq!(template_redacted["env"]["API_KEY"], "${env:MY_API_KEY}");
        assert_eq!(template_redacted["env"]["DB_PASSWORD"], "***");
        let tpl_cmd = template_redacted["command"]
            .as_str()
            .expect("command must stay a string");
        assert!(tpl_cmd.contains("${env:API_TOKEN}"), "got: {tpl_cmd}");
        assert!(tpl_cmd.contains("Bearer ${token}"), "got: {tpl_cmd}");
        assert!(
            tpl_cmd.contains("https://alice:${env:DB_PASS}@example.com"),
            "got: {tpl_cmd}"
        );
    }

    #[test]
    fn session_detach_and_reattach_round_trip_preserves_state() {
        let mut session = ShellSession {
            initial_cwd: PathBuf::from("/initial"),
            cwd: PathBuf::from("/initial/sub"),
            env: BTreeMap::from([("FOO".to_string(), "bar".to_string())]),
            unset_env: BTreeSet::from(["DROPPED".to_string()]),
            shell_bin: Some("bash".to_string()),
            history: VecDeque::new(),
        };

        let handle = session
            .detach()
            .expect("detach must succeed")
            .expect("shell session must be detachable");
        let mut reattached = reattach_session(&handle).expect("reattach must succeed");
        let concrete = reattached
            .as_any_mut()
            .downcast_mut::<ShellSession>()
            .expect("reattached session must be ShellSession");
        assert_eq!(concrete.initial_cwd, PathBuf::from("/initial"));
        assert_eq!(concrete.cwd, PathBuf::from("/initial/sub"));
        assert_eq!(concrete.env.get("FOO").map(String::as_str), Some("bar"));
        assert!(concrete.unset_env.contains("DROPPED"));
        assert_eq!(concrete.shell_bin.as_deref(), Some("bash"));
    }

    #[test]
    fn strip_windows_verbatim_prefix_normalizes_drive_and_unc_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\runneradmin\Temp")),
            PathBuf::from(r"C:\Users\runneradmin\Temp")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"C:\Users\plain")),
            PathBuf::from(r"C:\Users\plain")
        );
    }
}
