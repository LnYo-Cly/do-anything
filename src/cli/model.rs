//! Model flags shared by the session and hook options.

use super::*;

pub(crate) struct CliModelFlags<'a> {
    pub(crate) hook_flag: &'a str,
    pub(crate) hook_arg_flag: &'a str,
    pub(crate) model_flag: &'a str,
    pub(crate) adapter_flag: &'a str,
    pub(crate) endpoint_flag: &'a str,
    pub(crate) api_key_env_flag: &'a str,
    pub(crate) reasoning_effort_flag: &'a str,
    pub(crate) coord_mode_flag: &'a str,
}

pub(crate) const START_CLI_MODEL_FLAGS: CliModelFlags<'static> = CliModelFlags {
    hook_flag: "--model-hook",
    hook_arg_flag: "--model-hook-arg",
    model_flag: "--model",
    adapter_flag: "--model-adapter",
    endpoint_flag: "--model-endpoint",
    api_key_env_flag: "--model-api-key-env",
    reasoning_effort_flag: "--model-reasoning-effort",
    coord_mode_flag: "--model-coord-mode",
};

pub(crate) const CALL_CLI_MODEL_FLAGS: CliModelFlags<'static> = CliModelFlags {
    hook_flag: "--hook",
    hook_arg_flag: "--hook-arg",
    model_flag: "--model",
    adapter_flag: "--adapter",
    endpoint_flag: "--endpoint",
    api_key_env_flag: "--api-key-env",
    reasoning_effort_flag: "--reasoning-effort",
    coord_mode_flag: "--coord-mode",
};

pub(crate) struct CliModelInputs {
    pub(crate) hook: Option<String>,
    pub(crate) hook_args: Vec<String>,
    pub(crate) model: Option<String>,
    pub(crate) adapter: Option<String>,
    pub(crate) endpoint: Option<String>,
    pub(crate) api_key_env: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) coord_mode: Option<String>,
}

impl ModelStartArgs {
    pub(crate) fn resolve(self) -> Result<ResolvedCliModelConfig, String> {
        resolve_cli_model_config(
            CliModelInputs {
                hook: self.model_hook,
                hook_args: self.model_hook_args,
                model: self.model,
                adapter: self.model_adapter,
                endpoint: self.model_endpoint,
                api_key_env: self.model_api_key_env,
                reasoning_effort: self.model_reasoning_effort,
                coord_mode: self.model_coord_mode,
            },
            &START_CLI_MODEL_FLAGS,
            true,
        )
    }
}

impl ModelCallBaseArgs {
    pub(crate) fn resolve(self) -> Result<ResolvedCliModelConfig, String> {
        resolve_cli_model_config(
            CliModelInputs {
                hook: self.hook,
                hook_args: self.hook_args,
                model: self.model,
                adapter: self.adapter,
                endpoint: self.endpoint,
                api_key_env: self.api_key_env,
                reasoning_effort: self.reasoning_effort,
                coord_mode: None,
            },
            &CALL_CLI_MODEL_FLAGS,
            false,
        )
    }
}

impl ModelCallArgs {
    pub(crate) fn resolve(self) -> Result<(ResolvedCliModelConfig, u64), String> {
        let timeout_ms = self.timeout_ms;
        let resolved = self.base.resolve()?;
        Ok((resolved, timeout_ms))
    }
}

pub(crate) fn build_cli_hook_spec(
    command: Option<String>,
    args: Vec<String>,
    cmd_flag: &str,
    arg_flag: &str,
) -> Result<Option<ModelHookSpec>, String> {
    match command {
        Some(cmd) => {
            if cmd.trim().is_empty() {
                return Err(format!("`{cmd_flag}` executable path must not be empty"));
            }
            Ok(Some(ModelHookSpec { command: cmd, args }))
        }
        None if args.is_empty() => Ok(None),
        None => Err(format!("`{arg_flag}` requires `{cmd_flag} <EXECUTABLE>`")),
    }
}

pub(crate) fn build_cli_model_spec(
    inputs: CliModelInputs,
    flags: &CliModelFlags<'_>,
    require_model_for_effort: bool,
) -> Result<(Option<BuiltinModelSpec>, Option<String>), String> {
    for (value, flag) in [
        (&inputs.adapter, flags.adapter_flag),
        (&inputs.endpoint, flags.endpoint_flag),
        (&inputs.api_key_env, flags.api_key_env_flag),
    ] {
        if let Some(raw) = value
            && raw.trim().is_empty()
        {
            return Err(format!("`{flag}` must not be empty"));
        }
    }
    let normalized_effort = match inputs.reasoning_effort {
        Some(raw) => Some(validate_reasoning_effort(&raw)?),
        None => None,
    };
    let parsed_coord_mode = match inputs.coord_mode {
        Some(raw) => Some(CoordMode::parse(&raw)?),
        None => None,
    };
    match inputs.model {
        Some(m) => {
            if m.trim().is_empty() {
                return Err(format!("`{}` must not be empty", flags.model_flag));
            }
            Ok((
                Some(BuiltinModelSpec {
                    model: m,
                    adapter: inputs.adapter,
                    endpoint: inputs.endpoint,
                    api_key_env: inputs.api_key_env,
                    reasoning_effort: normalized_effort,
                    coord_mode: parsed_coord_mode,
                }),
                None,
            ))
        }
        None => {
            for (present, flag) in [
                (inputs.adapter.is_some(), flags.adapter_flag),
                (inputs.endpoint.is_some(), flags.endpoint_flag),
                (inputs.api_key_env.is_some(), flags.api_key_env_flag),
                (
                    require_model_for_effort && normalized_effort.is_some(),
                    flags.reasoning_effort_flag,
                ),
                (parsed_coord_mode.is_some(), flags.coord_mode_flag),
            ] {
                if present {
                    return Err(format!("`{flag}` requires `{} <MODEL>`", flags.model_flag));
                }
            }
            Ok((None, normalized_effort))
        }
    }
}

pub(crate) struct ResolvedCliModelConfig {
    pub(crate) hook: Option<ModelHookSpec>,
    pub(crate) model: Option<BuiltinModelSpec>,
    pub(crate) reasoning_effort: Option<String>,
}

pub(crate) fn resolve_cli_model_config(
    mut inputs: CliModelInputs,
    flags: &CliModelFlags<'_>,
    require_model_for_effort: bool,
) -> Result<ResolvedCliModelConfig, String> {
    let hook_spec = build_cli_hook_spec(
        inputs.hook.take(),
        std::mem::take(&mut inputs.hook_args),
        flags.hook_flag,
        flags.hook_arg_flag,
    )?;
    let (model_spec, effort_override) =
        build_cli_model_spec(inputs, flags, require_model_for_effort)?;
    if hook_spec.is_some() && model_spec.is_some() {
        return Err(format!(
            "pass either `{}` or `{}`, not both",
            flags.hook_flag, flags.model_flag
        ));
    }
    if hook_spec.is_some() && effort_override.is_some() {
        return Err(format!(
            "`{}` applies only to the built-in `{}`, not `{}`",
            flags.reasoning_effort_flag, flags.model_flag, flags.hook_flag
        ));
    }
    Ok(ResolvedCliModelConfig {
        hook: hook_spec,
        model: model_spec,
        reasoning_effort: effort_override,
    })
}

pub(crate) fn parse_optional_session_json(
    raw: Option<String>,
    flag: &str,
) -> Result<Option<serde_json::Value>, String> {
    match raw {
        Some(text) => case::parse_json_value(&text)
            .map(Some)
            .map_err(|err| format!("could not parse `{flag}`: {err}")),
        None => Ok(None),
    }
}

/// Whether a `da session` subcommand records the CLI `--plugin` paths in new
/// sessions. `da session daemon` starts sessions on behalf of later HTTP
/// callers, so it needs the same activated plugin list as `da session start`.
pub(crate) fn consumes_session_plugins(action: &SessionCommand) -> bool {
    match action {
        SessionCommand::Start(..) => true,
        #[cfg(feature = "live-preview")]
        SessionCommand::Daemon(..) => true,
        _ => false,
    }
}
