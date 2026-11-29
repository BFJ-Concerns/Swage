//! The environment every command started for an agent is given.
//!
//! A command never inherits the gateway's own environment, which holds the
//! secret store's key, provider keys and whatever else the gateway was
//! started with. It is built from nothing: the development settings named
//! here, the operator's proxy where the command reaches the host's network,
//! the variables the operator lists in `[sandbox] environment_passthrough`,
//! and what the caller adds for the command itself.

use std::ffi::OsString;

/// The gateway's variables every agent command takes: where programs,
/// home, locale, terminal and the operator's tool caches and git
/// configuration are.
const DEVELOPMENT_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TERM",
    "COLORTERM",
    "TZ",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    // Where the operator keeps Go's, uv's and npm's caches, which the
    // sandbox policy opens where these name them.
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "UV_CACHE_DIR",
    "npm_config_cache",
    "NPM_CONFIG_CACHE",
    // Which system and global git configuration the operator uses.
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

/// The operator's proxy, which a command on the host's network uses as the
/// operator's own programs do.
pub const PROXY_VARIABLES: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// Where the command reaches the network: the host's network takes the
/// operator's proxy, an isolated or proxied one does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandNetwork {
    Host,
    Isolated,
}

/// The gateway's variables a command started for an agent takes: the
/// development settings, the proxy on the host's network, and the names in
/// `passthrough`, each where the gateway has it set.
pub fn constructed_environment(
    passthrough: &[String],
    network: CommandNetwork,
) -> Vec<(OsString, OsString)> {
    let proxy = match network {
        CommandNetwork::Host => PROXY_VARIABLES,
        CommandNetwork::Isolated => &[],
    };
    let mut environment: Vec<(OsString, OsString)> = Vec::new();
    let names = DEVELOPMENT_VARIABLES
        .iter()
        .chain(proxy)
        .copied()
        .chain(passthrough.iter().map(String::as_str));
    for name in names {
        if environment.iter().any(|(existing, _)| existing == name) {
            continue;
        }
        if let Some(value) = std::env::var_os(name) {
            environment.push((name.into(), value));
        }
    }
    environment
}

/// Replace `command`'s inherited environment with the constructed one.
/// What the caller sets afterwards is added to it.
pub fn construct_environment(
    command: &mut tokio::process::Command,
    passthrough: &[String],
    network: CommandNetwork,
) {
    command.env_clear();
    command.envs(constructed_environment(passthrough, network));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A variable the gateway has that nothing names stays behind; a
    /// development setting and a listed name are taken.
    #[test]
    fn only_named_variables_are_taken() {
        let _lock = crate::SANDBOX_TEST_ENV_LOCK.blocking_lock();
        // SAFETY: tests that change the process environment hold the lock.
        unsafe {
            std::env::set_var("SWAGE_TEST_UNNAMED_CREDENTIAL", "kept-out");
            std::env::set_var("SWAGE_TEST_LISTED", "listed");
        }
        let environment =
            constructed_environment(&["SWAGE_TEST_LISTED".to_owned()], CommandNetwork::Isolated);
        unsafe {
            std::env::remove_var("SWAGE_TEST_UNNAMED_CREDENTIAL");
            std::env::remove_var("SWAGE_TEST_LISTED");
        }
        let names: Vec<_> = environment.iter().map(|(name, _)| name.clone()).collect();
        assert!(names.contains(&"SWAGE_TEST_LISTED".into()));
        assert!(!names.contains(&"SWAGE_TEST_UNNAMED_CREDENTIAL".into()));
        if std::env::var_os("PATH").is_some() {
            assert!(names.contains(&"PATH".into()));
        }
    }
}
