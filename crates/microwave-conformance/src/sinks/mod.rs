//! In-process SMTP and HTTP callback sinks for observing server side effects.

mod http;
mod smtp;

pub use http::{CapturedHttpRequest, HttpSink};
pub use smtp::{CapturedMail, SmtpSink};
