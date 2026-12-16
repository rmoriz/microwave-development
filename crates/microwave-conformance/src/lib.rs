//! Black-box conformance harness for Microwave Server and Chef-compatible servers.

mod artifacts;
mod client;
mod config;
mod ctl;
mod error;
mod mcp;
mod seed;
mod server;
mod sinks;
mod world;

pub use artifacts::{artifacts_root, RunDir};
pub use client::{Client, HttpResponse, SigningOptions};
pub use config::ServerConfig;
pub use ctl::{Ctl, CtlOutput};
pub use error::HarnessError;
pub use mcp::McpClient;
pub use microwave_crypto::SignVersion;
pub use seed::{unique_name, Actor, Org};
pub use server::ManagedServer;
pub use sinks::{CapturedHttpRequest, CapturedMail, HttpSink, SmtpSink};
pub use world::{ExternalTarget, World};
