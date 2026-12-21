//! Entry point: parse arguments, call the library and map the result to an exit code.
//!
//! Every command lives in [`cli`]; this file only starts the process.

mod cli;

#[cfg(all(windows, feature = "desktop"))]
use do_anything::drivers;

use std::process::ExitCode;

use cli::run_main;

fn main() -> ExitCode {
    #[cfg(all(windows, feature = "desktop"))]
    {
        if let Some(code) = drivers::desktop::maybe_run_internal_uia_invoke() {
            return ExitCode::from(code);
        }
        drivers::desktop::enable_internal_uia_invoke_helper();
    }

    #[cfg(windows)]
    {
        // Windows MSVC defaults the OS main-thread PE stack reserve to 1 MiB,
        // which unoptimized debug builds with deep clap/tokio/reqwest/rustls
        // call chains can still approach; match Unix's 8 MiB main-thread stack.
        match std::thread::Builder::new()
            .name("da-main".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(run_main)
        {
            Ok(handle) => match handle.join() {
                Ok(code) => code,
                Err(payload) => std::panic::resume_unwind(payload),
            },
            Err(_) => run_main(),
        }
    }
    #[cfg(not(windows))]
    {
        run_main()
    }
}
