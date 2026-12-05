//! Command-line entry point for `microwave-ctl`.
//!
//! Delegates argument parsing and dispatch to [`microwave_ctl::run`] and maps
//! the resulting [`microwave_ctl::CtlError`] onto the process exit code.

use std::process::ExitCode;

#[expect(
    clippy::print_stderr,
    reason = "CLI diagnostics are the program's output on stderr"
)]
fn main() -> ExitCode {
    match microwave_ctl::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(microwave_ctl::CtlError::Exit(code)) => ExitCode::from(code),
        Err(microwave_ctl::CtlError::Coded { code, message }) => {
            eprintln!("error: {message}");
            // An error must never report success, even if a command carries a
            // zero code.
            ExitCode::from(if code == 0 { 1 } else { code })
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
