//! What the model calls Codex tells of leave on the record and in the cost of
//! the turn they were made for.

use super::*;

/// Stops the turn as it runs, once Codex has had the time to say more.
struct StopsTheTurn(CancellationToken);

#[async_trait::async_trait]
impl Tool for StopsTheTurn {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        // Holds the turn up with this, so that what Codex says meanwhile
        // is waiting for it.
        std::thread::sleep(std::time::Duration::from_millis(300));
        self.0.cancel();
        std::future::pending().await
    }
}

/// What Codex reported of its calls is in a stopped turn's cost, what was
/// still waiting to be read as the turn stopped included, each call at
/// the price of the model that served it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_codex_turn_is_charged_for_the_calls_still_waiting_to_be_read() {
    // Codex gives a thread's last count again as it interrupts a turn.
    let again = |mut told: Value| {
        told["params"]["tokenUsage"]["total"] = json!({"totalTokens":9});
        told
    };
    let took = |turn: &str, input: u32| took("fake-thread", turn, input);
    let [turn_starts, agent_starts] = agent_starts();
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
                "thread":{"id":"fake-thread"},"modelProvider":"openai"
            }}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","id":"tool-1","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}},
                took("fake-turn", 10),
                took("fake-turn", 200),
                took("an-earlier-turn", 5000),
                {"jsonrpc":"2.0","method":"model/rerouted","params":{
                    "threadId":"fake-thread","turnId":"fake-turn","toModel":"fallback"
                }},
                again(took("fake-turn", 400)),
                turn_starts,
                agent_starts,
                took_agent(7000),
                agent_runs_on("fallback"),
                again(took_agent(30))
            ]
        },
        {"anyOrder":[
            saying_first([again(took("fake-turn", 400))], interrupted()),
            saying_first([again(took_agent(30)), took_agent(50)], agent_stops()),
            commands_stopped("fake-thread"),
            commands_stopped("fake-thread"),
            commands_stopped("agent-thread"),
            commands_stopped("agent-thread"),
        ]}
    ]});
    let cancellation = CancellationToken::new();
    let ran = Scripted {
        dispatcher: ToolDispatcher::allow_all([
            Arc::new(StopsTheTurn(cancellation.clone())) as Arc<dyn Tool>
        ]),
        cancellation,
        price: Some(a_microcent_a_token()),
        ..Scripted::new(scenario)
    }
    .run()
    .await;
    assert!(
        matches!(ran.result, Err(AgentError::Cancelled)),
        "{:?}",
        ran.result
    );
    let calls = ran.told_calls().await;
    let calls: Vec<_> = calls
        .iter()
        .map(|(model, input)| (model.as_str(), *input))
        .collect();
    assert_eq!(
        calls,
        [
            ("fake-codex", Some(10)),
            ("fake-codex", Some(200)),
            ("fallback", Some(400)),
            // An agent's, before Codex had said what it runs on.
            ("", Some(7000)),
            ("fallback", Some(30)),
            // Told as Codex was being stopped.
            ("fallback", Some(50)),
        ]
    );
    let known = 13 + 203 + 403 + 33 + 53;
    assert_eq!(ran.cost().await, (Some(known), None));
}

fn a_microcent_a_token() -> swage_config::ModelPricing {
    swage_config::ModelPricing {
        input_price_per_mtok: 1_000_000,
        output_price_per_mtok: 1_000_000,
        ..Default::default()
    }
}

/// Codex reports a model call that read `input` tokens and wrote 3.
fn took(thread: &str, turn: &str, input: u32) -> Value {
    json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{
        "threadId":thread,"turnId":turn,
        "tokenUsage":{"last":{"inputTokens":input,"outputTokens":3}}
    }})
}

fn took_agent(input: u32) -> Value {
    took("agent-thread", "agent-turn", input)
}

/// Codex begins the turn, and an agent it started begins work for it.
fn agent_starts() -> [Value; 2] {
    [("fake-thread", "fake-turn"), ("agent-thread", "agent-turn")].map(|(thread, turn)| {
        json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":thread,"turn":{"id":turn,"rootTurnId":"fake-turn"}
        }})
    })
}

/// The thread that started the agent says which model it was given.
fn agent_runs_on(model: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
        "id":"a","type":"subAgentActivity","kind":"started","agentPath":"/root/a",
        "agentThreadId":"agent-thread","model":model
    }}})
}

/// Codex stops the agent's turn.
fn agent_stops() -> Value {
    json!({
        "receive":{"method":"turn/interrupt","params":{"threadId":"agent-thread","turnId":"agent-turn"}},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
    })
}

fn agent_ends(status: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"turn/completed","params":{
        "threadId":"agent-thread","turn":{"id":"agent-turn","status":status}
    }})
}

impl Ran {
    /// The model and input of each call Codex told of, as kept for a
    /// restart.
    async fn told_calls(&self) -> Vec<(String, Option<u32>)> {
        let db = self.storage.db.lock().await;
        db.prompt_cache_observations
            .iter()
            .map(|call| (call.model.clone(), call.input_tokens))
            .collect()
    }

    /// What is known of the turn's cost, and its total where that is all.
    async fn cost(&self) -> (Option<i64>, Option<i64>) {
        let written = std::time::Duration::from_secs(5);
        crate::completion_record::completion_records_written(written).await;
        let turn = self.turn().await;
        (turn.known_cost_microcents, turn.cost_microcents)
    }
}

/// The calls of the agents Codex starts for a turn are in the turn's
/// cost. It is a total only where every one is known to be told and
/// priced.
#[tokio::test]
async fn a_completed_codex_turn_is_charged_for_the_agents_codex_started() {
    let rerouted = || {
        json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
            "threadId":"agent-thread","turnId":"agent-turn","toModel":"fallback"
        }})
    };
    let asks_for = json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
        "id":"s","type":"collabAgentToolCall","tool":"spawnAgent","status":"completed",
        "receiverThreadIds":["agent-thread"],"model":"fallback"
    }}});
    // The turn's own call read 10 tokens and wrote 3.
    let cases = [
        (
            "finished, on a model Codex named",
            vec![
                agent_runs_on("fallback"),
                took_agent(7000),
                took_agent(20),
                agent_ends("completed"),
            ],
            (13 + 7003 + 23, true),
        ),
        (
            "moved to another model",
            vec![
                agent_runs_on("no-price"),
                rerouted(),
                took_agent(7000),
                agent_ends("completed"),
            ],
            (13 + 7003, true),
        ),
        (
            "on a model Codex did not name",
            vec![took_agent(7000), agent_ends("completed")],
            (13, false),
        ),
        (
            "on a model asked for, which it need not have been given",
            vec![asks_for, took_agent(7000), agent_ends("completed")],
            (13, false),
        ),
        (
            "on a model without a price",
            vec![
                agent_runs_on("no-price"),
                took_agent(7000),
                agent_ends("completed"),
            ],
            (13, false),
        ),
        (
            "finished with nothing told of its calls",
            vec![agent_runs_on("fallback"), agent_ends("completed")],
            (13, false),
        ),
        (
            "failed",
            vec![
                agent_runs_on("fallback"),
                took_agent(7000),
                agent_ends("failed"),
            ],
            (13 + 7003, false),
        ),
        (
            "still at work as the turn ends",
            vec![agent_runs_on("fallback"), took_agent(7000)],
            (13 + 7003, false),
        ),
    ];
    for (agent, told, (known, whole)) in cases {
        // One whose own turn is over is not stopped, and what it left
        // running is.
        let ended = told.iter().any(|told| told["method"] == "turn/completed");
        let mut stops = vec![
            commands_stopped("fake-thread"),
            commands_stopped("agent-thread"),
        ];
        if !ended {
            stops.extend([agent_stops(), commands_stopped("agent-thread")]);
        }
        let mut events = agent_starts().to_vec();
        events.extend(told);
        events.push(took("fake-thread", "fake-turn", 10));
        events.extend(successful_turn_notifications());
        let ran = Scripted {
            price: Some(a_microcent_a_token()),
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending(events),
                {"anyOrder":stops},
            ]}))
        }
        .run()
        .await;
        let reply = ran.result.as_ref().expect("the turn completes");
        assert_eq!(
            (reply.input_tokens, reply.output_tokens),
            (10, 3),
            "{agent}"
        );
        let total = whole.then_some(known);
        assert_eq!(ran.cost().await, (Some(known), total), "{agent}");
    }
}

/// An agent that has not yet been heard of as the reply ends is heard as
/// Codex is stopped, and what it asks for then does not hold that up.
#[tokio::test]
async fn an_agent_heard_of_as_codex_is_stopped_is_in_the_turn_s_cost() {
    let first_call = |mut told: Value| {
        let usage = &mut told["params"]["tokenUsage"];
        usage["total"] = usage["last"].clone();
        told
    };
    // The last count of an agent that worked for earlier turns, and has
    // yet to ask its model anything in this one.
    let mut earlier = took("old-agent", "old-agent-turn", 500);
    earlier["params"]["tokenUsage"]["total"] = json!({"totalTokens":9000});
    let mut old_agent = agent_starts()[1].clone();
    old_agent["params"]["threadId"] = "old-agent".into();
    old_agent["params"]["turn"]["id"] = "old-agent-turn".into();
    let mut events = agent_starts().to_vec();
    events.push(took("fake-thread", "fake-turn", 10));
    events.extend(successful_turn_notifications());
    let ran = Scripted {
        price: Some(a_microcent_a_token()),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending(events),
            {"anyOrder":[
                commands_stopped("fake-thread"),
                commands_stopped("agent-thread"),
                saying_first([
                    agent_runs_on("fallback"),
                    first_call(took_agent(7000)),
                    old_agent,
                    json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
                        "id":"b","type":"subAgentActivity","agentThreadId":"old-agent","model":"fallback"
                    }}}),
                    earlier,
                    json!({"jsonrpc":"2.0","id":"late","method":"item/tool/call","params":{
                        "threadId":"agent-thread","turnId":"agent-turn",
                        "tool":"file_read","callId":"late","arguments":{}
                    }}),
                    agent_ends("interrupted"),
                ], agent_stops()),
                {"receive":{"id":"late","error":{"code":-32601}}},
                commands_stopped("agent-thread"),
                // Heard of only now, it is stopped all the same.
                {
                    "receive":{"method":"turn/interrupt","params":{"threadId":"old-agent"}},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
                },
                commands_stopped("old-agent"),
                commands_stopped("old-agent"),
            ]},
        ]}))
    }
    .run()
    .await;
    assert!(ran.result.is_ok(), "{:?}", ran.result);
    assert_eq!(ran.cost().await, (Some(13 + 7003), None));
}

/// Codex says that an agent begins, and nothing more of its turn.
fn late_agent() -> [Value; 3] {
    let [_, begins] = agent_starts();
    [begins, agent_runs_on("fallback"), took_agent(7000)]
}

/// Codex can take long to stop, and Swage may be gone before it has. What
/// Codex told of its calls by then is on record all the same.
#[tokio::test]
async fn calls_told_as_codex_is_stopped_are_on_record_if_swage_goes_first() {
    let mut told = late_agent().to_vec();
    told.insert(0, took("fake-thread", "fake-turn", 10));
    told.insert(0, json!({"wait_ms":100}));
    let ran = Scripted {
        price: Some(a_microcent_a_token()),
        stops_after: Some(std::time::Duration::from_millis(100)),
        shuts_down: true,
        gone_after: Some(std::time::Duration::from_millis(600)),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending([agent_starts()[0].clone()]),
            {"anyOrder":[
                {"receive":{"method":"turn/interrupt","params":{"turnId":"fake-turn"}},"send":told},
                {"receive":{"method":"turn/interrupt","params":{"turnId":"agent-turn"}}},
                {"receive":{"method":"thread/backgroundTerminals/clean"}},
                {"receive":{"method":"thread/backgroundTerminals/clean"}},
            ]},
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Interrupted);
    let told: Vec<_> = ran.told_calls().await;
    assert_eq!(
        told,
        [
            ("fake-codex".to_owned(), Some(10)),
            ("fallback".to_owned(), Some(7000)),
        ]
    );
}

/// A turn's total is told with its reply. An agent heard of only after that
/// leaves the turn without one, also where Swage is gone before the agent has
/// stopped.
#[tokio::test]
async fn a_total_is_taken_back_for_an_agent_heard_of_after_it() {
    let mut events = vec![agent_starts()[0].clone()];
    events.push(took("fake-thread", "fake-turn", 10));
    events.extend(successful_turn_notifications());
    let ran = Scripted {
        price: Some(a_microcent_a_token()),
        gone_after: Some(std::time::Duration::from_millis(500)),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(events),
            saying_first(late_agent(), commands_stopped("fake-thread")),
            {"anyOrder":[
                {"receive":{"method":"turn/interrupt","params":{"turnId":"agent-turn"}}},
                {"receive":{"method":"thread/backgroundTerminals/clean"}},
            ]},
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Completed);
    assert_eq!(ran.told_calls().await.len(), 2);
    assert_eq!(ran.cost().await, (Some(13 + 7003), None));
}
