//! SQLite-backed metadata store for Microwave Server.

mod artifacts;
mod authz;
mod backend;
mod backend_sqlite;
mod compression;
mod cookbooks;
mod derivations;
mod identity;
mod kv;
mod maintenance;
mod membership;
mod migration;
mod oauth;
mod objects;
mod policies;
mod quotas;
mod reports;
mod sandboxes;
pub mod search_job;
mod secrets;
mod sqlite;
pub mod timing;

pub use artifacts::{StoredCookbookArtifact, StoredCookbookArtifactVersion};
pub use authz::{Acl, AclEntry, Container, GlobalContainer, Group, GroupMembers, Permission};
pub use backend::{
    ArtifactRepository, AuthzRepository, CookbookRepository, HealthRepository, IdentityRepository,
    KvRepository, MembershipRepository, MetadataStore, NewNodeRun, NodeRunFilter, OAuthRepository,
    ObjectRepository, PolicyRepository, PoolStats, QuotaRepository, ReportRepository,
    SandboxRepository, SecretsRepository,
};
pub use compression::{
    decode_serialized, decode_serialized_optional, encode_serialized, encode_serialized_optional,
    Compression, COMPRESSED_PREFIX, MAX_DECOMPRESSED_BYTES,
};
pub use cookbooks::{parse_version, Frozen, StoredCookbookVersion};
pub use derivations::{cookbook_dependencies, environment_constraints};
pub use identity::{
    ActorKey, ActorType, Admin, Client, NewUserProvision, Org, Principal, RecoveryAuthentication,
    User, UserPatch, UserProfile, Validator,
};
pub use maintenance::{MaintenanceMode, MAINTENANCE_KV_KEY};
pub use membership::Invitation;
pub use migration::*;
pub use oauth::{
    validate_redirect_uri, Confidential, OAuthAccessGrant, OAuthAccessToken, OAuthApplication,
    RefreshToken, ID_SESSION_TTL_SECONDS,
};
pub use objects::{NewNode, StoredDataBagItem, StoredNode, StoredObject};
pub use policies::{
    StoredPolicy, StoredPolicyGroup, StoredPolicyGroupAssociation, StoredPolicyRevision,
};
pub use quotas::{count_sql, reject_if_full, QuotaKind, QuotaPolicy, QuotaTarget};
pub use reports::{normalize_rfc3339, NodeRunSummary, StoredNodeRun};
pub use sandboxes::SandboxCheck;
pub use secrets::{
    secret_kv_key, BOOKSHELF_ACCESS_KEY_ID, BOOKSHELF_SECRET_ACCESS_KEY, BOOKSHELF_SECRET_GROUP,
    OBJECT_STORE_SECRET_GROUP, OBJECT_STORE_SECRET_NAME, OTEL_SECRET_GROUP, OTEL_SECRET_NAME,
    WEBUI_PRIVATE_KEY_NAME, WEBUI_PUBLIC_KEY_NAME, WEBUI_SECRET_GROUP,
};
pub use sqlite::{SqliteStore, StoreError};
pub use timing::{DbSystem, StoreTimer};
