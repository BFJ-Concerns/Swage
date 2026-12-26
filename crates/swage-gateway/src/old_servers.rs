//! The old servers a configuration lets Swage connect to
//! (`[connections] old_servers`), handed to what opens every connection.

use swage_config::ResolvedConfig;
use swage_outbound_tls::PeerTrust;
use swage_protocol::client::runtime_settings::old_server;

/// Let every client of this process, the gateway's, connect to the old servers
/// `config` names, and to no other. A connection that needed a name since
/// removed is closed.
pub(crate) fn allow_configured(config: &ResolvedConfig) {
    allow("Old servers in Settings → Tools", config);
}

/// [`allow_configured`] for a command that connects to the gateway at
/// `address` from a process of its own, by the configuration of the machine
/// it runs on.
///
/// The configuration is read only for a secured address, since no other needs
/// it. One that cannot be read allows nothing, and the command goes on: it
/// matters only where the gateway's server turns out to be old.
pub(crate) fn allow_configured_on_this_machine(address: &str) {
    if PeerTrust::for_address(address) == PeerTrust::no_certificate() {
        return;
    }
    let config = swage_config::load_running_config().unwrap_or_else(|error| {
        eprintln!(
            "swage: this machine's configuration could not be read, so any old servers it names \
             are not allowed: {error}"
        );
        ResolvedConfig::default()
    });
    allow(
        "old_servers under [connections] in this machine's config.toml",
        &config,
    );
}

fn allow(named_in: &'static str, config: &ResolvedConfig) {
    let named = &config.runtime.connections.old_servers;
    // Every entry names a server: a configuration holding one that does not
    // fails to load, and a save of one is refused.
    let servers = named.iter().filter_map(|entry| old_server(entry));
    swage_outbound_tls::allow_old_servers(named_in, servers);
}
