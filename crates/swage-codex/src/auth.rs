//! Tokens the App Server keeps in its own auth.json and can renew itself.

use std::path::Path;

use swage_core::RegisteredSecretValues;

pub const ACCESS_TOKEN: &str = "/tokens/access_token";
pub const REFRESH_TOKEN: &str = "/tokens/refresh_token";

pub const TOKEN_FIELDS: &[&str] = &[ACCESS_TOKEN, REFRESH_TOKEN];

/// A program may print an earlier token long after it changed. Keep every
/// reading masked until the gateway stops.
pub async fn conceal_tokens(auth_store: &Path, secrets: &RegisteredSecretValues) {
    // There is no file before sign-in. A read during a rewrite can fail too.
    if let Ok(bytes) = tokio::fs::read(auth_store).await {
        secrets.keep_json_fields(&bytes, TOKEN_FIELDS);
    }
}
