use std::process::ExitCode;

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
