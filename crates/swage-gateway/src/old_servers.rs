//! The old servers a configuration lets Swage connect to
//! (`[connections] old_servers`), handed to what opens every connection.

use std::convert::Infallible;
use std::path::Path;
use std::time::Duration;

use swage_config::ResolvedConfig;
use swage_outbound_tls::PeerTrust;
use swage_protocol::client::runtime_settings::old_server;

/// Let every client of this process, the gateway's, connect to the old servers
/// `config` names, and to no other. A connection that needed a name since
/// removed is closed.
pub(crate) fn allow_configured(config: &ResolvedConfig) {
    allow("Old servers in Settings → Tools", config);
}

/// Where a person of a command that connects to a gateway names an old server.
const THIS_MACHINES: &str = "old_servers under [connections] in this machine's config.toml";

/// [`allow_configured`] for a command that connects to the gateway at
/// `address` from a process of its own, by the configuration of the machine
/// it runs on.
///
/// The configuration is read only for a secured address, since no other needs
/// it. One that cannot be read allows nothing, and the command goes on: it
/// matters only where the gateway's server turns out to be old.
pub(crate) fn allow_configured_on_this_machine(address: &str) {
    if needs_no_list(address) {
        return;
    }
    let config = swage_config::load_running_config().unwrap_or_else(|error| {
        eprintln!(
            "swage: this machine's configuration could not be read, so any old servers it names \
             are not allowed: {error}"
        );
        ResolvedConfig::default()
    });
    allow(THIS_MACHINES, &config);
}

/// [`allow_configured_on_this_machine`] for a command that goes on running,
/// and then whatever the file is changed to name, until the future is
/// dropped. A file that cannot be read once it has changed leaves the list as
/// it was.
pub(crate) async fn follow_configured_on_this_machine(address: &str) -> Infallible {
    allow_configured_on_this_machine(address);
    if needs_no_list(address) {
        return std::future::pending().await;
    }
    let Ok(root) = swage_config::resolve_root() else {
        return std::future::pending().await;
    };
    follow(&root, LOOKS_EVERY, |config| allow(THIS_MACHINES, config)).await
}

/// How often a command looks whether its machine's configuration has changed.
const LOOKS_EVERY: Duration = Duration::from_secs(2);

/// Tell `changed` the configuration under `root` each time its file changes.
async fn follow(root: &Path, every: Duration, changed: impl Fn(&ResolvedConfig)) -> Infallible {
    let read = || tokio::fs::read(root.join("config.toml"));
    // A file that is not there is one more thing it can have changed to.
    let mut acted_on = read().await.ok();
    let mut seen = acted_on.clone();
    loop {
        tokio::time::sleep(every).await;
        let now = read().await.ok();
        // A file seen the same twice is not half written.
        let settled = now == seen;
        seen = now;
        if !settled || seen == acted_on {
            continue;
        }
        acted_on.clone_from(&seen);
        match swage_config::load_running_config_from(root) {
            Ok(config) => changed(&config),
            Err(error) => eprintln!(
                "swage: this machine's configuration was changed and could not be read, so the \
                 old servers it named before still stand: {error}"
            ),
        }
    }
}

/// Whether a connection to `address` is made without TLS, so that no old
/// server is met on it.
fn needs_no_list(address: &str) -> bool {
    PeerTrust::for_address(address) == PeerTrust::no_certificate()
}

fn allow(named_in: &'static str, config: &ResolvedConfig) {
    let named = &config.runtime.connections.old_servers;
    // Every entry names a server: a configuration holding one that does not
    // fails to load, and a save of one is refused.
    let servers = named.iter().filter_map(|entry| old_server(entry));
    swage_outbound_tls::allow_old_servers(named_in, servers);
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn a_list_changed_while_a_command_runs_is_followed() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.toml");
        let write = |servers: &str| {
            let whole = file.with_extension("new");
            std::fs::write(&whole, format!("[connections]\nold_servers = {servers}")).unwrap();
            std::fs::rename(whole, &file).unwrap();
        };
        write("['printer.example']");
        let told = Mutex::new(Vec::new());
        let following = follow(root.path(), Duration::from_millis(5), |config| {
            let named = &config.runtime.connections.old_servers;
            told.lock().unwrap().push(named.clone());
        });
        let changing = async {
            let until = async |count: usize| {
                while told.lock().unwrap().len() < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(told.lock().unwrap().is_empty(), "nothing has changed yet");
            write("[]");
            until(1).await;
            // A file that cannot be read changes nothing.
            write("[");
            tokio::time::sleep(Duration::from_millis(50)).await;
            write("['other.example:8443']");
            until(2).await;
        };
        tokio::select! {
            never = following => match never {},
            () = changing => {}
        }
        assert_eq!(
            *told.lock().unwrap(),
            [vec![], vec!["other.example:8443".to_owned()]]
        );
    }
}
