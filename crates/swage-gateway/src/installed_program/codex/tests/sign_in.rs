//! The App Server can renew credentials independently of the page that
//! asked whether Codex was signed in.

use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct AccountServer {
    folder: tempfile::TempDir,
    stream: BufReader<DuplexStream>,
}

impl AccountServer {
    async fn connect(limit: Duration) -> (AppState, Self) {
        let (mut state, _) = crate::test_support::sqlite_state_with_session().await;
        let folder = tempfile::tempdir().unwrap();
        state
            .secret_manager
            .register_codex_auth_store(folder.path())
            .await
            .unwrap();
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        state.codex_supervisor = swage_codex::AppServerSupervisor::with_client(
            swage_codex::AppServerConfig::codex(folder.path().to_owned()),
            AppServerClient::new(write, read, limit),
        );
        (
            state,
            Self {
                folder,
                stream: BufReader::new(server),
            },
        )
    }

    fn renew(&self, generation: &str) {
        let tokens = json!({
            "access_token": format!("access-{generation}"),
            "refresh_token": format!("refresh-{generation}"),
        });
        std::fs::write(
            self.folder.path().join("auth.json"),
            json!({"tokens":tokens}).to_string(),
        )
        .unwrap();
    }

    async fn receive(&mut self, method: &str) -> Value {
        let mut line = String::new();
        self.stream.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], method);
        if method == "account/read" {
            assert_eq!(request["params"]["refreshToken"], true);
        }
        request["id"].clone()
    }

    async fn answer(&mut self, response: Value) {
        self.stream
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn leave_settings(&mut self, state: &AppState) -> Value {
        tokio::select! {
            result = sign_in_state(state) => panic!("check ended before request: {result:?}"),
            id = self.receive("account/read") => id,
        }
    }
}

async fn check_answer(state: &AppState, generation: &str) {
    let mut reply =
        format!("found access-first refresh-first access-{generation} refresh-{generation}");
    crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut reply).await;
    assert!(reply.starts_with("found "));
    assert!(
        !reply.contains("access-") && !reply.contains("refresh-"),
        "{reply}"
    );
}

fn check_stream(state: &AppState, generation: &str) {
    use swage_protocol::client::websocket::ServerEvent;

    let (send, mut events) = mpsc::unbounded_channel();
    let mut live = crate::turn::LiveTurn::new(send, state.storage.clone(), "model");
    let turn_id = Uuid::new_v4();
    for piece in ["found access-", generation, " refresh-", generation] {
        live.show(
            turn_id,
            AgentEvent::Token {
                content: piece.to_owned(),
            },
        );
    }
    live.show(
        turn_id,
        AgentEvent::ProviderRoundSettled {
            turn_id,
            round: 1,
            at: chrono::Utc::now(),
            outcome: ProviderRoundOutcome::Responded { tool_calls: 0 },
        },
    );
    let mut shown = String::new();
    while let Ok(ServerEvent::Token { content }) = events.try_recv() {
        shown.push_str(&content);
    }
    assert!(
        shown.starts_with("found ") && !shown.contains(generation),
        "{shown}"
    );
}

/// The account check itself can renew both tokens. A reply or an error can
/// repeat either generation before the next turn reads any credentials.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_sign_in_check_masks_both_generations_of_tokens_before_returning() {
    let (state, mut server) = AccountServer::connect(Duration::from_secs(5)).await;
    server.renew("first");
    for generation in ["second", "third"] {
        let answer = async {
            let id = server.receive("account/read").await;
            server.renew(generation);
            // No answer yet, and no other reading to refresh the registry.
            if generation == "second" {
                check_answer(&state, generation).await;
            } else {
                check_stream(&state, generation);
            }
            let response = if generation == "second" {
                json!({"id":id, "result":{"account":{
                    "type":"chatgpt", "email":"user@example.org",
                    "workspaceName":"Team access-first access-second"
                }}})
            } else {
                json!({"id":id, "error":{"code":-1,"message":"refused refresh-third"}})
            };
            server.answer(response).await;
        };
        let (checked, ()) = tokio::join!(sign_in_state(&state), answer);
        if generation == "second" {
            let checked = checked.unwrap();
            assert!(matches!(checked.status, ProviderSignInStatus::SignedIn));
            let details = checked.account.unwrap();
            assert_eq!(details.email.as_deref(), Some("user@example.org"));
            let name = details.named.unwrap();
            assert!(
                name.starts_with("Team ") && !name.contains("access-"),
                "{name}"
            );
        } else {
            let error = checked.unwrap_err();
            assert!(
                error.contains("refused") && !error.contains("refresh-third"),
                "{error}"
            );
        }
        check_answer(&state, generation).await;
    }
}

/// Timing out or leaving Settings ends the wait, but Codex can still
/// change both tokens before it answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_sign_in_check_still_masks_a_renewal_after_the_wait_ends() {
    for timed_out in [true, false] {
        let limit = if timed_out {
            Duration::from_millis(50)
        } else {
            Duration::from_secs(5)
        };
        let (state, mut server) = AccountServer::connect(limit).await;
        server.renew("first");
        let id = if timed_out {
            let error = sign_in_state(&state).await.unwrap_err();
            assert!(error.contains("timed out"), "{error}");
            server.receive("account/read").await
        } else {
            let first = server.leave_settings(&state).await;
            // Finishing a second check must not end the first one's protection.
            let answer = async {
                let second = server.receive("account/read").await;
                server
                    .answer(json!({"id":second,"result":{"account":null}}))
                    .await;
            };
            let (checked, ()) = tokio::join!(sign_in_state(&state), answer);
            checked.unwrap();
            first
        };
        server.renew("late");
        check_answer(&state, "late").await;
        server.renew("later");
        check_stream(&state, "later");
        server
            .answer(json!({"id":id,"result":{"account":null}}))
            .await;
        check_answer(&state, "late").await;
    }
}

/// Errors from the same Settings page can repeat the credentials that
/// Codex just renewed for an earlier check.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_sign_in_check_hides_renewals_in_other_account_errors() {
    let (state, mut server) = AccountServer::connect(Duration::from_secs(5)).await;
    server.leave_settings(&state).await;
    for method in ["account/login/start", "account/logout"] {
        let answer = async {
            let id = server.receive(method).await;
            server.renew(method);
            server
                .answer(json!({"id":id,"error":{
                    "code":-1, "message":format!("refused access-{method} refresh-{method}")
                }}))
                .await;
        };
        let ask = async {
            if method == "account/login/start" {
                start_sign_in(&state, Default::default()).await.unwrap_err()
            } else {
                sign_out(&state).await.unwrap_err()
            }
        };
        let (error, ()) = tokio::join!(ask, answer);
        assert!(
            error.contains("refused") && !error.contains(method),
            "{error}"
        );
    }
}

/// Codex uses such a token in place of its sign-in, and can repeat it in the
/// first thing it says. The environment is set for a process of the test's
/// own, away from other tests.
#[test]
fn a_token_codex_is_given_in_its_environment_is_hidden_whatever_is_asked_first() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "installed_program::codex::tests::sign_in::with_an_access_token_in_the_environment",
            "--ignored",
            "--nocapture",
        ])
        .env("CODEX_ACCESS_TOKEN", GIVEN_TOKEN)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const GIVEN_TOKEN: &str = "given-at-the-start-7Qx";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run with the token in its environment by a_token_codex_is_given_in_its_environment_is_hidden_whatever_is_asked_first"]
async fn with_an_access_token_in_the_environment() {
    for method in ["account/read", "account/login/start", "account/logout"] {
        let (state, mut server) = AccountServer::connect(Duration::from_secs(5)).await;
        let answer = async {
            let id = server.receive(method).await;
            server
                .answer(json!({"id":id,"error":{
                    "code":-1, "message":format!("no use for {GIVEN_TOKEN}")
                }}))
                .await;
        };
        let ask = async {
            match method {
                "account/read" => sign_in_state(&state).await.unwrap_err(),
                "account/login/start" => {
                    start_sign_in(&state, Default::default()).await.unwrap_err()
                }
                _ => sign_out(&state).await.unwrap_err(),
            }
        };
        let (error, ()) = tokio::join!(ask, answer);
        assert!(error.contains("no use for [REDACTED_SECRET]"), "{error}");
        // Reading the stored secrets again leaves it among the values.
        state.secret_manager.refresh_registered_values().await;
        let mut said = format!("refused {GIVEN_TOKEN}");
        crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut said).await;
        assert_eq!(said, "refused [REDACTED_SECRET]");
    }
}
