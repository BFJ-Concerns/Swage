//! The brokered process's lifecycle and door, against the fixture process
//! (`src/bin/swage-plugin-fixture.rs`).
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_plugin::{
    HostCallFailure, HostGrant, InvocationContext, PlainLauncher, PluginError, PluginHost,
    ProcessLauncher, ProcessObserver, ProcessPlugin, ProcessSpec, SilentObserver,
};
use swage_protocol::plugin::PluginProcessStopReason;
use swage_sandbox::egress::EGRESS_SOCKET_ENV;
use swage_sandbox::{
    EgressConnection, EgressPolicy, EgressRecorder, EgressRequest, EgressSetup, EgressVerdict,
    TurnEgress,
};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_swage-plugin-fixture"))
}

fn spec(grants: Vec<HostGrant>, args: Vec<String>, idle: Duration) -> ProcessSpec {
    ProcessSpec {
        plugin: "fixture".into(),
        command: fixture(),
        args,
        idle,
        grants,
        tools: vec![
            "echo".into(),
            "count".into(),
            "call".into(),
            "log".into(),
            "progress".into(),
            "progress_burst".into(),
            "reach".into(),
        ],
    }
}

fn context(session: &str) -> InvocationContext {
    InvocationContext {
        session_id: session.into(),
        agent_id: "agent-1".into(),
        call_id: Some("call-1".into()),
        working_directory: "/work".into(),
        conversation_position: None,
        reply_request: None,
    }
}

/// A host that answers every tool call with what it was asked and records
/// the calls and log lines.
#[derive(Default)]
struct RecordingHost {
    calls: Mutex<Vec<(String, Value)>>,
    logged: Mutex<Vec<String>>,
    progress: Mutex<Vec<String>>,
}

#[async_trait]
impl PluginHost for RecordingHost {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.calls
            .lock()
            .unwrap()
            .push((name.to_owned(), arguments.clone()));
        if name == "refused" {
            return Err(HostCallFailure {
                name: "PermissionDenied".into(),
                message: "the session does not grant 'refused'".into(),
            });
        }
        Ok(json!({ "ran": name, "with": arguments }))
    }

    fn progress(&self, message: &str) -> Result<(), HostCallFailure> {
        self.progress.lock().unwrap().push(message.to_owned());
        Ok(())
    }

    fn log(&self, message: &str) {
        self.logged.lock().unwrap().push(message.to_owned());
    }
}

/// Records every lifecycle event, in order.
#[derive(Default)]
struct Events(Mutex<Vec<String>>);

impl ProcessObserver for Events {
    fn started(&self, plugin: &str, session: &str, _pid: u32) {
        self.0
            .lock()
            .unwrap()
            .push(format!("started {plugin} {session}"));
    }
    fn stopped(&self, plugin: &str, session: &str, reason: PluginProcessStopReason) {
        self.0
            .lock()
            .unwrap()
            .push(format!("stopped {plugin} {session} {reason:?}"));
    }
    fn exited(&self, plugin: &str, session: &str, detail: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("exited {plugin} {session} {detail}"));
    }
}

async fn invoke(
    plugin: &Arc<ProcessPlugin>,
    session: &str,
    tool: &str,
    params: Value,
    host: &Arc<RecordingHost>,
) -> Result<Value, PluginError> {
    plugin
        .invoke_tool(
            tool,
            &params,
            &context(session),
            Arc::clone(host) as Arc<dyn PluginHost>,
            &PlainLauncher,
        )
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_position_is_sent_with_each_process_tool_invocation() {
    let mut spec = spec(vec![], vec![], Duration::from_secs(60));
    spec.tools.push("position".into());
    let plugin = ProcessPlugin::new(spec, Arc::new(SilentObserver));
    let mut context = context("session");
    let host = Arc::new(RecordingHost::default());
    for (position, expected) in [
        (None, None),
        (
            Some(swage_protocol::plugin::ConversationPosition {
                prior_assistant_replies: 3,
                prior_compacted_turns: 1,
            }),
            Some(json!({ "priorAssistantReplies": 3, "priorCompactedTurns": 1 })),
        ),
    ] {
        context.conversation_position = position;
        let received = plugin
            .invoke_tool(
                "position",
                &json!({}),
                &context,
                Arc::clone(&host) as Arc<dyn PluginHost>,
                &PlainLauncher,
            )
            .await
            .expect("the process reads the invocation context");
        assert_eq!(received.get("conversationPosition"), expected.as_ref());
    }
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_use_starts_a_process_per_session_that_keeps_its_state() {
    let events = Arc::new(Events::default());
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::clone(&events) as Arc<dyn ProcessObserver>,
    );
    let host = Arc::new(RecordingHost::default());
    assert!(plugin.serving_sessions().is_empty());

    let first = invoke(&plugin, "session-a", "count", json!({}), &host)
        .await
        .expect("serves");
    let second = invoke(&plugin, "session-a", "count", json!({}), &host)
        .await
        .expect("serves");
    let other = invoke(&plugin, "session-b", "count", json!({}), &host)
        .await
        .expect("serves");
    assert_eq!(first["count"], 1);
    assert_eq!(second["count"], 2, "the session's process kept its state");
    assert_eq!(
        other["count"], 1,
        "the other session got a process of its own"
    );
    assert_ne!(first["pid"], other["pid"]);
    assert_eq!(second["pid"], first["pid"]);
    assert_eq!(
        plugin.serving_sessions(),
        vec!["session-a".to_owned(), "session-b".to_owned()]
    );
    let echoed = invoke(&plugin, "session-a", "echo", json!({ "text": "hi" }), &host)
        .await
        .expect("serves");
    assert_eq!(echoed, json!({ "text": "hi" }));
    assert_eq!(
        *events.0.lock().unwrap(),
        vec!["started fixture session-a", "started fixture session-b"]
    );
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_call_from_the_process_is_answered_under_the_plugin_s_grants() {
    let granted = ProcessPlugin::new(
        spec(vec![HostGrant::Tools], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let host = Arc::new(RecordingHost::default());
    let ran = invoke(
        &granted,
        "s",
        "call",
        json!({ "tool": "shell", "arguments": { "command": "ls" } }),
        &host,
    )
    .await
    .expect("serves");
    assert_eq!(
        ran,
        json!({ "ran": { "ran": "shell", "with": { "command": "ls" } } })
    );
    let refused = invoke(&granted, "s", "call", json!({ "tool": "refused" }), &host)
        .await
        .expect("serves");
    assert_eq!(
        refused["refused"],
        "PermissionDenied: the session does not grant 'refused'"
    );
    let logged = invoke(&granted, "s", "log", json!({ "message": "note" }), &host)
        .await
        .expect("serves");
    assert_eq!(logged, json!({ "logged": true }));
    assert_eq!(*host.logged.lock().unwrap(), vec!["note"]);
    granted
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;

    let ungranted = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let host = Arc::new(RecordingHost::default());
    let told = invoke(
        &ungranted,
        "s",
        "progress",
        json!({ "message": "20 of 40" }),
        &host,
    )
    .await
    .expect("serves");
    assert_eq!(told, json!({ "told": true }), "progress needs no grant");
    assert_eq!(*host.progress.lock().unwrap(), vec!["20 of 40"]);
    let refused = invoke(&ungranted, "s", "call", json!({ "tool": "shell" }), &host)
        .await
        .expect("serves");
    assert!(
        refused["refused"]
            .as_str()
            .unwrap()
            .starts_with("HostCapabilityError:"),
        "{refused}"
    );
    assert!(
        host.calls.lock().unwrap().is_empty(),
        "nothing reached the host"
    );
    ungranted
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_close_idle_and_shutdown_each_stop_the_process_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let stop_file = dir.path().join("stop-reason");
    let events = Arc::new(Events::default());
    let plugin = ProcessPlugin::new(
        spec(
            vec![],
            vec!["--stop-file".into(), stop_file.display().to_string()],
            Duration::from_millis(200),
        ),
        Arc::clone(&events) as Arc<dyn ProcessObserver>,
    );
    let host = Arc::new(RecordingHost::default());

    invoke(&plugin, "closing", "echo", json!({}), &host)
        .await
        .expect("serves");
    let closed = PluginProcessStopReason::SessionClosed;
    assert!(plugin.stop_session("closing", closed).await);
    assert!(
        !plugin.stop_session("closing", closed).await,
        "stopped once"
    );
    assert_eq!(
        std::fs::read_to_string(&stop_file).unwrap(),
        "SessionClosed"
    );
    assert!(plugin.serving_sessions().is_empty());

    invoke(&plugin, "idling", "echo", json!({}), &host)
        .await
        .expect("serves");
    assert!(
        plugin.sweep_idle(Instant::now()).await.is_empty(),
        "a process just used is not idle"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(plugin.sweep_idle(Instant::now()).await, vec!["idling"]);
    assert_eq!(std::fs::read_to_string(&stop_file).unwrap(), "Idle");

    invoke(&plugin, "stopping-1", "echo", json!({}), &host)
        .await
        .expect("serves");
    invoke(&plugin, "stopping-2", "echo", json!({}), &host)
        .await
        .expect("serves");
    let mut stopped = plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
    stopped.sort();
    assert_eq!(stopped, vec!["stopping-1", "stopping-2"]);
    assert_eq!(
        std::fs::read_to_string(&stop_file).unwrap(),
        "GatewayStopping"
    );

    let events = events.0.lock().unwrap().clone();
    assert!(
        events.contains(&"stopped fixture closing SessionClosed".to_owned()),
        "{events:?}"
    );
    assert!(
        events.contains(&"stopped fixture idling Idle".to_owned()),
        "{events:?}"
    );
    assert!(
        events.contains(&"stopped fixture stopping-1 GatewayStopping".to_owned()),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_dies_mid_call_fails_the_call_and_the_next_call_starts_afresh() {
    let events = Arc::new(Events::default());
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::clone(&events) as Arc<dyn ProcessObserver>,
    );
    let host = Arc::new(RecordingHost::default());
    let first = invoke(&plugin, "s", "count", json!({}), &host)
        .await
        .expect("serves");
    assert_eq!(first["count"], 1);
    let died = invoke(&plugin, "s", "exit", json!({}), &host)
        .await
        .expect_err("the process ended mid-call");
    assert!(matches!(died, PluginError::ProcessExited(_)), "{died}");
    let fresh = invoke(&plugin, "s", "count", json!({}), &host)
        .await
        .expect("a fresh process serves");
    assert_eq!(fresh["count"], 1, "the state went with the process");
    assert_ne!(fresh["pid"], first["pid"]);
    let events = events.0.lock().unwrap().clone();
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("exited fixture s ")),
        "{events:?}"
    );
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

/// A launcher that starts processes as they are, under a boundary it names.
struct NamedBoundary(&'static str);

impl ProcessLauncher for NamedBoundary {
    fn command(
        &self,
        spec: &ProcessSpec,
        socket: &std::path::Path,
        egress: Option<&std::path::Path>,
    ) -> Result<tokio::process::Command, PluginError> {
        PlainLauncher.command(spec, socket, egress)
    }

    fn boundary(&self) -> String {
        self.0.to_owned()
    }
}

/// A session's process is reused only under the boundary it was started
/// under: a call placed under another stops it, the stop is recorded, and
/// the call is served by a process started under the new boundary.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_is_started_again_when_the_session_s_boundary_changes() {
    let events = Arc::new(Events::default());
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::clone(&events) as Arc<dyn ProcessObserver>,
    );
    let host = Arc::new(RecordingHost::default()) as Arc<dyn PluginHost>;
    let call = |boundary: &'static str| {
        let plugin = Arc::clone(&plugin);
        let host = Arc::clone(&host);
        async move {
            plugin
                .invoke_tool(
                    "count",
                    &json!({}),
                    &context("s"),
                    host,
                    &NamedBoundary(boundary),
                )
                .await
                .expect("serves")
        }
    };
    let unsandboxed = call("plain").await;
    let again = call("plain").await;
    assert_eq!(
        again["pid"], unsandboxed["pid"],
        "the same boundary reuses the process"
    );
    let sandboxed = call("sandboxed").await;
    assert_ne!(sandboxed["pid"], unsandboxed["pid"]);
    assert_eq!(
        sandboxed["count"], 1,
        "a fresh process serves the new boundary"
    );
    assert!(
        events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("BoundaryChanged")),
        "{:?}",
        events.0.lock().unwrap()
    );
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

/// A stop asked for because limits changed can come late, and ends only a
/// process from before the change that no turn has found fit since: not the
/// one that replaced it, nor one a later turn goes on using.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_spares_a_process_the_changed_limits_allow() {
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let call = async |boundary: &'static str| {
        plugin
            .invoke_tool(
                "count",
                &json!({}),
                &context("s"),
                Arc::new(RecordingHost::default()),
                &NamedBoundary(boundary),
            )
            .await
            .expect("serves")["pid"]
            .clone()
    };
    call("before").await;
    assert!(!plugin.stop_outdated("s").await, "nothing has changed");

    plugin.mark_outdated("s");
    let replaced = call("after").await;
    assert!(!plugin.stop_outdated("s").await, "a replacement stays");
    assert_eq!(call("after").await, replaced);

    plugin.mark_outdated("s");
    assert!(!plugin.hold_to("s", &NamedBoundary("after")).await);
    assert!(!plugin.stop_outdated("s").await, "one still fit stays");
    assert_eq!(call("after").await, replaced);

    plugin.mark_outdated("s");
    assert!(plugin.stop_outdated("s").await);
    assert!(plugin.serving_sessions().is_empty());
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

/// A process whose connection fails while it keeps running is ended and
/// reaped, not left behind once the next call starts another.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_drops_its_connection_is_ended_with_it() {
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(Events::default()) as Arc<dyn ProcessObserver>,
    );
    let host = Arc::new(RecordingHost::default());
    let first = invoke(&plugin, "s", "count", json!({}), &host)
        .await
        .expect("serves");
    let pid = first["pid"].as_u64().expect("the process's pid");
    let dropped = invoke(&plugin, "s", "disconnect", json!({}), &host)
        .await
        .expect_err("the connection ended mid-call");
    assert!(
        matches!(dropped, PluginError::ProcessExited(_)),
        "{dropped}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "process {pid} outlived its connection"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_does_not_serve_a_declared_tool_fails_the_start() {
    let mut spec = spec(vec![], vec![], Duration::from_secs(60));
    spec.tools.push("absent".into());
    let plugin = ProcessPlugin::new(spec, Arc::new(SilentObserver));
    let host = Arc::new(RecordingHost::default());
    let error = invoke(&plugin, "s", "echo", json!({}), &host)
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, PluginError::Script(message) if message.contains("'absent'")),
        "{error}"
    );
    assert!(plugin.serving_sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_cannot_run_fails_the_start_with_the_reason() {
    let mut spec = spec(vec![], vec![], Duration::from_secs(60));
    spec.command = PathBuf::from("/definitely/not/a/plugin/process");
    let plugin = ProcessPlugin::new(spec, Arc::new(SilentObserver));
    let host = Arc::new(RecordingHost::default());
    let error = invoke(&plugin, "s", "echo", json!({}), &host)
        .await
        .expect_err("refused");
    assert!(matches!(error, PluginError::Process(_)), "{error}");
}

#[tokio::test]
async fn closing_a_keeper_waits_for_an_in_progress_start_and_stops_it() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use swage_plugin::{Held, ProcessKeeper};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct StartingProcess(Mutex<Option<PluginProcessStopReason>>);

    #[async_trait]
    impl Held for StartingProcess {
        async fn stop(&self, reason: PluginProcessStopReason) {
            *self.0.lock().unwrap() = Some(reason);
        }
    }

    let keeper = Arc::new(ProcessKeeper::new(Duration::from_secs(60)));
    let process = Arc::new(StartingProcess::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let start = tokio::spawn({
        let (keeper, process, entered, release) = (
            keeper.clone(),
            process.clone(),
            entered.clone(),
            release.clone(),
        );
        async move {
            keeper
                .get_or_start(
                    "session",
                    || async {
                        entered.notify_one();
                        release.notified().await;
                        Ok(process)
                    },
                    || PluginError::Stopped,
                )
                .await
        }
    });
    entered.notified().await;
    let close = keeper.stop_all(PluginProcessStopReason::Removed);
    tokio::pin!(close);
    assert!(poll_fn(|cx| Poll::Ready(close.as_mut().poll(cx).is_pending())).await);
    release.notify_one();
    assert_eq!(close.await, ["session"]);
    assert!(matches!(start.await.unwrap(), Err(PluginError::Stopped)));
    assert_eq!(
        *process.0.lock().unwrap(),
        Some(PluginProcessStopReason::Removed)
    );
}

/// A turn's own list of hosts, and what its connections were recorded as.
#[derive(Default)]
struct TurnHosts {
    listed: &'static str,
    recorded: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl EgressPolicy for TurnHosts {
    async fn decide(&self, request: &EgressRequest) -> EgressVerdict {
        if request.host == self.listed {
            EgressVerdict::Allowed {
                basis: "listed".into(),
            }
        } else {
            EgressVerdict::Refused {
                reason: "not listed".into(),
            }
        }
    }
}

#[async_trait]
impl EgressRecorder for TurnHosts {
    async fn record(&self, connection: EgressConnection) -> Result<(), String> {
        self.recorded
            .lock()
            .unwrap()
            .push((connection.host, connection.verdict.is_allowed()));
        Ok(())
    }
}

/// A launcher whose processes reach the network by the proxy alone.
struct ProxiedTurn(Arc<TurnHosts>, tokio_util::sync::CancellationToken);

impl ProcessLauncher for ProxiedTurn {
    fn command(
        &self,
        spec: &ProcessSpec,
        socket: &std::path::Path,
        egress: Option<&std::path::Path>,
    ) -> Result<tokio::process::Command, PluginError> {
        let mut command = PlainLauncher.command(spec, socket, egress)?;
        command.env(EGRESS_SOCKET_ENV, egress.expect("a proxied turn's proxy"));
        Ok(command)
    }

    fn egress(&self) -> Option<TurnEgress> {
        Some(TurnEgress {
            setup: EgressSetup {
                policy: Arc::clone(&self.0) as Arc<dyn EgressPolicy>,
                recorder: Arc::clone(&self.0) as Arc<dyn EgressRecorder>,
                gateway_port: None,
            },
            ended: self.1.clone(),
        })
    }

    fn boundary(&self) -> String {
        "proxied".to_owned()
    }
}

/// Two conversations whose topics list different hosts call one plugin in
/// turn, under boundaries that read the same. Each has a process and a proxy
/// of its own, so a connection is allowed by its own list alone, whichever
/// conversation called last.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_is_allowed_by_its_own_conversations_hosts_alone() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = destination.local_addr().unwrap().port();
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let turn = |listed| {
        ProxiedTurn(
            Arc::new(TurnHosts {
                listed,
                ..Default::default()
            }),
            Default::default(),
        )
    };
    let (by_address, by_name) = (turn("127.0.0.1"), turn("localhost"));
    let host = Arc::new(RecordingHost::default()) as Arc<dyn PluginHost>;
    let reach = async |session: &str, turn: &ProxiedTurn, wanted: &str| {
        let answer = plugin
            .invoke_tool(
                "reach",
                &json!({ "host": wanted, "port": port }),
                &context(session),
                Arc::clone(&host),
                turn,
            )
            .await
            .expect("serves");
        answer.as_str().unwrap().contains(" 200 ")
    };
    for _ in 0..2 {
        assert!(reach("address", &by_address, "127.0.0.1").await);
        assert!(reach("name", &by_name, "localhost").await);
        assert!(!reach("address", &by_address, "localhost").await);
        assert!(!reach("name", &by_name, "127.0.0.1").await);
    }
    assert_eq!(plugin.serving_sessions(), ["address", "name"]);
    for (turn, other) in [(&by_address, "localhost"), (&by_name, "127.0.0.1")] {
        let own = (turn.0.listed.to_owned(), true);
        let others = (other.to_owned(), false);
        assert_eq!(
            *turn.0.recorded.lock().unwrap(),
            [own.clone(), others.clone(), own, others]
        );
    }
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

/// Pressing Stop ends the turn, and the call with it. The process goes on, as
/// the conversation's, and what it was doing for that call reaches nothing
/// more until a later turn calls it.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_loses_the_network_with_the_turn_whose_call_was_stopped() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = destination.local_addr().unwrap().port();
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let turn = || {
        ProxiedTurn(
            Arc::new(TurnHosts {
                listed: "127.0.0.1",
                ..Default::default()
            }),
            Default::default(),
        )
    };
    let host = Arc::new(RecordingHost::default()) as Arc<dyn PluginHost>;
    let call = async |tool: &str, turn: &ProxiedTurn| {
        plugin
            .invoke_tool(
                tool,
                &json!({ "host": "127.0.0.1", "port": port }),
                &context("session"),
                Arc::clone(&host),
                turn,
            )
            .await
            .expect("serves")
    };
    let stopped = turn();
    let pid = call("count", &stopped).await["pid"].clone();
    // Holds the connection it opens, and never answers.
    let read = tokio::select! {
        _ = call("reach_and_hang", &stopped) => panic!("it never answers"),
        accepted = destination.accept() => accepted.unwrap().0,
    };
    stopped.1.cancel();
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        read.readable().await.unwrap();
        read.try_read(&mut [0; 1])
    });
    assert!(matches!(closed.await, Ok(Ok(0))), "the connection ends");

    let next = turn();
    assert_eq!(call("count", &next).await["pid"], pid, "the same process");
    let answer = call("reach", &next).await;
    assert!(answer.as_str().unwrap().contains(" 200 "), "{answer}");
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}

/// The latest report stands, so reports a process sends one after another
/// arrive in that order however many threads the gateway runs on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn progress_a_process_sends_in_a_burst_arrives_in_order() {
    let plugin = ProcessPlugin::new(
        spec(vec![], vec![], Duration::from_secs(60)),
        Arc::new(SilentObserver),
    );
    let host = Arc::new(RecordingHost::default());
    invoke(
        &plugin,
        "s",
        "progress_burst",
        json!({ "count": 500 }),
        &host,
    )
    .await
    .expect("serves");
    let sent: Vec<String> = (1..=500).map(|n| n.to_string()).collect();
    assert_eq!(*host.progress.lock().unwrap(), sent);
    plugin
        .stop_all(PluginProcessStopReason::GatewayStopping)
        .await;
}
