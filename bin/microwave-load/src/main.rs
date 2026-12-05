//! Command-line entry point for the `microwave-load` load driver.
//!
//! All parsing and reporting lives in the `microwave-load` library; this binary
//! only turns its exit status into a process exit code.

use std::process::ExitCode;

fn main() -> ExitCode {
    microwave_load::run().code()
}
