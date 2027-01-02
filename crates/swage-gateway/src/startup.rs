//! Gateway startup sequence extracted from main.rs.
//!
//! Encapsulates the full gateway lifecycle — configuration, storage, provider,
//! tools, sandbox, binding, serving, and shutdown — in a callable function.
//! Consumed by both `--server-mode` (background daemon) and `--foreground`
//! (with output attached to the terminal).

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use swage_client::runtime::RuntimeMetadata;
use swage_config::LogLevel;
use swage_storage::{ChannelQueueStore, WorkflowStore};
use tokio_util::sync::CancellationToken;

use crate::model_connection::HeldCorrections;
use crate::self_restart::{RunEnd, StartedAs};
use crate::settings::model_check::{ModelChecks, PendingChecks};

/// Why a provider whose turns run in an installed program answers no single
/// completion ([`swage_config::Protocol::runs_installed_program`]).
const INSTALLED_PROGRAM_COMPLETION_REFUSAL: &str =
    "this model runs whole turns in its maker's installed program, which answers no other request";

/// The store's file name under the data root.
pub(crate) const STORE_FILE: &str = "swage.db";

pub(crate) fn gateway_bind_address(
    host: &str,
    port: u16,
) -> Result<SocketAddr, swage_client::error::ClientError> {
    if let Ok(ip) = host.parse::<Ipv6Addr>() {
        return Ok(SocketAddr::new(ip.into(), port));
    }
    format!("{host}:{port}").parse().map_err(|_| {
        swage_client::error::ClientError::InvalidBindHost {
            host: host.to_owned(),
        }
    })
}

/// Run the gateway while the caller retains its hold through runtime
/// shutdown, and say whether it ended to stop or to be started again as
/// `started_as` says.
pub async fn run_gateway(
    port: Option<u16>,
    host: Option<String>,
    log: Option<PathBuf>,
    started_as: &StartedAs,
    hold: &mut Option<crate::data_root_hold::DataRootHold>,
) -> Result<RunEnd, String> {
    use crate::data_root_hold::DataRootHold;
    use crate::launch::{CommitRefused, Launch};

    let stop = CancellationToken::new();
    let signals = crate::shutdown::watch_startup_signals(stop.clone())
        .map_err(|error| format!("Cannot watch gateway shutdown signals: {error}"))?;
    if hold.is_none() {
        let root = swage_config::discovery::effective_root_path();
        *hold = Some(DataRootHold::acquire(&root).map_err(|error| error.to_string())?);
    }
    let held = hold.as_ref().expect("gateway has its startup hold");
    let root = held.path().to_path_buf();
    let fresh_start = FreshStart {
        program: started_as.program().to_path_buf(),
        port,
        host: host.clone(),
        root_identity: directory_identity(&root),
        named_root: swage_config::discovery::effective_root_path(),
        key_from_environment: std::env::var_os(swage_storage::MANAGED_SECRET_KEY_ENV).is_some(),
    };
    let check_root = || {
        if held.names_held_directory() {
            Ok(())
        } else {
            Err(format!(
                "The data root {} no longer names the held directory. Check the path and start again.",
                held.path().display()
            ))
        }
    };
    check_root()?;
    let directory = crate::launch::directory(&root).map_err(|error| {
        format!(
            "Cannot locate the launch directory for {}: {error}",
            root.display()
        )
    })?;
    let mut launch = Launch::begin(&directory, &root, stop.clone()).map_err(|error| {
        format!(
            "Cannot record gateway startup in {}: {error}",
            directory.display()
        )
    })?;
    if !held.holds_directory_lock() {
        eprintln!(
            "The account's hold on {} is active. Another account holds the directory lock used by Swage 0.0.3.",
            root.display()
        );
    }
    let io_root = held.io_root();
    let db_path = io_root.join(STORE_FILE);
    let describe = |reason| describe_root_error(&io_root, &root, reason);
    let store_error =
        |error: &swage_core::StorageError| describe(storage_open_error(&db_path, error));
    let checked = async {
        launch.reading_store();
        swage_storage::SqliteStorage::check_known(&db_path).map_err(|error| store_error(&error))?;
        launch.checking();
        let (config, managed_secret_key, listing_problem) =
            read_launch_config(&root, port, host, &stop).await?;
        let opened_placement = open_provider_call_placement(held)?;
        let address = gateway_bind_address(&config.server.host, config.server.port)
            .map_err(|error| error.to_string())?;
        let listener = started_as
            .listen(address)
            .await
            .map_err(|error| format!("Failed to bind to {address}: {error}"))?;
        init_logging(&config);
        crate::old_servers::allow_configured(&config);
        launch.reading_store();
        let prepared = swage_storage::SqliteStorage::prepare_in_data_root(
            &db_path,
            &DataRootAtStart {
                root: &io_root,
                named_root: &root,
                config: &config,
                listing_problem: listing_problem.as_ref(),
                managed_secret_key: &managed_secret_key,
            },
            |release| {
                eprintln!("Carrying the store forward from release {release}...");
                launch.carrying(release);
            },
        )
        .map_err(|error| store_error(&error))?;
        launch.checking();
        if stop.is_cancelled() {
            return Err("Gateway startup was stopped before the store committed.".into());
        }
        check_root()?;
        Ok::<_, String>((
            prepared,
            config,
            listener,
            opened_placement,
            managed_secret_key,
        ))
    }
    .await;
    let (prepared, config, listener, opened_placement, managed_secret_key) = match checked {
        Ok(checked) => checked,
        Err(reason) => {
            launch.refuse(&reason);
            signals.abort();
            return Err(reason);
        }
    };
    let commit_error = |error: &CommitRefused| match error {
        CommitRefused::Stopped => "Gateway startup was stopped before the store committed.".into(),
        CommitRefused::Store(error) => store_error(error),
        CommitRefused::Record(error) => format!(
            "Cannot record the gateway commit in {}: {error}",
            directory.display()
        ),
    };
    let (mut admitted, committed) = launch
        .commit(prepared, commit_error)
        .map_err(|error| commit_error(&error))?;
    let result = async {
        check_root()?;
        if let Some(log) = log {
            let destination = log
                .strip_prefix(&root)
                .map_or_else(|_| log.clone(), |name| io_root.join(name));
            crate::cli::start::publish_detached_output(&directory, &destination)
                .map_err(describe)?;
        }
        let storage = committed.open().map_err(|error| store_error(&error))?;
        install_managed_secret_key(&io_root, managed_secret_key).map_err(describe)?;
        let placement = match opened_placement {
            Some(placement) => placement,
            None => hold_provider_call_placement(held)?,
        };
        crate::heap_future::build(|| {
            run_admitted(
                placement,
                config,
                held,
                listener,
                Arc::new(storage),
                &mut admitted,
                fresh_start,
                stop.clone(),
            )
        })
        .await
    }
    .await;
    let result = match result {
        Ok(RunEnd::ToRestart { .. }) if crate::shutdown::stop_signalled_by_now(&stop).await => {
            crate::shutdown::clear_pending_restart_notice(&io_root);
            Ok(RunEnd::Stopped)
        }
        result => result,
    };
    signals.abort();
    match &result {
        Ok(_) => admitted.stopped(),
        Err(error) => admitted.fail(error),
    }
    result
}

/// A configuration file may be a pipe. Its reader owns no hold and writes
/// nothing, so the gateway can exit while the file is still waiting for input.
async fn read_launch_config(
    root: &std::path::Path,
    port: Option<u16>,
    host: Option<String>,
    stop: &CancellationToken,
) -> Result<
    (
        swage_config::ResolvedConfig,
        ManagedSecretKey,
        Option<swage_config::ConfigProblem>,
    ),
    String,
> {
    let root = root.to_owned();
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("gateway-config".into())
        .spawn(move || {
            let result = (|| {
                let (config, listing_problem) = configured_to_serve(&root, port, host)?;
                Ok((config, read_managed_secret_key(&root)?, listing_problem))
            })();
            let _ = send.send(result);
        })
        .map_err(|error| format!("Cannot start configuration reader: {error}"))?;
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err("Gateway startup was stopped before the store committed.".into()),
        result = receive => result.map_err(|_| "The configuration reader exited unexpectedly.")?,
    }
}

/// What every provider's adapter is built with and tells how its calls went.
#[derive(Default)]
struct ProviderWatch {
    checks: Arc<ModelChecks>,
    corrections: Arc<HeldCorrections>,
    standings: Arc<crate::provider_standing::ProviderStandings>,
}

impl ProviderWatch {
    fn of(state: &crate::state::AppState) -> Self {
        Self {
            checks: Arc::clone(&state.model_checks),
            corrections: Arc::clone(&state.model_corrections),
            standings: Arc::clone(&state.provider_standings),
        }
    }
}

/// Build the initial adapters with the check queue the gateway will start and
/// the record of how providers answer that it will read. Without plugin
/// providers these adapters stay in use after startup.
/// Keep the file startup read alive for every sandbox derived from this state.
pub(crate) async fn gateway_state(
    storage: Arc<swage_storage::SqliteStorage>,
    keys: &crate::provider_keys::ProviderKeys,
    call_wrapper: Option<Arc<dyn swage_provider::CallWrapper>>,
    config: swage_config::ResolvedConfig,
    tool_dispatcher: crate::tool::ToolDispatcher,
    root: PathBuf,
    placement_file: swage_sandbox::HeldFile,
) -> crate::state::AppState {
    let watch = ProviderWatch::default();
    let provider = create_provider_with_retry(
        &config,
        keys,
        &(storage.clone() as Arc<dyn swage_storage::store::Storage>),
        &watch,
        None,
        call_wrapper,
        swage_provider::retry::RetryConfig::default(),
    )
    .await;
    let mut state = crate::state::AppState::new_with_config_root(
        storage.clone(),
        storage,
        provider,
        config,
        tool_dispatcher,
        None,
        root,
    );
    state.model_checks = watch.checks;
    state.model_corrections = watch.corrections;
    watch.standings.announce_on(state.broadcast.clone());
    state.provider_standings = watch.standings;
    state.provider_call_placement_file = Some(Arc::new(placement_file));
    state
}

async fn run_admitted(
    (placement, placement_file): (swage_config::ProviderCallPlacement, swage_sandbox::HeldFile),
    mut config: swage_config::ResolvedConfig,
    held: &crate::data_root_hold::DataRootHold,
    listener: tokio::net::TcpListener,
    raw_storage: Arc<swage_storage::SqliteStorage>,
    admitted: &mut crate::launch::Admitted,
    fresh_start: FreshStart,
    stop: CancellationToken,
) -> Result<RunEnd, String> {
    let root = held.path().to_path_buf();
    let io_root = held.io_root();
    // Every record written from here on is masked against the registered
    // values, so they are read before the start records anything.
    let background_shutdown = stop.child_token();
    let _cancel_on_exit = background_shutdown.clone().drop_guard();
    let startup_secret_manager = crate::secret::SecretManager::new(
        Arc::clone(&raw_storage) as Arc<dyn swage_storage::store::Storage>
    )
    .stopping_on(background_shutdown.clone())
    .storing_in(&config.runtime.logins);
    startup_secret_manager
        .read_registered_values_at_start()
        .await
        .map_err(|error| format!("Failed to read the stored secrets: {error}"))?;
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok().map(PathBuf::from);
    let metadata_path = RuntimeMetadata::metadata_path_for(
        std::env::var("SWAGE_HOME")
            .is_ok()
            .then_some(io_root.as_path()),
        runtime_dir.as_deref(),
        &io_root,
    );
    swage_sandbox::configure_environment_passthrough(
        config.sandbox.environment_passthrough.clone(),
    );
    info!(root = %root.display(), "Swage data root resolved");
    // Beside the start, which a locked password store must not hold up.
    let other_stores = startup_secret_manager.clone();
    tokio::spawn(async move { other_stores.read_other_stores().await });
    if let Err(problem) = swage_config::ModelListings::load(&root) {
        warn!(%problem, "the saved model listings could not be read");
    }
    // Step 5: The initial catalogue, adapters and first listing sweep share the
    // same key reads, including when startup rebuilds after loading plugins.
    let startup_keys = crate::provider_keys::ProviderKeys::new(&startup_secret_manager);
    startup_keys.retain_current_findings(&mut config).await;
    log_default_model(&config.models);
    crate::plugin::provider_wrapper::record_placement_read_at_start(
        raw_storage.as_ref(),
        &placement,
    )
    .await;
    let provider_calls =
        crate::plugin::provider_wrapper::InstallCallWrapper::for_placement(placement);
    let provider_call_wrapper = provider_calls
        .clone()
        .map(|wrapper| wrapper as Arc<dyn swage_provider::CallWrapper>);

    // Step 6: Build the tool dispatch pipeline from the root selected above.
    let tool_dispatcher = build_tool_dispatcher(
        &config,
        Arc::clone(&raw_storage) as Arc<dyn swage_storage::store::Storage>,
    );

    // Step 7: Assemble application state, including the message router
    // and hooks that startup recovery and live turns share. No work starts yet.
    let mut state = gateway_state(
        raw_storage.clone(),
        &startup_keys,
        provider_call_wrapper.clone(),
        config.clone(),
        tool_dispatcher,
        root,
        placement_file,
    )
    .await;
    let voice_provider = create_voice_provider(
        &config,
        &startup_keys,
        raw_storage.as_ref(),
        provider_call_wrapper,
    )
    .await;

    state.replace_voice_provider(voice_provider);
    state.secret_manager = Arc::new(startup_secret_manager);
    state.telegram = create_telegram_client(&state);
    state.fresh_start = Some(Arc::new(fresh_start));
    // The wrappers are served from the plugins this state holds, loaded
    // below; a call made before they load is stopped, never sent unwrapped.
    if let Some(wrapper) = provider_calls {
        state.place_provider_wrappers(wrapper);
    }
    // The token gate for this binding: a loopback binding is never gated; a
    // private-network binding asks every request from beyond loopback for the
    // token in the data root, generated now if absent.
    state.access_gate = Arc::new(
        crate::access_gate::AccessGate::for_binding(&state.config_root, &config.server.host)
            .map_err(|error| format!("Failed to read or create the gateway token: {error}"))?,
    );
    let gateway_port = listener
        .local_addr()
        .map_err(|error| format!("Failed to read the port the gateway is bound to: {error}"))?
        .port();
    state.serve_on_port(gateway_port);
    // Whether this machine can run the sandbox, found once, before any turn
    // reads it; the trail gains a record when the finding differs from the
    // last one recorded.
    let host_sandbox = state.host_sandbox().clone();
    if let (Some(detail), Some(ways_out)) =
        (host_sandbox.unavailable_detail(), host_sandbox.ways_out())
    {
        if config.sandbox.enabled {
            let until_then =
                crate::host_sandbox::until_then(config.sandbox.allow_degraded_execution);
            warn!("This machine cannot run the sandbox: {detail}. {ways_out} {until_then}");
        } else {
            info!(
                "This machine cannot run the sandbox ({detail}); the install runs turns without it"
            );
        }
    }
    if let Some(limits) = crate::host_sandbox::limits(&state).await {
        warn!("{}", crate::host_sandbox::limits_notice(&limits));
    }
    if crate::host_sandbox::ssh_agent_empty(&host_sandbox, config.sandbox.enabled).await
        == Some(true)
    {
        warn!("{}", crate::host_sandbox::EMPTY_AGENT_NOTICE);
    }
    // Before the record below, which is how a new install is told from one
    // in use.
    if let Err(error) = crate::setup::ask_a_new_install(&state).await {
        return Err(format!(
            "Failed to record whether this install is new: {error}"
        ));
    }
    if let Err(error) = crate::host_sandbox::record_probe(
        &state,
        &host_sandbox,
        &crate::host_sandbox::cannot_refuse(),
    )
    .await
    {
        return Err(format!(
            "Failed to record whether this machine can run the sandbox: {error}"
        ));
    }
    // The install's security settings take effect now, for requests outside
    // any turn as much as for turns: a relaxation a hand edit made — the
    // access gate off, the sandbox off — is recorded before anything uses it.
    if let Err(error) = crate::security_settings::record_install_settings_in_force(&state).await {
        return Err(format!(
            "Failed to record the install's security settings: {error}"
        ));
    }
    // Installed plugins come up from their records. Each session selects
    // from their tools when its dispatcher is built.
    if let Err(error) = state.plugins.load().await {
        return Err(format!("Failed to load installed plugins: {error}"));
    }
    // The turn graph's revisions come up from their records; an install
    // with none starts on the shipped graph.
    if let Err(error) = state.turn_graph.load().await {
        return Err(format!("Failed to load the turn graph: {error}"));
    }
    // Which skills a person has switched on or off.
    if let Err(error) = state.skill_switches.load().await {
        return Err(format!("Failed to load the skill switches: {error}"));
    }

    // Step 8: Requeue channel messages claimed by a crashed gateway before
    // interrupting the orphaned turns they were attached to. A running process
    // cannot survive startup, so any in-flight turn here is a crash orphan.
    match raw_storage.requeue_presented_for_inflight_turns().await {
        Ok(0) => {}
        Ok(n) => info!("Requeued {n} channel message(s) from orphaned turn(s)"),
        Err(e) => {
            return Err(format!("Channel queue startup recovery failed: {e}"));
        }
    }

    // Step 8b: Recover orphaned turns from a previous unclean shutdown.
    match crate::shutdown::recover_orphaned_turns_at_startup(&state).await {
        Ok(0) => {}
        Ok(n) => info!("Recovered {n} orphaned turn(s) from a previous shutdown"),
        Err(e) => {
            return Err(format!("Startup recovery failed: {e}"));
        }
    }

    // Step 8b2: Mask the context reports that run did not finish. A password
    // store can still be locked, so the rest is done as its logins are read.
    let unfinished = crate::turn::UnfinishedReports::left_by_the_last_run(
        Arc::clone(&state.storage),
        Arc::clone(&state.secret_manager),
    )
    .await;
    tokio::spawn(
        background_shutdown
            .clone()
            .run_until_cancelled_owned(unfinished.finish()),
    );

    let outstanding_replies = crate::channel_gateway::OutstandingReplies::read(&state)
        .await
        .map_err(|error| format!("Could not read outstanding chat replies: {error}"))?;

    match crate::telegram::recover_interrupted_link_commands(&state).await {
        Ok(0) => {}
        Ok(n) => info!("Accounted for {n} Telegram link reply(ies) interrupted by shutdown"),
        Err(error) => {
            return Err(format!(
                "Telegram link command startup recovery failed: {error}"
            ));
        }
    }

    match crate::plugin::reply_control::end_unfinished(&state).await {
        Ok(0) => {}
        Ok(n) => info!("Recorded {n} reply control(s) as interrupted by a previous shutdown"),
        Err(e) => {
            return Err(format!("Reply control startup recovery failed: {e}"));
        }
    }

    match crate::completion_record::turn_cost::settle_after_restart(&state).await {
        Ok(0) => {}
        Ok(n) => info!("Settled what {n} turn(s) from before this start are known to have cost"),
        Err(e) => {
            return Err(format!("Turn cost startup recovery failed: {e}"));
        }
    }

    match crate::shutdown::recover_orphaned_background_runs(&*raw_storage).await {
        Ok(counts) => {
            if counts.schedule_runs_ended > 0 {
                info!(
                    "Recovered {} orphaned schedule run(s) from a previous shutdown",
                    counts.schedule_runs_ended
                );
            }
            if counts.background_jobs_retried > 0 {
                info!(
                    "Recovered {} orphaned background job(s) from a previous shutdown",
                    counts.background_jobs_retried
                );
            }
        }
        Err(e) => {
            return Err(format!("Background startup recovery failed: {e}"));
        }
    }

    match raw_storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
    {
        // Marking is half the recovery; the workflow wake loop spawned at
        // server start relaunches these (and due parked runs) by replay.
        // Every run the gateway's absence touched — running or parked —
        // carries the interruption on its record.
        Ok(counts) if counts.running_interrupted > 0 || counts.parked > 0 => info!(
            "Marked {} workflow run(s) interrupted by a previous shutdown and {} parked run(s) as having outlived it; resuming",
            counts.running_interrupted, counts.parked
        ),
        Ok(_) => {}
        Err(e) => {
            return Err(format!("Workflow startup recovery failed: {e}"));
        }
    }

    // Step 8c: Settle every question left open when the gateway stopped:
    // no gate that could take its answer survived the restart.
    match crate::shutdown::recover_expired_approvals(&*raw_storage).await {
        Ok(counts) => {
            if counts.rejected_by_timeout > 0 {
                info!(
                    "Applied reject-policy timeout to {} expired approval(s)",
                    counts.rejected_by_timeout
                );
            }
            if counts.interrupted_by_timeout > 0 {
                info!(
                    "Applied interrupt-policy timeout to {} expired approval(s)",
                    counts.interrupted_by_timeout
                );
            }
            if counts.unanswered_at_restart > 0 {
                info!(
                    "Settled {} question(s) left unanswered when the gateway stopped",
                    counts.unanswered_at_restart
                );
            }
            if counts.left_waiting > 0 {
                info!(
                    "{} question(s) asked before the gateway stopped are still waiting for an answer",
                    counts.left_waiting
                );
            }
            if counts.orphaned_cleaned > 0 {
                info!(
                    "Cleaned up {} orphaned approval(s) with deleted turns",
                    counts.orphaned_cleaned
                );
            }
        }
        Err(e) => {
            // Non-fatal: log a warning and continue. The gateway can still
            // serve — the affected approvals will remain stale in storage.
            warn!("Approval startup recovery failed: {e}");
        }
    }

    // Step 8d: If the previous run restarted because an agent was asked for it,
    // record the one confirmation line on that conversation's thread now that
    // the fresh gateway is up.
    match crate::shutdown::announce_completed_restart(&state, &state.config_root).await {
        Ok(true) => info!("Recorded restart confirmation in the conversation that requested it"),
        Ok(false) => {}
        Err(error) => warn!(%error, "Failed to record restart confirmation"),
    }

    // The Codex CLI's auth store lives under a Swage-owned state directory;
    // registering it as file-backed secrets brings the harness's own tokens
    // under governance — audited resolution and redaction — without moving
    // them. Registration precedes sign-in, so the store need not exist yet.
    if let Err(error) = state
        .secret_manager
        .register_codex_auth_store(&state.codex_supervisor.state_dir())
        .await
    {
        return Err(format!(
            "Failed to register the Codex auth store as governed secrets: {error}"
        ));
    }
    if let Err(error) = crate::installed_program::process::clear_run_files(&state.config_root) {
        warn!(%error, "files an installed program was given in an earlier run could not be removed");
    }
    if let Err(error) = recover_worktrees_after_crash(&state).await {
        return Err(format!("Worktree startup recovery failed: {error}"));
    }
    if let Err(error) = crate::device::restore_registered_devices(&state).await {
        return Err(format!("Failed to restore devices: {error}"));
    }
    // Publish shipped resources only once the gateway has passed its
    // admission and recovery checks.
    if let Err(error) = crate::shipped_plugins::regenerate(&state.config_root).await {
        warn!(%error, "failed to regenerate shipped plugin packages");
    }
    // The parts the gateway ships on the plugin contracts install
    // themselves once per shipped version, through the same path an
    // operator's package takes, with provenance `shipped`.
    {
        let reserved = crate::plugin::built_in_tool_names(&state);
        let names: Vec<&str> = crate::shipped_plugins::SHIPPED_PLUGINS
            .iter()
            .map(|plugin| plugin.name)
            .collect();
        for installed in state
            .plugins
            .install_shipped(
                &crate::shipped_plugins::root(&state.config_root),
                &names,
                &reserved,
            )
            .await
        {
            info!(
                "Installed shipped plugin {} revision {}",
                installed.name, installed.revision
            );
        }
    }
    // Overrides for models a hand edit removed leave memory whatever happens;
    // a failed discard keeps them stored until the next start or until the
    // key is added again, which settles it first.
    if let Err(error) = state
        .plugins
        .prune_model_settings(&state.active_config().models)
        .await
    {
        warn!(%error, "settings for removed models could not be discarded from storage");
    }
    // A provider entry an installed plugin serves was built before the
    // plugins loaded; build the chain again now that its adapter can serve.
    if config
        .providers
        .entries
        .values()
        .any(|provider| provider.protocol == swage_config::Protocol::Plugin)
    {
        state.replace_provider(create_state_provider(&state, &config, &startup_keys).await);
    }
    // A provider whose key could not be read refuses every request; the
    // first listing sweep to read the key builds it again.
    let built = startup_keys.built().await;
    state.note_chat_keys_built(built.chat);
    state.note_voice_key_built(built.voice);
    if let Err(error) = crate::shipped_skill_projection::regenerate(&state.config_root).await {
        warn!(%error, "failed to regenerate shipped skill resources");
    }
    // A question that ran out while the gateway was down is settled at once,
    // which can put a model or a voice back, so every provider is there first.
    if let Err(error) = crate::question::deadline::restore_timers(&state).await {
        return Err(format!("Failed to restore question timers: {error}"));
    }
    let bound_addr = listener.local_addr().map_err(|error| error.to_string())?;
    let mut connect_addr = bound_addr;
    if bound_addr.ip().is_unspecified() {
        connect_addr.set_ip(if bound_addr.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::LOCALHOST.into()
        });
    }
    let metadata = RuntimeMetadata::new(std::process::id(), format!("http://{connect_addr}"));

    if stop.is_cancelled() {
        state.shutdown_signal.cancel();
        return Err("The gateway was stopped before it began serving.".into());
    }
    metadata.save_to(&metadata_path).map_err(|error| {
        state.shutdown_signal.cancel();
        describe_root_error(
            &io_root,
            held.path(),
            format!(
                "Failed to write runtime metadata to {}: {error}",
                metadata_path.display()
            ),
        )
    })?;
    state.start_agent_message_expiry();
    let router = crate::server::build_router(state.clone());
    let schedule_handle = crate::schedule::spawn_schedule_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    // Durable workflow waits: its first pass resumes the runs the previous
    // shutdown interrupted, then it wakes parked runs as they come due.
    let workflow_wake_handle =
        crate::workflow::spawn_workflow_wake_loop(state.clone(), background_shutdown.clone());
    let attachment_handle = crate::attachment::spawn_ingestion_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    // The inactivity archive: hides sessions nobody has spoken in for the
    // configured delay, first pass at startup.
    let archive_handle = crate::session_archive::spawn_archive_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    let login_answer_handle = crate::background_loop::spawn_periodic_loop(
        std::time::Duration::from_secs(30),
        background_shutdown.clone(),
        "could not deliver outstanding login answers",
        {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move { crate::login::request::recover(&state).await }
            }
        },
    );
    let login_removal_handle = crate::login::spawn_removal_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    // Messages queued behind turns the restart orphaned run now that those
    // turns are settled.
    let startup_queue_handle = {
        let state = state.clone();
        let stopping = background_shutdown.clone();
        tokio::spawn(async move {
            if !stopping.is_cancelled() {
                crate::telegram::drain_pending_link_commands(&state).await;
                outstanding_replies.deliver(&state).await;
                match crate::turn_queue::drain_queues_at_startup(&state).await {
                    Ok(0) => {}
                    Ok(count) => info!(count, "draining turn queues left by the previous process"),
                    Err(error) => warn!(%error, "turn queues could not be drained at startup"),
                }
            }
        })
    };
    // Memory curation: the platform's curator reads each attended
    // conversation into the operator's memory once it has fallen quiet.
    let curation_handle = crate::memory_curation::spawn_curation_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    let queue_handle = crate::background_loop::spawn_periodic_loop(
        std::time::Duration::from_millis(250),
        background_shutdown.clone(),
        "channel queue drain failed",
        {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move {
                    crate::channel_gateway::drain_channel_queue(state).await;
                    Ok(())
                }
            }
        },
    );
    let telegram_handle = crate::telegram::spawn_poll_loop_until_cancelled(
        state.clone(),
        background_shutdown.clone(),
    );
    // A plugin's brokered process that has sat idle for its manifest's
    // period is stopped here, and so is one whose limits changed during a
    // turn that has ended.
    let plugin_idle_handle = {
        let state = state.clone();
        crate::background_loop::spawn_periodic_loop(
            std::time::Duration::from_secs(30),
            background_shutdown.clone(),
            "plugin process idle sweep failed",
            move || {
                let state = state.clone();
                async move {
                    crate::plugin::process::stop_outdated(&state).await;
                    state.plugins.sweep_idle().await;
                    Ok(())
                }
            },
        )
    };
    let browser_idle_handle = {
        let state = state.clone();
        crate::background_loop::spawn_periodic_loop(
            std::time::Duration::from_secs(30),
            background_shutdown.clone(),
            "browser idle sweep failed",
            move || {
                let state = state.clone();
                async move {
                    crate::handlers::browser_pages::close_unseen_pages(
                        &state,
                        std::time::Instant::now(),
                    )
                    .await;
                    state.browser_runtime.sweep_idle().await;
                    Ok(())
                }
            },
        )
    };

    // Each provider's model listing is followed in the background. Shutdown
    // abandons a listing read in flight but waits for a catalogue write
    // already under way, so every write it makes is recorded.
    let model_listing_handle = crate::settings::listing_refresh::spawn_periodic_refresh(
        state.clone(),
        startup_keys,
        background_shutdown.clone(),
    );

    state.model_checks.start();

    // Step 12: Serve until shutdown.
    info!("Swage gateway listening on {bound_addr}");
    let state_for_shutdown = state.clone();
    let background_for_shutdown = background_shutdown.clone();
    admitted.ready(&metadata.address);
    let served = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let signalled = tokio::select! {
            _ = stop.cancelled() => true,
            _ = state_for_shutdown.shutdown_signal.cancelled() => false,
        };
        background_for_shutdown.cancel();
        state_for_shutdown.model_checks.stop();
        crate::shutdown::shutdown_active_turns(&state_for_shutdown).await;
        if signalled {
            state_for_shutdown.shutdown_signal.cancel();
            let _ = state_for_shutdown
                .broadcast
                .send(crate::websocket::ServerEvent::Shutdown {
                    reason: "gateway shutdown signal".into(),
                });
        } else if state_for_shutdown.restart_asked() {
            let _ = state_for_shutdown
                .broadcast
                .send(crate::websocket::ServerEvent::Shutdown {
                    reason: "the gateway is restarting".into(),
                });
        }
    })
    .await;
    // Drop in-flight background requests before waiting for their wrapper
    // audit and cleanup tasks. The listing loop owns those request futures.
    background_shutdown.cancel();
    if let Err(error) = model_listing_handle.await {
        warn!(%error, "background model listing loop did not shut down cleanly");
    }
    state.drain_sends().await;
    state.model_checks.drained().await;
    state.plugin_invocations.drained().await;
    state.drain_committed_changes().await;

    {
        state.drain_agent_message_expiry().await;
        for (name, handle) in [
            ("startup turn queue", startup_queue_handle),
            ("schedule", schedule_handle),
            ("workflow wake", workflow_wake_handle),
            ("attachment ingestion", attachment_handle),
            ("session archive", archive_handle),
            ("login answers", login_answer_handle),
            ("login removal", login_removal_handle),
            ("memory curation", curation_handle),
            ("channel queue", queue_handle),
        ] {
            if let Err(error) = handle.await {
                warn!(%error, "background {name} loop did not shut down cleanly");
            }
        }
        if let Some(handle) = telegram_handle
            && let Err(error) = handle.await
        {
            warn!(%error, "background telegram polling loop did not shut down cleanly");
        }
        if let Err(error) = browser_idle_handle.await {
            warn!(%error, "background browser idle loop did not shut down cleanly");
        }
    }

    if let Err(error) = plugin_idle_handle.await {
        warn!(%error, "background plugin idle loop did not shut down cleanly");
    }
    state.plugins.shutdown().await;
    state.browser_runtime.shutdown().await;
    state.worktree_host.shutdown(state.storage.as_ref()).await;
    // A completion that ended as the gateway stopped keeps its record.
    crate::completion_record::completion_records_written(std::time::Duration::from_secs(5)).await;

    // Step 12c: Remove runtime metadata now that the gateway has stopped.
    if let Err(e) = RuntimeMetadata::remove_at(&metadata_path) {
        warn!("Failed to remove runtime metadata on shutdown: {e}");
    }
    served.map_err(|error| format!("Gateway server failed: {error}"))?;
    Ok(if state.restart_asked() {
        if let Some(requester) = state.restart_requester() {
            crate::shutdown::save_pending_restart_notice(&state.config_root, &requester);
        }
        RunEnd::ToRestart { port: gateway_port }
    } else {
        RunEnd::Stopped
    })
}

/// Recover crash-stranded worktrees after durable workflow state is available.
///
/// Workflow runs that can replay retain their owner directories. Finalised
/// changed worker paths also remain available for later integration.
async fn recover_worktrees_after_crash(state: &crate::state::AppState) -> Result<usize, String> {
    let claims = state.worktree_recovery_claims().await?;
    state.worktree_host.recover(&claims).await
}

/// Builds the voice provider from its configured provider's endpoint and
/// credentials plus the `[voice]` model routes. Every unavailable case carries
/// a reason naming what to configure.
pub(crate) async fn create_voice_provider(
    config: &swage_config::ResolvedConfig,
    keys: &crate::provider_keys::ProviderKeys,
    storage: &dyn swage_storage::store::Storage,
    call_wrapper: Option<Arc<dyn swage_provider::CallWrapper>>,
) -> Arc<dyn swage_provider::VoiceProvider> {
    let (provider_id, provider_endpoint) = match voice_provider(config) {
        Ok(found) => found,
        Err(reason) => return Arc::new(swage_provider::UnsupportedVoiceProvider::new(reason)),
    };
    // The audio requests name their own models; the provider is built
    // around the transcription model, or the speech model, for its id.
    let model_endpoint = swage_config::ModelEndpointConfig {
        provider_id: provider_id.to_owned(),
        model_id: config
            .runtime
            .voice
            .transcription_model
            .clone()
            .or_else(|| config.runtime.voice.speech_model.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    let provider_config = match keys.voice_key(provider_id, provider_endpoint).await {
        Ok(api_key) => model_provider_config(provider_endpoint, &model_endpoint, api_key),
        Err(error) => {
            return Arc::new(swage_provider::UnsupportedVoiceProvider::new(format!(
                "voice is unavailable because the voice provider's key cannot be read: {error}"
            )));
        }
    };
    if let Err(reason) = crate::provider_credential_exposure::judge(
        storage,
        &model_endpoint.provider_id,
        provider_config.plaintext_credential_verdict(provider_endpoint.plaintext_credentials),
    )
    .await
    {
        return Arc::new(swage_provider::UnsupportedVoiceProvider::new(reason));
    }

    match provider_endpoint.protocol {
        swage_config::Protocol::OpenAi
        | swage_config::Protocol::OpenAiResponses
        | swage_config::Protocol::OpenRouter => Arc::new(swage_provider::OpenAiVoiceProvider::new(
            provider_config
                .with_provider_id(&model_endpoint.provider_id)
                .with_call_wrapper(swage_provider::endpoint_reach::around_calls(
                    config.provider_endpoint_chosen_by(
                        &model_endpoint.provider_id,
                        provider_endpoint,
                    ),
                    call_wrapper,
                )),
            swage_provider::VoiceModelRoutes {
                transcription_model: config.runtime.voice.transcription_model.clone(),
                speech_model: config.runtime.voice.speech_model.clone(),
            },
        )),
        swage_config::Protocol::Anthropic
        | swage_config::Protocol::Google
        | swage_config::Protocol::Codex
        | swage_config::Protocol::Antigravity
        | swage_config::Protocol::ClaudeSubscription
        | swage_config::Protocol::Plugin => {
            Arc::new(swage_provider::UnsupportedVoiceProvider::new(format!(
                "voice needs a provider that speaks OpenAI's audio API; provider protocol {:?} serves none",
                provider_endpoint.protocol
            )))
        }
    }
}

async fn resolve_provider_config(
    provider: &swage_config::ProviderEndpointConfig,
    model: &swage_config::ModelEndpointConfig,
    keys: &crate::provider_keys::ProviderKeys,
) -> Result<swage_provider::ProviderConfig, swage_core::ProviderError> {
    let api_key = keys.key(provider).await?;
    Ok(model_provider_config(provider, model, api_key))
}

/// The connection a model's adapter is built with: its provider's endpoint,
/// the model's upstream id, and the provider's key where it has one.
fn model_provider_config(
    provider: &swage_config::ProviderEndpointConfig,
    model: &swage_config::ModelEndpointConfig,
    api_key: Option<String>,
) -> swage_provider::ProviderConfig {
    let base_url = provider.request_base_url().to_string();
    match api_key {
        Some(api_key) => swage_provider::ProviderConfig::new(api_key, &model.model_id, base_url),
        None => swage_provider::ProviderConfig::keyless(&model.model_id, base_url),
    }
}

/// A provider key as read, with when its governed secret had last changed
/// as the read began; `None` where the key comes from no governed secret.
pub(crate) struct ProviderKeyRead {
    pub(crate) key: Option<String>,
    pub(crate) secret_changed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The key sent to `provider`'s endpoint, by turns and model discovery
/// alike: its governed credential, which must be stored as a provider key,
/// else the environment variable it names, else none. Read through
/// [`crate::provider_keys::ProviderKeys`], which shares one read across an
/// operation.
pub(crate) async fn read_provider_api_key(
    provider: &swage_config::ProviderEndpointConfig,
    secret_manager: &crate::secret::SecretManager,
) -> Result<ProviderKeyRead, swage_core::ProviderError> {
    let unavailable = |message| swage_core::ProviderError::KeyUnavailable {
        message,
        provider: None,
        model: None,
    };
    if let Some(reference) = provider.api_key_secret_ref.as_deref() {
        let resolved = secret_manager.resolve(reference).await.map_err(|error| {
            // A malformed reference may be the key itself pasted in
            // the wrong field. Never echo it in a startup warning.
            let message = if crate::secret::parse_secret_reference(reference).is_err() {
                "The saved key reference is invalid. Choose a provider key in Settings.".into()
            } else {
                let detail = match error {
                    swage_core::GatewayError::ValidationError(detail) => detail,
                    other => other.to_string(),
                };
                format!("Could not read '{reference}': {detail}.")
            };
            unavailable(message)
        })?;
        if resolved.record.material_kind != "provider_key" {
            return Err(unavailable(format!(
                "'{reference}' is not a provider key. Choose a provider key in Settings."
            )));
        }
        // The record is read before the value, so a rotation landing
        // between the two shows as a change.
        return Ok(ProviderKeyRead {
            key: Some(resolved.value),
            secret_changed_at: Some(resolved.record.updated_at),
        });
    }
    let key = provider
        .api_key_env
        .as_deref()
        .map(swage_provider::ProviderConfig::environment_key)
        .transpose()?;
    Ok(ProviderKeyRead {
        key,
        secret_changed_at: None,
    })
}

pub(crate) fn create_telegram_client(
    state: &crate::state::AppState,
) -> Option<Arc<crate::telegram::TelegramClient>> {
    use crate::telegram::{TelegramClient, TelegramClientConfig};

    let telegram = state.config.channels.telegram.as_ref()?;
    let timeout = std::time::Duration::from_secs(telegram.poll_timeout_secs.saturating_add(10));
    let client = if let Some(reference) = &telegram.bot_token_secret_ref {
        // A revoked token can be restored while the gateway is running.
        TelegramClient::with_secret(&telegram.api_base_url, timeout, state, reference.clone())
    } else {
        resolve_telegram_env_token(telegram)
            .map_err(swage_core::GatewayError::ValidationError)
            .and_then(|token| {
                TelegramClient::new(TelegramClientConfig {
                    base_url: telegram.api_base_url.clone(),
                    token,
                    request_timeout: timeout,
                })
            })
    };
    match client {
        Ok(client) => Some(Arc::new(client)),
        Err(error) => {
            tracing::warn!(
                "Telegram channel startup failed: {error}. \
                 The server will start, but Telegram polling will stay disabled \
                 until configuration is fixed."
            );
            None
        }
    }
}

fn resolve_telegram_env_token(
    telegram: &swage_config::TelegramChannelConfig,
) -> Result<String, String> {
    if let Some(env_var) = telegram.bot_token_env.as_deref() {
        warn!(
            "Telegram channel is using legacy bot_token_env credential resolution. \
             Create a governed channel_token secret through POST /api/secrets and set \
             bot_token_secret_ref."
        );
        return std::env::var(env_var)
            .map_err(|_| format!("environment variable '{env_var}' is not set"));
    }

    Err("telegram channel configured without bot_token_secret_ref or bot_token_env".into())
}

/// What [`create_voice_provider`] builds the voice route from: the voice
/// settings, and the endpoint of the voice provider, whose address and
/// credential the audio requests use. Which model is the Default is no part
/// of it: voice is work that belongs to no conversation's model.
pub(crate) fn voice_route(
    config: &swage_config::ResolvedConfig,
) -> (
    &swage_config::VoiceConfig,
    Option<(&swage_config::ProviderEndpointConfig, &str)>,
) {
    (
        &config.runtime.voice,
        voice_provider(config)
            .ok()
            .map(|(provider_id, provider)| (provider, provider_id)),
    )
}

/// Who chose the address speech requests are sent to, which decides where
/// they may lead; `None` where no provider serves voice.
pub(crate) fn voice_endpoint_chosen_by(
    config: &swage_config::ResolvedConfig,
) -> Option<swage_config::EndpointChosenBy> {
    voice_provider(config)
        .ok()
        .map(|(provider_id, provider)| config.provider_endpoint_chosen_by(provider_id, provider))
}

/// Whether `protocol` speaks OpenAI's audio API.
pub(crate) fn serves_audio(protocol: &swage_config::Protocol) -> bool {
    matches!(
        protocol,
        swage_config::Protocol::OpenAi
            | swage_config::Protocol::OpenAiResponses
            | swage_config::Protocol::OpenRouter
    )
}

/// The provider that serves voice, by id with its endpoint: the one the
/// voice settings name, else the one configured provider that serves
/// audio. With none, or with several and none named, there is none, and
/// the reason says what to do.
pub(crate) fn voice_provider(
    config: &swage_config::ResolvedConfig,
) -> Result<(&str, &swage_config::ProviderEndpointConfig), String> {
    if let Some(named) = config.runtime.voice.provider.as_deref() {
        return config
            .providers
            .entries
            .get_key_value(named)
            .map(|(id, provider)| (id.as_str(), provider))
            .ok_or_else(|| {
                format!(
                    "voice is unavailable: the voice provider '{named}' is not configured; \
                     choose another voice provider in Settings"
                )
            });
    }
    let mut audio: Vec<_> = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| serves_audio(&provider.protocol))
        .collect();
    audio.sort_by_key(|(id, _)| id.as_str());
    match audio.as_slice() {
        [(id, provider)] => Ok((id.as_str(), provider)),
        [] => Err(
            "voice needs a provider that speaks OpenAI's audio API, such as OpenAI or \
             OpenRouter; none is configured"
                .into(),
        ),
        several => Err(format!(
            "voice is unavailable: {} providers serve audio ({}); choose one as the voice \
             provider in Settings",
            several.len(),
            several
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Say in the log which default model the start settled, and on whose word.
fn log_default_model(models: &swage_config::ModelCatalogConfig) {
    let model = &models.default;
    if model.is_empty() {
        warn!("no model is offered, so there is no default model");
    } else if models.default_is_automatic() {
        info!(
            %model,
            "config.toml sets no default model; Swage chose this one from what the providers' listings offer"
        );
    } else if models
        .default_model()
        .is_some_and(|row| row.missing_from_listing)
    {
        warn!(
            %model,
            "the default model config.toml sets is not in its provider's saved listing; it is served as set until the listing is read again"
        );
    } else {
        info!(%model, "default model as config.toml sets it");
    }
}

fn default_provider_model(
    config: &swage_config::ResolvedConfig,
) -> Option<(
    &swage_config::ProviderEndpointConfig,
    &swage_config::ModelEndpointConfig,
)> {
    let model = config.models.default_model()?;
    let provider = config.providers.entries.get(&model.provider_id)?;
    Some((provider, model))
}

// ---------------------------------------------------------------------------
// Logging helpers (private — not part of the public API)
// ---------------------------------------------------------------------------

/// Convert a `LogLevel` enum variant to its tracing directive string.
///
/// The directive is the level name in lowercase, matching the syntax accepted
/// by `EnvFilter::new` and RUST_LOG-style env vars.
fn log_level_to_directive(level: &LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "trace",
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    }
}

/// Build an `EnvFilter` from a config level and an optional explicit override.
///
/// When `override_directive` is `Some` and parses successfully, it takes
/// precedence over the config level (same semantics as SWAGE_LOG / RUST_LOG).
/// An invalid override is silently ignored, falling back to the config level.
///
/// Accepts an explicit override rather than reading the env directly so that
/// unit tests can exercise the logic without mutating process environment.
///
/// Whatever is asked for, the browser's connection never logs what passes
/// over it: the libraries that carry it do so below `info`, a password typed
/// on a page among it.
fn build_log_filter(config_level: &LogLevel, override_directive: Option<&str>) -> EnvFilter {
    const CARRIES_WHAT_IS_TYPED: [&str; 3] = ["chromiumoxide", "tungstenite", "tokio_tungstenite"];
    // A directive for part of one of them would outweigh the one added below.
    let override_directive = override_directive.map(|directives| {
        directives
            .split(',')
            .filter(|directive| {
                !CARRIES_WHAT_IS_TYPED
                    .iter()
                    .any(|target| directive.trim_start().starts_with(target))
            })
            .collect::<Vec<_>>()
            .join(",")
    });
    let filter = override_directive
        .filter(|directives| !directives.is_empty())
        .and_then(|d| EnvFilter::try_new(d).ok())
        .unwrap_or_else(|| EnvFilter::new(log_level_to_directive(config_level)));
    CARRIES_WHAT_IS_TYPED.iter().fold(filter, |filter, target| {
        filter.add_directive(
            format!("{target}=info")
                .parse()
                .expect("a log directive naming a crate"),
        )
    })
}

fn select_log_override<'a>(
    swage_log: Option<&'a str>,
    legacy_tevik_log: Option<&'a str>,
) -> Option<&'a str> {
    swage_log.or(legacy_tevik_log)
}

/// Initialise the global tracing subscriber from resolved configuration.
///
/// Format is selected by the `SWAGE_LOG_FORMAT` env var:
/// - `"pretty"` → human-readable output (development)
/// - anything else → JSON structured output on stderr (production default)
///
/// `SWAGE_LOG` overrides the config log level using RUST_LOG directive syntax.
/// `TEVIK_LOG` remains as a legacy compatibility fallback.
fn init_logging(config: &swage_config::ResolvedConfig) {
    let swage_log = std::env::var("SWAGE_LOG").ok();
    let legacy_tevik_log = std::env::var("TEVIK_LOG").ok();
    let override_env = select_log_override(swage_log.as_deref(), legacy_tevik_log.as_deref());
    let filter = build_log_filter(&config.logging.level, override_env);

    let use_pretty = std::env::var("SWAGE_LOG_FORMAT")
        .map(|v| v.eq_ignore_ascii_case("pretty"))
        .unwrap_or(false);

    if use_pretty {
        if let Err(e) = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .try_init()
        {
            eprintln!("Warning: failed to initialise logging subscriber: {e}");
        }
    } else if let Err(e) = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init()
    {
        eprintln!("Warning: failed to initialise logging subscriber: {e}");
    }
}

// ---------------------------------------------------------------------------
// Construction helpers (private)
// ---------------------------------------------------------------------------

/// What stands around provider calls, as the placement file in the data
/// root `root` holds says, read and held open; `None` where the root has no
/// such file.
fn open_provider_call_placement(
    root: &crate::data_root_hold::DataRootHold,
) -> Result<Option<(swage_config::ProviderCallPlacement, swage_sandbox::HeldFile)>, String> {
    match root.open_entry(swage_config::PROVIDER_CALLS_FILE) {
        Ok(file) => read_provider_call_placement(root, file).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(placement_unopened(root, &error)),
    }
}

/// [`open_provider_call_placement`], writing a placement that places nothing
/// where the root has none.
pub(crate) fn hold_provider_call_placement(
    root: &crate::data_root_hold::DataRootHold,
) -> Result<(swage_config::ProviderCallPlacement, swage_sandbox::HeldFile), String> {
    use swage_config::PROVIDER_CALLS_FILE;

    if let Some(held) = open_provider_call_placement(root)? {
        return Ok(held);
    }
    let file = match root.create_empty_entry(PROVIDER_CALLS_FILE) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            root.open_entry(PROVIDER_CALLS_FILE)
        }
        result => result,
    }
    .map_err(|error| placement_unopened(root, &error))?;
    read_provider_call_placement(root, file)
}

fn read_provider_call_placement(
    root: &crate::data_root_hold::DataRootHold,
    mut file: std::fs::File,
) -> Result<(swage_config::ProviderCallPlacement, swage_sandbox::HeldFile), String> {
    let path = swage_config::ProviderCallPlacement::path(root.path());
    let placement = swage_config::ProviderCallPlacement::read_open_file(&path, &mut file)
        .map_err(|problem| problem.to_string())?;
    Ok((placement, swage_sandbox::HeldFile::hold(path, file)))
}

fn placement_unopened(
    root: &crate::data_root_hold::DataRootHold,
    error: &std::io::Error,
) -> String {
    format!(
        "{}: what stands around provider calls could not be opened: {error}",
        swage_config::ProviderCallPlacement::path(root.path()).display()
    )
}

/// The data root as this start found it: the configuration read from it
/// before this build wrote anything there, which is the configuration of
/// the release that last ran on it. Carrying that release's store forward
/// reads it here.
struct DataRootAtStart<'a> {
    /// The data root as this process reaches it.
    root: &'a std::path::Path,
    /// The data root as the store's rows name it.
    named_root: &'a std::path::Path,
    /// The installation's configuration as loaded at start.
    config: &'a swage_config::ResolvedConfig,
    listing_problem: Option<&'a swage_config::ConfigProblem>,
    managed_secret_key: &'a ManagedSecretKey,
}

impl swage_storage::sqlite::DataRoot for DataRootAtStart<'_> {
    fn catalogue_config(
        &self,
        scope: &swage_core::ScopeLocation,
        agent: &str,
    ) -> Result<swage_config::ResolvedConfig, String> {
        if let Some(problem) = self.listing_problem {
            return Err(format!(
                "{problem}. Restore or repair model-listings.json before upgrading so Swage can identify the saved model."
            ));
        }
        swage_config::overlay_scope_layers(self.config.clone(), self.root, scope, agent)
            .map_err(|error| error.to_string())
    }

    fn managed_secret_key(&self) -> Result<Option<String>, String> {
        Ok(match self.managed_secret_key {
            ManagedSecretKey::Environment(encoded) | ManagedSecretKey::Local(encoded) => {
                Some(encoded.clone())
            }
            ManagedSecretKey::Missing => None,
        })
    }

    fn skill_bundle_digests(
        &self,
        directory: &str,
    ) -> Result<Option<swage_storage::sqlite::SkillBundleDigests>, String> {
        let Ok(relative) = std::path::Path::new(directory).strip_prefix(self.named_root) else {
            return Ok(None);
        };
        crate::skill::bundle_digests_as_carried(self.root, relative)
    }
}

/// Store and file errors can include several paths beneath the open
/// directory. Translate them before the launch record outlives the fd.
fn describe_root_error(
    io_root: &std::path::Path,
    root: &std::path::Path,
    reason: String,
) -> String {
    reason.replace(
        &format!("{}/", io_root.display()),
        &format!("{}/", root.display()),
    )
}

fn storage_open_error(path: &std::path::Path, error: &swage_core::StorageError) -> String {
    match error {
        swage_core::StorageError::UnknownSchema { release_schema } => {
            unknown_store_refusal(path, release_schema.as_deref())
        }
        _ => format!("Failed to open database at {}: {error}", path.display()),
    }
}

/// Check the files a restart can validate while the gateway still holds
/// its root. An absent placement stays absent until startup commits.
pub(crate) fn check_restart_files(
    reservation: &crate::data_root_hold::Reserved,
) -> Result<(), String> {
    let root = reservation.io_root();
    let describe = |reason| describe_root_error(&root, reservation.path(), reason);
    check_data_root_store(&root).map_err(describe)?;
    swage_config::ProviderCallPlacement::load(&root)
        .map(|_| ())
        .map_err(|problem| describe(problem.to_string()))
}

/// What a restart of this gateway goes by beside the files in its data root:
/// what it was itself started with.
#[derive(Debug)]
pub(crate) struct FreshStart {
    pub(crate) program: PathBuf,
    /// The bind its command line names, which the saved one gives way to.
    pub(crate) port: Option<u16>,
    pub(crate) host: Option<String>,
    /// The data root as the environment names it, with any link in it, and
    /// the directory it named then.
    pub(crate) named_root: PathBuf,
    pub(crate) root_identity: Option<(u64, u64)>,
    /// Whether the environment holds the key secrets are sealed under, so
    /// that no start reads it from the data root.
    pub(crate) key_from_environment: bool,
}

impl FreshStart {
    /// Check what the start reads, while this gateway holds `root`: the
    /// program, the data root's path, the store's schema, the address to
    /// serve on, the configuration, the key secrets are sealed under and the
    /// wrappers around provider calls.
    pub(crate) fn check(&self, root: &std::path::Path) -> Result<(), String> {
        if !self.program.is_file() {
            return Err(format!("{} is no longer there", self.program.display()));
        }
        let named = directory_identity(&self.named_root);
        if named.is_none() || named != self.root_identity {
            return Err(format!(
                "{} no longer leads to {}, the data root this gateway is running on",
                self.named_root.display(),
                root.display()
            ));
        }
        check_data_root_store(root)?;
        let (config, _) = configured_to_serve(root, self.port, self.host.clone())?;
        gateway_bind_address(&config.server.host, config.server.port)
            .map_err(|error| error.to_string())?;
        if !self.key_from_environment {
            read_local_managed_secret_key(root)?;
        }
        swage_config::ProviderCallPlacement::load(root)
            .map(|_| ())
            .map_err(|problem| problem.to_string())
    }
}

/// What tells one directory from another, or none where nothing can be read
/// there.
fn directory_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// The configuration a start on `root` runs under, serving where its command
/// line says, else the saved lifecycle defaults, else the configuration.
fn configured_to_serve(
    root: &std::path::Path,
    port: Option<u16>,
    host: Option<String>,
) -> Result<
    (
        swage_config::ResolvedConfig,
        Option<swage_config::ConfigProblem>,
    ),
    String,
> {
    let (port, host) = crate::cli::install::with_saved_defaults(root, port, host)
        .map_err(|error| error.to_string())?;
    let (mut config, listing_problem) =
        swage_config::load_running_config_with_listing_problem(root)
            .map_err(|error| error.to_string())?;
    if let Some(port) = port {
        config.server.port = port;
    }
    if let Some(host) = host {
        config.server.host = host;
    }
    Ok((config, listing_problem))
}

/// Classify the store's schema without writing to the database. If it
/// needs carrying, return the release that introduced its schema. The
/// carry itself still needs readable configuration and a usable store.
pub(crate) fn check_data_root_store(
    root: &std::path::Path,
) -> Result<Option<&'static str>, String> {
    let store = root.join(STORE_FILE);
    swage_storage::SqliteStorage::check_known(&store)
        .map_err(|error| storage_open_error(&store, &error))
}

/// What an operator is told of a store this build will not open: whose
/// form its schema has, as far as this build knows it, and what to do. The
/// schema tells the form apart, not which build wrote the store.
fn unknown_store_refusal(store: &std::path::Path, release_schema: Option<&str>) -> String {
    let this = env!("CARGO_PKG_VERSION");
    let origin = match release_schema {
        Some(release) => {
            let step = match (line_of(release), line_of(this)) {
                (Some(made), Some(running)) if made + 1 < running => {
                    " To keep its data, upgrade it through a release of each 0.x line in between."
                }
                _ => "",
            };
            format!(
                "Its schema is release {release}'s, which this build does not carry forward from; release {release} still opens it.{step}"
            )
        }
        None => "Its schema is neither this build's nor any release's this build carries forward from. A build of main between releases, or a release or build later than this one, writes such a store; the build that wrote it still opens it, and a build of main promises no upgrade.".to_owned(),
    };
    let carried: Vec<&str> = swage_storage::SqliteStorage::carried_releases().collect();
    let carries = match carried.as_slice() {
        [] => String::new(),
        releases => format!(
            " This build ({this}) carries forward a store whose schema is that of release {}.",
            releases.join(" or ")
        ),
    };
    format!(
        "Swage will not open the store at {}. {origin} The data root is left as it was.{carries} To start afresh instead, point SWAGE_HOME at a new directory.",
        store.display()
    )
}

/// The 0.x line a version belongs to: its second number.
fn line_of(version: &str) -> Option<u64> {
    version.split('.').nth(1)?.parse().ok()
}

/// The tools that act on a workspace — shell and files — with the
/// configured limits. The gateway's own dispatcher starts from them, its
/// commands in the constructed environment; a device process runs exactly
/// this set over its dialled connection, its commands in the environment of
/// the machine the person started it on.
pub fn workspace_tools(
    config: &swage_config::ResolvedConfig,
    shell_environment: crate::tool::shell::ShellEnvironment,
) -> Vec<Arc<dyn crate::tool::Tool>> {
    use crate::tool::{
        file_edit::FileEditTool,
        file_write::FileWriteTool,
        looking_shell::{LookingShellTool, Sees},
        shell::ShellTool,
    };

    vec![
        Arc::new(ShellTool::new(&config.runtime.tools, shell_environment)),
        Arc::new(LookingShellTool::new(Sees::Contents, &config.runtime.tools)),
        Arc::new(LookingShellTool::new(Sees::Names, &config.runtime.tools)),
        Arc::new(FileEditTool),
        Arc::new(FileWriteTool),
        Arc::new(crate::tool::file_read::FileReadTool {
            max_output_bytes: config.runtime.tools.max_output_bytes,
        }),
    ]
}

pub(crate) fn gateway_readers(max_output_bytes: usize) -> Vec<Arc<dyn crate::tool::Tool>> {
    use crate::tool::{reference_read::ReferenceReadTool, url_fetch::UrlFetchTool};
    vec![
        Arc::new(UrlFetchTool {
            max_output_bytes,
            ..UrlFetchTool::default()
        }),
        Arc::new(ReferenceReadTool { max_output_bytes }),
    ]
}

/// Build the tool dispatch pipeline with the configured built-in tools.
pub(crate) fn build_tool_dispatcher(
    config: &swage_config::ResolvedConfig,
    storage: Arc<dyn swage_storage::store::Storage>,
) -> crate::tool::ToolDispatcher {
    build_tool_dispatcher_with_browser(config, storage, true)
}

pub(crate) fn build_tool_dispatcher_with_browser(
    config: &swage_config::ResolvedConfig,
    storage: Arc<dyn swage_storage::store::Storage>,
    include_browser: bool,
) -> crate::tool::ToolDispatcher {
    use crate::tool::{
        Tool, agent_definition::AgentDefinitionTool, browser::browser_tools,
        knowledge::KnowledgeCiteTool, knowledge::KnowledgeCurateOrientationTool,
        knowledge::KnowledgeCurateTool, knowledge::KnowledgeRecordTool,
        knowledge::KnowledgeSearchTool, memory::MemoryDeleteTool, memory::MemoryEditTool,
        memory::MemoryReadTool, memory::MemorySaveTool, memory::MemoryWriteTool,
        schedule::ScheduleTool, schedule::WakeMeLaterTool, session_variable::SessionVariableTool,
        surface::SurfaceLibraryTool, surface::SurfaceReadTool, surface::SurfaceWriteTool,
        task_definition::TaskDefinitionTool, web_search::WebSearchTool,
    };

    let max_output = config.runtime.tools.max_output_bytes;

    let mut base_tools: Vec<Arc<dyn Tool>> =
        workspace_tools(config, crate::tool::shell::ShellEnvironment::Constructed);
    base_tools.extend(gateway_readers(max_output));
    base_tools.extend::<Vec<Arc<dyn Tool>>>(vec![
        Arc::new(WebSearchTool::for_config(config)),
        Arc::new(swage_tool::delegate::DelegateTool),
        Arc::new(SurfaceReadTool),
        Arc::new(SurfaceWriteTool),
        Arc::new(SurfaceLibraryTool),
        Arc::new(crate::tool::model_list::ModelListTool),
        Arc::new(crate::tool::skill_activate::SkillActivateTool),
        Arc::new(crate::tool::workflows::SCRIPTS),
        Arc::new(crate::tool::workflow_run::WorkflowRunTool),
        Arc::new(crate::tool::workflows::INSPECT),
        Arc::new(crate::tool::workflows::CONTROL),
        // The operator's memory follows the calling session's scope on the
        // gateway host: every session may read; the curator alone holds the
        // whole-entry write (`Tool::platform_holder`); the agent a person is
        // talking to saves, edits and deletes an entry when it means to,
        // and no other session is offered those (`Tool::serves`).
        Arc::new(MemoryReadTool),
        Arc::new(MemoryWriteTool),
        Arc::new(MemorySaveTool),
        Arc::new(MemoryEditTool),
        Arc::new(MemoryDeleteTool),
        // Schedule tools reach the gateway's schedule service through the host
        // tool context; both are host-only (requires_device_execution).
        Arc::new(ScheduleTool),
        // The two definition kinds a conversation can author: the agents a
        // person picks for a session, and the contracts a delegated child
        // runs under. Both host-only, both audited through their service.
        Arc::new(AgentDefinitionTool),
        Arc::new(crate::tool::model_provider::ModelProviderTool),
        Arc::new(crate::tool::security_settings::SecuritySettingsTool),
        Arc::new(crate::tool::plugin_package::PluginPackageTool),
        Arc::new(crate::tool::plugin_settings::PluginSettingsTool),
        Arc::new(TaskDefinitionTool),
        Arc::new(WakeMeLaterTool),
        Arc::new(SessionVariableTool),
        Arc::new(crate::tool::session_effort::SessionEffortTool),
        Arc::new(crate::tool::login::LoginTool),
        Arc::new(crate::tool::ask_person::AskPersonTool),
        Arc::new(crate::tool::administrator::AdministratorTool::new(
            &config.runtime.tools,
        )),
        // Knowledge-base tools: the topic's gathered external evidence.
        // Host-only; read, capture authoring, and curation authoring are
        // separately grantable.
        Arc::new(KnowledgeSearchTool),
        Arc::new(KnowledgeRecordTool),
        Arc::new(KnowledgeCurateTool),
        Arc::new(KnowledgeCiteTool),
        Arc::new(KnowledgeCurateOrientationTool),
    ]);

    // The resources whose tools are made from the routes their screens call.
    base_tools.extend(
        crate::tool::resource::resource_tools()
            .into_iter()
            .filter(|tool| !matches!(tool.name(), "workflow" | "workflow_question")),
    );

    let base_tools = if include_browser {
        let mut tools = base_tools;
        tools.extend(browser_tools(None));
        tools
    } else {
        base_tools
    };

    let mut all_tools = base_tools;

    // Python switched off in the configuration is the operator's choice,
    // and nothing to warn about.
    if config.runtime.tools.python_execute.enabled {
        all_tools.push(Arc::new(python_execute_tool(config, storage)));
    } else {
        info!("tools.python_execute.enabled is false; python_execute is not offered");
    }

    info!(
        "Registered {} tool(s); workspace roots will be resolved from each tool context",
        all_tools.len()
    );

    crate::tool::ToolDispatcher::allow_all(all_tools)
}

/// The `python_execute` tool for this host. Host workers are kept warm
/// where turns will run Python on the host with no boundary: the install's
/// sandbox off. A turn in the permitted fallback starts its own worker under
/// its policy, as a sandboxed turn does.
fn python_execute_tool(
    config: &swage_config::ResolvedConfig,
    storage: Arc<dyn swage_storage::store::Storage>,
) -> crate::tool::python_execute::PythonExecuteTool {
    use crate::tool::python_execute::PythonExecuteTool;
    let runtime = match swage_python::PythonWorkerRuntime::new(
        config.runtime.tools.python_execute.clone(),
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            let reason = format!(
                "no Python runtime was found ({error}); install Python 3 or correct tools.python_execute.runtime_path"
            );
            warn!("python_execute will refuse its calls: {reason}");
            return PythonExecuteTool::unavailable(reason, storage);
        }
    };
    let warm_host_workers = !config.sandbox.enabled;
    match swage_python::WorkerPool::new(Arc::clone(&runtime), warm_host_workers) {
        Ok(pool) => {
            info!("Python worker runtime available — python_execute tool registered");
            PythonExecuteTool::new(runtime, pool, storage)
        }
        Err(error) => {
            let reason = format!("the Python worker pool could not be started ({error})");
            warn!("python_execute will refuse its calls: {reason}");
            PythonExecuteTool::unavailable(reason, storage)
        }
    }
}

/// A checked key from the environment or the local file, if present.
enum ManagedSecretKey {
    Environment(String),
    Local(String),
    Missing,
}

fn read_managed_secret_key(root: &std::path::Path) -> Result<ManagedSecretKey, String> {
    let env = swage_storage::MANAGED_SECRET_KEY_ENV;
    if let Some(encoded) = std::env::var_os(env) {
        let encoded = encoded
            .to_str()
            .ok_or_else(|| format!("{env} is not UTF-8"))?;
        validate_managed_secret_key(encoded, env)?;
        return Ok(ManagedSecretKey::Environment(encoded.to_owned()));
    }
    read_local_managed_secret_key(root)
}

fn read_local_managed_secret_key(root: &std::path::Path) -> Result<ManagedSecretKey, String> {
    let path = root.join("secrets").join("managed-secret.key");
    let source = format!("managed secret key at {}", path.display());
    match std::fs::read_to_string(&path) {
        Ok(encoded) => {
            validate_managed_secret_key(&encoded, &source)?;
            Ok(ManagedSecretKey::Local(encoded))
        }
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(ManagedSecretKey::Missing)
        }
        Err(error) => Err(format!("failed to read {source}: {error}")),
    }
}

fn validate_managed_secret_key(encoded: &str, source: &str) -> Result<(), String> {
    let bytes = BASE64
        .decode(encoded.trim())
        .map_err(|error| format!("{source} is invalid base64: {error}"))?;
    if bytes.len() != 32 {
        return Err(format!("{source} must decode to exactly 32 bytes"));
    }
    Ok(())
}

fn install_managed_secret_key(
    root: &std::path::Path,
    key: ManagedSecretKey,
) -> Result<PathBuf, String> {
    let directory = root.join("secrets");
    let path = directory.join("managed-secret.key");
    let encoded = match key {
        ManagedSecretKey::Environment(_) => return Ok(path),
        ManagedSecretKey::Local(encoded) => encoded,
        ManagedSecretKey::Missing => {
            let mut key = [0_u8; 32];
            rand::fill(&mut key);
            let encoded = BASE64.encode(key);
            std::fs::create_dir_all(&directory).map_err(|error| {
                format!(
                    "failed to create managed secret key directory {}: {error}",
                    directory.display()
                )
            })?;
            write_managed_secret_key(&path, &encoded)?;
            encoded
        }
    };

    // SAFETY: this runs during gateway startup before serving requests. The
    // storage encryption code reads the key from the process environment.
    unsafe { std::env::set_var(swage_storage::MANAGED_SECRET_KEY_ENV, encoded.trim()) };
    Ok(path)
}

/// Publish a complete private key without replacing a key another start wrote.
fn write_managed_secret_key(path: &std::path::Path, encoded: &str) -> Result<(), String> {
    use std::io::Write as _;

    let publish = || -> std::io::Result<()> {
        let directory = path.parent().expect("key is beneath the secrets directory");
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(encoded.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    };
    publish().map_err(|error| {
        format!(
            "failed to publish managed secret key at {}: {error}",
            path.display()
        )
    })
}

#[cfg(test)]
fn swage_database_path() -> Result<PathBuf, swage_config::ConfigProblem> {
    swage_config::discovery::resolve_root().map(|root| root.join(STORE_FILE))
}

/// Build the provider for the model a turn has already settled. Do not
/// start discovery here. In particular a Stop during discovery must not
/// join the same greeting again when preparing hooks.
///
/// The runtime provider routes a request to the first catalogue entry whose
/// upstream model id it names. Reuse it only when that entry's provider ID,
/// all settings its adapter is built with, and every connection setting
/// of its provider entry, credential included, match the turn's
/// configuration. A different route, or a model
/// absent from the runtime chain, needs a provider built from the turn's
/// configuration, where the selected entry leads.
///
/// The handle follows a provider key's change: its first call after the
/// running providers were built again for a key is served by the provider
/// resolved afresh in the same way, so a turn under way stops sending a
/// revoked or rotated key from its next model call.
pub(crate) async fn selected_model_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
) -> Arc<dyn swage_provider::LlmProvider> {
    if config.default_provider_protocol().runs_installed_program() {
        return installed_program_completion_refusal(state, config.default_model_id());
    }
    let resolved_at = state.provider_key_changes();
    let provider = selected_model_provider_now(state, config).await;
    let (state_for_resolve, captured) = (state.clone(), Arc::new(config.clone()));
    Arc::new(crate::provider_keys::KeyFollowingProvider::new(
        state,
        resolved_at,
        config
            .models
            .default_model()
            .map(|model| model.provider_id.as_str()),
        provider,
        Arc::new(move || {
            let (state, config) = (state_for_resolve.clone(), Arc::clone(&captured));
            Box::pin(async move { selected_model_provider_now(&state, &config).await })
        }),
    ))
}

/// [`selected_model_provider`] as the running providers and keys stand now.
async fn selected_model_provider_now(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
) -> Arc<dyn swage_provider::LlmProvider> {
    let runtime = state.active_provider();
    if !config.models.entries.contains_key(&config.models.default)
        || (state.active_config().experimentation == config.experimentation
            && runtime_serves_selected_route(&state.active_config(), config))
    {
        return runtime;
    }
    let keys = crate::provider_keys::ProviderKeys::for_call(state);
    // A turn can outlive a key. Its own configuration still names the same
    // secret, but the old account's findings no longer describe the route.
    let mut config = Box::new(config.clone());
    keys.retain_current_findings(&mut config).await;
    create_provider_with_retry(
        &config,
        &keys,
        &state.storage,
        &ProviderWatch::of(state),
        Some((state, false)),
        state.provider_call_wrapper(),
        swage_provider::retry::RetryConfig::default(),
    )
    .await
}

/// Resolve a provider once the turn exists. An automatic check made by
/// resolution needs the turn's session and the work that started the turn.
pub(crate) async fn turn_provider(
    state: &crate::state::AppState,
    config: &mut swage_config::ResolvedConfig,
    session_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    discover: bool,
) -> Arc<dyn swage_provider::LlmProvider> {
    use swage_provider::attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution};
    COMPLETION_ATTRIBUTION
        .scope(
            CompletionAttribution {
                session_id,
                turn_id: Some(turn_id),
            },
            async {
                if discover
                    && let Err(error) =
                        crate::settings::model_check::prepare_selected_model(state, config, None)
                            .await
                {
                    return unavailable_model(config, error);
                }
                selected_model_provider(state, config).await
            },
        )
        .await
}

/// An API greeting has already failed. The caller can report the same
/// cause through its usual provider interface without sending another call.
pub(crate) fn unavailable_model(
    config: &swage_config::ResolvedConfig,
    error: swage_core::ProviderError,
) -> Arc<dyn swage_provider::LlmProvider> {
    Arc::new(swage_provider::UnsupportedLlmProvider::unavailable(
        error,
        config.default_model_id(),
    ))
}

/// The completion provider for a conversation. An installed program runs
/// whole turns and has no completion adapter, so no other endpoint may
/// receive its history for a summary.
pub(crate) async fn conversation_completion_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
) -> Arc<dyn swage_provider::LlmProvider> {
    let found = match Box::pin(crate::settings::model_check::before_use(
        state,
        config,
        &config.models.default,
        None,
    ))
    .await
    {
        Ok(found) => found,
        Err(error) => return unavailable_model(config, error),
    };
    let config = found.as_deref().unwrap_or(config);
    selected_model_provider(state, config).await
}

/// What a completion asking for an installed program's model is answered by:
/// a refusal, recorded like any other completion, since no other endpoint may
/// be sent the request.
fn installed_program_completion_refusal(
    state: &crate::state::AppState,
    model_id: &str,
) -> Arc<dyn swage_provider::LlmProvider> {
    Arc::new(crate::completion_record::RecordingProvider::new(
        Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
            INSTALLED_PROGRAM_COMPLETION_REFUSAL,
            model_id,
        )),
        Arc::clone(&state.storage),
        state.secret_manager.as_ref().clone(),
    ))
}

/// The provider that serves `entry_key`, a key of `config`'s model catalogue,
/// on the provider that entry names — for a completion that asks for an
/// entry other than the configuration's selected one, such as a judge's or a
/// gate's model. Two entries may share an upstream model id on two
/// providers, so the id alone cannot choose between them.
pub(crate) async fn catalogue_entry_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    entry_key: &str,
) -> Arc<dyn swage_provider::LlmProvider> {
    if config.models.default == entry_key {
        return conversation_completion_provider(state, config).await;
    }
    let mut entry_config = config.clone();
    entry_config.models.default = entry_key.to_owned();
    conversation_completion_provider(state, &entry_config).await
}

/// Build a completion adapter pinned to this catalogue route. Credential
/// resolution must succeed before the adapter can send anything.
pub(crate) async fn pinned_completion_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    route: swage_config::ProviderRoute<'_>,
) -> Result<Arc<dyn swage_provider::LlmProvider>, swage_core::ProviderError> {
    let found = Box::pin(crate::settings::model_check::before_use(
        state,
        config,
        route.model_key,
        None,
    ))
    .await?;
    let config = found.as_deref().unwrap_or(config);
    let route = swage_config::ProviderRoute {
        model: config
            .models
            .entries
            .get(route.model_key)
            .unwrap_or(route.model),
        ..route
    };
    let provider = unretried_provider(state, config, route, |provider| provider).await?;
    Ok(build_provider_chain(
        vec![provider],
        swage_provider::retry::RetryConfig::default(),
        &state.storage,
        &state.secret_manager,
    ))
}

/// The recorded adapter for `route`, sending each request once, with the
/// adapter's configuration as `adjusted`: what a completion adapter is
/// built from, and all a check of a model needs, which reads a failure as
/// an answer and never repeats a request to be rid of one.
pub(crate) async fn unretried_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    route: swage_config::ProviderRoute<'_>,
    adjusted: impl FnOnce(swage_provider::ProviderConfig) -> swage_provider::ProviderConfig,
) -> Result<Box<dyn swage_provider::LlmProvider>, swage_core::ProviderError> {
    unretried_provider_with_keys(
        state,
        config,
        route,
        &crate::provider_keys::ProviderKeys::for_call(state),
        adjusted,
    )
    .await
}

/// Use the same key that identified a check for all its questions.
pub(crate) async fn unretried_provider_with_keys(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    route: swage_config::ProviderRoute<'_>,
    keys: &crate::provider_keys::ProviderKeys,
    adjusted: impl FnOnce(swage_provider::ProviderConfig) -> swage_provider::ProviderConfig,
) -> Result<Box<dyn swage_provider::LlmProvider>, swage_core::ProviderError> {
    use swage_core::ProviderError;

    if route.endpoint.protocol.runs_installed_program() {
        return Err(ProviderError::InvalidConfig {
            message: format!(
                "model '{}' cannot serve completions: {INSTALLED_PROGRAM_COMPLETION_REFUSAL}",
                route.model_key
            ),
        });
    }
    let limits = state.route_output_limits();
    let provider_config = resolve_provider_config(route.endpoint, route.model, keys).await?;
    let judgement = crate::provider_credential_exposure::judge(
        state.storage.as_ref(),
        route.provider_id,
        provider_config.plaintext_credential_verdict(route.endpoint.plaintext_credentials),
    )
    .await;
    Ok(recorded_completion_adapter(
        route,
        judgement
            .map_err(|message| swage_core::ProviderError::InvalidConfig { message })
            .map(|()| {
                adjusted(provider_config).with_call_wrapper(
                    swage_provider::endpoint_reach::around_calls(
                        config.provider_endpoint_chosen_by(route.provider_id, route.endpoint),
                        state.provider_call_wrapper(),
                    ),
                )
            }),
        &state.secret_manager,
        &state.storage,
        &ProviderWatch::of(state),
        Some((state, false)),
        config,
        Some(&limits),
    )
    .await)
}

fn runtime_serves_selected_route(
    runtime_config: &swage_config::ResolvedConfig,
    config: &swage_config::ResolvedConfig,
) -> bool {
    swage_config::resolve_provider_route(&config.models, &config.providers, None).is_some_and(
        |route| runtime_serves_route(runtime_config, route.model_key, route.model, route.endpoint),
    )
}

/// The most output tokens a provider adapter gives the running
/// configuration's catalogue model `key`, as a turn on that model reads it
/// (`crate::turn::output_limit_for_model`): the running provider's answer
/// where it serves the model's route, which may be a limit the model's
/// endpoint stated; else what the protocol's adapter documents, which is
/// what an adapter built for the turn knows before its first request.
pub(crate) fn adapter_output_limit(state: &crate::state::AppState, key: &str) -> Option<u32> {
    let runtime = state.active_config();
    let model = runtime
        .models
        .entries
        .get(key)
        .or_else(|| runtime.models.withheld.get(key))?;
    let endpoint = runtime.providers.entries.get(&model.provider_id)?;
    if !model.offered {
        return swage_provider::documented_output_limit(&endpoint.protocol, &model.model_id);
    }
    if runtime_serves_route(&runtime, key, model, endpoint) {
        state.active_provider().output_limit(&model.model_id)
    } else {
        let stated = (endpoint.protocol == swage_config::Protocol::Anthropic)
            .then(|| {
                let built = state.keys_built();
                let crate::provider_keys::BuiltKey::Sent(key) =
                    built.chat.get(&model.provider_id)?
                else {
                    return None;
                };
                state
                    .route_output_limits()
                    .of(swage_config::ModelConnection::of(
                        endpoint,
                        model,
                        key.clone(),
                    ))
                    .get(&model.model_id)
            })
            .flatten();
        stated.or_else(|| {
            swage_provider::documented_output_limit(&endpoint.protocol, &model.model_id)
        })
    }
}

/// Whether the running provider serves catalogue model `selected_key`
/// (`selected`, on `selected_endpoint`) as a provider built for it would.
fn runtime_serves_route(
    runtime_config: &swage_config::ResolvedConfig,
    selected_key: &str,
    selected: &swage_config::ModelEndpointConfig,
    selected_endpoint: &swage_config::ProviderEndpointConfig,
) -> bool {
    let first_serving_model = ordered_runtime_model_ids(runtime_config)
        .into_iter()
        .filter_map(|key| {
            let model = runtime_config.models.entries.get(&key)?;
            Some((key, model))
        })
        .find(|(_, model)| model.model_id == selected.model_id);
    first_serving_model
        .and_then(|(key, model)| {
            let runtime_endpoint = runtime_config.providers.entries.get(&model.provider_id)?;
            Some(
                model.provider_id == selected.provider_id
                    && same_connection(runtime_endpoint, selected_endpoint)
                    && EntryServing::of(&key, model, runtime_endpoint)
                        == EntryServing::of(selected_key, selected, selected_endpoint),
            )
        })
        .unwrap_or(false)
}

/// What a catalogue entry's provider is built with beyond its connection
/// and upstream model id. Two entries may share both and still differ
/// here, so an entry reuses another's provider only when these agree.
#[derive(Debug, PartialEq)]
struct EntryServing {
    /// The protocol the entry's requests are made in, which on an `openai`
    /// provider can differ between two of its models.
    protocol: swage_config::Protocol,
    /// Translations resolve per-model settings by the selected catalogue key.
    adapter_model_key: Option<String>,
    reasoning_replay: Option<swage_config::ReasoningReplay>,
    instruction_layout: swage_config::InstructionLayout,
    /// Set where the entry's model does not take supplied reasoning; it
    /// names the entry, so the record of reasoning left out names the
    /// entry the request was made under.
    refused_reasoning: Option<crate::completion_record::RefusedReasoning>,
    /// Whether the entry's model reads images, and so is sent the images
    /// tool results carry.
    reads_images: bool,
    short_replies: bool,
}

impl EntryServing {
    fn of(
        key: &str,
        model: &swage_config::ModelEndpointConfig,
        provider: &swage_config::ProviderEndpointConfig,
    ) -> Self {
        let accepts = model.accepts_supplied_reasoning(&provider.protocol);
        Self {
            protocol: model.served_over(&provider.protocol),
            adapter_model_key: (provider.protocol == swage_config::Protocol::Plugin)
                .then(|| key.to_owned()),
            reasoning_replay: model.declared_reasoning_replay(),
            instruction_layout: model.capabilities.instruction_layout,
            short_replies: model.asks_for_short_replies(provider).answer,
            refused_reasoning: (!accepts.answer).then(|| {
                crate::completion_record::RefusedReasoning {
                    model: key.to_owned(),
                    why: accepts.why(),
                }
            }),
            reads_images: model.reads_images(&provider.protocol).answer,
        }
    }
}

/// Two provider entries connect identically: every setting agrees once an
/// omitted base URL is read as the protocol's default.
fn same_connection(
    a: &swage_config::ProviderEndpointConfig,
    b: &swage_config::ProviderEndpointConfig,
) -> bool {
    let resolved =
        |endpoint: &swage_config::ProviderEndpointConfig| swage_config::ProviderEndpointConfig {
            display_name: None,
            base_url: Some(endpoint.request_base_url().to_owned()),
            ..endpoint.clone()
        };
    resolved(a) == resolved(b)
}

/// Create the LLM provider from resolved configuration before installed
/// plugins are loaded: a provider entry a plugin serves answers that its
/// plugin is not loaded until [`create_state_provider`] rebuilds it.
/// `storage` takes the audit record of a credential that would travel in
/// plaintext, and of every completion made through the provider
/// (`completion_record`).
#[cfg(test)]
pub(crate) async fn create_provider(
    config: &swage_config::ResolvedConfig,
    keys: &crate::provider_keys::ProviderKeys,
    storage: &Arc<dyn swage_storage::store::Storage>,
) -> Arc<dyn swage_provider::LlmProvider> {
    create_provider_with_retry(
        config,
        keys,
        storage,
        &ProviderWatch::default(),
        None,
        None,
        swage_provider::retry::RetryConfig::default(),
    )
    .await
}

/// Create the LLM provider from resolved configuration, with the gateway's
/// installed plugins serving the provider entries their adapters speak for.
/// `keys` are the operation's, read through the gateway's secret manager.
pub(crate) async fn create_state_provider(
    state: &crate::state::AppState,
    config: &swage_config::ResolvedConfig,
    keys: &crate::provider_keys::ProviderKeys,
) -> Arc<dyn swage_provider::LlmProvider> {
    create_provider_with_retry(
        config,
        keys,
        &state.storage,
        &ProviderWatch::of(state),
        Some((state, true)),
        state.provider_call_wrapper(),
        swage_provider::retry::RetryConfig::default(),
    )
    .await
}

async fn create_provider_with_retry(
    config: &swage_config::ResolvedConfig,
    keys: &crate::provider_keys::ProviderKeys,
    storage: &Arc<dyn swage_storage::store::Storage>,
    watch: &ProviderWatch,
    plugin_host: Option<(&crate::state::AppState, bool)>,
    call_wrapper: Option<Arc<dyn swage_provider::CallWrapper>>,
    retry: swage_provider::retry::RetryConfig,
) -> Arc<dyn swage_provider::LlmProvider> {
    if default_provider_model(config).is_none() {
        tracing::warn!(
            "No default provider/model pair is configured. \
             Messaging will fail until configuration is fixed."
        );
        return Arc::new(swage_provider::UnsupportedLlmProvider::new(
            "no default provider/model pair is configured",
        ));
    }

    let limits = plugin_host
        .filter(|(_, use_install_plugins)| !use_install_plugins)
        .map(|(state, _)| state.route_output_limits());
    let mut providers = Vec::new();
    // Warned about once each, however many of their models are built.
    let mut warned_providers = BTreeSet::new();
    // Each provider's key as this build read it, or why it could not be.
    let mut build_keys: std::collections::HashMap<
        String,
        Result<Option<String>, swage_core::ProviderError>,
    > = std::collections::HashMap::new();
    // Each provider's plaintext-credential judgement, made once for all of
    // its models: they share its endpoint and key.
    let mut judged = std::collections::HashMap::new();
    for model_id in ordered_runtime_model_ids(config) {
        let Some(model_endpoint) = config.models.entries.get(&model_id) else {
            continue;
        };
        let Some(provider_endpoint) = config.providers.entries.get(&model_endpoint.provider_id)
        else {
            tracing::warn!(
                model_id,
                provider_id = %model_endpoint.provider_id,
                "Skipping model because its provider entry is missing"
            );
            continue;
        };

        // An installed program is turn-shaped and runs below the
        // provider-parity selection surface. It must never enter the
        // completion router.
        if provider_endpoint.protocol.runs_installed_program() {
            continue;
        }

        let first_of_provider = warned_providers.insert(model_endpoint.provider_id.as_str());
        // Configuration construction owns the advisory; credential
        // resolution is also used by voice and must not repeat it.
        if first_of_provider
            && provider_endpoint.api_key_secret_ref.is_none()
            && provider_endpoint.api_key_env.is_some()
        {
            tracing::warn!(
                "Provider '{}' is using legacy api_key_env credential resolution. \
                 Store the credential in Settings > Providers to create a governed provider_key secret \
                 and set api_key_secret_ref.",
                model_endpoint.provider_id
            );
        }
        // Read once for the build however many of the provider's models are
        // built, so every one of them carries the same key: a key that
        // reads again partway through is left to the next sweep, which
        // finds it reads otherwise than this build recorded.
        let api_key = match build_keys.get(&model_endpoint.provider_id) {
            Some(api_key) => api_key.clone(),
            None => {
                let api_key = keys
                    .chat_key(&model_endpoint.provider_id, provider_endpoint)
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(
                            provider_id = %model_endpoint.provider_id,
                            "Provider '{}': {error} The server will start, but calls to this provider are unavailable until its configuration is corrected.",
                            model_endpoint.provider_id
                        );
                    });
                build_keys.insert(model_endpoint.provider_id.clone(), api_key.clone());
                api_key
            }
        };
        let route = swage_config::ProviderRoute {
            model_key: &model_id,
            provider_id: &model_endpoint.provider_id,
            endpoint: provider_endpoint,
            model: model_endpoint,
        };
        providers.push(match api_key {
            Ok(api_key) => {
                let provider_config =
                    model_provider_config(provider_endpoint, model_endpoint, api_key);
                let judgement = match judged.get(&model_endpoint.provider_id) {
                    Some(judgement) => Clone::clone(judgement),
                    None => {
                        let judgement = crate::provider_credential_exposure::judge(
                            storage.as_ref(),
                            &model_endpoint.provider_id,
                            provider_config.plaintext_credential_verdict(
                                provider_endpoint.plaintext_credentials,
                            ),
                        )
                        .await;
                        judged.insert(model_endpoint.provider_id.clone(), judgement.clone());
                        judgement
                    }
                };
                recorded_completion_adapter(
                    route,
                    judgement
                        .map_err(|message| swage_core::ProviderError::InvalidConfig { message })
                        .map(|()| {
                            provider_config.with_call_wrapper(
                                swage_provider::endpoint_reach::around_calls(
                                    config.provider_endpoint_chosen_by(
                                        &model_endpoint.provider_id,
                                        provider_endpoint,
                                    ),
                                    call_wrapper.clone(),
                                ),
                            )
                        }),
                    keys.secret_manager(),
                    storage,
                    watch,
                    plugin_host,
                    config,
                    limits.as_deref(),
                )
                .await
            }
            // A provider configured with a key that cannot be read sends
            // nothing in its name: it is not the keyless endpoint a
            // provider configured with no key is.
            Err(reason) => {
                recorded_completion_adapter(
                    route,
                    Err(reason),
                    keys.secret_manager(),
                    storage,
                    watch,
                    plugin_host,
                    config,
                    limits.as_deref(),
                )
                .await
            }
        });
    }

    if providers.is_empty() {
        return Arc::new(swage_provider::UnsupportedLlmProvider::new(
            INSTALLED_PROGRAM_COMPLETION_REFUSAL,
        ));
    }

    build_provider_chain(providers, retry, storage, keys.secret_manager())
}

/// The recorded adapter for `route`, built from `provider_config`, or
/// answering every request with the reason it may not send where there is
/// none to send with: a key that cannot be read, or one the
/// plaintext-credential policy refuses
/// ([`crate::provider_credential_exposure::judge`]).
async fn recorded_completion_adapter(
    route: swage_config::ProviderRoute<'_>,
    provider_config: Result<swage_provider::ProviderConfig, swage_core::ProviderError>,
    secret_manager: &crate::secret::SecretManager,
    storage: &Arc<dyn swage_storage::store::Storage>,
    watch: &ProviderWatch,
    plugin_host: Option<(&crate::state::AppState, bool)>,
    config: &swage_config::ResolvedConfig,
    limits: Option<&crate::state::RouteOutputLimits>,
) -> Box<dyn swage_provider::LlmProvider> {
    let swage_config::ProviderRoute {
        model_key,
        provider_id,
        endpoint,
        model,
    } = route;
    let serving = EntryServing::of(model_key, model, endpoint);
    let mut standing = watch.standings.of(provider_id, endpoint);
    let mut pending = None;
    let provider = match provider_config {
        Ok(provider_config) => {
            // Named from the key this adapter goes on to send, and the API
            // it speaks, whether or not the model has been asked for that.
            let key = provider_config
                .api_key
                .as_ref()
                .map(|key| crate::model_connection::key_mark(key.expose_secret()));
            let connection = swage_config::ModelConnection::of(endpoint, model, key)
                .over(swage_config::CheckApi::of(&serving.protocol));
            standing = standing.for_account(connection.account.clone());
            pending = Some(PendingChecks::new(
                &watch.checks,
                connection.account.clone(),
            ));
            concrete_provider(
                model_key,
                config.provider_endpoint_chosen_by(provider_id, endpoint),
                endpoint,
                &serving.protocol,
                provider_config
                    .with_corrections(watch.corrections.of(connection.clone()))
                    .with_provider_id(provider_id)
                    .with_reasoning_replay(serving.reasoning_replay)
                    .with_instruction_layout(serving.instruction_layout)
                    .with_supplied_reasoning(serving.refused_reasoning.is_none())
                    .with_images_read(serving.reads_images)
                    .with_short_replies(serving.short_replies),
                plugin_host,
                config,
                limits
                    .filter(|_| endpoint.protocol == swage_config::Protocol::Anthropic)
                    .map(|limits| limits.of(connection)),
            )
        }
        Err(reason) => Box::new(swage_provider::UnsupportedLlmProvider::unavailable(
            reason,
            &model.model_id,
        )),
    };
    // Record each adapter's attempts inside its retry.
    let recording = crate::completion_record::RecordingProvider::new(
        Arc::from(provider),
        Arc::clone(storage),
        secret_manager.clone(),
    )
    .with_provider_id(provider_id)
    .with_standing(standing)
    .refusing_supplied_reasoning(serving.refused_reasoning);
    Box::new(match pending {
        Some(checks) => recording.with_pending_checks(checks),
        None => recording,
    })
}

fn ordered_runtime_model_ids(config: &swage_config::ResolvedConfig) -> Vec<String> {
    let mut ordered = Vec::new();
    if !config.models.default.is_empty() {
        ordered.push(config.models.default.clone());
    }

    let default_seen = ordered.first().cloned();
    let remaining: BTreeSet<_> = config
        .models
        .entries
        .keys()
        .filter(|id| Some(id.as_str()) != default_seen.as_deref())
        .cloned()
        .collect();
    ordered.extend(remaining);
    ordered
}

/// The adapter for `protocol`, which serves the catalogue model `model_key`
/// on `endpoint` ([`swage_config::ModelEndpointConfig::served_over`]). A `plugin` entry resolves its adapter from the gateway's
/// installed functions when a round starts, and translates under the
/// settings saved for that key, handed no granted secret where an agent
/// chose the endpoint's address (`address_chosen_by`).
fn concrete_provider(
    model_key: &str,
    address_chosen_by: swage_config::EndpointChosenBy,
    endpoint: &swage_config::ProviderEndpointConfig,
    protocol: &swage_config::Protocol,
    provider_config: swage_provider::ProviderConfig,
    plugin_host: Option<(&crate::state::AppState, bool)>,
    config: &swage_config::ResolvedConfig,
    limits: Option<Arc<swage_provider::anthropic::StatedOutputLimits>>,
) -> Box<dyn swage_provider::LlmProvider> {
    match protocol {
        swage_config::Protocol::Anthropic => {
            let provider =
                swage_provider::anthropic::AnthropicProvider::from_config(provider_config);
            Box::new(match limits {
                Some(limits) => provider.with_stated_output_limits(limits),
                None => provider,
            })
        }
        swage_config::Protocol::OpenAi => {
            let cache =
                swage_provider::ChatPromptCache::for_endpoint(protocol, &provider_config.base_url);
            Box::new(swage_provider::openai::OpenAiProvider::from_config(
                provider_config.with_chat_prompt_cache(cache),
            ))
        }
        swage_config::Protocol::OpenRouter => {
            let cache =
                swage_provider::ChatPromptCache::for_endpoint(protocol, &provider_config.base_url);
            Box::new(swage_provider::openai::OpenAiProvider::from_config(
                provider_config
                    .with_own_reasoning_switch(true)
                    .with_chat_prompt_cache(cache),
            ))
        }
        swage_config::Protocol::OpenAiResponses => Box::new(
            swage_provider::responses::ResponsesProvider::from_config(provider_config),
        ),
        swage_config::Protocol::Google => Box::new(
            swage_provider::google::GoogleProvider::from_config(provider_config),
        ),
        swage_config::Protocol::Codex
        | swage_config::Protocol::Antigravity
        | swage_config::Protocol::ClaudeSubscription => Box::new(
            swage_provider::UnsupportedLlmProvider::new(INSTALLED_PROGRAM_COMPLETION_REFUSAL),
        ),
        swage_config::Protocol::Plugin => {
            let model = provider_config.model.clone();
            let Some(adapter) = endpoint
                .adapter
                .as_deref()
                .and_then(crate::plugin::provider::AdapterRef::parse)
            else {
                return Box::new(swage_provider::UnsupportedLlmProvider::for_model(
                    "this provider is served by a plugin but names no adapter as 'providers.<function>' or '<plugin>/<provider>'",
                    model,
                ));
            };
            let Some((state, resolve_topic)) = plugin_host else {
                return Box::new(swage_provider::UnsupportedLlmProvider::for_model(
                    format!(
                        "the plugin '{}' that serves this provider is not loaded yet",
                        adapter.label()
                    ),
                    model,
                ));
            };
            Box::new(swage_provider::TranslatedProvider::new(
                provider_config,
                Arc::new(crate::plugin::provider::PluginEndpointTranslator::new(
                    state,
                    adapter,
                    model_key,
                    address_chosen_by,
                    config,
                    resolve_topic,
                )),
            ))
        }
    }
}

/// One provider handle over the models' adapters, the first leading, each
/// retried on its own. A request is answered by the adapter for the model
/// it names, or by the lead where it names none, and by no other: there is
/// no fallback to a model the request did not name, and a request naming a
/// model no adapter serves is refused, the refusal recorded through
/// `storage` as any completion is (`completion_record`).
pub(crate) fn build_provider_chain(
    providers: Vec<Box<dyn swage_provider::LlmProvider>>,
    retry: swage_provider::retry::RetryConfig,
    storage: &Arc<dyn swage_storage::store::Storage>,
    secret_manager: &crate::secret::SecretManager,
) -> Arc<dyn swage_provider::LlmProvider> {
    use swage_provider::builder::ProviderChainBuilder;

    let mut retried = providers.into_iter().map(|provider| {
        Arc::<dyn swage_provider::LlmProvider>::from(
            ProviderChainBuilder::new()
                .provider_boxed(provider)
                .with_retry(retry.clone())
                .build(),
        )
    });
    let lead = retried
        .next()
        .expect("provider chain is non-empty after default provider validation");
    let (storage, secret_manager) = (Arc::clone(storage), secret_manager.clone());
    Arc::new(
        swage_provider::model_router::ModelRouterProvider::new(lead, retried).with_refusal(
            Arc::new(move |model, reason| {
                Arc::new(crate::completion_record::RecordingProvider::new(
                    Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
                        reason, model,
                    )),
                    Arc::clone(&storage),
                    secret_manager.clone(),
                ))
            }),
        ),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    use crate::test_support::SwageHomeGuard;

    use super::*;
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use futures::StreamExt;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use swage_config::{
        LogLevel, ModelCatalogConfig, ModelEndpointConfig, Protocol, ProviderCatalogConfig,
        ProviderEndpointConfig, TelegramChannelConfig,
    };
    use swage_storage::{
        SqliteStorage,
        model::{NewWorkflowJournalIntent, NewWorkflowRun},
        store::{AuditStore, Storage, TopicStore, WorkflowStore},
    };
    use tokio::net::TcpListener;

    use swage_agent::fixtures::TraceRecorder;

    /// A restart is refused with the reason wherever the next start would
    /// fail on what it reads, and not for what its command line overrides.
    #[test]
    fn a_restart_is_refused_where_the_next_start_would_fail() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("data");
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        let named = directory.path().join("named");
        std::os::unix::fs::symlink(&root, &named).unwrap();
        let start = |host: Option<&str>| FreshStart {
            program: std::env::current_exe().unwrap(),
            port: None,
            host: host.map(str::to_owned),
            named_root: named.clone(),
            root_identity: directory_identity(&root),
            key_from_environment: false,
        };
        let refused = |because: &str| {
            let reason = start(None).check(&root).unwrap_err();
            assert!(reason.contains(because), "{reason}");
        };
        start(None).check(&root).unwrap();

        for (file, text, because) in [
            ("service.json", r#"{"host":"my machine"}"#, "my machine"),
            (
                "config.toml",
                "[server]\nhost = \"localhost\"\n",
                "localhost",
            ),
        ] {
            std::fs::write(root.join(file), text).unwrap();
            refused(because);
            start(Some("127.0.0.1")).check(&root).unwrap();
            std::fs::remove_file(root.join(file)).unwrap();
        }

        let key = root.join("secrets/managed-secret.key");
        std::fs::write(&key, "short").unwrap();
        refused("managed secret key");
        FreshStart {
            key_from_environment: true,
            ..start(None)
        }
        .check(&root)
        .unwrap();
        std::fs::remove_file(key).unwrap();

        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::remove_file(&named).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &named).unwrap();
        refused("no longer leads to");
    }

    /// A stop asked for while a restart an agent wants is still being
    /// prepared stands: the gateway stops, and does not start again.
    #[tokio::test]
    async fn a_stop_asked_for_while_a_restart_is_prepared_stays_a_stop() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let mut state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all([]),
            None,
            root.clone(),
        );
        state.fresh_start = Some(Arc::new(FreshStart {
            program: std::env::current_exe().unwrap(),
            port: None,
            host: None,
            named_root: root.clone(),
            root_identity: directory_identity(&root),
            key_from_environment: true,
        }));
        let agent = crate::config_change::AgentCaller {
            tool: "settings",
            session_id: uuid::Uuid::new_v4(),
            agent_id: "default".into(),
            turn_id: Some(uuid::Uuid::new_v4()),
            access: None,
            reply_control: None,
        };

        // The store is busy, so the restart waits to read the turn that asked.
        let busy = storage.db.lock().await;
        let restarting = tokio::spawn({
            let state = state.clone();
            async move { crate::settings::restart_gateway(&state, Some(&agent)).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!restarting.is_finished());
        state.end_run("the gateway is stopping".to_owned(), false);
        drop(busy);

        assert!(restarting.await.unwrap().is_err());
        assert!(!state.restart_asked());
    }

    /// A 0.0.7 store names a skill's directory beneath the data root as
    /// its path read; start reaches the root through the directory it
    /// holds. The answer for an unchanged skill is carried through that
    /// rejoining, and a skill whose files cannot be read stops the carry,
    /// leaving the store as 0.0.7 made it for the next start.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_answer_is_carried_beneath_the_held_root_at_start() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let hold = crate::data_root_hold::DataRootHold::acquire(directory.path()).unwrap();
        let io_root = hold.io_root();
        assert_ne!(io_root, hold.path());
        let skill = hold.path().join("general/skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: Demo\n---\n").unwrap();
        std::fs::write(skill.join("helper.sh"), "echo").unwrap();
        let digests = crate::skill::bundle_digests_as_carried(
            hold.path(),
            std::path::Path::new("general/skills/demo"),
        )
        .unwrap()
        .unwrap();
        let subject = |digest: &str| {
            serde_json::to_string(&swage_protocol::client::question::QuestionSubject::Skill {
                name: "demo".into(),
                directory: skill.to_str().unwrap().into(),
                digest: digest.into(),
            })
            .unwrap()
        };
        let path = io_root.join(super::STORE_FILE);
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute_batch(include_str!(
                    "../../swage-storage/src/sqlite/release_steps/0.0.7.sql"
                ))
                .unwrap();
            connection
                .execute(
                    "INSERT INTO remembered_answers (id, subject, created_at)
                     VALUES ('answer', ?1, '2026-12-01T09:00:00Z')",
                    [subject(&digests.release)],
                )
                .unwrap();
        }
        let config = swage_config::ResolvedConfig::default();
        let data_root = super::DataRootAtStart {
            root: &io_root,
            named_root: hold.path(),
            config: &config,
            listing_problem: None,
            managed_secret_key: &super::ManagedSecretKey::Missing,
        };

        let helper = skill.join("helper.sh");
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&helper).is_err() {
            let refused = SqliteStorage::prepare_in_data_root(&path, &data_root, |_| {})
                .err()
                .expect("a skill that cannot be read stops the carry");
            assert!(
                refused.to_string().contains("could not be read"),
                "{refused}"
            );
            assert_eq!(
                super::check_data_root_store(&io_root).unwrap(),
                Some("0.0.7"),
                "the store is left for the next start"
            );
        }
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o644)).unwrap();

        let storage = SqliteStorage::prepare_in_data_root(&path, &data_root, |release| {
            assert_eq!(release, "0.0.7");
        })
        .unwrap()
        .commit()
        .unwrap()
        .open()
        .unwrap();
        let carried: String = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT subject FROM remembered_answers WHERE id = 'answer'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(carried, subject(&digests.current));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_failures_name_the_files_beneath_the_held_directory() {
        let root = tempfile::tempdir().unwrap();
        let hold = crate::data_root_hold::DataRootHold::acquire(root.path()).unwrap();
        let io_root = hold.io_root();
        let describe = |reason| super::describe_root_error(&io_root, hold.path(), reason);
        let db = io_root.join(super::STORE_FILE);
        let cause =
            swage_core::StorageError::SchemaFailed(format!("cannot carry {}", db.display()));
        let carry = describe(super::storage_open_error(&db, &cause));
        assert!(!carry.contains("/proc/self/fd/"), "{carry}");
        assert!(carry.contains(&format!(
            "cannot carry {}",
            hold.path().join(super::STORE_FILE).display()
        )));

        for name in ["secrets", "gateway.log"] {
            std::fs::create_dir(hold.path().join(name)).unwrap();
        }
        let key = "secrets/managed-secret.key";
        std::fs::create_dir(hold.path().join(key)).unwrap();
        let failed_key =
            super::install_managed_secret_key(&io_root, super::ManagedSecretKey::Missing)
                .unwrap_err();
        let failed_log =
            crate::cli::start::publish_detached_output(root.path(), &io_root.join("gateway.log"))
                .unwrap_err();
        for (name, reason) in [(key, failed_key), ("gateway.log", failed_log)] {
            let message = describe(reason);
            assert!(
                message.contains(&hold.path().join(name).display().to_string()),
                "{message}"
            );
            assert!(!message.contains("/proc/self/fd/"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn provider_placement_is_opened_under_the_held_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("data");
        let held = crate::data_root_hold::DataRootHold::acquire(&root).unwrap();
        let moved = scratch.path().join("moved");
        std::fs::rename(&root, &moved).unwrap();
        std::fs::create_dir(&root).unwrap();
        let replacement = swage_config::ProviderCallPlacement::path(&root);
        std::fs::write(&replacement, "replacement_marker = true").unwrap();

        let (placement, file) = super::hold_provider_call_placement(&held).unwrap();
        assert!(placement.wrappers.is_empty());
        assert_eq!(file.file().metadata().unwrap().len(), 0);
        assert!(swage_config::ProviderCallPlacement::path(&moved).is_file());
        assert_eq!(
            std::fs::read_to_string(&replacement).unwrap(),
            "replacement_marker = true"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn startup_recovery_retains_replayable_and_finalised_changed_worktrees() {
        let fixture = tempfile::tempdir().expect("fixture");
        let repo = fixture.path().join("repo");
        std::fs::create_dir(&repo).expect("repository directory");
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.invalid"][..],
            &["config", "user.name", "Test"][..],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .expect("run git")
                    .success()
            );
        }
        std::fs::write(repo.join("seed"), "seed").expect("seed repository");
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "seed"])
                .status()
                .expect("stage seed")
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-m", "seed"])
                .status()
                .expect("commit seed")
                .success()
        );

        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let new_run = |source_hash: &str| NewWorkflowRun {
            source_hash: source_hash.into(),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        };
        let run = storage
            .create_workflow_run(new_run("startup-recovery-interrupted"))
            .await
            .expect("workflow run");
        storage
            .update_workflow_run_state(run.id, "interrupted", None, None, None)
            .await
            .expect("interrupt run");
        let parked = storage
            .create_workflow_run(new_run("startup-recovery-parked"))
            .await
            .expect("parked workflow run");
        storage
            .set_workflow_run_parked(parked.id, chrono::Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("park run");
        let terminal = storage
            .create_workflow_run(new_run("startup-recovery-terminal"))
            .await
            .expect("terminal workflow run");
        storage
            .update_workflow_run_state(terminal.id, "failed", None, None, Some("test failure"))
            .await
            .expect("fail run");
        let failed_with_result = storage
            .create_workflow_run(new_run("startup-recovery-failed-result"))
            .await
            .expect("failed workflow run with result");
        storage
            .update_workflow_run_state(
                failed_with_result.id,
                "failed",
                None,
                None,
                Some("failure after worker completion"),
            )
            .await
            .expect("fail run after worker completion");
        let completed_with_result = storage
            .create_workflow_run(new_run("startup-recovery-completed-result"))
            .await
            .expect("completed workflow run with result");
        storage
            .update_workflow_run_state(
                completed_with_result.id,
                "completed",
                Some(Value::Null),
                None,
                None,
            )
            .await
            .expect("complete run with worker result");
        let state = crate::state::AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
        .with_worktree_root(fixture.path().join("worker-worktrees"));
        let worktree = state
            .worktree_host
            .provision(run.id, 0, &repo)
            .await
            .expect("provision worktree");
        let parked_worktree = state
            .worktree_host
            .provision(parked.id, 0, &repo)
            .await
            .expect("provision parked worktree");
        let terminal_worktree = state
            .worktree_host
            .provision(terminal.id, 0, &repo)
            .await
            .expect("provision terminal worktree");
        let failed_result_worktree = state
            .worktree_host
            .provision(failed_with_result.id, 0, &repo)
            .await
            .expect("provision failed-run result worktree");
        let completed_result_worktree = state
            .worktree_host
            .provision(completed_with_result.id, 0, &repo)
            .await
            .expect("provision completed-run result worktree");
        std::fs::write(failed_result_worktree.path.join("failed-change"), "changed")
            .expect("change failed-run worktree");
        std::fs::write(
            completed_result_worktree.path.join("completed-change"),
            "changed",
        )
        .expect("change completed-run worktree");
        let failed_completion = state
            .worktree_host
            .finish(failed_with_result.id, 0)
            .await
            .expect("finalise failed-run worktree");
        let completed_completion = state
            .worktree_host
            .finish(completed_with_result.id, 0)
            .await
            .expect("finalise completed-run worktree");
        for (run_id, path, completion) in [
            (
                failed_with_result.id,
                &failed_result_worktree.path,
                failed_completion,
            ),
            (
                completed_with_result.id,
                &completed_result_worktree.path,
                completed_completion,
            ),
        ] {
            let entry = storage
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: 0,
                    kind: "agent_call".into(),
                    args_hash: "test".into(),
                    request: json!({"prompt": "completed worker"}),
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .expect("journal completed worker");
            storage
                .complete_workflow_journal_entry(
                    entry.id,
                    json!({
                        "working_directory": path,
                        "worktree": {
                            "base_commit": completion.base_commit,
                            "tip_commit": completion.tip_commit,
                            "changed": completion.changed,
                            "removed": completion.removed,
                        }
                    }),
                )
                .await
                .expect("persist completed worker result");
        }

        assert_eq!(
            recover_worktrees_after_crash(&state)
                .await
                .expect("startup recovery"),
            1,
            "startup must reclaim only the unclaimed terminal worktree"
        );
        assert!(
            worktree.path.exists(),
            "replayable worktree must survive startup"
        );
        assert!(
            parked_worktree.path.exists(),
            "parked replayable worktree must survive startup"
        );
        assert!(
            !terminal_worktree.path.exists(),
            "an unfinished terminal worktree must be reclaimed at startup"
        );
        assert!(
            failed_result_worktree.path.exists(),
            "a changed worker must survive when its workflow later fails"
        );
        assert!(
            completed_result_worktree.path.exists(),
            "a completed run's changed worker must survive for integration"
        );
        assert!(
            !terminal_worktree
                .path
                .parent()
                .expect("terminal owner directory")
                .exists(),
            "terminal owner directory must be reclaimed at startup"
        );
        let registrations = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("list worktrees");
        assert!(registrations.status.success());
        assert!(
            String::from_utf8_lossy(&registrations.stdout)
                .contains(&format!("worktree {}", worktree.path.display())),
            "Git registration must survive startup recovery"
        );
        assert!(
            String::from_utf8_lossy(&registrations.stdout)
                .contains(&format!("worktree {}", parked_worktree.path.display())),
            "parked Git registration must survive startup recovery"
        );
        assert!(
            !String::from_utf8_lossy(&registrations.stdout)
                .contains(&format!("worktree {}", terminal_worktree.path.display())),
            "terminal Git registration must be reclaimed at startup"
        );
        assert!(
            String::from_utf8_lossy(&registrations.stdout).contains(&format!(
                "worktree {}",
                failed_result_worktree.path.display()
            )),
            "failed-run completion registration must survive startup recovery"
        );
        assert!(
            String::from_utf8_lossy(&registrations.stdout).contains(&format!(
                "worktree {}",
                completed_result_worktree.path.display()
            )),
            "completed-run registration must survive startup recovery"
        );

        state.worktree_host.shutdown(state.storage.as_ref()).await;
    }

    #[test]
    fn a_carry_without_model_choices_needs_no_saved_listing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(swage_config::ModelListings::path(root), "{broken").unwrap();
        let path = root.join(STORE_FILE);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(include_str!(
                "../../swage-storage/src/sqlite/release_steps/0.0.2.sql"
            ))
            .unwrap();
        let (config, problem) =
            swage_config::load_running_config_with_listing_problem(root).unwrap();
        assert!(problem.is_some());
        let data_root = DataRootAtStart {
            root,
            named_root: root,
            config: &config,
            listing_problem: problem.as_ref(),
            managed_secret_key: &ManagedSecretKey::Missing,
        };
        SqliteStorage::prepare_in_data_root(&path, &data_root, |_| {}).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_store_keys_model_choices_using_real_scope_files() {
        use swage_storage::store::SessionStore;
        use uuid::Uuid;

        // Carried by `swage gateway start` before the gateway opens the
        // store, and by the gateway's own opening where nothing carried it.
        for carried_by_start in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            std::fs::write(
                root.join("config.toml"),
                r#"
    [providers]
    default = "local"
    [providers.entries.local]
    protocol = "openai"
    [models]
    default = "general-model"
    [models.entries.general-model]
    provider_id = "local"
    model_id = "general"
    aliases = ["general-alias"]
    [models.entries.disabled-model]
    provider_id = "local"
    model_id = "disabled"
    offered = false
    "#,
            )
            .unwrap();
            let scope = swage_core::ScopeLocation::topic("research");
            let topic_dir = scope.data_dir(root);
            let agent_dir = scope.agent_dir(root, "reviewer");
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(
                topic_dir.join("config.toml"),
                r#"
    [models.entries.topic-model]
    provider_id = "local"
    model_id = "topic"
    aliases = ["topic-alias"]
    "#,
            )
            .unwrap();
            std::fs::write(
                agent_dir.join("config.toml"),
                r#"
    [models.entries.agent-model]
    provider_id = "local"
    model_id = "agent"
    aliases = ["agent-alias"]
    "#,
            )
            .unwrap();
            let path = root.join(STORE_FILE);
            let cases = [
                (
                    Uuid::new_v4(),
                    "general",
                    "gateway",
                    "general-alias",
                    Some("general-model"),
                ),
                (
                    Uuid::new_v4(),
                    "research",
                    "gateway",
                    "topic-alias",
                    Some("topic-model"),
                ),
                (
                    Uuid::new_v4(),
                    "research",
                    "reviewer",
                    "agent-alias",
                    Some("agent-model"),
                ),
                (Uuid::new_v4(), "research", "gateway", "agent-alias", None),
                (
                    Uuid::new_v4(),
                    "general",
                    "gateway",
                    "disabled-model",
                    Some("disabled-model"),
                ),
            ];
            let queued_session = cases[0].0;
            let queued_thread = Uuid::new_v4();
            {
                let connection = rusqlite::Connection::open(&path).unwrap();
                connection
                    .execute_batch(include_str!(
                        "../../swage-storage/src/sqlite/release_steps/0.0.2.sql"
                    ))
                    .unwrap();
                let scopes: std::collections::HashMap<_, _> = ["general", "research"]
                    .into_iter()
                    .map(|slug| (slug, Uuid::new_v4().to_string()))
                    .collect();
                for (slug, id) in &scopes {
                    connection
                        .execute(
                            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                         VALUES (?1, ?2, ?2, ?3, '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z')",
                            rusqlite::params![id, slug, *slug == "general"],
                        )
                        .unwrap();
                }
                for (id, slug, agent, choice, _) in cases {
                    connection.execute(
                        "INSERT INTO sessions (id, topic_id, agent_id, selected_model_id, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z')",
                        rusqlite::params![id.to_string(), scopes[slug], agent, choice],
                    ).unwrap();
                }
                connection
                    .execute(
                        "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'gateway', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z')",
                        rusqlite::params![queued_thread.to_string(), queued_session.to_string()],
                    )
                    .unwrap();
                connection.execute(
                    "INSERT INTO turn_queue (id, session_id, thread_id, seq, origin, content,
                        created_at, attended, unattended_only, requested_model)
                     VALUES (?1, ?2, ?3, 0, 'user', 'waiting', '2026-12-01T09:00:00Z', 0, 1, 'general-alias')",
                    rusqlite::params![Uuid::new_v4().to_string(), queued_session.to_string(), queued_thread.to_string()],
                ).unwrap();
            }
            assert_eq!(check_data_root_store(root).unwrap(), Some("0.0.2"));
            let config = swage_config::load_running_config_from(root).unwrap();
            let data_root = DataRootAtStart {
                root,
                named_root: root,
                config: &config,
                listing_problem: None,
                managed_secret_key: &ManagedSecretKey::Missing,
            };
            let storage = if carried_by_start {
                let prepared = SqliteStorage::prepare_in_data_root(&path, &data_root, |release| {
                    assert_eq!(release, "0.0.2");
                })
                .unwrap();
                assert_eq!(check_data_root_store(root).unwrap(), Some("0.0.2"));
                prepared.commit().unwrap().open().unwrap()
            } else {
                SqliteStorage::open_in_data_root(&path, &data_root).unwrap()
            };
            for (id, _, _, choice, key) in cases {
                let session = storage.get_session(id).await.unwrap().unwrap();
                assert_eq!(session.selected_model_id.as_deref(), key);
                assert_eq!(
                    session.unmatched_model_choice.as_deref(),
                    key.is_none().then_some(choice)
                );
                if key.is_none() {
                    let updated = storage
                        .set_session_selected_model(id, Some("general-model".into()))
                        .await
                        .unwrap();
                    assert!(updated.unmatched_model_choice.is_none());
                }
            }
            let drained = swage_storage::TurnQueueStore::drain_queued_turn_inputs(
                &storage,
                queued_session,
                "gateway",
            )
            .await
            .unwrap()
            .unwrap();
            let requested = drained.inputs[0].requested_model.as_deref().unwrap();
            assert_eq!(
                crate::turn::resolve_offered_model_key(&config, requested).unwrap(),
                "general-model"
            );
            drop(storage);
            assert!(
                SqliteStorage::open(&path).is_ok(),
                "the converted store needs no second carry"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_in_no_known_form_is_refused_as_another_builds() {
        let directory = tempfile::tempdir().expect("data root");
        let path = directory.path().join("swage.db");
        let storage = swage_storage::SqliteStorage::open(&path).expect("seed current database");
        storage
            .with_conn(|connection| connection.execute_batch("DROP TABLE workflow_runs;"))
            .await
            .expect("strip workflow schema from database");
        drop(storage);

        let refusal = check_data_root_store(directory.path())
            .expect_err("a store whose definitions differ from this build's is refused");

        assert!(refusal.contains(&path.display().to_string()), "{refusal}");
        assert!(
            refusal
                .contains("neither this build's nor any release's this build carries forward from"),
            "{refusal}"
        );
        assert!(refusal.contains("left as it was"), "{refusal}");
        let carried: Vec<&str> = swage_storage::SqliteStorage::carried_releases().collect();
        assert!(
            refusal.contains(&format!(
                "carries forward a store whose schema is that of release {}.",
                carried.join(" or ")
            )),
            "{refusal}"
        );
        assert!(
            refusal.contains("point SWAGE_HOME at a new directory"),
            "{refusal}"
        );
    }

    /// What is said of a store whose form is `release`'s, once it is shown to
    /// name that release as the one that still opens it.
    fn refusal_of_a_store_made_by(release: &str) -> String {
        let refusal = storage_open_error(
            std::path::Path::new("/data/swage.db"),
            &swage_core::StorageError::UnknownSchema {
                release_schema: Some(release.into()),
            },
        );
        assert!(
            refusal.contains(&format!(
                "Its schema is release {release}'s, which this build does not carry forward from"
            )),
            "{refusal}"
        );
        assert!(
            refusal.contains(&format!("release {release} still opens it")),
            "{refusal}"
        );
        refusal
    }

    /// The 0.x line this build is of, which moves with each release that
    /// opens one: a test of the lines behind it counts back from here.
    fn running_line() -> u64 {
        line_of(env!("CARGO_PKG_VERSION")).expect("this build's version has a line")
    }

    #[test]
    fn a_store_a_past_release_made_is_refused_by_its_name() {
        let line_before = running_line().saturating_sub(1);
        let refusal = refusal_of_a_store_made_by(&format!("0.{line_before}.1"));

        assert!(
            !refusal.contains("each 0.x line in between"),
            "a release of the line before is not told to step through lines: {refusal}"
        );
    }

    /// While Swage is at 0.1.x no line is further back than the one before,
    /// and there is nothing here to refuse.
    #[test]
    fn a_store_from_further_back_than_the_line_before_is_told_to_step_through_lines() {
        for line in 0..running_line().saturating_sub(1) {
            let refusal = refusal_of_a_store_made_by(&format!("0.{line}.1"));

            assert!(
                refusal.contains("upgrade it through a release of each 0.x line in between"),
                "{refusal}"
            );
        }
    }

    #[test]
    fn a_line_is_the_versions_second_number() {
        assert_eq!(line_of("0.0.1"), Some(0));
        assert_eq!(line_of("0.12.3"), Some(12));
        assert_eq!(line_of("dev"), None);
    }

    /// The voice route is the voice settings and the voice provider's
    /// endpoint: which model is the Default does not move it.
    #[test]
    fn the_voice_route_follows_the_voice_provider_not_the_default() {
        let mut config = swage_config::ResolvedConfig::default();
        for (id, url) in [("speech", "http://a/v1"), ("other", "http://b/v1")] {
            config.providers.entries.insert(
                id.into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some(url.into()),
                    ..Default::default()
                },
            );
        }
        for (key, provider, model) in [
            ("speech/first", "speech", "first"),
            ("other/model", "other", "model"),
        ] {
            config.models.entries.insert(
                key.into(),
                swage_config::ModelEndpointConfig {
                    provider_id: provider.into(),
                    model_id: model.into(),
                    ..Default::default()
                },
            );
        }
        let with_default = |config: &swage_config::ResolvedConfig, key: &str| {
            let mut config = config.clone();
            config.models.default = key.into();
            config
        };

        // Two providers serve audio and none is named: voice has none.
        let unnamed = with_default(&config, "speech/first");
        let reason = voice_provider(&unnamed).expect_err("two audio providers");
        assert!(
            reason.contains("choose one as the voice provider"),
            "{reason}"
        );
        assert_eq!(voice_route(&unnamed).1, None);

        // Named, it stays on its provider whichever model is the Default.
        config.runtime.voice.provider = Some("speech".into());
        let first = with_default(&config, "speech/first");
        let elsewhere = with_default(&config, "other/model");
        assert_eq!(voice_route(&first), voice_route(&elsewhere));
        assert_eq!(voice_route(&elsewhere).1.map(|(_, id)| id), Some("speech"));

        // The one provider that serves audio serves voice unnamed.
        config.runtime.voice.provider = None;
        config.providers.entries.get_mut("other").unwrap().protocol =
            swage_config::Protocol::Anthropic;
        let only = with_default(&config, "other/model");
        assert_eq!(voice_route(&only).1.map(|(_, id)| id), Some("speech"));
    }

    #[test]
    fn swage_database_path_uses_swage_root() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let root = temp_dir.path().join("app-data");
        let _swage_home = SwageHomeGuard::set_to(&root);

        let path = swage_database_path().unwrap();

        assert_eq!(path, root.join("swage.db"));
        assert!(
            root.is_dir(),
            "database path resolution should auto-create root"
        );
    }

    #[tokio::test]
    async fn ensure_managed_secret_key_creates_local_key_when_env_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let mut environment = crate::test_support::ProcessEnvGuard::lock().await;
        environment.remove_managed_secret_key();

        let result = read_managed_secret_key(root.path())
            .and_then(|key| install_managed_secret_key(root.path(), key));

        let key_path = result.expect("managed secret key should be provisioned");
        let encoded = std::fs::read_to_string(&key_path).expect("key file should exist");
        assert!(write_managed_secret_key(&key_path, &BASE64.encode([42_u8; 32])).is_err());
        assert_eq!(std::fs::read_to_string(&key_path).unwrap(), encoded);
        let decoded = BASE64
            .decode(encoded.trim())
            .expect("key should be base64 encoded");
        assert_eq!(decoded.len(), 32);
        assert_eq!(
            std::env::var(swage_storage::MANAGED_SECRET_KEY_ENV).unwrap(),
            encoded.trim()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn ensure_managed_secret_key_uses_existing_env_key() {
        let root = tempfile::tempdir().unwrap();
        let mut environment = crate::test_support::ProcessEnvGuard::lock().await;
        let explicit_key = BASE64.encode([23_u8; 32]);
        environment.set_managed_secret_key(23);

        let result = read_managed_secret_key(root.path())
            .and_then(|key| install_managed_secret_key(root.path(), key));

        let key_path = result.expect("explicit managed secret key should be accepted");
        assert!(!key_path.exists());
        assert_eq!(
            std::env::var(swage_storage::MANAGED_SECRET_KEY_ENV).unwrap(),
            explicit_key
        );
    }

    // log_level_to_directive must map every LogLevel variant correctly.
    #[test]
    fn log_level_directive_maps_all_variants() {
        assert_eq!(log_level_to_directive(&LogLevel::Trace), "trace");
        assert_eq!(log_level_to_directive(&LogLevel::Debug), "debug");
        assert_eq!(log_level_to_directive(&LogLevel::Info), "info");
        assert_eq!(log_level_to_directive(&LogLevel::Warn), "warn");
        assert_eq!(log_level_to_directive(&LogLevel::Error), "error");
    }

    // No override: filter should encode the config level.
    #[test]
    fn build_log_filter_uses_config_level_when_no_override() {
        let filter = build_log_filter(&LogLevel::Debug, None);
        assert!(
            filter.to_string().contains("debug"),
            "expected 'debug' in filter, got: {filter}",
        );
    }

    // Valid override takes precedence over config level.
    #[test]
    fn build_log_filter_uses_override_when_valid() {
        let filter = build_log_filter(&LogLevel::Info, Some("warn"));
        assert!(
            filter.to_string().contains("warn"),
            "expected 'warn' in filter, got: {filter}",
        );
    }

    // What a person types on a page passes through these libraries, which
    // write it out at the levels held back here.
    #[test]
    fn no_log_level_writes_what_passes_to_the_browser() {
        for filter in [
            build_log_filter(&LogLevel::Trace, None),
            build_log_filter(&LogLevel::Info, Some("trace")),
            build_log_filter(
                &LogLevel::Info,
                Some("info,chromiumoxide::handler=trace,tungstenite=debug"),
            ),
        ] {
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                assert!(
                    !tracing::enabled!(target: "chromiumoxide::handler", tracing::Level::DEBUG)
                );
                assert!(!tracing::enabled!(target: "chromiumoxide::conn", tracing::Level::TRACE));
                assert!(!tracing::enabled!(target: "tungstenite::protocol", tracing::Level::DEBUG));
                assert!(tracing::enabled!(target: "chromiumoxide::handler", tracing::Level::WARN));
            });
        }
    }

    // An unparseable override should fall back to the config level.
    #[test]
    fn build_log_filter_falls_back_on_invalid_override() {
        let filter = build_log_filter(&LogLevel::Error, Some("!!!invalid!!!"));
        assert!(
            filter.to_string().contains("error"),
            "expected 'error' in filter, got: {filter}",
        );
    }

    #[test]
    fn select_log_override_prefers_swage_name() {
        assert_eq!(
            select_log_override(Some("debug"), Some("warn")),
            Some("debug")
        );
    }

    #[test]
    fn select_log_override_falls_back_to_legacy_name() {
        assert_eq!(select_log_override(None, Some("warn")), Some("warn"));
    }

    #[test]
    fn ordered_runtime_model_ids_keeps_default_first_then_sorts_the_rest() {
        let mut config = swage_config::ResolvedConfig {
            models: ModelCatalogConfig {
                default: "primary".to_string(),
                entries: [
                    ("zeta".to_string(), model("provider", "zeta-model")),
                    ("primary".to_string(), model("provider", "primary-model")),
                    ("alpha".to_string(), model("provider", "alpha-model")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            ordered_runtime_model_ids(&config),
            vec!["primary", "alpha", "zeta"]
        );

        config.models.default = "missing".to_string();
        assert_eq!(
            ordered_runtime_model_ids(&config),
            vec!["missing", "alpha", "primary", "zeta"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_fails_on_its_model_is_not_answered_by_another() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let secondary_calls = Arc::new(AtomicUsize::new(0));
        let primary_base_url = spawn_openai_compatible_server(
            Arc::clone(&primary_calls),
            StatusCode::INTERNAL_SERVER_ERROR,
            "primary unavailable",
        )
        .await;
        let secondary_base_url = spawn_openai_compatible_server(
            Arc::clone(&secondary_calls),
            StatusCode::OK,
            "secondary response",
        )
        .await;
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "primary".to_string(),
                entries: [
                    (
                        "primary".to_string(),
                        ProviderEndpointConfig {
                            adapter: None,
                            display_name: None,
                            worker_staleness_threshold_ms: None,
                            protocol: Protocol::OpenAi,
                            api_key_secret_ref: None,
                            api_key_env: None,
                            base_url: Some(primary_base_url),
                            command: None,
                            state_dir: None,
                            program_setup: false,
                            plaintext_credentials: Default::default(),
                            api: None,
                        },
                    ),
                    (
                        "secondary".to_string(),
                        ProviderEndpointConfig {
                            adapter: None,
                            display_name: None,
                            worker_staleness_threshold_ms: None,
                            protocol: Protocol::OpenAi,
                            api_key_secret_ref: None,
                            api_key_env: None,
                            base_url: Some(secondary_base_url),
                            command: None,
                            state_dir: None,
                            program_setup: false,
                            plaintext_credentials: Default::default(),
                            api: None,
                        },
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "primary-model".to_string(),
                entries: [
                    (
                        "primary-model".to_string(),
                        model("primary", "primary-wire"),
                    ),
                    (
                        "secondary-model".to_string(),
                        model("secondary", "secondary-wire"),
                    ),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let retry = swage_provider::retry::RetryConfig {
            max_retries: 0,
            initial_backoff: std::time::Duration::ZERO,
            max_backoff: std::time::Duration::ZERO,
        };

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            retry,
        )
        .await;
        let error = provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .expect_err("the default model's failure is the request's");

        assert_eq!(provider.model_id(), "primary-wire");
        assert!(error.to_string().contains("primary unavailable"), "{error}");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(secondary_calls.load(Ordering::SeqCst), 0);

        let error = provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![],
                model: Some("primary-wire".into()),
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .expect_err("the named model's failure is the request's");
        assert!(error.to_string().contains("primary unavailable"), "{error}");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(secondary_calls.load(Ordering::SeqCst), 0);

        let response = provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![],
                model: Some("secondary-wire".into()),
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .expect("a request naming the secondary model is served by it");
        assert_eq!(response.content, "secondary response");
        assert_eq!(secondary_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn codex_only_configuration_does_not_emit_no_provider_warning() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "codex".to_string(),
                entries: [(
                    "codex".to_string(),
                    ProviderEndpointConfig {
                        adapter: None,
                        display_name: None,
                        worker_staleness_threshold_ms: None,
                        protocol: Protocol::Codex,
                        api_key_secret_ref: None,
                        api_key_env: None,
                        base_url: None,
                        command: None,
                        state_dir: None,
                        program_setup: false,
                        plaintext_credentials: Default::default(),
                        api: None,
                    },
                )]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "codex".to_string(),
                entries: [("codex".to_string(), model("codex", "gpt-5.6-codex"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let recorder = TraceRecorder::default();
        let (provider_model, completion_error) = recorder
            .capture(async {
                let provider = create_provider(
                    &config,
                    &crate::provider_keys::ProviderKeys::new(&secret_manager),
                    &(std::sync::Arc::clone(&storage)
                        as std::sync::Arc<dyn swage_storage::store::Storage>),
                )
                .await;
                let provider_model = provider.model_id().to_string();
                let completion_error = provider
                    .complete(swage_core::CompletionRequest {
                        effort: None,
                        messages: vec![],
                        model: None,
                        max_tokens: None,
                        temperature: None,
                        stop_sequences: None,
                        metadata: None,
                        tool_definitions: vec![],
                    })
                    .await
                    .expect_err("Codex-only configuration must fail closed on completion");
                (provider_model, completion_error)
            })
            .await;

        let events = recorder.messages();
        assert!(
            !events.iter().any(|event| event.message().is_some_and(
                |message| message.contains("No usable provider/model pairs are configured")
            )),
            "Codex-only configuration emitted a false no-provider warning: {events:?}"
        );
        assert_eq!(provider_model, "unavailable");
        assert!(matches!(
            completion_error,
            swage_core::ProviderError::InvalidConfig { message }
                if message == INSTALLED_PROGRAM_COMPLETION_REFUSAL
        ));
    }

    #[tokio::test]
    async fn unusable_configuration_retains_provider_configuration_warning() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let config = swage_config::ResolvedConfig::default();
        let recorder = TraceRecorder::default();
        recorder
            .capture(create_provider(
                &config,
                &crate::provider_keys::ProviderKeys::new(&secret_manager),
                &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
            ))
            .await;

        let events = recorder.messages();
        assert!(
            events.iter().any(|event| event.message().is_some_and(
                |message| message.contains("No default provider/model pair is configured")
            )),
            "genuinely unusable configuration omitted the warning: {events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_environment_credentials_warn_with_governed_remedies() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        unsafe {
            std::env::set_var("SWAGE_LEGACY_PROVIDER_KEY_TEST", "provider-key");
            std::env::set_var("SWAGE_LEGACY_TELEGRAM_TOKEN_TEST", "telegram-token");
        }
        let provider = ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol: Protocol::OpenAi,
            api_key_secret_ref: None,
            api_key_env: Some("SWAGE_LEGACY_PROVIDER_KEY_TEST".into()),
            base_url: Some("https://provider.invalid".into()),
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
            api: None,
        };
        let model = model("provider", "test-model");
        let telegram = TelegramChannelConfig {
            bot_token_env: Some("SWAGE_LEGACY_TELEGRAM_TOKEN_TEST".into()),
            ..Default::default()
        };

        let provider_config = resolve_provider_config(
            &provider,
            &model,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
        )
        .await
        .expect("legacy provider environment credential should still resolve");
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "provider".into(),
                entries: [("provider".into(), provider)].into_iter().collect(),
            },
            models: ModelCatalogConfig {
                default: "test".into(),
                entries: [("test".into(), model)].into_iter().collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let recorder = TraceRecorder::default();
        let telegram_token = recorder
            .capture(async {
                create_provider(
                    &config,
                    &crate::provider_keys::ProviderKeys::new(&secret_manager),
                    &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
                )
                .await;
                create_voice_provider(
                    &config,
                    &crate::provider_keys::ProviderKeys::new(&secret_manager),
                    storage.as_ref(),
                    None,
                )
                .await;
                resolve_telegram_env_token(&telegram)
                    .expect("legacy Telegram environment credential should still resolve")
            })
            .await;

        assert_eq!(provider_config.api_key.as_deref(), Some("provider-key"));
        assert_eq!(telegram_token, "telegram-token");
        let events = recorder.messages();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.message().is_some_and(
                    |message| message.contains("legacy api_key_env credential resolution")
                ))
                .count(),
            1,
            "LLM and voice startup must share one provider credential warning: {events:?}"
        );
        assert!(
            events.iter().any(|event| event
                .message()
                .is_some_and(|message| message.contains("Settings > Providers"))),
            "provider legacy credential warning must direct operators to Settings: {events:?}"
        );
        assert!(
            events.iter().any(|event| event
                .message()
                .is_some_and(|message| message.contains("POST /api/secrets"))),
            "Telegram legacy credential warning must direct operators to its governed route: {events:?}"
        );
    }

    #[test]
    fn create_provider_candidates_preserve_default_provider_as_primary() {
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "anthropic".to_string(),
                entries: [
                    (
                        "openai".to_string(),
                        ProviderEndpointConfig {
                            adapter: None,
                            display_name: None,
                            worker_staleness_threshold_ms: None,
                            protocol: Protocol::OpenAi,
                            api_key_secret_ref: None,
                            api_key_env: None,
                            base_url: Some("http://localhost/openai".to_string()),
                            command: None,
                            state_dir: None,
                            program_setup: false,
                            plaintext_credentials: Default::default(),
                            api: None,
                        },
                    ),
                    (
                        "anthropic".to_string(),
                        ProviderEndpointConfig {
                            adapter: None,
                            display_name: None,
                            worker_staleness_threshold_ms: None,
                            protocol: Protocol::Anthropic,
                            api_key_secret_ref: None,
                            api_key_env: None,
                            base_url: Some("http://localhost/anthropic".to_string()),
                            command: None,
                            state_dir: None,
                            program_setup: false,
                            plaintext_credentials: Default::default(),
                            api: None,
                        },
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "claude".to_string(),
                entries: [
                    ("gpt".to_string(), model("openai", "gpt-test")),
                    ("claude".to_string(), model("anthropic", "claude-test")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        let ids = ordered_runtime_model_ids(&config);

        assert_eq!(ids, vec!["claude", "gpt"]);
    }

    fn model(provider_id: &str, model_id: &str) -> ModelEndpointConfig {
        ModelEndpointConfig {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            aliases: vec![],
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: swage_config::ModelCapabilitiesConfig::default(),
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        }
    }

    fn endpoint(protocol: Protocol, base_url: String) -> ProviderEndpointConfig {
        ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol,
            api_key_secret_ref: None,
            api_key_env: None,
            base_url: Some(base_url),
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
            api: None,
        }
    }

    /// An address of this machine that is not loopback, so a request to it
    /// is plaintext in the policy's sense, or `None` on a host with no such
    /// interface.
    fn non_loopback_local_address() -> Option<std::net::IpAddr> {
        swage_provider::own_addresses::interface_addresses()
            .ok()?
            .into_iter()
            .find(|address| matches!(address, std::net::IpAddr::V4(v4) if !v4.is_loopback()))
    }

    async fn plaintext_exposure_events(
        storage: &swage_storage::SqliteStorage,
    ) -> Vec<swage_storage::AuditEvent> {
        use swage_storage::store::AuditStore;
        storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                event_kind: Some(crate::provider_credential_exposure::EVENT_KIND.into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .expect("list exposure events")
    }

    /// A one-provider, one-model configuration whose provider carries a
    /// credential from the environment and the given policy.
    fn keyed_provider_config(
        base_url: String,
        key_env: &'static str,
        policy: swage_config::PlaintextCredentialPolicy,
    ) -> swage_config::ResolvedConfig {
        unsafe { std::env::set_var(key_env, "provider-key") };
        let mut provider = endpoint(Protocol::OpenAi, base_url);
        provider.api_key_env = Some(key_env.into());
        provider.plaintext_credentials = policy;
        swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "lan".into(),
                entries: [("lan".into(), provider)].into_iter().collect(),
            },
            models: ModelCatalogConfig {
                default: "lan-model".into(),
                entries: [("lan-model".into(), model("lan", "lan-wire"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A request that names a refused model is answered with the refusal at
    /// that model's place in the chain, not passed to another provider.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_for_a_refused_model_is_refused_not_rerouted() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let local_url =
            spawn_openai_compatible_server(Arc::clone(&calls), StatusCode::OK, "local reply").await;
        let mut config = keyed_provider_config(
            "http://192.0.2.13:9/v1".into(),
            "SWAGE_PLAINTEXT_REROUTE_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Refuse,
        );
        config
            .providers
            .entries
            .insert("local".into(), endpoint(Protocol::OpenAi, local_url));
        config.providers.default = "local".into();
        config
            .models
            .entries
            .insert("local-model".into(), model("local", "local-wire"));
        config.models.default = "local-model".into();

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let error = provider
            .complete(selected_model_request("lan-wire"))
            .await
            .expect_err("the refused model answers with its refusal");
        assert!(error.to_string().contains("plaintext"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_credential_to_a_loopback_endpoint_sends_with_nothing_recorded() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let base_url =
            spawn_openai_compatible_server(Arc::clone(&calls), StatusCode::OK, "local reply").await;
        let config = keyed_provider_config(
            base_url,
            "SWAGE_PLAINTEXT_LOOPBACK_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Refuse,
        );

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let response = provider
            .complete(selected_model_request("lan-wire"))
            .await
            .expect("a loopback endpoint is never plaintext, whatever the policy");

        assert_eq!(response.content, "local reply");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(plaintext_exposure_events(&storage).await.is_empty());
    }

    /// Under the refuse policy no request leaves: the provider built in the
    /// chain's place answers every call with the reason, and the record
    /// carries one refusal however often the provider is rebuilt.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_credential_to_a_remote_plaintext_endpoint_is_refused_before_transmission() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        // TEST-NET-1 (RFC 5737): routable nowhere, so a request that did
        // leave would hang rather than succeed; none may.
        let config = keyed_provider_config(
            "http://192.0.2.10:9/v1".into(),
            "SWAGE_PLAINTEXT_REFUSE_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Refuse,
        );

        for _ in 0..2 {
            let provider = create_provider_with_retry(
                &config,
                &crate::provider_keys::ProviderKeys::new(&secret_manager),
                &(std::sync::Arc::clone(&storage)
                    as std::sync::Arc<dyn swage_storage::store::Storage>),
                &ProviderWatch::default(),
                None,
                None,
                no_retry(),
            )
            .await;
            let error = provider
                .complete(selected_model_request("lan-wire"))
                .await
                .expect_err("the refuse policy sends nothing");
            assert!(
                matches!(&error, swage_core::ProviderError::InvalidConfig { message }
                    if message.contains("plaintext") && message.contains("'lan'")),
                "{error}"
            );
        }

        let events = plaintext_exposure_events(&storage).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].entity_id, "lan");
        assert_eq!(events[0].metadata["decision"], "refused");
        assert_eq!(events[0].metadata["host"], "192.0.2.10");
        assert!(!events[0].summary.contains("provider-key"));
    }

    /// Under the warn policy the request is sent, after one warning in the
    /// record for the provider; a rebuild finds the warning and adds none.
    /// Under the allow policy nothing is recorded. Both need an address of
    /// this machine that is not loopback to send to.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_credential_to_a_remote_plaintext_endpoint_warns_once_or_sends_silently() {
        let Some(address) = non_loopback_local_address() else {
            eprintln!("no non-loopback interface: transmission under warn and allow not exercised");
            return;
        };
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let base_url = spawn_openai_compatible_server_on(
            address,
            Arc::clone(&calls),
            StatusCode::OK,
            "remote reply",
        )
        .await;

        let warn = keyed_provider_config(
            base_url.clone(),
            "SWAGE_PLAINTEXT_WARN_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Warn,
        );
        for _ in 0..2 {
            let provider = create_provider_with_retry(
                &warn,
                &crate::provider_keys::ProviderKeys::new(&secret_manager),
                &(std::sync::Arc::clone(&storage)
                    as std::sync::Arc<dyn swage_storage::store::Storage>),
                &ProviderWatch::default(),
                None,
                None,
                no_retry(),
            )
            .await;
            let response = provider
                .complete(selected_model_request("lan-wire"))
                .await
                .expect("the warn policy sends");
            assert_eq!(response.content, "remote reply");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let events = plaintext_exposure_events(&storage).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].metadata["decision"], "warned");
        let origin = events[0].metadata["origin"]
            .as_str()
            .expect("origin recorded");
        assert!(
            base_url.starts_with(origin),
            "{origin} is {base_url}'s origin"
        );

        let allow_storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let allow = keyed_provider_config(
            base_url,
            "SWAGE_PLAINTEXT_ALLOW_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Allow,
        );
        let provider = create_provider_with_retry(
            &allow,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&allow_storage)
                as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        provider
            .complete(selected_model_request("lan-wire"))
            .await
            .expect("the allow policy sends");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(plaintext_exposure_events(&allow_storage).await.is_empty());
    }

    /// The voice provider shares the default provider's credential and route,
    /// so it is judged by the same policy.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_voice_provider_follows_the_default_providers_plaintext_policy() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let config = keyed_provider_config(
            "http://192.0.2.12:9/v1".into(),
            "SWAGE_PLAINTEXT_VOICE_TEST_KEY",
            swage_config::PlaintextCredentialPolicy::Refuse,
        );

        let voice = create_voice_provider(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            storage.as_ref(),
            None,
        )
        .await;
        let error = voice
            .synthesise(swage_provider::SpeechRequest {
                text: "hello".into(),
                voice: None,
                format: None,
            })
            .await
            .expect_err("voice under the refuse policy sends nothing");
        assert!(error.to_string().contains("plaintext"), "{error}");
        assert_eq!(plaintext_exposure_events(&storage).await.len(), 1);
    }

    async fn unreachable_base_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
        let addr = listener.local_addr().expect("probe address");
        drop(listener);
        format!("http://{addr}/v1")
    }

    fn selected_model_request(model: &str) -> swage_core::CompletionRequest {
        swage_core::CompletionRequest {
            effort: None,
            messages: vec![swage_core::ChatMessage::new(swage_core::Role::User, "hi")],
            model: Some(model.to_string()),
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    fn no_retry() -> swage_provider::retry::RetryConfig {
        swage_provider::retry::RetryConfig {
            max_retries: 0,
            initial_backoff: std::time::Duration::ZERO,
            max_backoff: std::time::Duration::ZERO,
        }
    }

    /// Two entries may serve one upstream model on one provider, one taking
    /// supplied reasoning and one not. Whichever is the runtime's, a
    /// completion under the other is sent, and recorded, by its own setting:
    /// reasoning sent where it accepts it, and left out with a record naming
    /// it where it does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_entry_sharing_an_upstream_model_keeps_its_supplied_reasoning_setting() {
        let (url, bodies) =
            crate::test_support::spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
        let entry = |accepts| ModelEndpointConfig {
            capabilities: swage_config::ModelCapabilitiesConfig {
                accepts_supplied_reasoning: Some(accepts),
                ..Default::default()
            },
            ..model("house", "shared-model")
        };
        let config = |selected: &str| swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "house".to_string(),
                entries: [("house".to_string(), endpoint(Protocol::OpenAi, url.clone()))]
                    .into_iter()
                    .collect(),
            },
            models: ModelCatalogConfig {
                default: selected.to_string(),
                entries: [
                    ("accepting".to_string(), entry(true)),
                    ("refusing".to_string(), entry(false)),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let request = swage_core::CompletionRequest {
            messages: vec![
                swage_core::ChatMessage::new(swage_core::Role::User, "hi"),
                swage_core::ChatMessage::new(swage_core::Role::Assistant, "Hello.")
                    .with_supplied_reasoning(Some("Greet briefly.".into())),
                swage_core::ChatMessage::new(swage_core::Role::User, "Go on."),
            ],
            ..selected_model_request("shared-model")
        };
        for runtime_entry in ["accepting", "refusing"] {
            for selected in ["accepting", "refusing"] {
                let case = format!("runtime {runtime_entry}, selected {selected}");
                let storage =
                    Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
                let runtime_config = config(runtime_entry);
                let runtime = create_provider_with_retry(
                    &runtime_config,
                    &crate::provider_keys::ProviderKeys::new(&crate::secret::SecretManager::new(
                        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
                    )),
                    &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
                    &ProviderWatch::default(),
                    None,
                    None,
                    no_retry(),
                )
                .await;
                let state = crate::state::AppState::for_test(
                    Arc::clone(&storage) as Arc<dyn Storage>,
                    Arc::clone(&storage) as Arc<dyn TopicStore>,
                    runtime,
                    runtime_config,
                    crate::tool::ToolDispatcher::allow_all(vec![]),
                    None,
                );
                bodies.lock().unwrap().clear();

                let _ = selected_model_provider(&state, &config(selected))
                    .await
                    .complete(request.clone())
                    .await;

                let sent = bodies.lock().unwrap().first().cloned().expect(&case);
                assert_eq!(
                    sent["messages"][1]
                        .get("reasoning_content")
                        .and_then(Value::as_str),
                    (selected == "accepting").then_some("Greet briefly."),
                    "{case}: {sent}"
                );
                let expected: Vec<Value> = if selected == "refusing" {
                    vec![json!("refusing")]
                } else {
                    vec![]
                };
                // The completion is recorded on a task of its own, and the
                // record of reasoning left out right behind it on the same
                // task: wait for the completion and for each record expected
                // beside it, then give an unexpected one a moment to land.
                let left_out = |events: &[swage_storage::AuditEvent]| {
                    events
                        .iter()
                        .filter(|event| event.event_kind == "supplied_reasoning_left_out")
                        .map(|event| event.metadata["model"].clone())
                        .collect::<Vec<_>>()
                };
                let events = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    loop {
                        let events = storage.list_audit_events().await.unwrap();
                        if events.iter().any(|event| event.event_kind == "completion")
                            && left_out(&events).len() >= expected.len()
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    storage.list_audit_events().await.unwrap()
                })
                .await
                .expect(&case);
                assert_eq!(left_out(&events), expected, "{case}");
            }
        }
    }

    /// Two entries serve one upstream model on two providers — a
    /// subscription beside a key — and a completion asking for either entry
    /// is served, and billed, by the provider that entry names.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_entry_sharing_an_upstream_model_is_served_by_its_own_provider() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let subscription_calls = Arc::new(AtomicUsize::new(0));
        let key_calls = Arc::new(AtomicUsize::new(0));
        let subscription_url = spawn_openai_compatible_server(
            Arc::clone(&subscription_calls),
            StatusCode::OK,
            "subscription reply",
        )
        .await;
        let key_url =
            spawn_openai_compatible_server(Arc::clone(&key_calls), StatusCode::OK, "key reply")
                .await;
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "subscription".to_string(),
                entries: [
                    (
                        "subscription".to_string(),
                        endpoint(Protocol::OpenAi, subscription_url),
                    ),
                    ("key".to_string(), endpoint(Protocol::OpenAi, key_url)),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "via-subscription".to_string(),
                entries: [
                    (
                        "via-subscription".to_string(),
                        model("subscription", "shared-model"),
                    ),
                    ("via-key".to_string(), model("key", "shared-model")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let runtime = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let state = crate::state::AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            runtime,
            config.clone(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );

        let reply = catalogue_entry_provider(&state, &config, "via-key")
            .await
            .complete(selected_model_request("shared-model"))
            .await
            .expect("the key's entry answers");
        assert_eq!(reply.content, "key reply");
        assert_eq!(key_calls.load(Ordering::SeqCst), 1);
        assert_eq!(subscription_calls.load(Ordering::SeqCst), 0);

        let reply = catalogue_entry_provider(&state, &config, "via-subscription")
            .await
            .complete(selected_model_request("shared-model"))
            .await
            .expect("the subscription's entry answers");
        assert_eq!(reply.content, "subscription reply");
        assert_eq!(subscription_calls.load(Ordering::SeqCst), 1);
        assert_eq!(key_calls.load(Ordering::SeqCst), 1);
    }

    /// A provider whose address an agent set is sent nothing where that
    /// address leads to a private peer, for a model turn, a pinned or a
    /// judge's completion, or speech,
    /// while the person's provider on this machine answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agents_provider_address_reaches_no_private_peer() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let agent_calls = Arc::new(AtomicUsize::new(0));
        let own_calls = Arc::new(AtomicUsize::new(0));
        let agent_url =
            spawn_openai_compatible_server(Arc::clone(&agent_calls), StatusCode::OK, "agent reply")
                .await;
        let own_url =
            spawn_openai_compatible_server(Arc::clone(&own_calls), StatusCode::OK, "own reply")
                .await;
        let mut config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "agent".to_string(),
                entries: [
                    (
                        "agent".to_string(),
                        endpoint(Protocol::OpenAi, agent_url.clone()),
                    ),
                    ("own".to_string(), endpoint(Protocol::OpenAi, own_url)),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "via-agent".to_string(),
                entries: [
                    ("via-agent".to_string(), model("agent", "served-model")),
                    ("via-own".to_string(), model("own", "served-model")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        config.runtime.voice.provider = Some("agent".into());
        config.runtime.voice.speech_model = Some("served-model".into());
        config
            .agent_set_endpoints
            .agent_set(swage_config::provider_address_setting("agent"), agent_url);
        let keys = crate::provider_keys::ProviderKeys::new(&secret_manager);
        let runtime = create_provider_with_retry(
            &config,
            &keys,
            &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let state = crate::state::AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            runtime,
            config.clone(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );

        let refused = catalogue_entry_provider(&state, &config, "via-agent")
            .await
            .complete(selected_model_request("served-model"))
            .await
            .expect_err("an agent's address leads to this machine");
        assert!(refused.to_string().contains("set by an agent"), "{refused}");
        // A completion pinned to the agent's entry, as a plugin asks for one
        // by name, and one for an entry other than the default, as the
        // request judge's is, are refused the same.
        let route = swage_config::resolve_provider_route(
            &config.models,
            &config.providers,
            Some("via-agent"),
        )
        .unwrap();
        let pinned = pinned_completion_provider(&state, &config, route)
            .await
            .expect("the pinned provider is built")
            .complete(selected_model_request("served-model"))
            .await
            .expect_err("a pinned completion at an agent's address on this machine");
        assert!(pinned.to_string().contains("set by an agent"), "{pinned}");
        let mut judged = config.clone();
        judged.models.default = "via-own".into();
        let judge = catalogue_entry_provider(&state, &judged, "via-agent")
            .await
            .complete(selected_model_request("served-model"))
            .await
            .expect_err("a judge's completion at an agent's address on this machine");
        assert!(judge.to_string().contains("set by an agent"), "{judge}");
        let speech = create_voice_provider(&config, &keys, storage.as_ref(), None)
            .await
            .synthesise(swage_provider::SpeechRequest {
                text: "hello".into(),
                voice: None,
                format: None,
            })
            .await
            .expect_err("speech at an agent's address leads to this machine");
        assert!(speech.to_string().contains("set by an agent"), "{speech}");
        assert_eq!(agent_calls.load(Ordering::SeqCst), 0);

        let reply = catalogue_entry_provider(&state, &config, "via-own")
            .await
            .complete(selected_model_request("served-model"))
            .await
            .expect("the person's own provider answers");
        assert_eq!(reply.content, "own reply");
    }

    /// A completion asking for a Codex entry, such as a gate's or a
    /// judge's, is refused: no other provider is sent it under Codex's id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_codex_entry_asked_for_a_completion_reaches_no_other_provider() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let url =
            spawn_openai_compatible_server(Arc::clone(&calls), StatusCode::OK, "local reply").await;
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "local".to_string(),
                entries: [
                    ("local".to_string(), endpoint(Protocol::OpenAi, url)),
                    (
                        "codex".to_string(),
                        endpoint(Protocol::Codex, "http://127.0.0.1:9".into()),
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "local:m".to_string(),
                entries: [
                    ("local:m".to_string(), model("local", "m")),
                    ("codex:gpt".to_string(), model("codex", "gpt")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let runtime = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let state = crate::state::AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            runtime,
            config.clone(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );

        let error = catalogue_entry_provider(&state, &config, "codex:gpt")
            .await
            .complete(selected_model_request("gpt"))
            .await
            .expect_err("a Codex entry serves no completion");
        assert!(
            error
                .to_string()
                .contains(INSTALLED_PROGRAM_COMPLETION_REFUSAL),
            "{error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // The refusal is recorded like any other completion.
        let recorded = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let events = storage.list_audit_events().await.unwrap();
                if let Some(event) = events
                    .into_iter()
                    .find(|event| event.event_kind == "completion")
                {
                    break event;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the refused completion is recorded");
        assert!(
            recorded.metadata.to_string().contains("gpt"),
            "{}",
            recorded.metadata
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn selected_model_turn_fails_at_its_unreachable_provider_without_other_providers() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let anthropic_calls = Arc::new(AtomicUsize::new(0));
        let fixture_calls = Arc::new(AtomicUsize::new(0));
        let anthropic_base_url = spawn_openai_compatible_server(
            Arc::clone(&anthropic_calls),
            StatusCode::OK,
            "anthropic-route reply",
        )
        .await;
        let fixture_base_url = spawn_openai_compatible_server(
            Arc::clone(&fixture_calls),
            StatusCode::OK,
            "fixture reply",
        )
        .await;
        let unreachable = unreachable_base_url().await;
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "proxy-openai".to_string(),
                entries: [
                    (
                        "proxy-openai".to_string(),
                        endpoint(Protocol::OpenAi, unreachable.clone()),
                    ),
                    (
                        "proxy-anthropic".to_string(),
                        endpoint(Protocol::OpenAi, anthropic_base_url),
                    ),
                    (
                        "fixture".to_string(),
                        endpoint(Protocol::OpenAi, fixture_base_url),
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "luna".to_string(),
                entries: [
                    ("luna".to_string(), model("proxy-openai", "gpt-6-luna")),
                    (
                        "sonnet".to_string(),
                        model("proxy-anthropic", "claude-sonnet-5-5"),
                    ),
                    (
                        "fake-echo".to_string(),
                        model("fixture", "fake-fixture-model"),
                    ),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;

        let completion = provider
            .complete(selected_model_request("gpt-6-luna"))
            .await;
        let error = completion.expect_err("an unreachable selected provider must fail the turn");
        let port = unreachable
            .rsplit(':')
            .next()
            .expect("port")
            .trim_end_matches("/v1");
        assert!(
            error.to_string().contains(port),
            "error should name the unreachable endpoint: {error}"
        );

        let chunks: Vec<_> = provider
            .stream(selected_model_request("gpt-6-luna"))
            .collect()
            .await;
        assert!(
            chunks
                .iter()
                .all(|chunk| !matches!(chunk, swage_core::StreamChunk::Delta { .. })),
            "no reply may arrive from another provider: {chunks:?}"
        );
        assert!(
            chunks.iter().any(|chunk| matches!(
                chunk,
                swage_core::StreamChunk::ProviderFailure(swage_core::ProviderError::NotConnected(
                    _
                ))
            )),
            "the streamed turn must end in an error: {chunks:?}"
        );

        assert_eq!(anthropic_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fixture_calls.load(Ordering::SeqCst), 0);

        let fixture_reply = provider
            .complete(selected_model_request("fake-fixture-model"))
            .await
            .expect("a model bound to the fixture reaches the fixture");
        assert_eq!(fixture_reply.content, "fixture reply");
        assert_eq!(fixture_calls.load(Ordering::SeqCst), 1);
        assert_eq!(anthropic_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn openai_responses_provider_turn_records_responses_protocol_after_a_failure() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let chat_base_url = spawn_openai_compatible_server(
            Arc::clone(&chat_calls),
            StatusCode::OK,
            "chat completions reply",
        )
        .await;
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "proxy-responses".to_string(),
                entries: [
                    (
                        "proxy-responses".to_string(),
                        endpoint(Protocol::OpenAiResponses, unreachable_base_url().await),
                    ),
                    (
                        "proxy-openai".to_string(),
                        endpoint(Protocol::OpenAi, chat_base_url),
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "sol".to_string(),
                entries: [
                    ("sol".to_string(), model("proxy-responses", "gpt-6.1-sol")),
                    ("luna".to_string(), model("proxy-openai", "gpt-6-luna")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let request = selected_model_request("gpt-6.1-sol");
        let _failed = provider.complete(request.clone()).await;

        let snapshot = provider.provider_request_snapshot(&request, true);
        assert_eq!(snapshot["protocol"], "responses", "snapshot: {snapshot}");
        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
    }

    /// Each model's provider is built with the model's reasoning setting,
    /// its own or else its listing's: on OpenAI Responses an explicit reach
    /// asks for the reasoning it sends back even of a model the gateway does
    /// not know to reason, and `off` stops the ask even for one it does.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_models_provider_asks_for_reasoning_as_the_model_is_set() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let set = |model_id: &str, replay| ModelEndpointConfig {
            capabilities: swage_config::ModelCapabilitiesConfig {
                reasoning_replay: Some(replay),
                ..Default::default()
            },
            ..model("house", model_id)
        };
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "house".to_string(),
                entries: [(
                    "house".to_string(),
                    endpoint(Protocol::OpenAiResponses, unreachable_base_url().await),
                )]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "unknown".to_string(),
                entries: [
                    (
                        "unknown".to_string(),
                        set("house-model", swage_config::ReasoningReplay::EveryRequest),
                    ),
                    (
                        "known".to_string(),
                        set("gpt-6.2-sol", swage_config::ReasoningReplay::Off),
                    ),
                    (
                        "listed".to_string(),
                        ModelEndpointConfig {
                            listed: swage_config::ListedCapabilities {
                                reasoning_replay: Some(swage_config::ReasoningReplay::ToolRounds),
                                ..Default::default()
                            },
                            ..model("house", "listed-model")
                        },
                    ),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        let provider = create_provider_with_retry(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
            &ProviderWatch::default(),
            None,
            None,
            no_retry(),
        )
        .await;
        let include = |model: &str| {
            provider.provider_request_snapshot(&selected_model_request(model), true)["body"]
                ["include"]
                .clone()
        };

        assert_eq!(
            include("house-model"),
            serde_json::json!(["reasoning.encrypted_content"])
        );
        assert!(
            include("gpt-6.2-sol").as_array().is_none_or(Vec::is_empty),
            "{}",
            include("gpt-6.2-sol")
        );
        assert_eq!(
            include("listed-model"),
            serde_json::json!(["reasoning.encrypted_content"])
        );
    }

    #[test]
    fn a_scoped_credential_override_does_not_reuse_the_runtime_provider() {
        let endpoint_with = |secret: Option<&str>, env: Option<&str>| ProviderEndpointConfig {
            display_name: None,
            api_key_secret_ref: secret.map(str::to_owned),
            api_key_env: env.map(str::to_owned),
            ..endpoint(Protocol::OpenAi, "https://proxy.example/v1".to_owned())
        };
        let config_with = |provider: ProviderEndpointConfig| swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "proxy".to_string(),
                entries: [("proxy".to_string(), provider)].into_iter().collect(),
            },
            models: ModelCatalogConfig {
                default: "luna".to_string(),
                entries: [("luna".to_string(), model("proxy", "gpt-6-luna"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let runtime = config_with(endpoint_with(Some("operator-key"), None));

        assert!(runtime_serves_selected_route(&runtime, &runtime.clone()));
        for scoped in [
            endpoint_with(Some("topic-key"), None),
            endpoint_with(None, Some("TOPIC_API_KEY")),
        ] {
            assert!(
                !runtime_serves_selected_route(&runtime, &config_with(scoped)),
                "a changed credential must build the turn's own provider"
            );
        }
        let mut default_url = endpoint_with(Some("operator-key"), None);
        default_url.base_url = None;
        let mut explicit_default = default_url.clone();
        explicit_default.base_url = Some("https://api.openai.com/v1".to_owned());
        assert!(runtime_serves_selected_route(
            &config_with(default_url),
            &config_with(explicit_default)
        ));
    }

    /// Two catalogue entries may serve one upstream model on one provider
    /// with different reasoning settings. The runtime provider routes the
    /// model to the first, so a turn on the other builds its own provider
    /// rather than take the first entry's setting.
    #[test]
    fn an_entry_set_apart_from_the_runtime_route_does_not_reuse_it() {
        let entry = |replay| ModelEndpointConfig {
            capabilities: swage_config::ModelCapabilitiesConfig {
                reasoning_replay: replay,
                ..Default::default()
            },
            ..model("proxy", "gpt-6-luna")
        };
        let config = |selected: &str| swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "proxy".to_string(),
                entries: [(
                    "proxy".to_string(),
                    endpoint(Protocol::OpenAi, "https://proxy.example/v1".to_owned()),
                )]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: selected.to_string(),
                entries: [
                    (
                        "luna".to_string(),
                        entry(Some(swage_config::ReasoningReplay::Off)),
                    ),
                    (
                        "luna-replayed".to_string(),
                        entry(Some(swage_config::ReasoningReplay::EveryRequest)),
                    ),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let runtime = config("luna");

        assert!(runtime_serves_selected_route(&runtime, &config("luna")));
        let mut scoped = config("luna");
        scoped
            .models
            .entries
            .get_mut("luna")
            .unwrap()
            .capabilities
            .instruction_layout = swage_config::InstructionLayout::InUserMessage;
        assert!(!runtime_serves_selected_route(&runtime, &scoped));
        assert!(!runtime_serves_selected_route(
            &runtime,
            &config("luna-replayed")
        ));
    }

    /// An entry that does not take supplied reasoning names itself in the
    /// record of it left out, so it shares no provider with an entry that
    /// takes it, nor with another entry that refuses it.
    #[test]
    fn an_entry_set_apart_by_supplied_reasoning_does_not_reuse_the_runtime_route() {
        let entry = |accepts| ModelEndpointConfig {
            capabilities: swage_config::ModelCapabilitiesConfig {
                accepts_supplied_reasoning: accepts,
                ..Default::default()
            },
            ..model("proxy", "gpt-6-luna")
        };
        let config = |selected: &str| swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "proxy".to_string(),
                entries: [(
                    "proxy".to_string(),
                    endpoint(Protocol::OpenAi, "https://proxy.example/v1".to_owned()),
                )]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: selected.to_string(),
                entries: [
                    ("accepting".to_string(), entry(None)),
                    ("refusing".to_string(), entry(Some(false))),
                    ("also-refusing".to_string(), entry(Some(false))),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        for (runtime, selected, shared) in [
            ("accepting", "accepting", true),
            ("refusing", "refusing", true),
            ("accepting", "refusing", false),
            ("refusing", "accepting", false),
            ("refusing", "also-refusing", false),
        ] {
            assert_eq!(
                runtime_serves_selected_route(&config(runtime), &config(selected)),
                shared,
                "runtime {runtime}, selected {selected}"
            );
        }
    }

    async fn spawn_openai_compatible_server(
        calls: Arc<AtomicUsize>,
        status: StatusCode,
        content: &'static str,
    ) -> String {
        spawn_openai_compatible_server_on(
            std::net::Ipv4Addr::LOCALHOST.into(),
            calls,
            status,
            content,
        )
        .await
    }

    /// The same mock provider bound on `bind`, addressed by that address.
    async fn spawn_openai_compatible_server_on(
        bind: std::net::IpAddr,
        calls: Arc<AtomicUsize>,
        status: StatusCode,
        content: &'static str,
    ) -> String {
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if status.is_success() {
                        (
                            status,
                            Json(json!({
                                "id": "chatcmpl-test",
                                "object": "chat.completion",
                                "created": 0,
                                "model": "mock-model",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": content,
                                    },
                                    "finish_reason": "stop",
                                }],
                                "usage": {
                                    "prompt_tokens": 1,
                                    "completion_tokens": 2,
                                    "total_tokens": 3,
                                },
                            })),
                        )
                            .into_response()
                    } else {
                        (status, content).into_response()
                    }
                }
            }),
        );
        let listener = TcpListener::bind((bind, 0))
            .await
            .expect("bind mock provider");
        let addr = listener.local_addr().expect("mock provider addr");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve mock provider");
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn build_tool_dispatcher_registers_delegate_tool() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );

        assert!(
            dispatcher
                .registry()
                .get(swage_tool::delegate::DELEGATE_TOOL_NAME)
                .is_some(),
            "delegate tool should be registered with the built-in dispatcher",
        );
    }

    /// Every tool the orientation's preferences and its missing-workspace
    /// guidance name is a tool of this gateway — registered by the built-in
    /// dispatcher, or a built-in name a host registers when its runtime is
    /// present — so a renamed tool fails here rather than silently losing its
    /// sentence.
    #[tokio::test]
    async fn orientation_guidance_names_only_the_gateways_tools() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );
        let registry = dispatcher.registry();

        for tool in swage_context::orientation::tools_named_in_preferences()
            .chain([swage_context::orientation::WORKSPACE_RELINK_TOOL])
        {
            assert!(
                registry.get(tool).is_some() || registry.is_protected(tool),
                "the orientation names `{tool}`, which is no tool of this gateway",
            );
        }
    }

    /// What a tool declares to be about other tools is in its description, and
    /// the tools it is about are this gateway's, so a sentence reworded or a
    /// tool renamed fails here rather than being sent to a session it is no
    /// use to.
    #[tokio::test]
    async fn what_a_description_says_of_other_tools_is_found_in_it() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );
        let registry = dispatcher.registry();

        let mut declared = 0;
        for name in registry.list() {
            let tool = registry.get(name).unwrap();
            for stretch in tool.about_other_tools() {
                declared += 1;
                assert!(
                    tool.description().contains(stretch.text),
                    "`{name}` does not say {:?}",
                    stretch.text
                );
                for other in stretch.tools {
                    assert!(
                        registry.get(other).is_some() || registry.is_protected(other),
                        "`{name}` names `{other}`, which is no tool of this gateway"
                    );
                }
            }
        }
        assert!(declared > 0);
    }

    /// The registered-secrets section names, from the tools' own
    /// declarations, each gateway tool whose parameters resolve a
    /// `secret://` reference — so the text never names a tool or parameter
    /// the executor does not resolve, nor omits one it does.
    #[tokio::test]
    async fn orientation_names_the_tools_that_resolve_secret_references() {
        use swage_context::element::ContextElement;
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );
        let registry = dispatcher.registry();
        let offered = registry.offered(|_, _| true, |_| true);
        assert!(
            !offered.secret_reference_parameters.is_empty(),
            "the gateway ships at least one tool that resolves a secret reference"
        );
        for (tool, parameters) in &offered.secret_reference_parameters {
            let declared = registry
                .get(tool)
                .expect("a declared resolver is a registered tool");
            assert_eq!(
                parameters,
                &declared
                    .device_secret_keys()
                    .iter()
                    .map(|key| (*key).to_owned())
                    .collect::<Vec<_>>()
            );
            for parameter in parameters {
                assert!(
                    declared.parameters()["properties"].get(parameter).is_some(),
                    "`{tool}` resolves `{parameter}`, which its schema does not offer"
                );
            }
        }

        let text = swage_context::orientation::OrientationElement::new(
            swage_context::orientation::SessionEnvironment {
                workspaces: vec![],
                missing_workspaces: vec![],
                topic_name: String::new(),
                topic_description: String::new(),
                tool_root: swage_context::orientation::ToolRoot::ManagedScratch(
                    "/scratch/session".into(),
                ),
                started_at: chrono::Utc::now(),
                channel: None,
                sandboxed_ssh: None,
            },
            vec![],
            offered.names.clone(),
            offered.secret_reference_parameters.clone(),
        )
        .content()[0]
            .text_content();
        for (tool, parameters) in &offered.secret_reference_parameters {
            let parameters = parameters
                .iter()
                .map(|parameter| format!("`{parameter}`"))
                .collect::<Vec<_>>()
                .join(" and ");
            assert!(
                text.contains(&format!("`{tool}` resolves one in {parameters}")),
                "{text}"
            );
        }
        assert!(
            text.contains("Every other tool, `shell` included,"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn build_tool_dispatcher_registers_workflow_scripts() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );

        assert!(dispatcher.registry().get("workflow_scripts").is_some());
    }

    #[tokio::test]
    async fn build_tool_dispatcher_omits_disabled_python_with_missing_runtime() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.python_execute.enabled = false;
        config.runtime.tools.python_execute.runtime_path =
            Some("/definitely/missing/python".to_string());

        let dispatcher =
            build_tool_dispatcher(&config, storage as Arc<dyn swage_storage::store::Storage>);

        assert!(dispatcher.registry().get("python_execute").is_none());
    }

    /// Where Python cannot run, a call of `python_execute` is refused with
    /// the reason. No session is offered it there.
    #[tokio::test]
    async fn python_that_cannot_run_refuses_with_the_reason() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.python_execute.runtime_path =
            Some("/definitely/missing/python".to_string());

        let dispatcher =
            build_tool_dispatcher(&config, storage as Arc<dyn swage_storage::store::Storage>);

        let tool = dispatcher
            .registry()
            .get("python_execute")
            .expect("python_execute is registered where Python cannot run");
        let ctx = swage_tool::context::MockToolContext::new("gateway", "session");
        let error = tool
            .execute(serde_json::json!({"code": "print(1)"}), &ctx)
            .await
            .expect_err("a Python that cannot run refuses the call");
        let message = error.to_string();
        assert!(
            message.contains("Python cannot run on this host"),
            "{message}"
        );
        assert!(message.contains("/definitely/missing/python"), "{message}");
    }

    #[tokio::test]
    async fn build_tool_dispatcher_registers_citation_tool() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );

        assert!(
            dispatcher.registry().get("knowledge_cite").is_some(),
            "citation tool should be registered with the built-in dispatcher",
        );
    }

    #[tokio::test]
    async fn build_tool_dispatcher_registers_orientation_tool() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
        );

        assert!(
            dispatcher.offers_key("knowledge_orient"),
            "orientation should be available with the built-in dispatcher",
        );
        assert!(
            dispatcher
                .registry()
                .get("knowledge_curate_orientation")
                .is_some(),
            "orientation curation tool should be registered with the built-in dispatcher",
        );
    }

    #[tokio::test]
    async fn a_plugin_tool_cannot_take_a_built_in_tools_name() {
        // `shell` is registered here, and this dispatcher is built with no
        // browser, so `browser_act` is a reserved name with nothing
        // registered under it: a plugin's tool takes neither.
        struct PluginTool(&'static str);
        #[async_trait::async_trait]
        impl crate::tool::Tool for PluginTool {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "A plugin's tool"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            async fn execute(
                &self,
                _: serde_json::Value,
                _: &dyn swage_tool::context::ToolContext,
            ) -> Result<serde_json::Value, swage_core::ToolError> {
                Ok(serde_json::Value::Null)
            }
        }
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let dispatcher = build_tool_dispatcher_with_browser(
            &swage_config::ResolvedConfig::default(),
            storage as Arc<dyn swage_storage::store::Storage>,
            false,
        );

        let mut registry = dispatcher
            .registry()
            .for_agent("gateway", swage_tool::tool::Audience::Person);
        for name in ["shell", "browser_act"] {
            assert!(registry.register(Arc::new(PluginTool(name))).is_err());
        }
        let shell = registry.get("shell").expect("built-in shell");
        assert_ne!(shell.description(), "A plugin's tool");
        assert!(registry.get("browser_act").is_none());
    }

    #[tokio::test]
    async fn create_provider_fails_closed_when_default_model_provider_is_missing() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        let mut config = swage_config::ResolvedConfig::default();
        // Wire up a default model that points at a provider id absent from
        // the catalogue — exactly the misconfiguration this test exercises.
        config.models.default = "default".to_string();
        config.models.entries.insert(
            "default".to_string(),
            swage_config::ModelEndpointConfig {
                provider_id: "missing-provider".to_string(),
                model_id: "any-model".to_string(),
                aliases: Vec::new(),
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: swage_config::ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: Default::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );

        let provider = create_provider(
            &config,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
            &(std::sync::Arc::clone(&storage) as std::sync::Arc<dyn swage_storage::store::Storage>),
        )
        .await;
        let result = provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await;

        assert_eq!(provider.model_id(), "unavailable");
        assert!(matches!(
            result,
            Err(swage_core::ProviderError::InvalidConfig { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_config_resolves_api_key_from_governed_secret_reference() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        unsafe {
            std::env::set_var("SWAGE_PROVIDER_SECRET_REF_TEST", "resolved-provider-key");
        }

        let secret = secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Anthropic provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_PROVIDER_SECRET_REF_TEST".into()),
                details: Default::default(),
            })
            .await
            .expect("secret should be created");

        let provider = swage_config::ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol: swage_config::Protocol::Anthropic,
            api_key_secret_ref: Some(secret.reference),
            api_key_env: Some("SHOULD_NOT_BE_READ".into()),
            base_url: Some("https://provider.invalid".into()),
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
            api: None,
        };
        let model = swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude-test".into(),
            aliases: Vec::new(),
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: swage_config::ModelCapabilitiesConfig::default(),
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        };

        let config = resolve_provider_config(
            &provider,
            &model,
            &crate::provider_keys::ProviderKeys::new(&secret_manager),
        )
        .await
        .expect("provider config should resolve from governed secret");

        assert_eq!(config.api_key.as_deref(), Some("resolved-provider-key"));
        assert_eq!(config.model, "claude-test");
        assert_eq!(config.base_url, "https://provider.invalid");

        let audit_events = storage.list_audit_events().await.expect("audit events");
        assert!(
            audit_events
                .iter()
                .any(|event| event.event_kind == "accessed"),
            "secret access should be audited"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_key_failure_never_echoes_a_key_in_place_of_a_reference() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let manager = crate::secret::SecretManager::new(storage);
        let endpoint = swage_config::ProviderEndpointConfig {
            api_key_secret_ref: Some("private-value".to_owned()),
            ..Default::default()
        };
        let Err(swage_core::ProviderError::KeyUnavailable { message, .. }) =
            super::read_provider_api_key(&endpoint, &manager).await
        else {
            panic!("a malformed key reference must stop the call locally");
        };
        assert!(message.contains("reference is invalid"));
        assert!(!message.contains("private-value"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_key_failure_names_a_wrong_kind_without_printing_its_value() {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let manager = crate::secret::SecretManager::new(storage);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "private-token-material").unwrap();
        let secret = manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Channel".into(),
                material_kind: "channel_token".into(),
                owner_kind: "service".into(),
                backend_kind: "file".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(file.path().to_string_lossy().into_owned()),
                details: Default::default(),
            })
            .await
            .unwrap();
        let endpoint = swage_config::ProviderEndpointConfig {
            api_key_secret_ref: Some(secret.reference.clone()),
            ..Default::default()
        };
        let error = crate::provider_keys::ProviderKeys::new(&manager)
            .key(&endpoint)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            swage_core::ProviderError::KeyUnavailable { .. }
        ));
        let words = error.to_string();
        assert!(
            words.contains(&secret.reference) && words.contains("not a provider key"),
            "{words}"
        );
        assert!(!words.contains("private-token-material"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_credential_is_read_once_however_many_models_it_serves() {
        let storage =
            Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        );
        unsafe {
            std::env::set_var("SWAGE_PROVIDER_KEY_READ_ONCE_TEST", "listed-provider-key");
        }
        let secret = secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Hosted provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_PROVIDER_KEY_READ_ONCE_TEST".into()),
                details: Default::default(),
            })
            .await
            .expect("secret should be created");
        let hosted = ProviderEndpointConfig {
            api_key_secret_ref: Some(secret.reference),
            ..endpoint(Protocol::OpenAi, "https://hosted.invalid".into())
        };
        let config = swage_config::ResolvedConfig {
            providers: ProviderCatalogConfig {
                default: "hosted".to_string(),
                entries: [
                    ("hosted".to_string(), hosted),
                    (
                        "local".to_string(),
                        endpoint(Protocol::OpenAi, "http://127.0.0.1:9".into()),
                    ),
                ]
                .into_iter()
                .collect(),
            },
            models: ModelCatalogConfig {
                default: "hosted-a".to_string(),
                entries: (0..50)
                    .map(|n| (format!("hosted-{n}"), model("hosted", &format!("wire-{n}"))))
                    .chain([
                        ("hosted-a".to_string(), model("hosted", "wire-a")),
                        ("local-a".to_string(), model("local", "local-wire")),
                    ])
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        // As the gateway starts: the adapters and the voice provider share
        // the start's keys.
        let keys = crate::provider_keys::ProviderKeys::new(&secret_manager);
        let provider = create_provider(
            &config,
            &keys,
            &(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>),
        )
        .await;
        let _voice = create_voice_provider(&config, &keys, storage.as_ref(), None).await;

        assert_eq!(provider.model_id(), "wire-a");
        let accesses = storage
            .list_audit_events()
            .await
            .expect("audit events")
            .into_iter()
            .filter(|event| event.event_kind == "accessed")
            .count();
        assert_eq!(accesses, 1, "one read of the hosted provider's key");
    }
}
