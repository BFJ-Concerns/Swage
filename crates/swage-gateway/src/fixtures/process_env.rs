use std::ffi::{OsStr, OsString};
use std::sync::{Mutex, MutexGuard};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use swage_storage::MANAGED_SECRET_KEY_ENV;

static PROCESS_ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restores the original value of each variable before releasing the lock.
/// Unit tests await their lock. Integration tests take a blocking lock in
/// their own test executable.
pub struct ProcessEnvGuard<L = MutexGuard<'static, ()>> {
    _lock: L,
    saved_vars: Vec<(OsString, Option<OsString>)>,
}

impl Default for ProcessEnvGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessEnvGuard {
    pub fn new() -> Self {
        Self::holding(
            PROCESS_ENV_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

#[cfg(test)]
impl ProcessEnvGuard<tokio::sync::MutexGuard<'static, ()>> {
    /// Acquires the async process-environment lock for unit tests.
    ///
    /// When a test also holds `test_support::SwageHomeGuard`, acquire
    /// `SwageHomeGuard` before calling this so concurrent tests cannot
    /// deadlock on opposite lock orders.
    pub(crate) async fn lock() -> Self {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        Self::holding(LOCK.lock().await)
    }
}

impl<L> ProcessEnvGuard<L> {
    pub(crate) fn holding(lock: L) -> Self {
        Self {
            _lock: lock,
            saved_vars: Vec::new(),
        }
    }

    pub fn set_swage_home(&mut self, path: &std::path::Path) {
        self.set_var("SWAGE_HOME", path);
    }

    pub fn set_managed_secret_key(&mut self, byte: u8) {
        self.set_var(MANAGED_SECRET_KEY_ENV, BASE64.encode([byte; 32]));
    }

    pub fn remove_managed_secret_key(&mut self) {
        self.remove_var(MANAGED_SECRET_KEY_ENV);
    }

    pub fn set_var<K, V>(&mut self, key: K, value: V)
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.save_original(&key);
        unsafe { std::env::set_var(key, value) };
    }

    pub fn remove_var<K>(&mut self, key: K)
    where
        K: AsRef<OsStr>,
    {
        self.save_original(&key);
        unsafe { std::env::remove_var(key) };
    }

    fn save_original<K>(&mut self, key: K)
    where
        K: AsRef<OsStr>,
    {
        let key = key.as_ref().to_os_string();
        if self.saved_vars.iter().any(|(saved, _)| saved == &key) {
            return;
        }
        self.saved_vars.push((key.clone(), std::env::var_os(key)));
    }
}

impl<L> Drop for ProcessEnvGuard<L> {
    fn drop(&mut self) {
        for (key, value) in self.saved_vars.iter().rev() {
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}
