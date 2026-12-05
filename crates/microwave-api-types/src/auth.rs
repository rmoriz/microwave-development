//! The API version marker and the authenticated request context.
use microwave_store::{Org, Principal};

/// The Chef Server API version negotiated for the current request.
#[derive(Debug, Clone, Copy)]
pub struct ApiVersion(pub u8);

/// The authenticated principal of the current request.
#[derive(Debug, Clone)]
pub struct AuthContext {
    /// The user or client that signed the request.
    pub principal: Principal,
    /// The organization the request is scoped to, when it is org-scoped.
    pub org: Option<Org>,
    /// Name of the actor key that verified the request signature, when known.
    pub key_name: Option<String>,
    /// Whether the principal is the configured platform superuser.
    pub is_superuser: bool,
}
