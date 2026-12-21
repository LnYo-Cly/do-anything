//! Resolves a step input and the variable sources of a run.

use super::*;

pub(crate) fn resolve_step_input(
    action: Option<String>,
    use_step: Option<String>,
    args: Vec<(String, String)>,
    with: Option<String>,
    step: Option<String>,
    file: Option<PathBuf>,
    save: Vec<(String, String)>,
) -> Result<StepInput, String> {
    let chosen_action = match (action, use_step) {
        (Some(_), Some(_)) => {
            return Err(
                "pass either positional `<action>` or `--use <step>`, not both".to_string(),
            );
        }
        (Some(a), None) => Some(a),
        (None, Some(u)) => Some(u),
        (None, None) => None,
    };

    let sources = [
        chosen_action.is_some() || !args.is_empty() || with.is_some() || !save.is_empty(),
        step.is_some(),
        file.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();

    if sources > 1 {
        return Err(
            "provide one step source: stdin, `--file`, `--step`, or `<action>`/`--use` flags"
                .to_string(),
        );
    }

    if let Some(path) = file {
        if path.as_os_str() == "-" {
            let mut text = String::new();
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("could not read step from stdin: {error}"))?;
            if text.trim().is_empty() {
                return Err("stdin was empty; pass a YAML or JSON step".to_string());
            }
            return Ok(StepInput::Text(text));
        }
        let text = std::fs::read_to_string(&path).map_err(|error| {
            format!(
                "could not read step file `{}`: {error}",
                path.to_string_lossy()
            )
        })?;
        return Ok(StepInput::Text(text));
    }

    if let Some(text) = step {
        if text.trim().is_empty() {
            return Err("`--step` must not be empty".to_string());
        }
        return Ok(StepInput::Text(text));
    }

    if let Some(action) = chosen_action {
        return Ok(StepInput::Flags {
            action,
            with_raw: with,
            args,
            save,
        });
    }

    if !args.is_empty() || with.is_some() || !save.is_empty() {
        return Err(
            "`--arg`, `--with`, and `--save` require a step name (`<action>` or `--use`)"
                .to_string(),
        );
    }

    if io::stdin().is_terminal() {
        return Err(
            "no step provided; pipe a YAML/JSON step on stdin, pass `--file`, `--step`, or `<action> --arg key=value`"
                .to_string(),
        );
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| format!("could not read step from stdin: {error}"))?;
    if text.trim().is_empty() {
        return Err(
            "no step provided on stdin; pipe a YAML/JSON step, pass `--file`, `--step`, or `<action> --arg key=value`"
                .to_string(),
        );
    }
    Ok(StepInput::Text(text))
}

/// Variables that come from outside the case file, in increasing precedence.
#[derive(Debug, Default)]
pub(crate) struct VarSources {
    /// The values of each `--vars-file`, with the file they came from, in
    /// command-line order.
    pub(crate) files: Vec<(PathBuf, Vec<(String, String)>)>,
    /// The values of each `--var`.
    pub(crate) inline: Vec<(String, String)>,
}

impl VarSources {
    /// Reads every `--vars-file` in command-line order.
    ///
    /// The file each value came from is kept so that a problem inside one can
    /// name it; the values are applied in this order, so a later file wins.
    pub(crate) fn load(paths: &[PathBuf], inline: &[(String, String)]) -> Result<Self, String> {
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            files.push((path.clone(), case::load_vars_file(path)?));
        }
        Ok(Self {
            files,
            inline: inline.to_vec(),
        })
    }
}

/// Reports a problem with the command line without running anything.
pub(crate) fn usage_error(message: &str) -> ExitCode {
    let _ = write_stderr(&format!("error: {message}\n"));
    DaExitCode::Usage.into()
}

/// Refuses a record directory that already holds files.
///
/// Writing a second run into the same names would leave a mix of two runs, and
/// deleting the old contents could destroy evidence the user still needs.
pub(crate) fn check_record_directory(directory: &PathBuf) -> Result<(), String> {
    match std::fs::metadata(directory) {
        Ok(metadata) if !metadata.is_dir() => Err(format!(
            "`{}` is not a directory; choose an empty directory for `--record`",
            do_anything::core::paths::display(directory)
        )),
        Ok(_) => {
            let mut entries = std::fs::read_dir(directory).map_err(|error| {
                format!(
                    "could not read `{}`: {error}",
                    do_anything::core::paths::display(directory)
                )
            })?;
            if entries.next().is_some() {
                return Err(format!(
                    "`{}` is not empty; choose an empty directory for `--record` or remove its contents first",
                    do_anything::core::paths::display(directory)
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not check `{}`: {error}",
            do_anything::core::paths::display(directory)
        )),
    }
}
