//! Tokens the App Server keeps in its own auth.json and can renew itself.

use std::path::Path;

use serde_json::Value;
use swage_core::RegisteredSecretValues;

pub const ACCESS_TOKEN: &str = "/tokens/access_token";
pub const REFRESH_TOKEN: &str = "/tokens/refresh_token";

/// A program may print an earlier token long after it changed. Keep every
/// reading masked until the gateway stops.
pub async fn conceal_tokens(auth_store: &Path, secrets: &RegisteredSecretValues) {
    // There is no file before sign-in. A read during a rewrite can fail too.
    let Some(kept) = tokio::fs::read(auth_store)
        .await
        .ok()
        .and_then(|kept| serde_json::from_slice::<Value>(&kept).ok())
    else {
        return;
    };
    for pointer in [ACCESS_TOKEN, REFRESH_TOKEN] {
        if let Some(token) = kept.pointer(pointer).and_then(Value::as_str)
            && !token.is_empty()
        {
            secrets.keep_given(token);
        }
    }
}
