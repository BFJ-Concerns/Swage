use std::{path::PathBuf, time::Duration};

use swage_codex::{
    AppServerClient, AppServerConfig, AppServerSupervisor, ClientError, SupervisorError,
    ThreadEvent, ThreadEvents,
};
use swage_core::RegisteredSecretValues;

/// The method of the thread's next event, with `request:` before a request's.
async fn next_method(events: &mut ThreadEvents) -> Option<String> {
    Some(match events.recv().await? {
        ThreadEvent::Notification(notification) => notification.method,
        ThreadEvent::Request(request) => format!("request:{}", request.method),
        ThreadEvent::StopAsked => "stop asked".to_owned(),
    })
}

fn scripted_client(
    scenario: serde_json::Value,
) -> (
    AppServerClient,
    tokio::task::JoinHandle<Result<Vec<serde_json::Value>, String>>,
) {
    let (client_side, server_side) = tokio::io::duplex(16 * 1024);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (server_read, server_write) = tokio::io::split(server_side);
    let client = AppServerClient::new(client_write, client_read, Duration::from_millis(250));
    let server = tokio::spawn(async move {
        swage_codex::fake::run_scenario(
            &scenario,
            tokio::io::BufReader::new(server_read),
            server_write,
        )
        .await
    });
    (client, server)
}

#[tokio::test]
async fn malformed_scenario_frame_closes_the_pending_request_cleanly() {
    let (client, server) = scripted_client(serde_json::json!({"steps":[{
        "receive":{"method":"account/read"},
        "send":[{"raw":"this is not JSON"}],
        "close":true
    }]}));

    assert!(matches!(
        client.request("account/read", serde_json::json!({})).await,
        Err(ClientError::Closed)
    ));
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn mid_turn_server_death_closes_the_notification_stream() {
    let (client, server) = scripted_client(serde_json::json!({"steps":[{
        "receive":{"method":"turn/start"},
        "send":[
            {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
            {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"fake-thread","turn":{"id":"fake-turn","status":"inProgress"}}}
        ],
        "close":true
    }]}));
    let mut events = client.subscribe_thread("fake-thread");

    client
        .request("turn/start", serde_json::json!({}))
        .await
        .expect("turn starts before the fake dies");
    assert_eq!(
        next_method(&mut events).await.as_deref(),
        Some("turn/started")
    );
    assert_eq!(next_method(&mut events).await, None);
    client.closed().await;
    assert_eq!(
        next_method(&mut client.subscribe_thread("fake-thread")).await,
        None,
        "listening after the transport closed ends at once"
    );
    server.await.unwrap().unwrap();
}

/// One app server carries every session's threads, so a listener hears its
/// own thread and the threads working for that one's turns, in the order they
/// were sent, and a request nobody is listening for is refused rather than
/// left waiting.
#[tokio::test]
async fn each_thread_is_heard_by_its_own_listener_in_the_order_sent() {
    let (client, server) = scripted_client(serde_json::json!({"steps":[
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","method":"item/started","params":{"threadId":"one","item":{"id":"a"}}},
                {"jsonrpc":"2.0","id":7,"method":"item/fileChange/requestApproval","params":{"threadId":"one","itemId":"a"}},
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one","turn":{"id":"t1","rootTurnId":"t1"}}},
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one-worker","turn":{"id":"w1","rootTurnId":"t1"}}},
                {"jsonrpc":"2.0","id":8,"method":"item/tool/call","params":{"threadId":"one-worker"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"two","turn":{"id":"t2"}}},
                {"jsonrpc":"2.0","method":"account/updated","params":{}},
                {"jsonrpc":"2.0","id":9,"method":"item/tool/call","params":{"threadId":"nobody"}},
                {"jsonrpc":"2.0","id":"$request_id","result":{}}
            ]
        },
        {"receive":{"id":9,"error":{"code":-32601}},"close":true}
    ]}));
    let mut one = client.subscribe_thread("one");
    let mut two = client.subscribe_thread("two");
    client
        .request("turn/start", serde_json::json!({}))
        .await
        .expect("turn starts");
    server.await.unwrap().unwrap();

    let mut heard = Vec::new();
    while let Some(method) = next_method(&mut one).await {
        heard.push(method);
    }
    assert_eq!(
        heard,
        [
            "item/started",
            "request:item/fileChange/requestApproval",
            "turn/started",
            "turn/started",
            "request:item/tool/call",
        ]
    );
    assert_eq!(
        next_method(&mut two).await.as_deref(),
        Some("turn/completed")
    );
    assert_eq!(next_method(&mut two).await, None);
}

/// A thread that goes on working for a turn whose listener has gone is not
/// heard by the thread's next listener, and what it asks is refused.
#[tokio::test]
async fn a_thread_working_for_an_ended_turn_is_not_heard_by_the_next_one() {
    let (client, server) = scripted_client(serde_json::json!({"steps":[
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one","turn":{"id":"t1","rootTurnId":"t1"}}},
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one-worker","turn":{"id":"w1","rootTurnId":"t1"}}},
                {"jsonrpc":"2.0","id":"$request_id","result":{}}
            ]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one","turn":{"id":"t2","rootTurnId":"t2"}}},
                {"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"one-worker","turn":{"id":"w2","rootTurnId":"t1"}}},
                {"jsonrpc":"2.0","id":9,"method":"item/commandExecution/requestApproval","params":{"threadId":"one-worker","turnId":"w2"}},
                {"jsonrpc":"2.0","id":"$request_id","result":{}}
            ]
        },
        {"receive":{"id":9,"error":{"code":-32601}},"close":true}
    ]}));
    let start = || client.request("turn/start", serde_json::json!({}));
    let first = client.subscribe_thread("one");
    start().await.expect("the first turn starts");
    drop(first);
    let mut second = client.subscribe_thread("one");
    start().await.expect("the second turn starts");
    server.await.unwrap().unwrap();
    assert_eq!(
        next_method(&mut second).await.as_deref(),
        Some("turn/started")
    );
    assert_eq!(next_method(&mut second).await, None);
}

/// A request made once the server has gone is told so, rather than waiting
/// for an answer until its time runs out.
#[tokio::test]
async fn a_request_after_the_transport_closed_does_not_wait_its_time_out() {
    let (client, server) = scripted_client(serde_json::json!({"steps":[
        {"receive":{"method":"one"},"close":true}
    ]}));
    assert!(client.request("one", serde_json::json!({})).await.is_err());
    server.await.unwrap().unwrap();
    client.closed().await;
    assert!(matches!(
        client.request("two", serde_json::json!({})).await,
        Err(ClientError::Closed)
    ));
}

/// A listener that falls behind is owed everything sent to its thread: a
/// long reply read slowly is late, never lost.
#[tokio::test]
async fn a_slow_listener_loses_nothing() {
    let answer = serde_json::json!({"jsonrpc":"2.0","id":"$request_id","result":{}});
    let sent: Vec<_> = std::iter::once(answer)
        .chain((0..2000).map(|index| {
            serde_json::json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"one","delta":index}})
        }))
        .collect();
    let (client, server) = scripted_client(serde_json::json!({"steps":[
        {"receive":{"method":"turn/start"},"send":sent,"close":true}
    ]}));
    let mut events = client.subscribe_thread("one");
    client
        .request("turn/start", serde_json::json!({}))
        .await
        .expect("turn starts");
    server.await.unwrap().unwrap();
    let mut heard = 0;
    while next_method(&mut events).await.is_some() {
        heard += 1;
    }
    assert_eq!(heard, 2000);
}

#[tokio::test]
async fn failed_start_is_backed_off_before_another_spawn() {
    let state = tempfile::tempdir().expect("temporary state");
    let supervisor = AppServerSupervisor::new(
        AppServerConfig {
            command: "/bin/false".to_string(),
            state_dir: state.path().to_path_buf(),
            request_timeout: Duration::from_millis(250),
        },
        RegisteredSecretValues::default(),
    );

    assert!(supervisor.ensure_running().await.is_err());
    assert!(matches!(
        supervisor.ensure_running().await,
        Err(SupervisorError::Backoff { retry_after_ms }) if retry_after_ms <= 250
    ));
}

#[tokio::test]
async fn a_changed_command_is_not_held_back_by_the_former_ones_failures() {
    let state = tempfile::tempdir().expect("temporary state");
    let config = |command: &str| AppServerConfig {
        command: command.to_string(),
        state_dir: state.path().to_path_buf(),
        request_timeout: Duration::from_millis(250),
    };
    let supervisor =
        AppServerSupervisor::new(config("/bin/false"), RegisteredSecretValues::default());
    assert!(supervisor.ensure_running().await.is_err());

    // Being told again what it already does lifts nothing.
    supervisor.reconfigure(config("/bin/false")).await;
    assert!(matches!(
        supervisor.ensure_running().await,
        Err(SupervisorError::Backoff { .. })
    ));

    let missing = config("/nonexistent/codex");
    assert!(supervisor.differs_from(&missing).await);
    supervisor.reconfigure(missing.clone()).await;
    assert!(!supervisor.differs_from(&missing).await);
    assert!(matches!(
        supervisor.ensure_running().await,
        Err(SupervisorError::Spawn(_))
    ));
}

#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn a_changed_folder_starts_another_server_and_leaves_the_running_one_to_its_turn() {
    let fake = env!("CARGO_BIN_EXE_fake-app-server");
    let (before, after) = (
        tempfile::tempdir().expect("temporary state"),
        tempfile::tempdir().expect("temporary state"),
    );
    let config = |state: &tempfile::TempDir| AppServerConfig {
        command: fake.to_string(),
        state_dir: state.path().to_path_buf(),
        request_timeout: Duration::from_secs(2),
    };
    let supervisor = AppServerSupervisor::new(config(&before), RegisteredSecretValues::default());
    let mut runtime = supervisor.subscribe_runtime();
    let first = supervisor.client().await.expect("start the first");
    let _turn = first.subscribe_thread("fake-thread");

    supervisor.reconfigure(config(&after)).await;
    assert_eq!(supervisor.state_dir(), after.path());
    supervisor.client().await.expect("start the second");
    first
        .request("account/read", serde_json::json!({}))
        .await
        .expect("the first still serves the turn on it");

    supervisor.shutdown().await;
    let mut seen = Vec::new();
    while let Ok(event) = runtime.try_recv() {
        seen.push(match event {
            swage_codex::RuntimeEvent::Spawned { .. } => "spawned",
            swage_codex::RuntimeEvent::Stopped { .. } => "stopped",
            _ => continue,
        });
    }
    assert_eq!(seen, ["spawned", "spawned", "stopped", "stopped"]);
}

/// Only the server that began a sign-in can finish it, so one the person is in
/// the middle of keeps the former server until it is over.
#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn a_changed_folder_leaves_the_former_server_to_a_sign_in_begun_with_it() {
    let (before, after) = (
        tempfile::tempdir().expect("temporary state"),
        tempfile::tempdir().expect("temporary state"),
    );
    let scenario = before.path().join("scenario.json");
    let answers = |method: &str, result: serde_json::Value| {
        serde_json::json!({
            "receive":{"method":method},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":result}]
        })
    };
    let mut finishes = answers("account/read", serde_json::json!({"account":null}));
    finishes["send"].as_array_mut().unwrap().insert(
        0,
        serde_json::json!({"jsonrpc":"2.0","method":"account/login/completed",
            "params":{"loginId":"a-sign-in","success":true,"error":null}}),
    );
    let steps = serde_json::json!({"keepOpen":true,"steps":[
        answers("initialize", serde_json::json!({})),
        {"receive":{"method":"initialized"}},
        answers("account/login/start", serde_json::json!({"loginId":"a-sign-in"})),
        finishes,
    ]});
    std::fs::write(&scenario, steps.to_string()).unwrap();
    let program = before.path().join("codex");
    swage_sandbox::fixtures::write_executable(
        &program,
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && exit\n\
             SWAGE_CODEX_FAKE_SCENARIO='{}' exec '{}' \"$@\"\n",
            scenario.display(),
            env!("CARGO_BIN_EXE_fake-app-server"),
        ),
    );
    let config = |state: &tempfile::TempDir| AppServerConfig {
        command: program.display().to_string(),
        state_dir: state.path().to_path_buf(),
        request_timeout: Duration::from_secs(5),
    };
    let supervisor = AppServerSupervisor::new(config(&before), RegisteredSecretValues::default());
    let mut runtime = supervisor.subscribe_runtime();
    let first = supervisor.client().await.expect("start the first");
    let begun = first
        .request("account/login/start", serde_json::json!({}))
        .await
        .expect("a sign-in begins");
    first.note_sign_in(begun["loginId"].as_str().unwrap());
    supervisor.reconfigure(config(&after)).await;

    // The former server is looked at every so often.
    let time_passes = async || {
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(40)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    time_passes().await;
    first
        .request("account/read", serde_json::json!({}))
        .await
        .expect("the server the person is signing in with still runs");
    time_passes().await;
    let reason = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let swage_codex::RuntimeEvent::Stopped { reason } = runtime.recv().await.unwrap() {
                break reason;
            }
        }
    })
    .await
    .expect("it is stopped once the sign-in is over");
    assert!(reason.contains("changed"), "{reason}");
    supervisor.shutdown().await;
}

/// One that fails at the turn it was left to finish did not stop because of
/// the change, and what is recorded of it says so.
#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn a_former_server_that_crashes_is_not_said_to_have_been_changed() {
    let (before, after) = (
        tempfile::tempdir().expect("temporary state"),
        tempfile::tempdir().expect("temporary state"),
    );
    let config = |state: &tempfile::TempDir| AppServerConfig {
        command: env!("CARGO_BIN_EXE_fake-app-server").to_string(),
        state_dir: state.path().to_path_buf(),
        request_timeout: Duration::from_secs(5),
    };
    let supervisor = AppServerSupervisor::new(config(&before), RegisteredSecretValues::default());
    let mut runtime = supervisor.subscribe_runtime();
    let first = supervisor.client().await.expect("start the first");
    let _turn = first.subscribe_thread("fake-thread");
    supervisor.reconfigure(config(&after)).await;

    // It cannot read this, and ends.
    let crashed = first.request("thread/start", serde_json::json!({})).await;
    assert!(matches!(crashed, Err(ClientError::Closed)), "{crashed:?}");
    let reason = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let swage_codex::RuntimeEvent::Stopped { reason } = runtime.recv().await.unwrap() {
                break reason;
            }
        }
    })
    .await
    .expect("its end is told");
    assert!(reason.contains("unexpectedly"), "{reason}");
    supervisor.shutdown().await;
}

#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn fake_server_handshakes_and_serves_requests() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-app-server"));
    let state = tempfile::tempdir().expect("temporary state");
    let supervisor = AppServerSupervisor::new(
        AppServerConfig {
            command: fake.display().to_string(),
            state_dir: state.path().to_path_buf(),
            request_timeout: Duration::from_secs(2),
        },
        RegisteredSecretValues::default(),
    );
    let handle = supervisor.ensure_running().await.expect("start fake");
    assert_eq!(
        handle.user_agent.as_deref(),
        Some("swage-fake-app-server/1")
    );
    let account = handle
        .client
        .request("account/read", serde_json::json!({}))
        .await
        .expect("account response");
    assert_eq!(account["account"]["email"], "fake@example.test");
    supervisor.shutdown().await;
}

/// A program that hangs at being asked its version is started all the same:
/// everything that needs it waits for that start.
#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn a_program_that_never_says_its_version_is_started_without_it() {
    let state = tempfile::tempdir().expect("temporary state");
    let program = state.path().join("codex");
    let fake = env!("CARGO_BIN_EXE_fake-app-server");
    swage_sandbox::fixtures::write_executable(
        &program,
        &format!("#!/bin/sh\n[ \"$1\" = --version ] && exec sleep 60\nexec '{fake}' \"$@\"\n"),
    );
    let supervisor = AppServerSupervisor::new(
        AppServerConfig {
            command: program.display().to_string(),
            state_dir: state.path().to_path_buf(),
            request_timeout: Duration::from_secs(2),
        },
        RegisteredSecretValues::default(),
    );
    let started = tokio::time::timeout(Duration::from_secs(20), supervisor.ensure_running())
        .await
        .expect("the start does not wait for its version")
        .expect("start the program");
    assert_eq!(started.cli_version, None);
    supervisor.shutdown().await;
}

#[cfg(feature = "fake-app-server")]
#[tokio::test]
async fn fake_server_pins_thread_start_and_stream_order() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-app-server"));
    let state = tempfile::tempdir().expect("temporary state");
    let supervisor = AppServerSupervisor::new(
        AppServerConfig {
            command: fake.display().to_string(),
            state_dir: state.path().to_path_buf(),
            request_timeout: Duration::from_secs(2),
        },
        RegisteredSecretValues::default(),
    );
    let client = supervisor.client().await.expect("client");
    let mut events = client.subscribe_thread("fake-thread");
    let thread = client
        .request(
            "thread/start",
            serde_json::json!({
                "model":"fake-codex",
                "sandbox":"read-only",
                "approvalPolicy":"on-request",
                "cwd":"/tmp",
                "developerInstructions":"test context",
                "dynamicTools":[],
                "ephemeral":false
            }),
        )
        .await
        .expect("thread start");
    assert_eq!(thread["thread"]["id"], "fake-thread");
    client
        .request(
            "turn/start",
            serde_json::json!({
                "threadId":"fake-thread",
                "input":[{"type":"text","text":"hello"}]
            }),
        )
        .await
        .expect("turn start");
    let mut methods = Vec::new();
    while methods.last().map(String::as_str) != Some("turn/completed") {
        methods.push(next_method(&mut events).await.expect("notification"));
    }
    assert_eq!(methods.first().map(String::as_str), Some("turn/started"));
    assert_eq!(methods.last().map(String::as_str), Some("turn/completed"));
    supervisor.shutdown().await;
}

#[tokio::test]
#[ignore = "requires the operator-installed Codex CLI and its managed account"]
async fn live_cli_initialises_and_reads_account_and_models() {
    let home = std::env::var_os("HOME").expect("HOME");
    let supervisor = AppServerSupervisor::new(
        AppServerConfig::codex(PathBuf::from(home).join(".codex")),
        RegisteredSecretValues::default(),
    );
    let client = supervisor.client().await.expect("live Codex client");
    client
        .request("account/read", serde_json::json!({"refreshToken":true}))
        .await
        .expect("account/read");
    let models = client
        .request("model/list", serde_json::json!({}))
        .await
        .expect("model/list");
    assert!(
        models
            .get("data")
            .and_then(serde_json::Value::as_array)
            .is_some()
    );
    supervisor.shutdown().await;
}
