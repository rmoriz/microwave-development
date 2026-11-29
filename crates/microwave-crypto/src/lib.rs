//! Chef-compatible request authentication primitives.

pub mod auth;
pub mod error;
pub mod keygen;
pub mod password;
pub mod signature;

pub use auth::{
    canonical_path, canonical_request, content_hash, parse_sign_header, CanonicalRequest,
    SignVersion,
};
pub use error::CryptoError;
pub use keygen::{KeyPair, KeygenCache, KeygenStatus};
pub use password::{
    hash_password, needs_upgrade, verify_password, PasswordHash, MIN_PASSWORD_LENGTH,
};
pub use signature::{
    decode_signature, generate_rsa_keypair, parse_private_key_pem, parse_public_key_pem,
    public_key_bits, public_key_fingerprint, public_key_pem_from_private, sign_request,
    verify_request, AuthHeaders,
};
