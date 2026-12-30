//! What a sandboxed command may reach on the network, and the record of it.
//!
//! The sandbox crate's egress proxy decides nothing itself: this module
//! supplies the policy — what the turn may use, the listed hosts among it,
//! then the request judge for a host that leaves shut, failing closed
//! without its yes — and the recorder, which writes every connection attempt
//! as an `egress_connection` audit event attributed to the session and turn
//! whose command made it (C15, C67).

use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::{JudgeRequest, JudgeVerdict, RequestedReach, SharedRequestJudge};
use swage_protocol::client::resource::{Resource, site_host};
use swage_sandbox::{
    EgressConnection, EgressPolicy, EgressRecorder, EgressRequest, EgressSetup, EgressVerdict,
};
use swage_storage::Storage;
use uuid::Uuid;

/// The tool name a network connection is judged under: the proxy sees the
/// connection, not the tool call that opened it.
const EGRESS_TOOL_NAME: &str = "network";

/// One host pattern from the install's list: an exact host, or `*.suffix`
/// matching the suffix and every name beneath it. Matching is
/// case-insensitive, as host names are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    Exact(String),
    Suffix(String),
}

impl HostPattern {
    pub fn parse(pattern: &str) -> Self {
        let pattern = pattern.trim().to_ascii_lowercase();
        match pattern.strip_prefix("*.") {
            Some(suffix) => HostPattern::Suffix(suffix.to_owned()),
            None => HostPattern::Exact(pattern),
        }
    }

    pub fn matches(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        match self {
            HostPattern::Exact(exact) => &host == exact,
            HostPattern::Suffix(suffix) => {
                &host == suffix
                    || host
                        .strip_suffix(suffix.as_str())
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        }
    }
}

/// The policy a turn's sandbox runs under: the sites the turn has, then the
/// judge.
pub struct SessionEgressPolicy {
    allowed: Vec<HostPattern>,
    /// What the turn may use, where a turn owns the connection.
    access: Option<Arc<crate::turn::TurnAccess>>,
    judge: Option<SharedRequestJudge>,
    /// Where the turn's input is read for the judge and the judgement is
    /// recorded; a judgement that cannot be recorded refuses (C68).
    storage: Arc<dyn Storage>,
    /// The session and turn a judgement is attributed to. A sandbox with
    /// neither — a turn no session owns — has nobody to answer for an
    /// unlisted host, so such a host is refused.
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    agent_id: String,
}

impl SessionEgressPolicy {
    pub fn new(
        allowed_hosts: &[String],
        judge: Option<SharedRequestJudge>,
        storage: Arc<dyn Storage>,
        session_id: Option<Uuid>,
        turn_id: Option<Uuid>,
        agent_id: impl Into<String>,
    ) -> Self {
        Self {
            allowed: allowed_hosts
                .iter()
                .map(|pattern| HostPattern::parse(pattern))
                .collect(),
            access: None,
            judge,
            storage,
            session_id,
            turn_id,
            agent_id: agent_id.into(),
        }
    }

    /// Decide by what `access` has, the listed hosts among it.
    pub(crate) fn for_turn(mut self, access: Arc<crate::turn::TurnAccess>) -> Self {
        self.access = Some(access);
        self
    }

    fn owner(&self) -> (Option<Uuid>, Option<Uuid>) {
        self.access
            .as_ref()
            .map_or((self.session_id, self.turn_id), |access| {
                access.command_owner(self.turn_id)
            })
    }

    fn listed(&self, host: &str) -> bool {
        self.allowed.iter().any(|pattern| pattern.matches(host))
    }
}

#[async_trait]
impl EgressPolicy for SessionEgressPolicy {
    async fn decide(&self, request: &EgressRequest) -> EgressVerdict {
        let listed = self.listed(&site_host(&request.host));
        // A turn has the listed hosts among the rest of what it may use, and
        // none that the limits its work came with leave shut.
        let open = match &self.access {
            Some(access) => access.reaches_site(&request.host).await,
            None => listed,
        };
        if !open {
            // The judge may decide only where the person left it to them.
            // A command can ask the person by naming the site in its needs.
            if self.waits_for_the_person(&request.host).await {
                return Self::unjudged();
            }
            let verdict = self.judged(request).await;
            // They may have listed the site while the judge was thinking.
            if verdict.is_allowed() && self.waits_for_the_person(&request.host).await {
                return Self::unjudged();
            }
            return verdict;
        }
        let basis = if listed {
            "the install's reachable hosts"
        } else {
            "the run has this site"
        };
        EgressVerdict::Allowed {
            basis: basis.into(),
        }
    }
}

impl SessionEgressPolicy {
    async fn waits_for_the_person(&self, host: &str) -> bool {
        match &self.access {
            Some(access) => (access.now().await).waits_for_a_yes(&Resource::site(host)),
            None => false,
        }
    }

    fn unjudged() -> EgressVerdict {
        EgressVerdict::Refused {
            reason: "the run does not have permission to reach this host".into(),
        }
    }

    /// The verdict on a host nothing opens yet.
    async fn judged(&self, request: &EgressRequest) -> EgressVerdict {
        let (Some(judge), (Some(session_id), Some(turn_id))) = (&self.judge, self.owner()) else {
            return Self::unjudged();
        };
        if !judge.is_configured() {
            return Self::unjudged();
        }
        // A network request carries no justification of its own; the judge
        // is given the task the turn is doing, as the person stated it, and
        // weighs the host against that.
        let task = match self.storage.get_turn(turn_id).await {
            Ok(Some(turn)) => turn
                .user_input
                .as_deref()
                .map(swage_agent::judge::task_excerpt),
            Ok(None) => None,
            Err(error) => {
                return EgressVerdict::Refused {
                    reason: format!("the turn's task could not be read for the judge: {error}"),
                };
            }
        };
        let reach = RequestedReach::NetworkHost {
            host: request.host.clone(),
            port: request.port,
        };
        let arguments = serde_json::json!({
            "host": request.host,
            "port": request.port,
        });
        let judgement = judge
            .judge(JudgeRequest {
                session_id,
                turn_id,
                agent_id: self.agent_id.clone(),
                tool_name: EGRESS_TOOL_NAME.into(),
                arguments: arguments.clone(),
                justification: None,
                task: task.clone(),
                reach: reach.clone(),
            })
            .await;
        // The judgement is part of the record before the connection can be
        // made, as every judgement is; one that cannot be written refuses.
        let recorded = self
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(session_id),
                entity_kind: "turn".into(),
                entity_id: turn_id.to_string(),
                event_kind: "request_judged".into(),
                summary: format!(
                    "{} {} for {EGRESS_TOOL_NAME}: {}",
                    judgement.verdict.as_str(),
                    reach.summary(),
                    judgement.reason
                ),
                metadata: serde_json::json!({
                    "tool": EGRESS_TOOL_NAME,
                    "arguments": arguments,
                    "reach": reach,
                    "justification": serde_json::Value::Null,
                    "task": task,
                    "verdict": judgement.verdict.as_str(),
                    "confident": judgement.confident,
                    "reason": judgement.reason,
                    "judge": judgement.judge,
                }),
            })
            .await;
        if let Err(error) = recorded {
            return EgressVerdict::Refused {
                reason: format!("the judgement could not be recorded: {error}"),
            };
        }
        match judgement.verdict {
            JudgeVerdict::Allowed => EgressVerdict::Allowed {
                basis: format!(
                    "the judge{}: {}",
                    judgement
                        .judge
                        .as_deref()
                        .map(|judge| format!(" ({judge})"))
                        .unwrap_or_default(),
                    judgement.reason
                ),
            },
            JudgeVerdict::Refused => EgressVerdict::Refused {
                reason: format!("the judge refused it: {}", judgement.reason),
            },
            JudgeVerdict::Unavailable => EgressVerdict::Refused {
                reason: format!("no judge could allow it: {}", judgement.reason),
            },
        }
    }
}

/// The audit event kind of a connection attempt.
pub(crate) const CONNECTION_EVENT: &str = "egress_connection";

/// The hosts the recording proxy has turned a turn's programs away from
/// since `since`, each with what it told the program. Where the record
/// cannot be read there is nothing to tell.
pub(crate) async fn hosts_refused_since(
    storage: &dyn swage_storage::store::Storage,
    turn_id: uuid::Uuid,
    since: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let recorded = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("turn".into()),
            entity_id: Some(turn_id.to_string()),
            event_kind: Some(CONNECTION_EVENT.into()),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the turn's refused connections could not be read");
            Vec::new()
        });
    let mut refused: Vec<_> = recorded
        .iter()
        .filter(|event| event.created_at >= since)
        .filter_map(|event| refused_destination(&event.metadata))
        .collect();
    refused.sort();
    refused.dedup();
    refused
}

/// The host a recorded connection attempt was turned away from, and what the
/// program that made it was told.
pub(crate) fn refused_destination(metadata: &serde_json::Value) -> Option<(String, String)> {
    let text = |field: &str| metadata[field].as_str();
    if text("verdict") != Some("refused") {
        return None;
    }
    let host = text("host")?;
    let port = u16::try_from(metadata["port"].as_u64()?).ok()?;
    Some((
        host.to_owned(),
        swage_sandbox::refused_destination(host, port, text("detail")?),
    ))
}

/// Writes every connection attempt to the audit record, attributed to the
/// session and turn whose sandboxed command made it. A write that fails is
/// returned, and the proxy refuses the connection on it.
pub struct AuditEgressRecorder {
    storage: Arc<dyn Storage>,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
}

impl AuditEgressRecorder {
    pub fn new(storage: Arc<dyn Storage>, session_id: Option<Uuid>, turn_id: Option<Uuid>) -> Self {
        Self {
            storage,
            session_id,
            turn_id,
        }
    }
}

#[async_trait]
impl EgressRecorder for AuditEgressRecorder {
    async fn record(&self, connection: EgressConnection) -> Result<(), String> {
        let (verdict, detail) = match &connection.verdict {
            EgressVerdict::Allowed { basis } => ("allowed", basis.clone()),
            EgressVerdict::Refused { reason } => ("refused", reason.clone()),
        };
        let event = swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id,
            entity_kind: "turn".into(),
            entity_id: self
                .turn_id
                .map(|turn| turn.to_string())
                .unwrap_or_else(|| "unattributed".into()),
            event_kind: CONNECTION_EVENT.into(),
            summary: format!(
                "{verdict} {} {}:{}: {detail}",
                connection.method, connection.host, connection.port
            ),
            metadata: serde_json::json!({
                "host": connection.host,
                "port": connection.port,
                "method": connection.method,
                "verdict": verdict,
                "detail": detail,
            }),
        };
        self.storage
            .create_audit_event(event)
            .await
            .map(|_| ())
            .map_err(|error| {
                tracing::error!(%error, host = %connection.host, "egress connection could not be recorded");
                error.to_string()
            })
    }
}

#[async_trait]
impl EgressRecorder for SessionEgressPolicy {
    async fn record(&self, connection: EgressConnection) -> Result<(), String> {
        let (session_id, turn_id) = self.owner();
        AuditEgressRecorder::new(self.storage.clone(), session_id, turn_id)
            .record(connection)
            .await
    }
}

/// The policy and recorder for one turn's sandbox.
pub(crate) fn turn_egress_setup(
    allowed_hosts: &[String],
    storage: Arc<dyn Storage>,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    agent_id: &str,
    gateway_port: Option<u16>,
    access: Arc<crate::turn::TurnAccess>,
) -> EgressSetup {
    let policy = SessionEgressPolicy::new(
        allowed_hosts,
        Some(access.clone()),
        storage,
        session_id,
        turn_id,
        agent_id,
    )
    .for_turn(access);
    let policy = Arc::new(policy);
    EgressSetup {
        policy: policy.clone(),
        recorder: policy,
        gateway_port,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use swage_agent::{Judgement, RequestJudge};
    use swage_storage::SqliteStorage;
    use swage_storage::store::{AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore};
    use swage_storage::{NewThread, NewTurn, TurnState};

    /// A store with one session and one turn whose input is the task text.
    async fn store_with_turn() -> (Arc<SqliteStorage>, Uuid, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .expect("thread");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Pending,
                user_input: Some("fetch the deps and build".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        (storage, session.id, turn.id)
    }

    use super::*;

    #[test]
    fn a_pattern_matches_the_host_or_the_suffix_and_what_lies_beneath_it() {
        let exact = HostPattern::parse("GitHub.com");
        assert!(exact.matches("github.com"));
        assert!(!exact.matches("api.github.com"));
        assert!(!exact.matches("notgithub.com"));

        let suffix = HostPattern::parse("*.github.com");
        assert!(suffix.matches("github.com"));
        assert!(suffix.matches("api.github.com"));
        assert!(suffix.matches("deep.api.GITHUB.com"));
        assert!(!suffix.matches("evilgithub.com"));
    }

    struct ScriptedJudge {
        verdict: JudgeVerdict,
        asked: Mutex<Vec<JudgeRequest>>,
    }

    #[async_trait]
    impl RequestJudge for ScriptedJudge {
        async fn judge(&self, request: JudgeRequest) -> Judgement {
            self.asked.lock().unwrap().push(request);
            Judgement {
                verdict: self.verdict.clone(),
                confident: true,
                reason: "scripted".into(),
                judge: Some("judge".into()),
            }
        }
    }

    fn request(host: &str) -> EgressRequest {
        EgressRequest {
            host: host.into(),
            port: 443,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_host_is_allowed_without_the_judge_and_an_unlisted_one_is_judged_and_recorded()
    {
        let judge = Arc::new(ScriptedJudge {
            verdict: JudgeVerdict::Allowed,
            asked: Mutex::new(Vec::new()),
        });
        let (storage, session_id, turn_id) = store_with_turn().await;
        let policy = SessionEgressPolicy::new(
            &["github.com".into(), "*.crates.io".into()],
            Some(judge.clone()),
            storage.clone(),
            Some(session_id),
            Some(turn_id),
            "agent",
        );

        assert!(policy.decide(&request("github.com")).await.is_allowed());
        assert!(
            policy
                .decide(&request("index.crates.io"))
                .await
                .is_allowed()
        );
        assert!(judge.asked.lock().unwrap().is_empty());

        let verdict = policy.decide(&request("example.org")).await;
        assert_eq!(
            verdict,
            EgressVerdict::Allowed {
                basis: "the judge (judge): scripted".into()
            }
        );
        {
            let asked = judge.asked.lock().unwrap();
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].tool_name, EGRESS_TOOL_NAME);
            assert_eq!(
                asked[0].reach,
                RequestedReach::NetworkHost {
                    host: "example.org".into(),
                    port: 443
                }
            );
            assert_eq!(
                asked[0].task.as_deref(),
                Some("fetch the deps and build"),
                "the judge is shown the task the turn is doing"
            );
        }

        // The judgement is on the record like every other, beside the
        // connection event the proxy writes.
        let judged: Vec<_> = storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "request_judged")
            .collect();
        assert_eq!(judged.len(), 1, "{judged:?}");
        assert_eq!(judged[0].metadata["reach"]["kind"], "network_host");
        assert_eq!(judged[0].metadata["verdict"], "allowed");
        assert_eq!(judged[0].metadata["confident"], true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_chosen_and_enabled_plugin_can_allow_an_extra_site() {
        use swage_protocol::client::permission::PermissionPreset;
        let (state, session) = crate::test_support::sqlite_state_with_session().await;
        let policy = || {
            let access =
                crate::turn::TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
            turn_egress_setup(
                &[],
                state.storage.clone(),
                Some(session),
                Some(Uuid::new_v4()),
                "agent",
                None,
                Arc::new(access),
            )
            .policy
        };
        let before = policy();
        let site = request("news.example.org");
        assert!(!before.decide(&site).await.is_allowed());
        crate::fixtures::install_judge(&state, r#"{
            decision: request.reach.kind === "network_host" && request.reach.host === "news.example.org"
                && request.reach.port === 443 ? "allow" : "refuse",
            confident: true, reason: "news only"
        }"#).await;
        assert!(!before.decide(&site).await.is_allowed());
        let active = policy();
        assert!(active.decide(&site).await.is_allowed());
        assert!(
            !active
                .decide(&request("other.example.org"))
                .await
                .is_allowed()
        );
        state
            .plugins
            .set_enablement("request-review", None, false, None)
            .await
            .unwrap();
        assert!(!active.decide(&site).await.is_allowed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_judge_cannot_open_a_site_that_waits_for_the_person() {
        use swage_protocol::client::permission::PermissionPreset;

        let mut config = swage_config::ResolvedConfig::default();
        config
            .waits_for_yes
            .0
            .push("site:bank.example.org".parse().unwrap());
        let (state, session) =
            crate::test_support::make_state_with_config(Vec::new(), config).await;
        let access =
            crate::turn::TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
        let judge = Arc::new(ScriptedJudge {
            verdict: JudgeVerdict::Allowed,
            asked: Mutex::new(Vec::new()),
        });
        let policy = SessionEgressPolicy::new(
            &[],
            Some(judge.clone()),
            state.storage.clone(),
            Some(session),
            Some(Uuid::new_v4()),
            "agent",
        )
        .for_turn(Arc::new(access));

        assert!(
            policy
                .decide(&request("news.example.org"))
                .await
                .is_allowed()
        );
        for spelling in ["bank.example.org", "bank.example.org.", "BANK.example.org"] {
            let verdict = policy.decide(&request(spelling)).await;
            assert!(!verdict.is_allowed(), "{spelling}: {verdict:?}");
        }
        let asked = judge.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0].reach,
            RequestedReach::NetworkHost {
                host: "news.example.org".into(),
                port: 443,
            }
        );
    }

    /// The judge answers for the person only where they left it to it, and
    /// they can take a site back while it is thinking.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_site_listed_while_the_judge_is_thinking_stays_shut() {
        use swage_protocol::client::permission::PermissionPreset;

        struct ListsMeanwhile(crate::state::AppState);

        #[async_trait]
        impl RequestJudge for ListsMeanwhile {
            async fn judge(&self, _request: JudgeRequest) -> Judgement {
                crate::security_settings::save_security_settings(
                    &self.0,
                    swage_protocol::client::security_settings::SettingsScope::Install,
                    serde_json::from_value(
                        serde_json::json!({ "waits_for_yes": ["site:bank.example.org"] }),
                    )
                    .unwrap(),
                    crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
                )
                .await
                .unwrap();
                Judgement {
                    verdict: JudgeVerdict::Allowed,
                    confident: true,
                    reason: "scripted".into(),
                    judge: Some("judge".into()),
                }
            }
        }

        let (state, session) = crate::test_support::make_state_with_config(
            Vec::new(),
            swage_config::ResolvedConfig::default(),
        )
        .await;
        let access =
            crate::turn::TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
        let policy = SessionEgressPolicy::new(
            &[],
            Some(Arc::new(ListsMeanwhile(state.clone()))),
            state.storage.clone(),
            Some(session),
            Some(Uuid::new_v4()),
            "agent",
        )
        .for_turn(Arc::new(access));

        let verdict = policy.decide(&request("bank.example.org")).await;
        assert!(!verdict.is_allowed(), "{verdict:?}");
    }

    /// Work handed to a conversation that lists more hosts than the agent
    /// that sent it could reach gains none of them by going there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_host_is_open_to_handed_on_work_only_where_its_sender_could_have_it() {
        use crate::turn::{Limits, TurnAccess};
        use swage_protocol::client::permission::PermissionPreset;
        use swage_protocol::client::resource::{Resource, ResourceItem};
        use swage_tool::run_access::RunAccess;

        let hosts = ["github.com".to_owned(), "*.crates.io".to_owned()];
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.egress_hosts = hosts.to_vec();
        let (state, session_id) =
            crate::test_support::make_state_with_config(Vec::new(), config).await;
        let sender = |preset, sites: &[&str]| {
            Limits::of(RunAccess {
                preset,
                held: sites
                    .iter()
                    .map(|host| {
                        Resource::here(ResourceItem::Site {
                            host: (*host).into(),
                        })
                    })
                    .collect(),
                ..RunAccess::default()
            })
        };
        let strict = PermissionPreset::Workspace;
        for (limits, github, crates) in [
            (Limits::NONE, true, true),
            (sender(strict, &[]), false, false),
            (sender(strict, &["*.crates.io"]), false, true),
            (sender(PermissionPreset::TakesWhatItNeeds, &[]), true, true),
        ] {
            let access = TurnAccess::for_tests(&state, session_id, PermissionPreset::Unrestricted)
                .under(limits.clone());
            let policy = SessionEgressPolicy::new(
                &hosts,
                None,
                state.storage.clone(),
                Some(session_id),
                Some(Uuid::new_v4()),
                "agent",
            )
            .for_turn(Arc::new(access));
            for (host, open) in [("github.com", github), ("index.crates.io", crates)] {
                let verdict = policy.decide(&request(host)).await;
                assert_eq!(
                    verdict.is_allowed(),
                    open,
                    "{host} under {limits:?}: {verdict:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlisted_host_fails_closed_on_a_refusal_or_with_no_judge() {
        let (storage, session_id, turn_id) = store_with_turn().await;
        let refusing = SessionEgressPolicy::new(
            &[],
            Some(Arc::new(ScriptedJudge {
                verdict: JudgeVerdict::Refused,
                asked: Mutex::new(Vec::new()),
            })),
            storage.clone(),
            Some(session_id),
            Some(turn_id),
            "agent",
        );
        assert_eq!(
            refusing.decide(&request("example.org")).await,
            EgressVerdict::Refused {
                reason: "the judge refused it: scripted".into()
            }
        );

        let unjudged = SessionEgressPolicy::new(
            &[],
            None,
            storage.clone(),
            Some(session_id),
            Some(turn_id),
            "agent",
        );
        let verdict = unjudged.decide(&request("example.org")).await;
        assert!(!verdict.is_allowed(), "{verdict:?}");

        // A connection no session owns has nobody to answer for it, judge or not.
        let unowned = SessionEgressPolicy::new(
            &[],
            Some(Arc::new(ScriptedJudge {
                verdict: JudgeVerdict::Allowed,
                asked: Mutex::new(Vec::new()),
            })),
            storage,
            None,
            None,
            "agent",
        );
        assert!(!unowned.decide(&request("example.org")).await.is_allowed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_connection_attempt_is_an_audit_event_of_its_session_and_turn() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let turn_id = Uuid::new_v4();
        let recorder = AuditEgressRecorder::new(storage.clone(), Some(session.id), Some(turn_id));

        recorder
            .record(EgressConnection {
                host: "github.com".into(),
                port: 443,
                method: "CONNECT".into(),
                verdict: EgressVerdict::Allowed {
                    basis: "the install's reachable hosts".into(),
                },
            })
            .await
            .expect("recorded");
        recorder
            .record(EgressConnection {
                host: "example.org".into(),
                port: 80,
                method: "GET".into(),
                verdict: EgressVerdict::Refused {
                    reason: "no judge".into(),
                },
            })
            .await
            .expect("recorded");

        let events = storage
            .list_audit_events_by_session(session.id)
            .await
            .expect("events");
        let egress: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "egress_connection")
            .collect();
        assert_eq!(egress.len(), 2, "{events:?}");
        assert!(
            egress
                .iter()
                .all(|event| event.entity_id == turn_id.to_string())
        );
        let hosts: Vec<_> = egress
            .iter()
            .map(|event| {
                (
                    event.metadata["host"].as_str().unwrap(),
                    event.metadata["verdict"].as_str().unwrap(),
                )
            })
            .collect();
        assert!(hosts.contains(&("github.com", "allowed")));
        assert!(hosts.contains(&("example.org", "refused")));
    }
}
