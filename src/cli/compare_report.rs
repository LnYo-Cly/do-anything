//! `da compare` and `da report`.

use super::*;

pub(crate) fn compare(
    format: OutputFormat,
    baseline_dir: &std::path::Path,
    candidate_dir: &std::path::Path,
    partial: bool,
) -> ExitCode {
    let options = run_compare::CompareOptions { partial };
    match run_compare::compare_with_options(baseline_dir, candidate_dir, options) {
        Ok(report) => {
            let rendered = output::render_compare(&report, format.into());
            let _ = write_stdout(&rendered.stdout);
            let _ = write_stderr(&rendered.stderr);
            if report.is_ok() {
                DaExitCode::Success.into()
            } else {
                DaExitCode::TestFailure.into()
            }
        }
        Err(error) => {
            let rendered =
                output::render_compare_error(error.kind(), error.message(), format.into());
            let _ = write_stdout(&rendered.stdout);
            let _ = write_stderr(&rendered.stderr);
            error.exit_code().into()
        }
    }
}

pub(crate) fn write_markdown_summary(path: &std::path::Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "could not create summary directory `{}`: {error}",
                do_anything::core::paths::display(parent)
            )
        })?;
    }
    std::fs::write(path, content.as_bytes()).map_err(|error| {
        format!(
            "could not write summary `{}`: {error}",
            do_anything::core::paths::display(path)
        )
    })
}

/// Renders one recorded directory and reports where it was written.
pub(crate) fn report(
    format: OutputFormat,
    directory: &std::path::Path,
    output_file: Option<PathBuf>,
    shareable: bool,
    summary_md: Option<PathBuf>,
    report_link: Option<String>,
) -> ExitCode {
    let report = match html_report::build(directory, shareable) {
        Ok(report) => report,
        Err(error) => {
            let _ = write_stderr(&format!("error: {}\n", error.message()));
            return error.exit_code().into();
        }
    };
    let path = output_file.unwrap_or_else(|| directory.join("report.html"));
    if let Err(error) = report.write(&path) {
        let _ = write_stderr(&format!("error: {}\n", error.message()));
        return error.exit_code().into();
    }
    if let Some(summary_path) = summary_md {
        let default_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("report.html");
        let link = report_link.as_deref().unwrap_or(default_name);
        let md = report.summary_markdown(Some(link));
        if let Err(message) = write_markdown_summary(&summary_path, &md) {
            let _ = write_stderr(&format!("error: {message}\n"));
            return DaExitCode::Environment.into();
        }
    }
    let rendered = output::render_report(report.summary(), &path, format.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    DaExitCode::Success.into()
}
