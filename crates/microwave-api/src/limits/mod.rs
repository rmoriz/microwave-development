//! In-memory request limits.
//!
//! The limiter engine lives in `microwave-limits`; the axum admission layer
//! stays here because it depends on bookshelf authentication and the landing
//! page helpers.

pub mod layer;

pub use layer::{admission, AdmissionApplied};
pub use microwave_limits::{
    bucket, client_ip, proxy_matches, source, LimitPermit, Limiter, Rejection, Scope,
};
