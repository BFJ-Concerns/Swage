use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path as RoutePath, Query, RawQuery, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::get;
use chromiumoxide::Browser;
use chromiumoxide::cdp::browser_protocol::accessibility::{EnableParams, GetFullAxTreeParams};
use chromiumoxide::cdp::browser_protocol::dom::BackendNodeId;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use swage_config::{BrowserScreenshotPolicy, BrowserToolConfig, ToolPermissionConfig};
use swage_core::{FinishReason, StreamChunk};
use swage_gateway::browser::{
    BrowserConfig, BrowserHost, BrowserObservation, BrowserTurn, RefTable, render_snapshot,
};
use swage_gateway::fixtures::ChannelProvider;
use swage_gateway::secret::{CreateSecretRequest, RotateSecretRequest, SecretManager};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SecretStore, ToolCallStore, TopicStore};
use swage_tool::permission::{PermissionConfig, check_permission};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::process::Child;
use tokio_tungstenite::tungstenite;
use tower::ServiceExt;

use crate::support::{ProcessEnvGuard, start_live_server};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

static BROWSER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_reads_an_article_without_actionable_refs() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let mut config = browser_config(&binary, temp.path(), fixture.host());
    config.max_snapshot_bytes = 700;
    let host = FixtureBrowser::new(config);

    let observation = host
        .turn("article-session")
        .navigate(&fixture.url("/article"))
        .await
        .expect("navigate to the article");
    host.shutdown().await;
    assert!(
        observation
            .refs
            .values()
            .all(|entry| entry.role == "RootWebArea")
    );
    assert!(
        observation
            .output
            .contains("Herons are long-legged wading birds."),
        "{}",
        observation.output
    );
    let full = observation.full_snapshot.expect("full article snapshot");
    assert!(full.contains("The last heron takes flight."), "{full}");
    assert_eq!(
        full.matches("Herons are long-legged wading birds.").count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_follows_contents_links_on_an_over_budget_page() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let mut config = browser_config(&binary, temp.path(), fixture.host());
    config.max_snapshot_bytes = 1_200;
    let host = FixtureBrowser::new(config);
    let browser = host.turn("article-contents");
    let article_url = fixture.url("/article-contents");

    let opened = browser.navigate(&article_url).await.expect("open article");
    assert!(opened.output.contains(r#"heading "Local wildlife""#));
    assert!(
        opened.full_snapshot.is_some(),
        "the article exceeds the budget"
    );
    let toggle = extract_ref_for_name(&opened.output, "Show contents")
        .expect("the contents control is visible in the inline snapshot");
    let (expanded, _) = browser.click(&toggle).await.expect("open contents");
    let link = extract_ref_for_name(&expanded.output, "Nesting sites")
        .expect("the contents link is visible in the inline snapshot");
    let (destination, _) = browser.click(&link).await.expect("follow contents link");
    assert_eq!(destination.url, format!("{article_url}#nests"));
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_navigate_returns_the_page_after_a_fragment_change() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let browser = host.turn("fragment-navigation");
    let url = fixture.url("/article-contents");
    let opened = browser.navigate(&url).await.expect("open article");
    let toggle = extract_ref_for_name(&opened.output, "Show contents").expect("contents toggle");
    browser.click(&toggle).await.expect("show the contents");

    for fragment in ["#nests", "#other"] {
        let address = format!("{url}{fragment}");
        let observation = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            browser.navigate(&address),
        )
        .await
        .expect("fragment navigation should return promptly")
        .expect("open the fragment");
        assert_eq!(observation.url, address);
        assert_eq!(observation.title, "Local wildlife");
        assert!(observation.output.contains(r#"heading "Local wildlife""#));
        assert!(extract_ref_for_name(&observation.output, "Nesting sites").is_some());
    }
    let loaded = browser
        .navigate(&fixture.url("/article"))
        .await
        .expect("open a new document after the fragment moves");
    assert_eq!(loaded.title, "Herons");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_records_the_snapshot_policy_once_per_session() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("temporary gateway root");
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser_config(&binary, temp.path(), fixture.host());
    config.runtime.tools.browser.max_snapshot_bytes = 1_200;
    let location = "browser.snapshot_priority";
    config.experimentation.locations.insert(
        location.into(),
        swage_config::model::ExperimentLocationConfig {
            forced_variant: Some("interactive".into()),
            ..Default::default()
        },
    );
    let (navigate_tx, navigate_rx) = tokio::sync::mpsc::channel(2);
    let (snapshot_tx, snapshot_rx) = tokio::sync::mpsc::channel(2);
    let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(2);
    for (tool, arguments, tx) in [
        (
            "browser_navigate",
            json!({"url": fixture.url("/article-contents")}),
            navigate_tx,
        ),
        ("browser_snapshot", json!({}), snapshot_tx),
    ] {
        tx.try_send(StreamChunk::ToolUse {
            call_id: tool.into(),
            name: tool.into(),
            arguments,
        })
        .unwrap();
        tx.try_send(StreamChunk::Done {
            finish_reason: None,
        })
        .unwrap();
    }
    reply_tx
        .try_send(StreamChunk::Delta {
            content: "Done".into(),
        })
        .unwrap();
    reply_tx
        .try_send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .unwrap();
    drop(reply_tx);
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(ChannelProvider::new(
            "browser-channel-model",
            vec![navigate_rx, snapshot_rx, reply_rx],
        )),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(
            swage_gateway::tool::browser::browser_tools(None),
        ),
        None,
        temp.path().to_path_buf(),
    );
    let host = state.browser_host_for_tests().await.unwrap();
    let router = build_router(state.clone());
    let (status, session) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "{session}");
    let session_id = session["id"].as_str().unwrap().parse().unwrap();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    swage_gateway::turn::process_turn(
        &state,
        session_id,
        None,
        "Open the article and read it",
        tx,
        Arc::new(tokio::sync::Mutex::new(
            swage_gateway::subscription::SubscriptionState::new(true),
        )),
        None,
    )
    .await
    .expect("browser turn");

    use swage_protocol::client::websocket::ServerEvent;
    let mut browser_results = 0;
    let mut completed_turn = None;
    while let Ok(event) = events.try_recv() {
        match event {
            ServerEvent::ToolEnd { result, tool, .. }
                if matches!(tool.as_str(), "browser_navigate" | "browser_snapshot") =>
            {
                assert!(result["full_snapshot"].is_string(), "{result}");
                let output = result["output"].as_str().unwrap();
                assert!(output.contains("Local wildlife"), "{result}");
                assert!(!result.to_string().contains("interactive"), "{result}");
                browser_results += 1;
            }
            ServerEvent::TurnComplete { turn_id, .. } => completed_turn = Some(turn_id),
            _ => {}
        }
    }
    assert_eq!(browser_results, 2);
    let selections = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(session_id),
            entity_kind: Some("experiment_location".into()),
            entity_id: Some(location.into()),
            event_kind: Some("variant_selected".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].metadata["variant"], "interactive");
    assert_eq!(selections[0].metadata["reason"], "forced");
    assert_eq!(
        selections[0].metadata["turn_id"],
        json!(completed_turn.unwrap())
    );
    host.shutdown().await;
}

/// A server on 127.0.0.1 whose pages send the browser on to `localhost`:
/// `/away` redirects there, and `/form` posts a field there. `/landing`
/// counts the requests that reach it and shows what was posted.
struct CrossSiteFixture {
    port: u16,
    landed: Arc<std::sync::atomic::AtomicUsize>,
    release_input: Arc<tokio::sync::Notify>,
    shutdown: CancellationToken,
}

impl CrossSiteFixture {
    async fn spawn() -> Self {
        use std::sync::atomic::AtomicUsize;
        let landed = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind cross-site fixture");
        let port = listener
            .local_addr()
            .expect("cross-site fixture address")
            .port();
        let counter = Arc::clone(&landed);
        let release_input = Arc::new(tokio::sync::Notify::new());
        let land = move |body: String| {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Html(format!(
                    "<title>Landing</title><main><p>Landed with {body}.</p></main>"
                ))
            }
        };
        let app = Router::new()
            .route(
                "/away",
                get(move || async move {
                    Redirect::temporary(&format!("http://localhost:{port}/landing"))
                }),
            )
            .route("/to-late-question", get(move || async move {
                Redirect::temporary(&format!("http://93.184.216.34:{port}/late-question"))
            }))
            .route("/late-question", get(|| async {
                // Let the approved navigation enter its document load wait.
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                Html("<script>alert('Continue reading?')</script><main>Article</main>")
            }))
            .route("/public-redirect", get(|| async {
                Redirect::temporary("https://1.1.1.1/landing")
            }))
            .route("/within", get(|| async { Redirect::temporary("/form") }))
            .route(
                "/form",
                get(move || async move {
                    Html(format!(
                        r#"<title>Form</title><main><form method="post" action="http://localhost:{port}/landing"><input type="hidden" name="proof" value="preset-review"><button type="submit">Send</button></form></main>"#
                    ))
                }),
            )
            .route("/open-later", get(|| async {
                Html(r#"<button onclick="open('/window-later', '_blank', 'width=400,height=300')">Private</button>
                         <button onclick="open('/window-later?public', '_blank', 'width=400,height=300')">Public</button>"#)
            }))
            .route("/window-later", get(move || async move {
                Html(format!(r#"<script>fetch('/hold-input').then(() => {{
                    location.href = location.search ? 'https://1.1.1.1/landing' : 'http://localhost:{port}/landing';
                }})</script>"#))
            }))
            .route(
                "/later",
                get(move || async move {
                    Html(format!(
                        r#"<title>Later</title><main><p>Moving on soon.</p></main>
                        <script>setTimeout(() => {{
                            Object.defineProperty(document, "title", {{
                                configurable: true,
                                get() {{
                                    delete document.title;
                                    throw new Error("the first title read fails");
                                }}
                            }});
                            location.href = "http://localhost:{port}/landing";
                        }}, 1500);</script>"#
                    ))
                }),
            )
            .route(
                "/child-form",
                get(move || async move {
                    Html(format!(
                        r#"<title>Child form</title><main><iframe title="Result" name="result"></iframe><form method="post" target="result" action="http://localhost:{port}/landing"><button type="submit">Send to frame</button></form></main>"#
                    ))
                }),
            )
            .route(
                "/opens-question",
                get(move || async move {
                    Html(format!(
                        r#"<button onclick="open('http://localhost:{port}/question', 'other', 'width=400,height=300')">Open question</button>
                            <button onclick="open('http://localhost:{port}/close-after', 'other', 'width=400,height=300')">Open briefly</button>
                            <button onclick="open('http://localhost:{port}/inline', 'other', 'width=400,height=300')">Open inline</button>
                            <button onclick="open('http://localhost:{port}/empty-frame', 'other', 'width=400,height=300')">Open empty frame</button>
                            <a target="_blank" rel="noopener" href="http://localhost:{port}/question">Open apart</a>"#
                    ))
                }),
            )
            .route("/with-widget", get(move || async move {
                Html(format!(r#"<iframe width="300" height="250" src="http://localhost:{port}/widget"
                    onload="document.querySelector('h1').textContent='Ready'"></iframe><h1>Loading</h1>"#))
            }))
            .route("/widget", get(|| async {
                Html(r#"<button style="width:240px;height:180px" onclick="fetch('/hold-input').then(() => {
                    const w = open('', '_blank', 'width=400,height=300');
                    w.prompt('Widget asks?');
                })">Ask</button>"#)
            }))
            .route("/empty-frame", get(|| async {
                Html(r#"<iframe></iframe><script>setTimeout(() => frames[0].alert('We use cookies.'), 600)</script>"#)
            }))
            .route("/inline", get(|| async {
                Html(r#"<iframe srcdoc="<script>setTimeout(() => alert('We use cookies.'), 600)</script>"></iframe>"#)
            }))
            .route("/embed-question", get(move || async move {
                Html(format!(r#"<iframe src="http://localhost:{port}/question"></iframe>"#))
            }))
            .route("/delayed-click", get(move || async move {
                Html(format!(r#"<button onclick="open('http://localhost:{port}/interrupt', '_blank', 'width=400,height=300')">Open window</button>
                    <button onclick="const req=new XMLHttpRequest(); req.open('POST','/wait-click',false); req.send()">Wait</button>"#))
            }))
            .route("/wait-click", axum::routing::post({
                let release = release_input.clone();
                move || async move {
                    release.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(12)).await;
                    "done"
                }
            }))
            .route("/two-boxes", get(move || async move {
                Html(format!(r#"<button onclick="open('http://localhost:{port}/interrupt', '_blank', 'width=400,height=300')">Open window</button>
                    <button onclick="document.body.textContent='Answer: '+prompt('Name?', 'Ada')">Name</button>"#))
            }))
            .route("/interrupt", get(|| async {
                Html(r#"<script>fetch('/hold-input').then(() => alert('Interrupt'))</script>"#)
            }))
            .route("/asks-again", get(move || async move {
                Html(format!(r#"<button onclick="open('http://localhost:{port}/ask-first', '_blank', 'width=400,height=300')">Stay</button>
                    <button onclick="open('http://localhost:{port}/ask-first?close', '_blank', 'width=400,height=300')">Close</button>
                    <button onclick="open('http://localhost:{port}/ask-first?again', '_blank', 'width=400,height=300')">Again</button>
                    <script>onmessage = () => alert('Second question')</script>"#))
            }))
            .route("/asks-privately", get(move || async move {
                Html(format!(r#"<button onclick="open('/ask-first?close', '_blank', 'width=400,height=300')">Close</button>
                    <button onclick="open('/ask-first', '_blank', 'width=400,height=300')">Stay</button>
                    <iframe></iframe><script>
                    frames[0].location = location.search
                        ? 'http://localhost:{port}/private-question'
                        : 'data:text/html,%3Cscript%3Eonmessage=()=>prompt("Private question")%3C/script%3E';
                    onmessage = () => frames[0].postMessage('ask', '*');
                    </script>"#))
            }))
            .route("/private-question", get(|| async {
                Html(r#"<script>onmessage = () => prompt("Private question")</script>"#)
            }))
            .route("/ask-first", get(|| async {
                Html(r#"<script>setTimeout(() => {
                    alert('First question');
                    if (location.search === '?again') return alert('Second question');
                    opener.postMessage('answered', '*');
                    if (location.search) close();
                }, 600)</script>"#)
            }))
            .route("/close-after", get(|| async {
                Html(r#"<title>Question</title><script>setTimeout(() => { alert('We use cookies.'); close(); }, 600)</script>"#)
            }))
            .route("/question", get({
                let requests = Arc::clone(&landed);
                move || {
                    requests.fetch_add(1, Ordering::SeqCst);
                    async { Html(r#"<title>Question</title><script>setTimeout(() => alert('We use cookies.'), 600)</script>"#) }
                }
            }))
            .route(
                "/to-embed",
                get(|| async {
                    Html(r#"<title>Contents</title><main><a href="/embed">Open the article</a></main>"#)
                }),
            )
            .route(
                "/embed",
                get(move || async move {
                    Html(format!(
                        r#"<title>Article</title><main><p>The article itself.</p><iframe title="Result" name="result" src="http://localhost:{port}/landing"></iframe><form method="post" target="result" action="http://localhost:{port}/landing"><button type="submit">Send to frame</button></form></main>"#
                    ))
                }),
            )
            .route(
                "/post-and-leave",
                get(move || async move {
                    Html(format!(
                        r#"<title>Post and leave</title><main><iframe title="Result" name="result"></iframe><form method="post" target="result" action="http://localhost:{port}/landing"></form><button type="button" onclick="document.forms[0].submit(); setTimeout(() => {{ location.href = '/form'; }}, 300);">Send and leave</button></main>"#
                    ))
                }),
            )
            .route(
                "/pending-input",
                get(|| async {
                    Html(r#"<title>Pending input</title><main>
                        <script>function wait() { const req = new XMLHttpRequest(); req.open('POST', '/hold-input', false); req.send('started'); }</script>
                        <button onclick="wait()">Send</button>
                        <label>Name <input oninput="this.oninput=null; wait()"></label></main>"#)
                }),
            )
            .route(
                "/hold-input",
                {
                    let landed = Arc::clone(&landed);
                    let release_input = Arc::clone(&release_input);
                    let hold = move || {
                        let landed = Arc::clone(&landed);
                        let release_input = Arc::clone(&release_input);
                        async move {
                            landed.fetch_add(1, Ordering::SeqCst);
                            release_input.notified().await;
                            "input released"
                        }
                    };
                    get(hold.clone()).post(hold)
                },
            )
            .route(
                "/landing",
                get({
                    let land = land.clone();
                    move || land(String::from("nothing"))
                })
                .post(move |body: String| land(body)),
            );
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
                .expect("cross-site fixture");
        });
        Self {
            port,
            landed,
            release_input,
            shutdown,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn landed(&self) -> usize {
        self.landed.load(Ordering::SeqCst)
    }
}

impl Drop for CrossSiteFixture {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// The call policy of an attended turn in an unrestricted session.
fn unrestricted() -> swage_tool::session_policy::TurnCallPolicy {
    swage_tool::session_policy::TurnCallPolicy {
        session: swage_tool::session_policy::SessionPolicy {
            preset: swage_protocol::client::permission::PermissionPreset::Unrestricted,
            ask_before_changes: false,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        },
        attendance: swage_tool::session_policy::TurnAttendance::Attended,
        sandboxed: false,
    }
}

/// The hosts and addresses a page asked about, in order.
type AskedSites = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// Answer each site request with `outcome`, keeping the hosts asked about.
fn answer_sites(
    outcome: Result<(), String>,
) -> (
    tokio::sync::mpsc::UnboundedSender<swage_gateway::browser::SiteRequest>,
    AskedSites,
) {
    let (asker, mut requests) =
        tokio::sync::mpsc::unbounded_channel::<swage_gateway::browser::SiteRequest>();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            seen.lock()
                .expect("asked sites")
                .push((request.host.clone(), request.url.clone()));
            request.answer(outcome.clone());
        }
    });
    (asker, asked)
}

/// A click that opens a page holding a frame on a site not allowed is the
/// page opened: the frame is left out and told as a note. A form posted into
/// a frame is what the click itself started, so refusing it fails the click,
/// and the error says where the page is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_frame_fails_the_click_that_posts_into_it_and_not_the_one_that_opens_its_page() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let turn = host.turn("embedded-frame");
    let (asker, asked) = answer_sites(Err("refused here".into()));
    let _hold = host.hold_sites("embedded-frame", asker, true, unrestricted());

    let contents = turn
        .navigate(&fixture.url("/to-embed"))
        .await
        .expect("open the page with the link");
    let open = extract_ref_for_name(&contents.output, "Open the article").expect("link ref");
    let (article, audit) = turn
        .click(&open)
        .await
        .expect("a frame the opened page holds does not fail the click");
    assert_eq!(article.url, fixture.url("/embed"));
    assert!(audit.navigated);
    assert!(
        article.output.contains("The article itself."),
        "{}",
        article.output
    );
    assert!(
        article.output.starts_with(
            "A frame in the page tried to open localhost and was stopped: refused here"
        ),
        "{}",
        article.output
    );
    assert_eq!(asked.lock().unwrap().len(), 1, "the frame was asked about");
    assert_eq!(fixture.landed(), 0, "the frame's site was not reached");

    // The same page's form, posted into the frame that was refused.
    let send = extract_ref_for_name(&article.output, "Send to frame").expect("submit ref");
    let error = turn
        .click(&send)
        .await
        .expect_err("a form posted into the frame is stopped");
    assert!(
        error.to_string().contains("the page stayed where it was"),
        "{error}"
    );
    assert_eq!(fixture.landed(), 0);

    // And posted into the frame once its own document has loaded, as it does
    // where the page was opened by its address.
    let article = turn
        .navigate(&fixture.url("/embed"))
        .await
        .expect("open the article by its address");
    let loaded = fixture.landed();
    assert_eq!(loaded, 1, "the frame loaded with the page");
    let send = extract_ref_for_name(&article.output, "Send to frame").expect("submit ref");
    let error = turn
        .click(&send)
        .await
        .expect_err("a form posted into a loaded frame is stopped");
    assert!(
        error
            .to_string()
            .contains("a frame in the page could not open localhost: refused here"),
        "{error}"
    );
    assert_eq!(fixture.landed(), loaded, "the form did not reach the site");

    // A page that posts into its frame and then moves on has still had its
    // submission refused, and is not where it was.
    let page = turn
        .navigate(&fixture.url("/post-and-leave"))
        .await
        .expect("open the page that posts and leaves");
    let send = extract_ref_for_name(&page.output, "Send and leave").expect("button ref");
    let error = turn
        .click(&send)
        .await
        .expect_err("the refused submission fails the click though the page moved")
        .to_string();
    assert!(
        error.contains(&format!("the page is now at {}", fixture.url("/form"))),
        "{error}"
    );
    assert!(!error.contains("stayed where it was"), "{error}");
    assert_eq!(fixture.landed(), loaded);
    host.shutdown().await;

    // Where the frame's site is allowed, the form reaches it.
    let temp = TempDir::new().expect("temporary browser root");
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let turn = host.turn("allowed-frame");
    let article = turn
        .navigate(&fixture.url("/embed"))
        .await
        .expect("open the article");
    let loaded = fixture.landed();
    let send = extract_ref_for_name(&article.output, "Send to frame").expect("submit ref");
    turn.click(&send)
        .await
        .expect("a form posted into an allowed frame goes on");
    assert_eq!(fixture.landed(), loaded + 1, "the form reached the site");
    host.shutdown().await;
}

/// A page goes on to another site only once that site is decided: a
/// redirect or a form's POST waits, unsent, while the running call decides,
/// and a refusal fails it with no request reaching the site.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_going_on_to_another_site_waits_for_its_decision() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let landing = format!("http://localhost:{}/landing", fixture.port);
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));

    // A refused redirect is never sent.
    let (asker, asked) = answer_sites(Err("refused here".into()));
    let hold = host.hold_sites("cross-site", asker, true, unrestricted());
    let error = host
        .turn("cross-site")
        .navigate(&fixture.url("/away"))
        .await
        .expect_err("the refused redirect fails the navigation");
    assert!(error.to_string().contains("refused here"), "{error}");
    assert_eq!(
        asked.lock().unwrap().clone(),
        vec![("localhost".to_string(), landing.clone())]
    );
    assert_eq!(fixture.landed(), 0, "no request reached the site");
    drop(hold);

    // A form's submission is held the same way when a click starts it.
    let (asker, asked) = answer_sites(Err("refused here".into()));
    let _hold = host.hold_sites("cross-site", asker, true, unrestricted());
    let form = host
        .turn("cross-site")
        .navigate(&fixture.url("/form"))
        .await
        .expect("the form's own site is configured");
    let send = extract_ref_for_name(&form.output, "Send").expect("send button ref");
    let error = host
        .turn("cross-site")
        .click(&send)
        .await
        .expect_err("a refused submission fails the click");
    assert_eq!(
        asked.lock().unwrap().len(),
        1,
        "the submission was asked about"
    );
    assert!(error.to_string().contains("refused here"), "{error}");
    assert_eq!(fixture.landed(), 0);

    // A submission into a child frame meets the same checks while the
    // action runs.
    let form = host
        .turn("cross-site")
        .navigate(&fixture.url("/child-form"))
        .await
        .expect("open the form that posts into a child frame");
    let send =
        extract_ref_for_name(&form.output, "Send to frame").expect("child-frame submit button");
    let error = host
        .turn("cross-site")
        .click(&send)
        .await
        .expect_err("an action cannot submit to a blocked child-frame destination");
    assert!(error.to_string().contains("localhost"), "{error}");
    assert_eq!(fixture.landed(), 0);
    host.shutdown().await;

    // Where no site policy applies, each hop still meets the address checks.
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    host.turn("cross-site")
        .navigate(&fixture.url("/away"))
        .await
        .expect_err("the address checks refuse the redirect");
    assert_eq!(fixture.landed(), 0);
    host.shutdown().await;

    // A request let go on is the page's own: a form's POST arrives with its
    // body, and a site on this machine needs no more than that decision.
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let (asker, _) = answer_sites(Ok(()));
    let _hold = host.hold_sites("cross-site", asker, true, unrestricted());
    let form = host
        .turn("cross-site")
        .navigate(&fixture.url("/form"))
        .await
        .unwrap();
    let send = extract_ref_for_name(&form.output, "Send").expect("send button ref");
    let (after, _) = host
        .turn("cross-site")
        .click(&send)
        .await
        .expect("click send");
    assert!(
        after.output.contains("Landed with proof=preset-review"),
        "{}",
        after.output
    );
    assert_eq!(fixture.landed(), 1);
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_browser_call_keeps_the_action_that_landed_on_the_page() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let scope = storage.general_scope().await.unwrap();
    let session = swage_storage::SessionStore::create_session(
        storage.as_ref(),
        swage_storage::fixtures::new_session(scope.id),
    )
    .await
    .unwrap();
    let turn = Arc::new(host.turn(&session.id.to_string()));
    let form = turn.navigate(&fixture.url("/form")).await.unwrap();
    let send = extract_ref_for_name(&form.output, "Send").unwrap();
    let tools = swage_gateway::tool::browser::browser_tools(Some(turn));
    let act = tools
        .iter()
        .find(|tool| tool.name() == "browser_act")
        .unwrap();
    // The agent's context for the call, which the agent settles a call
    // cut short from.
    let base =
        swage_agent::context::AgentToolContext::new("agent", session.id.to_string(), temp.path())
            .with_call_id("submit-form")
            .with_turn_id(uuid::Uuid::new_v4());
    let (ws, _) = tokio::sync::mpsc::unbounded_channel();
    let ctx = swage_gateway::tool_executor::GatewayToolContext::new(&base, ws, storage.clone());

    {
        let call = act.execute(json!({"action": "click", "ref": send}), &ctx);
        tokio::pin!(call);
        let request_landed = async {
            while fixture.landed() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // Give Chromium time to commit the fixture's response while
            // the tool is still in its page-settling pause.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        tokio::select! {
            biased;
            result = &mut call => panic!("call ended before cancellation: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), request_landed) => {
                result.expect("form submission reached its server");
            }
        }
    }

    let event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let mut events = storage
                .list_audit_events_by_session(session.id)
                .await
                .unwrap();
            if !events.is_empty() {
                assert_eq!(events.len(), 1);
                break events.pop().unwrap();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the cancelled call's landed action is recorded");
    assert_eq!(event.event_kind, "browser_click");
    assert_eq!(event.metadata["call_id"], "submit-form");
    assert_eq!(event.metadata["turn_id"], base.turn_id.unwrap().to_string());
    assert_eq!(event.metadata["target_name"], "Send");
    assert_eq!(event.metadata["outcome"], "stopped");
    assert_eq!(event.metadata["navigated"], true);
    assert_eq!(event.metadata["url_before"], fixture.url("/form"));
    assert!(
        event.metadata["url_after"]
            .as_str()
            .unwrap()
            .contains("localhost")
    );
    assert!(
        event.summary.ends_with("127.0.0.1 (stopped)"),
        "{}",
        event.summary
    );
    assert!(event.metadata["artifacts"]["full_snapshot"].is_null());
    assert_eq!(fixture.landed(), 1);
    // The call's own account of what it did, which its cut-short result
    // carries into the conversation, names the target and the landing.
    let account = base
        .progress
        .account()
        .expect("the cut-short click reports");
    assert!(
        account.starts_with(&format!(
            "clicked button \"Send\" on {}; the browser then reached ",
            fixture.url("/form")
        )),
        "{account}"
    );
    assert!(account.contains("localhost"), "{account}");

    let navigate = tools
        .iter()
        .find(|tool| tool.name() == "browser_navigate")
        .unwrap();
    let snapshot = tools
        .iter()
        .find(|tool| tool.name() == "browser_snapshot")
        .unwrap();
    navigate
        .execute(json!({"url": fixture.url("/form")}), &ctx)
        .await
        .unwrap();
    snapshot.execute(json!({}), &ctx).await.unwrap();
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let opened = events
        .iter()
        .find(|event| event.event_kind == "browser_navigate")
        .unwrap();
    let observed = events
        .iter()
        .find(|event| event.event_kind == "browser_snapshot")
        .unwrap();
    assert!(opened.summary.starts_with("opened "));
    assert_eq!(opened.metadata["navigated"], true);
    assert_eq!(opened.metadata["outcome"], "completed");
    assert!(observed.summary.starts_with("observed "));
    assert_eq!(observed.metadata["navigated"], false);

    act.execute(json!({"action": "scroll", "direction": "down"}), &ctx)
        .await
        .unwrap();
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let scroll = events
        .iter()
        .find(|event| event.event_kind == "browser_scroll")
        .unwrap();
    assert!(
        scroll.summary.starts_with("scrolled "),
        "{}",
        scroll.summary
    );
    let pending = navigate
        .execute(json!({"url": fixture.url("/pending-input")}), &ctx)
        .await
        .unwrap();
    let send = extract_ref_for_name(pending["output"].as_str().unwrap(), "Send").unwrap();
    {
        let call = act.execute(json!({"action": "click", "ref": send}), &ctx);
        tokio::pin!(call);
        let request_landed = async {
            while fixture.landed() == 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            biased;
            result = &mut call => panic!("the command replied while its request was held: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), request_landed) => {
                result.expect("Chromium delivered the input before replying to the tool");
            }
        }
    }
    let unacknowledged = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let events = storage
                .list_audit_events_by_session(session.id)
                .await
                .unwrap();
            if let Some(event) = events.into_iter().find(|event| {
                event.event_kind == "browser_click"
                    && event.metadata["url_before"] == fixture.url("/pending-input")
            }) {
                break event;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    fixture.release_input.notify_one();
    let unacknowledged =
        unacknowledged.expect("input is recorded even though its reply was dropped");
    assert_eq!(unacknowledged.metadata["acknowledged"], false);
    assert_eq!(unacknowledged.metadata["outcome"], "stopped");
    assert!(unacknowledged.summary.starts_with("attempted to click"));
    assert!(unacknowledged.metadata["navigated"].is_null());
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_and_stopped_navigations_audit_the_request_separately_from_the_page() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let scope = storage.general_scope().await.unwrap();
    let session = swage_storage::SessionStore::create_session(
        storage.as_ref(),
        swage_storage::fixtures::new_session(scope.id),
    )
    .await
    .unwrap();
    let base = swage_tool::context::MockToolContext::new("agent", session.id.to_string());
    let turn = Arc::new(host.turn(&base.session_id));
    let tools = swage_gateway::tool::browser::browser_tools(Some(Arc::clone(&turn)));
    let navigate = tools
        .iter()
        .find(|tool| tool.name() == "browser_navigate")
        .unwrap();
    let (ws, _) = tokio::sync::mpsc::unbounded_channel();
    let mut policy = unrestricted();
    policy.session.preset = swage_protocol::client::permission::PermissionPreset::Workspace;
    policy.attendance = swage_tool::session_policy::TurnAttendance::Unattended;
    let ctx = swage_gateway::tool_executor::GatewayToolContext::new(&base, ws, storage.clone())
        .with_call_policy(Some(policy));

    let requested = fixture.url("/away");
    navigate
        .execute(json!({"url": &requested}), &ctx)
        .await
        .expect_err("the navigation's redirect is refused");
    let failed = wait_for_navigation_audit(&storage, session.id, "failed", &requested).await;
    assert_eq!(
        failed.summary,
        format!("attempted to open {requested} (failed)")
    );
    assert_eq!(failed.metadata["url_requested"], requested);
    assert_eq!(failed.metadata["url_before"], "about:blank");
    assert!(failed.metadata["url_after"].is_null());

    let form = fixture.url("/form");
    let within = fixture.url("/within");
    navigate
        .execute(json!({"url": &within}), &ctx)
        .await
        .unwrap();
    let completed = wait_for_navigation_audit(&storage, session.id, "completed", &within).await;
    assert_eq!(completed.summary, format!("opened {form}"));
    assert_eq!(completed.metadata["url_requested"], within);
    assert_eq!(completed.metadata["url_after"], form);
    storage
        .registered_secret_values()
        .replace(vec!["fixture-token".into()]);
    let requested = fixture.url("/hold-input?q=1+2&token=fixture-token");
    {
        let call = navigate.execute(json!({"url": &requested}), &ctx);
        tokio::pin!(call);
        let request_landed = async {
            while fixture.landed() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = &mut call => panic!("navigation returned while the fixture held it: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), request_landed) => {
                result.expect("the navigation reached the fixture");
            }
        }
    }
    fixture.release_input.notify_one();
    let redacted = requested.replace("fixture-token", swage_core::REDACTED_SECRET);
    let stopped = wait_for_navigation_audit(&storage, session.id, "stopped", &redacted).await;
    assert_eq!(
        stopped.summary,
        format!("attempted to open {redacted} (stopped)")
    );
    assert_eq!(stopped.metadata["url_requested"], redacted);
    assert_eq!(stopped.metadata["url_before"], form);
    assert!(stopped.metadata["url_after"].is_null());
    assert_eq!(stopped.metadata["acknowledged"], false);

    let landing = fixture.url("/landing");
    {
        let call = navigate.execute(json!({"url": &landing}), &ctx);
        tokio::pin!(call);
        let committed = async {
            while fixture.landed() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // Let the fixture's document load while the call is still
            // waiting in its one-second page-settling pause.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        };
        tokio::select! {
            result = &mut call => panic!("navigation returned before the settling pause: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), committed) => {
                result.expect("the navigation reached its landing page");
            }
        }
    }
    let settled = wait_for_navigation_audit(&storage, session.id, "stopped", &landing).await;
    assert_eq!(settled.metadata["acknowledged"], true);
    assert_eq!(settled.metadata["navigated"], true);
    assert_eq!(settled.metadata["url_after"], landing);
    assert_eq!(settled.summary, format!("opened {landing} (stopped)"));
    host.shutdown().await;
}

async fn wait_for_navigation_audit(
    storage: &SqliteStorage,
    session: uuid::Uuid,
    outcome: &str,
    requested: &str,
) -> swage_storage::AuditEvent {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let events = storage
                .list_audit_events_by_session(session)
                .await
                .expect("read the session audit");
            if let Some(event) = events.into_iter().find(|event| {
                event.event_kind == "browser_navigate"
                    && event.metadata["outcome"] == outcome
                    && event.metadata["url_requested"] == requested
            }) {
                break event;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the navigation is recorded")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_screenshot_belongs_to_the_action_before_a_queued_navigation() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let mut config = browser_config_with_screenshots(
        &binary,
        temp.path(),
        "127.0.0.1".into(),
        BrowserScreenshotPolicy::default(),
    );
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let turn = Arc::new(host.turn("screenshot-session"));
    let form_url = fixture.url("/form");
    let form = turn.navigate(&form_url).await.unwrap();
    let send = extract_ref_for_name(&form.output, "Send").unwrap();
    let tools = swage_gateway::tool::browser::browser_tools(Some(Arc::clone(&turn)));
    let act = tools
        .iter()
        .find(|tool| tool.name() == "browser_act")
        .unwrap();
    let mut ctx = swage_tool::context::MockToolContext::new("agent", "screenshot-session");
    ctx.working_directory = temp.path().to_owned();
    let submit = act.execute(json!({"action": "click", "ref": send}), &ctx);
    let next = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while fixture.landed() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the form submission reached its server");
        turn.navigate(&form_url).await.unwrap()
    };
    let (submit, next) = tokio::join!(submit, next);
    let submit = submit.unwrap();
    assert_eq!(submit["title"], "Landing");
    assert_eq!(next.title, "Form");
    let path = submit["images"][0]["path"]
        .as_str()
        .expect("a screenshot was saved");
    let screenshot = std::fs::read(temp.path().join(path)).unwrap();
    let form_screenshot = turn.screenshot_after_action().await.unwrap().unwrap();
    assert_ne!(
        screenshot, form_screenshot,
        "the submit screenshot shows the later form"
    );
    host.shutdown().await;
}

/// A site refused, or left unanswered, leaves the page on the document it
/// had: a navigation's redirect, a form's submission and a navigation the
/// page starts by itself once no call is running all fail without
/// Chromium's error page taking the document's place, and each says what
/// happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_refused_or_unanswered_leaves_the_page_as_it_was() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let turn = host.turn("kept-page");
    let form_url = fixture.url("/form");
    turn.navigate(&form_url).await.expect("open the form");
    let within = std::time::Duration::from_secs(10);

    // A refused redirect ends the navigation promptly, on the form.
    let (asker, _) = answer_sites(Err("refused here".into()));
    let hold = host.hold_sites("kept-page", asker, true, unrestricted());
    let error = tokio::time::timeout(within, turn.navigate(&fixture.url("/away")))
        .await
        .expect("a refused redirect does not wait out Chromium's deadline")
        .expect_err("the refused redirect fails the navigation");
    assert!(error.to_string().contains("stayed where it was"), "{error}");
    let page = turn.snapshot().await.expect("read the page");
    assert_eq!(page.url, form_url, "the page is still the form");
    drop(hold);

    // A refused submission leaves the form in place.
    let send = extract_ref_for_name(&page.output, "Send").expect("send button ref");
    let (asker, _) = answer_sites(Err("refused here".into()));
    let hold = host.hold_sites("kept-page", asker, true, unrestricted());
    tokio::time::timeout(within, turn.click(&send))
        .await
        .expect("a refused submission ends promptly")
        .expect_err("the refused submission fails the click");
    let page = turn.snapshot().await.expect("read the page");
    assert_eq!(page.url, form_url);
    assert!(extract_ref_for_name(&page.output, "Send").is_some());
    drop(hold);

    // A question that runs out of time is told as unanswered, and the page
    // stays on the form.
    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let hold = host.hold_sites("kept-page", asker, true, unrestricted());
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            swage_gateway::browser::SiteRequest::unanswered(request);
        }
    });
    let error = tokio::time::timeout(within, turn.navigate(&fixture.url("/away")))
        .await
        .expect("an unanswered redirect ends promptly")
        .expect_err("the unanswered redirect fails the navigation");
    assert!(error.to_string().contains("nobody answered"), "{error}");
    assert!(!error.to_string().contains("cancelled"), "{error}");
    drop(hold);

    // With no call running, the page's own navigation to an undecided site
    // is refused, the page stays, and the next read says so.
    let later_url = fixture.url("/later");
    let (asker, _) = answer_sites(Err("not asked".into()));
    let hold = host.hold_sites("kept-page", asker, true, unrestricted());
    turn.navigate(&later_url)
        .await
        .expect("open the page that moves on");
    drop(hold);
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let (asker, _) = answer_sites(Err("this call was refused".into()));
    let hold = host.hold_sites("kept-page", asker, true, unrestricted());
    let error = tokio::time::timeout(within, turn.navigate(&fixture.url("/away")))
        .await
        .expect("the redirect fails promptly")
        .expect_err("the redirect is refused");
    let model_error = swage_agent::agent::format_tool_error_for_model(&error);
    assert!(
        model_error.contains("this call was refused"),
        "{model_error}"
    );
    assert!(!model_error.contains("browser_hosts"), "{model_error}");
    drop(hold);

    let unreadable = turn
        .snapshot()
        .await
        .expect_err("the first title read fails");
    assert!(unreadable.to_string().contains("title"), "{unreadable}");
    let page = turn.snapshot().await.expect("read the page");
    assert_eq!(page.url, later_url);
    assert!(page.output.contains("Moving on soon"), "{}", page.output);
    assert!(page.output.contains("localhost"), "{}", page.output);
    assert!(page.output.contains("browser_hosts"), "{}", page.output);
    assert!(!page.output.contains("browser_navigate"), "{}", page.output);
    let next = turn.snapshot().await.expect("read again");
    assert!(!next.output.contains("browser_hosts"), "{}", next.output);
    assert_eq!(fixture.landed(), 0, "nothing reached the refused site");
    host.shutdown().await;
}

/// A window can move on after the click has finished. Only a public
/// destination can be opened by asking permission in another call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_moving_between_calls_offers_only_a_decision_that_can_help() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    for (button, destination, public) in [
        ("Private", "localhost", false),
        ("Public", "https://1.1.1.1/landing", true),
    ] {
        let turn = host.turn(button);
        let (asker, asked) = answer_sites(Err("unexpected question".into()));
        let hold = host.hold_sites(button, asker, true, unrestricted());
        let page = turn
            .navigate(&fixture.url("/open-later"))
            .await
            .expect("open page");
        click_on(&turn, &page.output, button).await;
        drop(hold);
        fixture.release_input.notify_one();
        let report = soon("the window's navigation", async {
            loop {
                let read = turn.snapshot().await.expect("read the opener");
                if read.output.contains(destination) {
                    break read;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await;
        assert_eq!(report.url, page.url);
        assert_eq!(
            report.output.contains("browser_hosts"),
            !public,
            "{}",
            report.output
        );
        assert_eq!(
            report.output.contains("browser_navigate"),
            public,
            "{}",
            report.output
        );
        assert!(asked.lock().expect("questions").is_empty());
    }
    assert_eq!(fixture.landed(), 2, "only the two waits reached the server");
    host.shutdown().await;
}

/// A `browser_navigate` given up with its turn — its site question run out
/// of time or the turn stopped while it was open — does not hold the next
/// navigation back, and that navigation is told what became of the site.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_navigation_given_up_with_its_turn_lets_the_next_start_at_once() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let turn = host.turn("given-up");
    let form_url = fixture.url("/form");
    turn.navigate(&form_url).await.expect("open the form");

    for (ending, told) in [
        ("timed out", "nobody answered whether it might"),
        ("stopped", "was cancelled"),
    ] {
        let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let hold = host.hold_sites("given-up", asker, true, unrestricted());
        let away = fixture.url("/away");
        let request = {
            let navigation = turn.navigate(&away);
            tokio::pin!(navigation);
            tokio::select! {
                result = &mut navigation => panic!("the redirect opened without a question: {result:?}"),
                request = requests.recv() => request.expect("site question"),
            }
        };
        // The turn ended with the question open; its timer, or Stop, then
        // answers the held request.
        drop(hold);
        if ending == "timed out" {
            swage_gateway::browser::SiteRequest::unanswered(request);
        } else {
            drop(request);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let next =
            tokio::time::timeout(std::time::Duration::from_secs(8), turn.navigate(&form_url))
                .await
                .unwrap_or_else(|_| panic!("after a {ending} question the next navigation waited"))
                .unwrap_or_else(|error| panic!("after a {ending} question: {error}"));
        assert_eq!(next.url, form_url);
        assert!(next.output.contains(told), "{ending}: {}", next.output);
        let again = turn.snapshot().await.expect("read the page");
        assert!(
            !again.output.contains("localhost"),
            "{ending}: the note is told once: {}",
            again.output
        );
    }
    assert_eq!(fixture.landed(), 0);
    host.shutdown().await;
}

/// Keep the site question open past the browser's navigation deadline.
/// The fixture acts as Chromium's HTTP proxy so even the public address
/// used for the approval is served locally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_site_approval_can_lead_to_a_message_box() {
    use std::time::Duration;
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.binary_path = Some(isolated_browser_binary(
        &binary,
        temp.path(),
        &[&format!("--proxy-server=http://127.0.0.1:{}", fixture.port)],
    ));
    let host = FixtureBrowser::new(config);
    let turn = host.turn("approved");
    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let _hold = host.hold_sites("approved", asker, true, unrestricted());
    let url = fixture.url("/to-late-question");
    let navigation = turn.navigate(&url);
    tokio::pin!(navigation);
    let request = tokio::select! {
        result = &mut navigation => panic!("opened without asking: {result:?}"),
        request = requests.recv() => request.unwrap(),
    };
    assert_eq!(request.host, "93.184.216.34");
    tokio::select! {
        result = &mut navigation => panic!("gave up before approval: {result:?}"),
        () = tokio::time::sleep(Duration::from_secs(32)) => request.answer(Ok(())),
    }
    let page = soon("the question after approval", navigation)
        .await
        .unwrap();
    assert!(page.output.contains("Continue reading?"), "{}", page.output);
    let article = click_on(&turn, &page.output, "OK").await;
    assert!(article.contains("Article"), "{article}");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_interrupting_a_refusal_leaves_the_next_navigation_free() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let turn = host.turn("refused");
    let page = turn.navigate(&fixture.url("/delayed-click")).await.unwrap();
    click_on(&turn, &page.output, "Open window").await;
    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let hold = host.hold_sites("refused", asker, true, unrestricted());
    let url = fixture.url("/public-redirect");
    let navigation = turn.navigate(&url);
    tokio::pin!(navigation);
    let request = tokio::select! {
        result = &mut navigation => panic!("opened without asking: {result:?}"),
        request = requests.recv() => request.unwrap(),
    };
    // Resume the caller only after the refusal and the window's
    // interruption have both had time to reach the page.
    request.answer(Err("declined".into()));
    fixture.release_input.notify_one();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let error = soon("the refusal", navigation).await.unwrap_err();
    assert!(error.to_string().contains("declined"), "{error}");
    drop(hold);
    let page = turn.snapshot().await.unwrap();
    click_on(&turn, &page.output, "OK").await;
    let form = fixture.url("/form");
    let next = soon("the next navigation", turn.navigate(&form))
        .await
        .unwrap();
    assert_eq!(next.url, form);
    host.shutdown().await;
}

/// No screenshot is written while a registered secret the browser
/// entered is anywhere in the page: on the form, on the form restored by
/// going back to it, on a page whose scripts undo any styling of the
/// field, or handed to a frame, same-origin or cross-site. Plain typed text,
/// and a page the secret has left, still capture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_is_never_kept_while_a_typed_secret_is_on_the_page() {
    captures_beside_a_typed_secret(&[]).await;
}

/// The same where Chromium keeps no page it leaves, and so loads the form
/// again on going back to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_is_never_kept_while_a_page_loaded_again_holds_a_typed_secret() {
    captures_beside_a_typed_secret(&["--disable-features=BackForwardCache"]).await;
}

/// Drive each page that takes a secret through typing, leaving and going
/// back, in a Chromium started with `arguments`. Without any it restores the
/// page it left, unless it is short of processor time and loads it again.
async fn captures_beside_a_typed_secret(arguments: &[&str]) {
    const SECRET: &str = "REGISTERED-SECRET-123";
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut config = browser_config_with_screenshots(
        &binary,
        temp.path(),
        fixture.host(),
        BrowserScreenshotPolicy::default(),
    );
    config.binary_path = Some(isolated_browser_binary(&binary, temp.path(), arguments));
    // The framed field's frame is on this name, and loads again with it.
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    // Each path runs in a session of its own, since a page keeps the
    // secrets typed on it for as long as it lives.
    let click = async |turn: &BrowserTurn, output: &str, name: &str| {
        let target =
            extract_ref_for_name(output, name).unwrap_or_else(|| panic!("no {name} in {output}"));
        let (after, _) = turn.click(&target).await.expect("click");
        let shot = turn.screenshot_after_action().await.expect("capture");
        (after, shot)
    };

    for path in [
        "/typed-field",
        "/typed-area",
        "/guarded-field",
        "/framed-field",
        "/same-origin-framed-field",
        "/shadow-field",
    ] {
        let turn = host.turn(&format!("typed-secret{}", path.replace('/', "-")));
        let page = turn
            .navigate(&fixture.url(path))
            .await
            .expect("open the field");
        let field = extract_ref_for_name(&page.output, "Account").expect("field ref");
        let (typed, _) = turn
            .type_text(&field, "plain words", true, false)
            .await
            .expect("type plain text");
        let (typed, shot) = click(&turn, &typed.output, "More").await;
        assert!(shot.is_some(), "{path}: plain typed text still captures");

        let field = extract_ref_for_name(&typed.output, "Account").expect("field ref");
        let (typed, _) = turn
            .type_secret(&field, SECRET, &fixture.url(""), true, false)
            .await
            .expect("type the secret");
        let (on_form, shot) = click(&turn, &typed.output, "More").await;
        assert!(
            shot.is_none(),
            "{path}: a capture showed the form holding the secret"
        );

        let (help, shot) = click(&turn, &on_form.output, "Help").await;
        assert!(help.output.contains("Help page"), "{}", help.output);
        assert!(shot.is_some(), "{path}: a page without the secret captures");
        let (back, shot) = click(&turn, &help.output, "Back").await;
        let restored = back.output.contains("Restored by Chromium");
        assert!(
            restored || back.output.contains("Loaded from the site"),
            "{path}: {}",
            back.output
        );
        assert!(
            arguments.is_empty() || !restored,
            "{path}: no page was kept to restore"
        );
        // Chromium fills in the fields of a page it loads again, and cannot
        // for one a script made, so that page comes back without the secret.
        let holds_secret = restored || path != "/shadow-field";
        assert_eq!(
            shot.is_none(),
            holds_secret,
            "{path}: restored {restored}, captured {}",
            shot.is_some()
        );
    }
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_site_question_preserves_the_current_document() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let turn = host.turn("cancelled-site");
    let form_url = fixture.url("/form");
    let form = turn
        .navigate(&form_url)
        .await
        .expect("open the original form");
    let send = extract_ref_for_name(&form.output, "Send").expect("send button ref");

    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let hold = host.hold_sites("cancelled-site", asker, true, unrestricted());
    let submit = turn.click(&send);
    tokio::pin!(submit);
    let question = tokio::select! {
        result = &mut submit => panic!("submission finished without a question: {result:?}"),
        request = requests.recv() => request.expect("site question"),
    };
    assert_eq!(question.host, "localhost");
    // Stopping the turn drops its unanswered request.
    drop(question);
    let error = submit
        .await
        .expect_err("the interrupted submission must fail");
    assert!(error.to_string().contains("cancelled"), "{error}");
    drop(hold);

    let page = turn.snapshot().await.expect("read the original page");
    assert_eq!(page.url, form_url);
    assert!(extract_ref_for_name(&page.output, "Send").is_some());
    assert_eq!(fixture.landed(), 0, "the form was never submitted");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_read_question_leaves_the_page_usable() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let allowed = host.turn("stopped-question");
    let form_url = fixture.url("/form");
    allowed.navigate(&form_url).await.expect("open the form");

    let mut settings = host.settings.clone();
    settings.allow_hosts.clear();
    let questioning = BrowserTurn::new(host.host.clone(), "stopped-question".into(), &settings);

    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let hold = host.hold_sites("stopped-question", asker, true, unrestricted());
    let question = {
        let read = questioning.snapshot();
        tokio::pin!(read);
        tokio::select! {
            result = &mut read => panic!("the read finished without asking: {result:?}"),
            request = requests.recv() => request.expect("site question"),
        }
    };
    drop(hold);

    // The cancelled future owned the wait. A new action can settle even
    // while the question's receiver still holds its request.
    let next = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        allowed.scroll(Some("down"), None),
    )
    .await
    .expect("the next action settled")
    .expect("the next action used the same page");
    assert_eq!(next.0.url, form_url);
    drop(question);

    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_site_question_leaves_another_conversation_free_to_browse() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary browser root");
    let browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (first_tx, first_rx) = tokio::sync::mpsc::channel(4);
    let (second_tx, second_rx) = tokio::sync::mpsc::channel(4);
    let (first_reply_tx, first_reply_rx) = tokio::sync::mpsc::channel(4);
    let (second_reply_tx, second_reply_rx) = tokio::sync::mpsc::channel(4);
    let provider = ChannelProvider::new(
        "browser-channel-model",
        vec![first_rx, second_rx, second_reply_rx, first_reply_rx],
    );
    let (router, addr, host) =
        start_browser_tool_server(temp.path(), provider, browser.clone(), storage).await;

    let (_, first) = http(&router, "POST", "/api/conversations").await;
    let (_, second) = http(&router, "POST", "/api/conversations").await;
    let first = first["id"].as_str().expect("first conversation");
    let second = second["id"].as_str().expect("second conversation");
    BrowserTurn::new(host.clone(), second.into(), &browser)
        .navigate(&fixture.url("/form"))
        .await
        .expect("second page");

    let send_message = |content: &str| json!({"type": "send_message", "content": content});
    let subscribe_tools = json!({"type": "subscribe", "channels": ["tools"]});
    let send_tool = |call_id: &str, name: &str, arguments| {
        [
            StreamChunk::ToolUse {
                call_id: call_id.into(),
                name: name.into(),
                arguments,
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]
    };
    for chunk in send_tool(
        "held-navigation",
        "browser_navigate",
        json!({"url": fixture.url("/public-redirect")}),
    ) {
        first_tx.send(chunk).await.unwrap();
    }
    drop(first_tx);
    let (mut first_write, mut first_read) = connect_ws(addr, first).await;
    ws_send(&mut first_write, subscribe_tools.clone()).await;
    ws_send(&mut first_write, send_message("Open the redirect")).await;
    let question = ws_recv_until(&mut first_read, |event| {
        event["type"] == "approval_required"
    })
    .await;
    assert_eq!(
        question["subject"],
        json!({"kind": "site", "host": "1.1.1.1"})
    );
    assert_eq!(fixture.landed(), 0);

    let second_url = fixture.url("/form?second-navigation");
    for chunk in [
        StreamChunk::ToolUse {
            call_id: "snapshot".into(),
            name: "browser_snapshot".into(),
            arguments: json!({}),
        },
        StreamChunk::ToolUse {
            call_id: "second-navigation".into(),
            name: "browser_navigate".into(),
            arguments: json!({"url": second_url}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ] {
        second_tx.send(chunk).await.unwrap();
    }
    drop(second_tx);
    let (mut second_write, mut second_read) = connect_ws(addr, second).await;
    ws_send(&mut second_write, subscribe_tools).await;
    ws_send(&mut second_write, send_message("Read the form")).await;
    let observed = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        let snapshot = ws_recv_until(&mut second_read, |event| {
            event["type"] == "tool_end" && event["call_id"] == "snapshot"
        })
        .await;
        let navigation = ws_recv_until(&mut second_read, |event| {
            event["type"] == "tool_end" && event["call_id"] == "second-navigation"
        })
        .await;
        (snapshot, navigation)
    })
    .await;

    second_reply_tx
        .send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
    drop(second_reply_tx);
    ws_send(
        &mut first_write,
        json!({
            "type": "approval_decision",
            "approval_id": question["approval_id"],
            "decision": "rejected",
        }),
    )
    .await;
    let refused = ws_recv_until(&mut first_read, |event| {
        event["type"] == "tool_end" && event["call_id"] == "held-navigation"
    })
    .await;
    first_reply_tx
        .send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
    drop(first_reply_tx);
    host.shutdown().await;

    let (snapshot, navigation) =
        observed.expect("the second conversation can browse while the first awaits an answer");
    assert_eq!(snapshot["status"], "success", "{snapshot}");
    assert!(
        snapshot["result"]["output"]
            .as_str()
            .unwrap()
            .contains("Send"),
        "{snapshot}"
    );
    assert_eq!(navigation["status"], "success", "{navigation}");
    assert_eq!(navigation["result"]["url"], second_url);
    assert_eq!(refused["status"], "error", "{refused}");
    assert_eq!(fixture.landed(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_act_clicks_selects_and_submits_typed_text() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config_with_screenshots(
        &binary,
        temp.path(),
        fixture.host(),
        BrowserScreenshotPolicy::default(),
    ));

    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(
        swage_gateway::tool::browser::browser_tools(Some(Arc::new(host.turn("typing-session")))),
    );
    let mut context = swage_tool::context::MockToolContext::new("agent", "typing-session");
    context.working_directory = temp.path().to_owned();
    let call = |name, args| {
        let dispatcher = &dispatcher;
        let context = &context;
        async move {
            dispatcher
                .dispatch(name, args, context, "agent")
                .await
                .expect("browser tool call")
                .result
        }
    };
    let page = call(
        "browser_navigate",
        json!({"url": fixture.url("/prefilled")}),
    )
    .await;
    let button =
        extract_ref_for_name(page["output"].as_str().unwrap(), "Show title").expect("button ref");
    let clicked = call("browser_act", json!({"action": "click", "ref": button})).await;
    assert!(
        clicked["images"][0]["path"]
            .as_str()
            .is_some_and(|path| temp.path().join(path).is_file()),
        "click should return a screenshot artefact: {clicked}"
    );
    assert!(
        clicked["output"]
            .as_str()
            .unwrap()
            .starts_with("clicked button \"Show title\"\n"),
        "the result names what was clicked: {clicked}"
    );
    let menu = extract_ref_for_name(clicked["output"].as_str().unwrap(), "Title")
        .expect("click revealed the title menu");
    let selected = call(
        "browser_act",
        json!({"action": "select", "ref": menu, "option": "Doctor"}),
    )
    .await;
    let field =
        extract_ref_for_name(selected["output"].as_str().unwrap(), "Name").expect("field ref");
    let submitted = call(
        "browser_act",
        json!({"action": "type", "ref": field, "text": "surname", "replace": false, "submit": true}),
    )
    .await;
    host.shutdown().await;
    assert!(
        submitted["output"]
            .as_str()
            .unwrap()
            .contains("Received Dr first surname"),
        "{submitted}"
    );
}

/// Give a browser call far less time than a page left waiting would take.
async fn soon<T>(what: &str, call: impl Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .unwrap_or_else(|_| panic!("{what} was left waiting"))
}

/// Click what `page` calls `name`, and return what the browser then shows.
async fn click_on(turn: &BrowserTurn, page: &str, name: &str) -> String {
    let reference =
        extract_ref_for_name(page, name).unwrap_or_else(|| panic!("no {name} in {page}"));
    soon(name, turn.click(&reference))
        .await
        .unwrap_or_else(|error| panic!("{name}: {error}"))
        .0
        .output
}

/// The ref of a message box's field, which has no name.
fn box_field(shown: &str) -> String {
    shown
        .lines()
        .find(|line| line.trim_start().starts_with("- textbox"))
        .and_then(|line| line.split("ref=").nth(1))
        .unwrap_or_else(|| panic!("no field in {shown}"))
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_windows_question_needs_its_own_site_allowed() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let turn = host.turn("window-site");
    let (asker, asked) = answer_sites(Err("refused here".into()));
    let _hold = host.hold_sites("window-site", asker, true, unrestricted());
    for name in ["Open question", "Open apart"] {
        let page = turn
            .navigate(&fixture.url("/opens-question"))
            .await
            .unwrap();
        let button = extract_ref_for_name(&page.output, name).unwrap();
        let result = turn.click(&button).await;
        if let Ok((view, _)) = &result {
            assert!(!view.output.contains("We use cookies."), "{}", view.output);
        }
        let error = result.expect_err("the window's site was refused");
        assert!(error.to_string().contains("refused here"), "{error}");
        assert_eq!(fixture.landed(), 0, "{name} reached the refused site");
        assert_eq!(
            asked.lock().unwrap().pop(),
            Some((
                "localhost".into(),
                format!("http://localhost:{}/question", fixture.port)
            ))
        );
    }
    host.shutdown().await;
}

// A click or navigation can finish before a frame asks its question.
// Stop on the first message or refusal. Check its site separately so
// misattribution fails immediately instead of looking like a slow page.
async fn wait_for_question(
    turn: &BrowserTurn,
    message: &str,
) -> Result<BrowserObservation, swage_core::ToolError> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let shown = turn.snapshot().await?;
            if shown.output.contains(message) {
                return Ok(shown);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the page never asked {message}"))
}

/// A site's permission can change between the click and the answer.
/// The agent and the action record see the address of the question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_is_named_and_checked_again_when_answered() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    for (button, path) in [
        ("Open question", "/question"),
        ("Open briefly", "/close-after"),
        ("Open inline", ""),
        ("Open empty frame", ""),
    ] {
        let turn = host.turn("question");
        let page = turn
            .navigate(&fixture.url("/opens-question"))
            .await
            .unwrap();
        let button = extract_ref_for_name(&page.output, button).unwrap();
        let (mut question, audit) = turn.click(&button).await.unwrap();
        assert_eq!(audit.url_after, question.url);
        if !question.output.contains("We use cookies.") {
            question = wait_for_question(&turn, "We use cookies.").await.unwrap();
        }
        let url = format!("http://localhost:{}{path}", fixture.port);
        assert_eq!(question.url, url);
        assert!(question.output.contains(&url), "{}", question.output);
        let ok = extract_ref_for_name(&question.output, "OK").unwrap();

        let mut settings = host.settings.clone();
        settings.allow_hosts.pop();
        let restricted = BrowserTurn::new(host.host.clone(), "question".into(), &settings);
        let (asker, asked) = answer_sites(Err("refused here".into()));
        let _hold = host.hold_sites("question", asker, true, unrestricted());
        let error = restricted
            .click(&ok)
            .await
            .expect_err("the answer is refused");
        assert!(error.to_string().contains("refused here"), "{error}");
        let error = restricted
            .snapshot()
            .await
            .expect_err("the question is refused");
        assert!(error.to_string().contains("refused here"), "{error}");
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert!(error.to_string().contains("browser_hand_over"), "{error}");
        for error in [
            restricted
                .navigate(&page.url)
                .await
                .expect_err("the question blocks leaving"),
            restricted.click("e1").await.expect_err("unrelated action"),
            restricted
                .scroll(Some("down"), None)
                .await
                .expect_err("the question blocks scrolling"),
        ] {
            let message = error.to_string();
            assert!(message.contains("browser_hand_over"), "{message}");
            assert!(message.contains("refused here"), "{message}");
            assert!(!message.contains("We use cookies."), "{message}");
        }
        assert_eq!(
            asked.lock().unwrap().len(),
            2,
            "blocked calls need no further permission"
        );
        let (back, audit) = turn.click(&ok).await.expect("still there to answer");
        assert_eq!(back.url, page.url);
        assert_eq!(
            audit.answered_window_open,
            Some(path != "/close-after"),
            "{}",
            back.output
        );
        assert_eq!(audit.url_before.as_deref(), Some(url.as_str()));
    }
    host.shutdown().await;
}

async fn first_question(turn: &BrowserTurn, page: &str, button: &str) -> String {
    let mut first = click_on(turn, page, button).await;
    if !first.contains("First question") {
        first = wait_for_question(turn, "First question")
            .await
            .expect("read the first question")
            .output;
    }
    extract_ref_for_name(&first, "OK").expect("first answer")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_window_is_reported_when_the_next_box_is_private() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    for path in ["/asks-privately", "/asks-privately?known"] {
        let mut results = Vec::new();
        for button in ["Close", "Stay"] {
            let temp = TempDir::new().unwrap();
            let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
            config.allow_hosts.push("localhost".into());
            let host = FixtureBrowser::new(config);
            let mut settings = host.settings.clone();
            settings.allow_hosts.pop();
            let session = format!("{path}-{button}");
            let turn = host.turn(&session);
            let page = turn
                .navigate(&fixture.url(path))
                .await
                .unwrap_or_else(|e| panic!("{session}: {e}"));
            let ok = first_question(&turn, &page.output, button).await;
            let restricted = BrowserTurn::new(host.host.clone(), session.clone(), &settings);
            let (asker, _) = answer_sites(Err("refused here".into()));
            let _hold = host.hold_sites(&session, asker, true, unrestricted());
            let error = soon("answering the first question", restricted.click(&ok))
                .await
                .expect_err("private next question")
                .to_string();
            assert!(error.contains("browser_hand_over"), "{error}");
            assert!(!error.contains("Private question"), "{error}");
            if path.contains('?') {
                assert!(error.contains("refused here"), "{error}");
            }
            results.push(error);
            host.shutdown().await;
        }
        assert_ne!(
            results[0], results[1],
            "the answer must distinguish a closed window from an open one"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_interrupting_a_prompt_leaves_its_draft_intact() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let turn = host.turn("draft");
    let page = turn.navigate(&fixture.url("/two-boxes")).await.unwrap();
    let page = click_on(&turn, &page.output, "Open window").await;
    let asked = click_on(&turn, &page, "Name").await;
    turn.type_text(&box_field(&asked), " Lovelace", false, false)
        .await
        .unwrap();
    fixture.release_input.notify_one();
    let interrupt = soon("the second window", async {
        loop {
            let view = turn.snapshot().await.unwrap();
            if view.output.contains("Interrupt") {
                break view.output;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    let original = click_on(&turn, &interrupt, "OK").await;
    let page = click_on(&turn, &original, "OK").await;
    assert!(page.contains("Answer: Ada Lovelace"), "{page}");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_in_an_embedded_site_only_blocks_its_own_conversation() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    let first = host.turn("first");
    let asked = first
        .navigate(&fixture.url("/embed-question"))
        .await
        .unwrap();
    if !asked.output.contains("We use cookies.") {
        wait_for_question(&first, "We use cookies.").await.unwrap();
    }
    let other = host.turn("other");
    let loaded = soon(
        "a second conversation embedding the same site",
        other.navigate(&fixture.url("/embed")),
    )
    .await
    .unwrap();
    assert!(
        loaded.output.contains("The article itself."),
        "{}",
        loaded.output
    );
    assert_eq!(fixture.landed(), 2);
    let still = first.snapshot().await.unwrap();
    click_on(&first, &still.output, "OK").await;
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_cannot_confirm_an_unfinished_click_or_restore_pictures() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().unwrap();
    let agent = Arc::new(BrowserTurn::new(
        pages.host.clone(),
        session.into(),
        &pages.browser,
    ));
    agent
        .navigate(&pages.site.url("/digits?advance"))
        .await
        .unwrap();
    let (_, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id":session}),
    )
    .await;
    let id = taken["id"].as_str().unwrap();
    let view = view_until(&pages.router, id, |v| part(v, "field", "Digit 1").is_some()).await;
    act(&pages.router, id, fill("Digit 1", SITE_CODE)(&view)).await;
    let (_, closed) = close_page(&pages.router, id, true).await;
    assert_eq!(closed["agent_pictures_withheld"], true);

    let tools = swage_gateway::tool::browser::browser_tools(Some(agent.clone()));
    let act = tools
        .iter()
        .find(|tool| tool.name() == "browser_act")
        .unwrap();
    let base = swage_agent::context::AgentToolContext::new("agent", session, pages._root.path());
    let (ws, _) = tokio::sync::mpsc::unbounded_channel();
    let ctx =
        swage_gateway::tool_executor::GatewayToolContext::new(&base, ws, pages.storage.clone());
    let navigate = tools
        .iter()
        .find(|tool| tool.name() == "browser_navigate")
        .unwrap();
    let held = fixture.url("/hold-input");
    {
        let call = navigate.execute(json!({"url": held}), &ctx);
        tokio::select! {
            result = call => panic!("held navigation ended early: {result:?}"),
            () = soon("request reached server", async {
                while fixture.landed() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }) => {}
        }
    }
    fixture.release_input.notify_one();
    let stopped =
        wait_for_navigation_audit(&pages.storage, session.parse().unwrap(), "stopped", &held).await;
    let page = agent
        .navigate(&fixture.url("/delayed-click"))
        .await
        .unwrap();
    let page = click_on(&agent, &page.output, "Open window").await;
    let wait = extract_ref_for_name(&page, "Wait").unwrap();
    let result = soon(
        "the interrupting window",
        act.execute(json!({"action":"click","ref":wait}), &ctx),
    )
    .await
    .unwrap();
    assert!(
        result["output"].as_str().unwrap().contains("Interrupt"),
        "{result}"
    );
    let events = pages
        .storage
        .list_audit_events_by_session(session.parse().unwrap())
        .await
        .unwrap();
    let click = events
        .iter()
        .find(|e| e.event_kind == "browser_click")
        .unwrap();
    assert_eq!(
        (
            &click.metadata["acknowledged"],
            &stopped.metadata["pictures_withheld"]
        ),
        (&json!(false), &json!(true)),
        "the window cannot confirm the click, and stopping a navigation cannot restore pictures"
    );
    pages.host.shutdown().await;
}

/// Stop at successive yields of the tool, including between changing
/// the field and reading the page back. No changed field may go unreported.
#[tokio::test]
async fn stopping_a_draft_change_keeps_a_record_if_the_answer_changed() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().unwrap();
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let turn = Arc::new(host.turn("draft"));
    let page = turn.navigate(&fixture.url("/boxes")).await.unwrap();
    let mut asked = click_on(&turn, &page.output, "Name").await;
    let tools = swage_gateway::tool::browser::browser_tools(Some(turn.clone()));
    let act = tools
        .iter()
        .find(|tool| tool.name() == "browser_act")
        .unwrap();
    for stop in 1.. {
        let ctx = swage_agent::context::AgentToolContext::new("agent", "draft", temp.path());
        let name = format!("answer-{stop}-end");
        let completed = {
            let mut call = act.execute(
                json!({"action":"type", "ref":box_field(&asked), "text":name,"replace":true}),
                &ctx,
            );
            let mut polls = 0;
            std::future::poll_fn(|cx| {
                polls += 1;
                match call.as_mut().poll(cx) {
                    std::task::Poll::Ready(result) => std::task::Poll::Ready(Some(result)),
                    std::task::Poll::Pending if polls == stop => std::task::Poll::Ready(None),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            })
            .await
        };
        asked = turn.snapshot().await.unwrap().output;
        if let Some(result) = completed {
            result.unwrap();
            assert!(asked.contains(&name), "{asked}");
            break;
        }
        if asked.contains(&name) {
            assert!(
                ctx.progress.account().is_some(),
                "draft changed without a record at yield {stop}"
            );
        }
    }
    host.shutdown().await;
}

/// A second message in the opener says nothing about the window that
/// asked the first. Its answer still belongs to that window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answering_a_window_keeps_its_outcome_alongside_the_next_question() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = browser_config(&binary, temp.path(), "127.0.0.1".into());
    config.allow_hosts.push("localhost".into());
    let host = FixtureBrowser::new(config);
    for (button, open, next_window) in [
        ("Close", false, None),
        ("Stay", true, None),
        ("Again", true, Some(true)),
    ] {
        let turn = host.turn(button);
        let page = turn.navigate(&fixture.url("/asks-again")).await.unwrap();
        let ok = first_question(&turn, &page.output, button).await;
        let (second, audit) = soon("answering the window", turn.click(&ok)).await.unwrap();
        assert!(
            second.output.contains("Second question"),
            "{}",
            second.output
        );
        assert_eq!(audit.answered_window_open, Some(open), "{}", second.output);
        let ok = extract_ref_for_name(&second.output, "OK").unwrap();
        let (back, audit) = soon("answering the next question", turn.click(&ok))
            .await
            .unwrap();
        assert_eq!(back.url, page.url);
        assert_eq!(audit.answered_window_open, next_window);
    }
    host.shutdown().await;
}

/// A frame Chromium runs separately can open a window with no address
/// of its own, including after the person has handed the page back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_window_belongs_to_the_site_of_the_frame_that_opened_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let pages = TakenPages::start(&binary).await;
    let site = format!("http://localhost:{}", fixture.port);
    for hand_back in [false, true] {
        let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
        let session = body["id"].as_str().unwrap().to_owned();
        let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
        agent.navigate(&fixture.url("/with-widget")).await.unwrap();
        let (_, taken) = send_json(
            &pages.router,
            "/api/browser-pages",
            json!({"session_id":session}),
        )
        .await;
        let page = taken["id"].as_str().unwrap();
        view_until(&pages.router, page, |v| {
            part(v, "heading", "Ready").is_some()
        })
        .await;
        let before = fixture.landed();
        act(
            &pages.router,
            page,
            json!([
                {"kind":"pointer","phase":"down","x":100,"y":100},
                {"kind":"pointer","phase":"up","x":100,"y":100}
            ]),
        )
        .await;
        // The widget's click handler fetches /hold-input before opening
        // the empty window. Do not change page ownership mid-click.
        soon("the widget receiving the click", async {
            while fixture.landed() == before {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
        if !hand_back {
            fixture.release_input.notify_one();
            let view = view_until(&pages.router, page, |v| v["dialog"].is_object()).await;
            assert_eq!(view["dialog"]["message"], "Widget asks?");
            assert_eq!(view["dialog"]["site"], site);
            let (_, listed) = http(&pages.router, "GET", "/api/browser-pages").await;
            assert_eq!(listed["pages"][0]["site"], site);
            act(&pages.router, page, answer_box(&view)).await;
            close_page(&pages.router, page, false).await;
            continue;
        }

        assert_eq!(
            close_page(&pages.router, page, true).await.0,
            StatusCode::OK
        );
        let mut settings = pages.browser.clone();
        settings.allow_hosts.retain(|host| host != "localhost");
        let restricted = BrowserTurn::new(pages.host.clone(), session.clone(), &settings);
        let (asker, asked) = answer_sites(Err("refused here".into()));
        let _hold = pages.host.hold_sites(&session, asker, true, unrestricted());
        fixture.release_input.notify_one();
        let error = wait_for_question(&restricted, "Widget asks?")
            .await
            .expect_err("the refused widget must not disclose its question");
        assert!(error.to_string().contains("refused here"), "{error}");
        assert!(!error.to_string().contains("Widget asks?"), "{error}");
        assert_eq!(
            asked.lock().unwrap().pop(),
            Some(("localhost".into(), site.clone()))
        );

        let question = agent.snapshot().await.unwrap();
        assert!(
            question.output.contains("Widget asks?"),
            "{}",
            question.output
        );
        assert_eq!(question.url, site);
        let error = restricted
            .type_text(&box_field(&question.output), "Ada", true, true)
            .await
            .expect_err("typing and submitting are refused");
        assert!(error.to_string().contains("refused here"), "{error}");
        let ok = extract_ref_for_name(&question.output, "OK").unwrap();
        let error = restricted
            .click(&ok)
            .await
            .expect_err("the answer is refused");
        assert!(error.to_string().contains("refused here"), "{error}");
        let (_, audit) = agent.click(&ok).await.expect("still there to answer");
        assert_eq!(audit.url_before.as_deref(), Some(site.as_str()));
    }
    pages.host.shutdown().await;
}

/// An agent is told of each kind of message box a website opens and answers
/// it by its buttons, and what the page made of the answer comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_answers_each_kind_of_message_box() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config_with_screenshots(
        &binary,
        temp.path(),
        fixture.host(),
        BrowserScreenshotPolicy::default(),
    ));
    let turn = host.turn("boxes");

    let loading = soon("a box on load", turn.navigate(&fixture.url("/box-on-load")))
        .await
        .expect("the box is returned");
    assert!(
        loading.output.contains("We use cookies."),
        "{}",
        loading.output
    );
    let page = click_on(&turn, &loading.output, "OK").await;
    assert!(page.contains("The page itself"), "{page}");

    let page = soon("opening the page", turn.navigate(&fixture.url("/boxes")))
        .await
        .expect("open the page")
        .output;
    let notice = click_on(&turn, &page, "Notice").await;
    assert!(notice.contains("Saved."), "{notice}");
    assert!(!notice.contains("Cancel"), "{notice}");
    let page = click_on(&turn, &notice, "OK").await;
    assert!(page.contains("notice read"), "{page}");

    for (answer, outcome) in [("Cancel", "files kept"), ("OK", "files deleted")] {
        let page = soon("reading", turn.snapshot()).await.expect("read").output;
        let asked = click_on(&turn, &page, "Delete").await;
        assert!(asked.contains("Delete 3 files?"), "{asked}");
        let page = click_on(&turn, &asked, answer).await;
        assert!(page.contains(outcome), "{page}");
    }

    let page = soon("reading", turn.snapshot()).await.expect("read").output;
    let asked = click_on(&turn, &page, "Name").await;
    assert!(asked.contains("[value=\"Ada\"]"), "{asked}");
    let typed = soon(
        "typing",
        turn.type_text(&box_field(&asked), " Lovelace", false, false),
    )
    .await
    .expect("type in the box")
    .0
    .output;
    assert!(typed.contains("[value=\"Ada Lovelace\"]"), "{typed}");
    let page = click_on(&turn, &typed, "OK").await;
    assert!(page.contains("called Ada Lovelace"), "{page}");
    let asked = click_on(&turn, &page, "Name").await;
    let page = soon(
        "typing and accepting",
        turn.type_text(&box_field(&asked), "Grace", true, true),
    )
    .await
    .expect("answer the box")
    .0
    .output;
    assert!(page.contains("called Grace"), "{page}");

    let asked = click_on(&turn, &page, "Send").await;
    let told = click_on(&turn, &asked, "OK").await;
    assert!(told.contains("Sent."), "the page's next box: {told}");
    let page = click_on(&turn, &told, "OK").await;
    assert!(page.contains("sent and told"), "{page}");
    host.shutdown().await;
}

/// A page that asks before it is left keeps an address from opening until the
/// agent has said which it wants.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_decides_whether_to_leave_a_page_that_asks() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let turn = host.turn("leaving");
    let page = turn
        .navigate(&fixture.url("/unsent"))
        .await
        .expect("open the form");
    let note = extract_ref_for_name(&page.output, "Note").expect("Note");
    turn.type_text(&note, "half a thought", true, false)
        .await
        .expect("type a note");

    for (answer, heading) in [("Stay", "Unsent form"), ("Leave", "Nothing answered")] {
        let asked = soon("leaving", turn.navigate(&fixture.url("/boxes")))
            .await
            .expect("the question is returned");
        assert_eq!(asked.url, fixture.url("/unsent"));
        let page = click_on(&turn, &asked.output, answer).await;
        assert!(page.contains(heading), "{answer}: {page}");
    }
    let next = soon("the next page", turn.navigate(&fixture.url("/help")))
        .await
        .expect("a later address opens");
    assert_eq!(next.url, fixture.url("/help"));
    host.shutdown().await;
}

/// A page nobody has used for a while closes without its question whether to
/// be left, which would keep it open for an answer nobody gives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unused_page_that_asks_about_being_left_closes_all_the_same() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut settings = browser_config(&binary, temp.path(), fixture.host());
    settings.page_idle_secs = 1;
    let host = FixtureBrowser::new(settings);
    let turn = host.turn("unused");
    let page = turn
        .navigate(&fixture.url("/unsent"))
        .await
        .expect("open the form");
    let note = extract_ref_for_name(&page.output, "Note").expect("Note");
    turn.type_text(&note, "half a thought", true, false)
        .await
        .expect("type a note");
    let calls = || STILL_OPEN.load(Ordering::SeqCst);
    let before = calls();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(calls() > before, "the page is open and says so");

    soon("closing unused pages", host.sweep_idle()).await;
    // One it sent as it closed may still be on its way.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let closed = calls();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(calls(), closed, "the page is still open");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_page_closes_the_window_it_opened() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut settings = browser_config(&binary, temp.path(), fixture.host());
    settings.page_idle_secs = 1;
    let host = FixtureBrowser::new(settings);
    let turn = host.turn("expires");
    let page = turn.navigate(&fixture.url("/opens-unsent")).await.unwrap();
    click_on(&turn, &page.output, "Open form").await;
    let calls = || STILL_OPEN.load(Ordering::SeqCst);
    let before = calls();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(calls() > before);
    host.sweep_idle().await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let closed = calls();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(calls(), closed, "the separate window is still open");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_taken_without_a_view_closes_its_window_when_discarded() {
    use std::time::{Duration, Instant};
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().unwrap();
    let browser = browser_config(&binary, temp.path(), fixture.host());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser.clone();
    let state = browser_tool_state(
        temp.path(),
        ChannelProvider::new("browser-channel-model", vec![]),
        config,
        Arc::new(SqliteStorage::in_memory().unwrap()),
    );
    let (router, _, host) = serve_browser_tools(state.clone()).await;
    #[derive(Debug)]
    enum End {
        Expire,
        Discard,
        Replace,
    }
    for end in [End::Expire, End::Discard, End::Replace] {
        let (_, body) = http(&router, "POST", "/api/conversations").await;
        let session = body["id"].as_str().unwrap();
        let turn = BrowserTurn::new(host.clone(), session.into(), &browser);
        let page = turn.navigate(&fixture.url("/opens-unsent")).await.unwrap();
        click_on(&turn, &page.output, "Open form").await;
        let (status, taken) = send_json(
            &router,
            "/api/browser-pages",
            json!({"session_id": session}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{taken}");
        let calls = || STILL_OPEN.load(Ordering::SeqCst);
        let before = calls();
        soon("the inherited window", async {
            while calls() == before {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let id = taken["id"].as_str().unwrap();
        match end {
            End::Expire => {
                swage_gateway::handlers::browser_pages::close_unseen_pages(
                    &state,
                    Instant::now() + Duration::from_secs(1800),
                )
                .await;
            }
            End::Discard => {
                let (status, body) = close_page(&router, id, false).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            End::Replace => {
                let address = fixture.url("/help");
                act(&router, id, json!([{"kind":"open","address":address}])).await;
                view_until(&router, id, |view| {
                    view["address"] == address && view["popup"] == false
                })
                .await;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let closed = calls();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(calls(), closed, "window survived {end:?}");
    }
    host.shutdown().await;
}

/// A box that opens between two calls turns away whatever does not answer
/// it, and reading the page shows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_box_nobody_was_told_of_is_told_to_the_next_call() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let turn = host.turn("late-box");
    let page = turn
        .navigate(&fixture.url("/boxes"))
        .await
        .expect("open the page")
        .output;
    let page = click_on(&turn, &page, "Wait").await;
    let delete = extract_ref_for_name(&page, "Delete").expect("Delete");
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;

    let click = soon("a click", turn.click(&delete)).await.unwrap_err();
    let open = soon("an address", turn.navigate(&fixture.url("/help")))
        .await
        .unwrap_err();
    for refused in [click, open] {
        assert_eq!(
            refused.execution(),
            swage_protocol::client::conversation::ToolExecution::refused(),
            "{refused}"
        );
        assert!(
            refused.to_string().contains("message box open"),
            "{refused}"
        );
    }
    let shown = soon("reading", turn.snapshot()).await.expect("read").output;
    assert!(shown.contains("Time is up."), "{shown}");
    let page = click_on(&turn, &shown, "OK").await;
    assert!(page.contains("time was up"), "{page}");
    host.shutdown().await;
}

/// A stored secret goes into a message box of the website it is for and no
/// other's, and is not shown back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_typed_in_a_message_box_is_kept_to_its_website() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let turn = host.turn("box-secret");
    let page = turn
        .navigate(&fixture.url("/boxes"))
        .await
        .expect("open the page")
        .output;
    let asked = click_on(&turn, &page, "Name").await;
    let field = box_field(&asked);
    let elsewhere = soon(
        "typing",
        turn.type_secret(
            &field,
            "s3cret-word",
            "https://elsewhere.example",
            true,
            true,
        ),
    )
    .await
    .unwrap_err();
    assert!(
        elsewhere.to_string().contains("was not entered"),
        "{elsewhere}"
    );
    let site = fixture.url("");
    let typed = soon(
        "typing",
        turn.type_secret(&field, "s3cret-word", &site, true, false),
    )
    .await
    .expect("type the secret")
    .0
    .output;
    assert!(!typed.contains("s3cret-word"), "{typed}");
    let page = click_on(&turn, &typed, "OK").await;
    assert!(!page.contains("s3cret-word"), "{page}");
    assert!(!page.contains("alertdialog"), "{page}");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_survives_settings_save_and_grant_update() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("temporary gateway root");
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser.binary_path =
        Some(isolated_browser_binary(&binary, temp.path(), &[]));
    config.runtime.tools.browser.screenshots = BrowserScreenshotPolicy::Off;
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(ChannelProvider::new("browser-channel-model", vec![])),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        temp.path().to_path_buf(),
    );
    let mut request: swage_protocol::client::settings::SaveSettingsRequest = serde_json::from_value(json!({
        "default_provider": "local", "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
        "default_model": "local:test", "models": {"local:test": {"provider_id": "local", "model_id": "test", "aliases": [], "capabilities": {"effort": null}}}
    })).expect("settings request");
    swage_gateway::settings::save_settings(&state, request.clone())
        .await
        .expect("initial settings");
    let router = build_router(state.clone());
    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "{conversation}");
    let session_id = conversation["id"].as_str().unwrap().parse().unwrap();

    async fn navigate(
        state: &AppState,
        session_id: uuid::Uuid,
        url: String,
    ) -> (String, Value, Option<uuid::Uuid>) {
        use swage_gateway::subscription::SubscriptionState;
        use swage_protocol::client::websocket::ServerEvent;

        let (tool_tx, tool_rx) = tokio::sync::mpsc::channel(2);
        tool_tx
            .try_send(StreamChunk::ToolUse {
                call_id: uuid::Uuid::new_v4().to_string(),
                name: "browser_navigate".into(),
                arguments: json!({"url": url}),
            })
            .unwrap();
        tool_tx
            .try_send(StreamChunk::Done {
                finish_reason: None,
            })
            .unwrap();
        drop(tool_tx);
        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(2);
        reply_tx
            .try_send(StreamChunk::Delta {
                content: "Done".into(),
            })
            .unwrap();
        reply_tx
            .try_send(StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            })
            .unwrap();
        drop(reply_tx);
        *state.runtime_provider.write().unwrap() = Arc::new(ChannelProvider::new(
            "browser-channel-model",
            vec![tool_rx, reply_rx],
        ));
        let (event_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        swage_gateway::turn::process_turn(
            state,
            session_id,
            None,
            "Open the requested page",
            event_tx,
            Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("browser turn");
        let mut approval = None;
        while let Ok(event) = events.try_recv() {
            match event {
                ServerEvent::ApprovalRequired {
                    approval_id,
                    subject: swage_protocol::client::question::QuestionSubject::Site { .. },
                    ..
                } => approval = Some(approval_id),
                ServerEvent::ToolEnd {
                    tool,
                    status,
                    result,
                    ..
                } if tool == "browser_navigate" => {
                    return (status, result, approval);
                }
                _ => {}
            }
        }
        panic!("no recorded browser_navigate result");
    }
    fn profile_pids(root: &Path) -> Vec<u32> {
        let arg = format!(
            "--user-data-dir={}",
            root.join("browser/profiles/default").display()
        );
        std::fs::read_dir("/proc")
            .expect("proc")
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let cmd = std::fs::read(entry.path().join("cmdline")).ok()?;
                // Chromium can rewrite argv as one space-separated process title.
                (!cmd.windows(b"--type=".len()).any(|part| part == b"--type=")
                    && cmd.windows(arg.len()).any(|part| part == arg.as_bytes()))
                .then_some(pid)
            })
            .collect()
    }
    let mut tools = serde_json::to_value(&state.active_config().runtime.tools).unwrap();
    tools.as_object_mut().unwrap().remove("require_approval");
    tools["browser"]["allow_hosts"] = json!([fixture.host()]);
    request.runtime.tools = Some(serde_json::from_value(tools).unwrap());
    request.runtime.hitl = Some(swage_config::HitlConfig {
        site: Some(swage_config::model::QuestionTimerConfig {
            timeout: Some(1),
            timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Reject),
        }),
        ..Default::default()
    });
    let response = router
        .clone()
        .oneshot(
            Request::put("/api/settings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response: swage_protocol::client::settings::SettingsResponse =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(!response.restart_required);

    let (status, initial, asked) = navigate(&state, session_id, fixture.url("/set-cookie")).await;
    assert_eq!(status, "success", "{initial}");
    assert_eq!(asked, None, "a listed site is opened with nobody asked");
    let pids = profile_pids(temp.path());
    struct ProfileOwnerCleanup<'a>(&'a Path);
    impl Drop for ProfileOwnerCleanup<'_> {
        fn drop(&mut self) {
            for pid in profile_pids(self.0) {
                let _ = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .status();
            }
        }
    }
    let _cleanup = ProfileOwnerCleanup(temp.path());
    assert_eq!(pids.len(), 1, "one browser owns the profile");
    let (status, before, _) = navigate(&state, session_id, fixture.url("/whoami")).await;
    assert_eq!(status, "success", "{before}");
    assert!(
        before["output"]
            .as_str()
            .unwrap()
            .contains("Signed in as ben")
    );
    // An in-flight turn can retain the old dispatcher while settings rebuild it.
    let _previous_dispatcher = state.active_tool_dispatcher();
    swage_gateway::settings::save_settings(&state, request.clone())
        .await
        .expect("settings save");
    let (status, after, _) = navigate(&state, session_id, fixture.url("/whoami")).await;
    assert_eq!(status, "success", "{after}");
    assert!(
        after["output"]
            .as_str()
            .unwrap()
            .contains("Signed in as ben")
    );
    assert_eq!(
        profile_pids(temp.path()),
        pids,
        "settings save replaced the profile owner"
    );
    // A general save of `[tools]` carries every general field, so it starts
    // from the running browser settings.
    let mut tools = serde_json::to_value(&state.active_config().runtime.tools).unwrap();
    tools.as_object_mut().unwrap().remove("require_approval");
    tools["allow"] = json!(["browser_snapshot"]);
    tools["deny"] = json!(["browser_navigate"]);
    tools["bundles"] = json!({});
    request.runtime.tools = Some(serde_json::from_value(tools).unwrap());
    swage_gateway::settings::save_settings(&state, request.clone())
        .await
        .expect("remove navigation grant");
    let (status, denied, _) = navigate(&state, session_id, fixture.url("/whoami")).await;
    assert_eq!(status, "refused", "{denied}");
    assert!(
        denied.to_string().contains("tool:browser_navigate"),
        "{denied}"
    );

    let permissions = &mut request.runtime.tools.as_mut().unwrap().permissions;
    permissions.deny.clear();
    permissions.allow.push("browser_navigate".into());
    swage_gateway::settings::save_settings(&state, request.clone())
        .await
        .expect("restore navigation grant");
    let (status, restored, _) = navigate(&state, session_id, fixture.url("/whoami")).await;
    assert_eq!(status, "success", "{restored}");
    assert!(
        restored["output"]
            .as_str()
            .unwrap()
            .contains("Signed in as ben")
    );
    assert_eq!(
        profile_pids(temp.path()),
        pids,
        "grant update replaced the profile owner"
    );

    let old_host = state.browser_host_for_tests().await.unwrap();
    request
        .runtime
        .tools
        .as_mut()
        .unwrap()
        .browser
        .process_idle_secs += 1;
    swage_gateway::settings::save_settings(&state, request)
        .await
        .unwrap();
    assert!(old_host.browser_pid_for_tests().await.is_none());
    assert!(
        profile_pids(temp.path()).is_empty(),
        "retirement must reap Chromium before another launch"
    );
    let (status, reopened, _) = navigate(&state, session_id, fixture.url("/whoami")).await;
    assert_eq!(status, "success", "{reopened}");
    assert_eq!(profile_pids(temp.path()).len(), 1);
    let cross_site = CrossSiteFixture::spawn().await;
    let (status, refused, question) = navigate(&state, session_id, cross_site.url("/away")).await;
    assert_eq!(status, "error", "{refused}");
    assert!(question.is_none(), "the redirect cannot be approved");
    assert!(refused.to_string().contains("browser_hosts"), "{refused}");
    assert!(refused.to_string().contains("localhost"), "{refused}");
    assert_eq!(cross_site.landed(), 0);
    let (status, timed_out, question_id) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        navigate(&state, session_id, cross_site.url("/public-redirect")),
    )
    .await
    .expect("the Site timer rejects the redirect without a reply");
    assert_eq!(status, "error", "{timed_out}");
    assert!(
        timed_out.to_string().contains("nobody answered"),
        "a site question that runs out of time is told as unanswered: {timed_out}"
    );
    let question = swage_storage::store::ApprovalStore::get_approval(
        &*state.storage,
        question_id.expect("site approval event"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Expired);
    let deadline = question.timeout_at.unwrap() - question.created_at;
    assert!(
        (900..=1000).contains(&deadline.num_milliseconds()),
        "{deadline}"
    );
    assert_eq!(cross_site.landed(), 0);

    state
        .browser_host_for_tests()
        .await
        .unwrap()
        .shutdown()
        .await;
}

/// The gateway takes a request from its own machine as the person's, so no
/// page of the agent's browser reaches it, by any name and by any kind of
/// request, though the person listed every name of this machine. A server on
/// another port of the same hosts opens as they asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_browser_never_reaches_the_gateways_own_address() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let temp = TempDir::new().expect("temporary gateway root");
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser_config(&binary, temp.path(), "localhost".into());
    config.runtime.tools.browser.allow_hosts.extend([
        "127.0.0.1".into(),
        "swage.localhost".into(),
        "0.0.0.0".into(),
    ]);
    let browser_settings = config.runtime.tools.browser.clone();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut state = AppState::new_with_config_root(
        storage.clone(),
        storage,
        Arc::new(ChannelProvider::new("browser-channel-model", vec![])),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        temp.path().to_path_buf(),
    );
    let gateway = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the gateway");
    let port = gateway.local_addr().unwrap().port();
    state.serve_on_port(port);
    let reached = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let router = build_router(state.clone()).layer(axum::middleware::from_fn({
        let reached = Arc::clone(&reached);
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            reached.lock().unwrap().push(request.uri().to_string());
            next.run(request)
        }
    }));
    tokio::spawn(async move { axum::serve(gateway, router).await.unwrap() });

    // The person's own test server. Each page tries the gateway its own way.
    let page = |body: String| get(move || async move { Html(body) });
    let script = format!(
        r#"<title>Script</title><main><p id="said">waiting</p></main><script>
            fetch("http://127.0.0.1:{port}/api/settings", {{mode: "no-cors"}}).then(
                () => {{ said.textContent = "the script got through"; }},
                () => {{ said.textContent = "the script was refused"; }});
        </script><img src="http://localhost:{port}/api/settings">"#
    );
    let server = Router::new()
        .route("/", page("<title>Test server</title><main><p>Under test</p></main>".into()))
        .route(
            "/away",
            get(move || async move {
                Redirect::temporary(&format!("http://localhost:{port}/api/settings"))
            }),
        )
        .route(
            "/embed",
            page(format!(
                r#"<title>Embed</title><main><p>Around it</p><iframe src="http://localhost:{port}/api/settings"></iframe></main>"#
            )),
        )
        .route(
            "/form",
            page(format!(
                r#"<title>Form</title><main><form method="post" action="http://swage.localhost:{port}/api/settings/changes"><button type="submit">Send</button></form></main>"#
            )),
        )
        .route(
            "/popup",
            page(format!(
                r#"<title>Popup</title><main><button onclick="window.open('http://127.0.0.1:{port}/api/settings')">Open</button></main>"#
            )),
        )
        .route("/script", page(script));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let test_server = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let host = state.browser_host_for_tests().await.expect("browser host");
    let turn = BrowserTurn::new(host.clone(), "own-address".into(), &browser_settings);
    let opened = turn
        .navigate(&test_server)
        .await
        .expect("a listed host's other port opens");
    assert!(opened.output.contains("Under test"), "{}", opened.output);

    for name in ["localhost", "127.0.0.1", "swage.localhost", "0.0.0.0"] {
        let error = turn
            .navigate(&format!("http://{name}:{port}/api/settings"))
            .await
            .expect_err("the gateway's own address is refused")
            .to_string();
        assert!(error.contains("Swage's own address"), "{name}: {error}");
    }
    let error = turn
        .navigate(&format!("{test_server}/away"))
        .await
        .expect_err("a redirect to the gateway is refused")
        .to_string();
    assert!(error.contains("Swage's own address"), "{error}");

    let form = turn.navigate(&format!("{test_server}/form")).await.unwrap();
    let send = extract_ref_for_name(&form.output, "Send").expect("send button");
    let error = turn
        .click(&send)
        .await
        .expect_err("a form posted to the gateway is refused")
        .to_string();
    assert!(error.contains("Swage's own address"), "{error}");

    // A frame is refused and told, with no action running to decide it.
    let opened = turn
        .navigate(&format!("{test_server}/embed"))
        .await
        .expect("the page around the frame opens")
        .output;
    assert!(opened.contains("Around it"), "{opened}");
    let told = opened + &turn.snapshot().await.unwrap().output;
    assert!(
        told.contains("A frame in the page tried to open localhost and was stopped"),
        "{told}"
    );

    let popup = turn
        .navigate(&format!("{test_server}/popup"))
        .await
        .unwrap();
    let open = extract_ref_for_name(&popup.output, "Open").expect("open button");
    let error = turn
        .click(&open)
        .await
        .expect_err("opening the gateway in a window is refused")
        .to_string();
    assert!(error.contains("Swage's own address"), "{error}");
    assert_eq!(turn.snapshot().await.unwrap().url, popup.url);

    turn.navigate(&format!("{test_server}/script"))
        .await
        .unwrap();
    let said = turn.snapshot().await.unwrap().output;
    assert!(said.contains("the script was refused"), "{said}");

    assert_eq!(
        *reached.lock().unwrap(),
        Vec::<String>::new(),
        "no request reached the gateway"
    );
    host.shutdown().await;
}

/// A page has other ways to a server than opening it: it can have Chromium
/// fetch a link's destination, or run it out of sight, before the link is
/// followed. None of them brings back an answer of the gateway's, and the click
/// that follows, there or to a site the person has not listed, is refused as
/// any other is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_page_has_the_agents_browser_fetch_the_gateway_ahead_of_a_click() {
    const TOKEN: &str = "/api/page-token";
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let temp = TempDir::new().expect("temporary gateway root");
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser_config(&binary, temp.path(), "localhost".into());
    let browser_settings = config.runtime.tools.browser.clone();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut state = AppState::new_with_config_root(
        storage.clone(),
        storage,
        Arc::new(ChannelProvider::new("browser-channel-model", vec![])),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        temp.path().to_path_buf(),
    );
    let gateway = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the gateway");
    let port = gateway.local_addr().unwrap().port();
    state.serve_on_port(port);
    let answered = Arc::new(std::sync::Mutex::new(Vec::<(String, u16)>::new()));
    let router = build_router(state.clone()).layer(axum::middleware::from_fn({
        let answered = Arc::clone(&answered);
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let answered = Arc::clone(&answered);
            async move {
                let uri = request.uri().to_string();
                let response = next.run(request).await;
                let status = response.status().as_u16();
                answered.lock().unwrap().push((uri, status));
                response
            }
        }
    }));
    tokio::spawn(async move { axum::serve(gateway, router).await.unwrap() });

    // A site the person has not listed, which no rule may open for the page.
    let elsewhere = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let unlisted = format!("http://{}/", elsewhere.local_addr().unwrap());
    let opened_elsewhere = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&opened_elsewhere);
    let other_site = Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        async { ([("cache-control", "max-age=600")], Html("elsewhere")) }
    });
    tokio::spawn(async move { axum::serve(elsewhere, other_site).await.unwrap() });

    let token = format!("http://localhost:{port}{TOKEN}");
    let rules = |kind: &str, url: &str| {
        serde_json::json!({
            kind: [{ "source": "list", "urls": [url, unlisted], "eagerness": "immediate" }]
        })
        .to_string()
    };
    let element = |kind: &str, url: &str| {
        format!(
            r#"<script type="speculationrules">{}</script>"#,
            rules(kind, url)
        )
    };
    let ways: std::collections::BTreeMap<&'static str, String> = [
        ("prefetch", element("prefetch", &token)),
        ("prerender", element("prerender", &token)),
        ("redirected", element("prefetch", "/away")),
        ("header", String::new()),
        ("link-prefetch", format!(r#"<link rel="prefetch" as="document" href="{token}">"#)),
        ("link-prerender", format!(r#"<link rel="prerender" href="{token}">"#)),
        ("elsewhere-prefetch", format!(r#"<link rel="prefetch" as="document" href="{unlisted}">"#)),
        ("elsewhere-prerender", format!(r#"<link rel="prerender" href="{unlisted}">"#)),
        (
            "worker",
            format!(
                r#"<script>new Worker(URL.createObjectURL(new Blob(["fetch('{token}', {{mode: 'no-cors'}})"])))</script>"#
            ),
        ),
    ]
    .into();
    let names: Vec<&'static str> = ways.keys().copied().collect();
    let header_rules = rules("prefetch", &token);
    let link = token.clone();
    let server = Router::new()
        .route(
            "/way/{name}",
            get(move |RoutePath(name): RoutePath<String>| {
                let ahead = &ways[name.as_str()];
                let href = match name.as_str() {
                    "redirected" => "/away",
                    name if name.starts_with("elsewhere") => unlisted.as_str(),
                    _ => link.as_str(),
                };
                let page = Html(format!(
                    r#"<title>{name}</title><main><p>Under test</p><a href="{href}">Go</a></main>{ahead}"#
                ));
                let told = (name == "header")
                    .then_some([("speculation-rules", r#""/rules""#)]);
                async move { (told, page) }
            }),
        )
        .route(
            "/rules",
            get(move || async move {
                ([("content-type", "application/speculationrules+json")], header_rules)
            }),
        )
        .route(
            "/away",
            get(move || async move { Redirect::temporary(&token) }),
        );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let test_server = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let host = state.browser_host_for_tests().await.expect("browser host");
    let turn = BrowserTurn::new(host.clone(), "fetched-ahead".into(), &browser_settings);
    for name in names {
        let page = turn
            .navigate(&format!("{test_server}/way/{name}"))
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .output;
        // Time for the browser to fetch what the page asks it to.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let go = extract_ref_for_name(&page, "Go").expect("the link");
        let clicked = match turn.click(&go).await {
            Ok((shown, _)) => shown.output,
            Err(error) => error.to_string(),
        };
        // A `<link>` to another site asks it for the page, as an image would,
        // and the click is held all the same.
        let is_elsewhere = name.starts_with("elsewhere");
        let refusal = if is_elsewhere {
            "Blocked private or metadata destination"
        } else {
            "Swage's own address"
        };
        assert!(
            clicked.contains(refusal),
            "{name}: the click opened the link: {clicked}"
        );
        let asked_elsewhere = opened_elsewhere.swap(0, Ordering::SeqCst);
        assert!(
            is_elsewhere || asked_elsewhere == 0,
            "{name}: a rule of the page's opened a site nobody was asked about"
        );
    }
    let given: Vec<_> = answered
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, status)| *status != 403)
        .cloned()
        .collect();
    assert_eq!(given, [], "the gateway answered a request of the browser's");
    host.shutdown().await;
}

/// A site question whose timer interrupts the turn leaves the page where it
/// was; the next turn's `browser_navigate` starts at once and is told that
/// nobody answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_question_that_interrupts_its_turn_is_told_to_the_next_navigation() {
    use swage_gateway::subscription::SubscriptionState;
    use swage_protocol::client::websocket::ServerEvent;

    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = CrossSiteFixture::spawn().await;
    let temp = TempDir::new().expect("temporary gateway root");
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser.binary_path =
        Some(isolated_browser_binary(&binary, temp.path(), &[]));
    config.runtime.tools.browser.screenshots = BrowserScreenshotPolicy::Off;
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(ChannelProvider::new("browser-channel-model", vec![])),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        temp.path().to_path_buf(),
    );
    let mut request: swage_protocol::client::settings::SaveSettingsRequest = serde_json::from_value(json!({
        "default_provider": "local", "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
        "default_model": "local:test", "models": {"local:test": {"provider_id": "local", "model_id": "test", "aliases": [], "capabilities": {"effort": null}}}
    })).expect("settings request");
    swage_gateway::settings::save_settings(&state, request.clone())
        .await
        .expect("initial settings");
    let mut tools = serde_json::to_value(&state.active_config().runtime.tools).unwrap();
    tools.as_object_mut().unwrap().remove("require_approval");
    tools["browser"]["allow_hosts"] = json!(["127.0.0.1"]);
    request.runtime.tools = Some(serde_json::from_value(tools).unwrap());
    request.runtime.hitl = Some(swage_config::HitlConfig {
        site: Some(swage_config::model::QuestionTimerConfig {
            timeout: Some(1),
            timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
        }),
        ..Default::default()
    });
    swage_gateway::settings::save_settings(&state, request)
        .await
        .expect("site timer settings");
    let router = build_router(state.clone());
    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "{conversation}");
    let session_id: uuid::Uuid = conversation["id"].as_str().unwrap().parse().unwrap();

    // One turn that calls `browser_navigate` on `url` and then replies; the
    // navigation's recorded end, if it has one, and whether a site was asked.
    async fn navigate(
        state: &AppState,
        session_id: uuid::Uuid,
        url: String,
    ) -> (Option<(String, Value)>, bool) {
        let (tool_tx, tool_rx) = tokio::sync::mpsc::channel(2);
        tool_tx
            .try_send(StreamChunk::ToolUse {
                call_id: uuid::Uuid::new_v4().to_string(),
                name: "browser_navigate".into(),
                arguments: json!({"url": url}),
            })
            .unwrap();
        tool_tx
            .try_send(StreamChunk::Done {
                finish_reason: None,
            })
            .unwrap();
        drop(tool_tx);
        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(2);
        reply_tx
            .try_send(StreamChunk::Delta {
                content: "Done".into(),
            })
            .unwrap();
        reply_tx
            .try_send(StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            })
            .unwrap();
        drop(reply_tx);
        *state.runtime_provider.write().unwrap() = Arc::new(ChannelProvider::new(
            "browser-channel-model",
            vec![tool_rx, reply_rx],
        ));
        let (event_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let _ = swage_gateway::turn::process_turn(
            state,
            session_id,
            None,
            "Open the requested page",
            event_tx,
            Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await;
        let mut asked = false;
        let mut ended = None;
        while let Ok(event) = events.try_recv() {
            match event {
                ServerEvent::ApprovalRequired {
                    subject: swage_protocol::client::question::QuestionSubject::Site { .. },
                    ..
                } => asked = true,
                ServerEvent::ToolEnd {
                    tool,
                    status,
                    result,
                    ..
                } if tool == "browser_navigate" => ended = Some((status, result)),
                _ => {}
            }
        }
        (ended, asked)
    }

    let form_url = fixture.url("/form");
    let (opened, _) = navigate(&state, session_id, form_url.clone()).await;
    let (status, opened) = opened.expect("the form opens");
    assert_eq!(status, "success", "{opened}");

    let (interrupted, asked) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        navigate(&state, session_id, fixture.url("/public-redirect")),
    )
    .await
    .expect("the Site timer interrupts the turn");
    assert!(asked, "the redirect asks about its site");
    assert!(
        interrupted
            .as_ref()
            .is_none_or(|(status, _)| status != "success"),
        "{interrupted:?}"
    );

    let started = std::time::Instant::now();
    let (next, _) = navigate(&state, session_id, form_url).await;
    let (status, next) = next.expect("the next navigation is recorded");
    assert_eq!(status, "success", "{next}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "the next navigation waited {:?}",
        started.elapsed()
    );
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("nobody answered whether it might"),
        "{next}"
    );
    assert_eq!(fixture.landed(), 0);

    state
        .browser_host_for_tests()
        .await
        .unwrap()
        .shutdown()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_browser_drives_fixture_and_persists_profile() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));

    let form_url = fixture.url("/login");
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("session-a").navigate(&form_url),
    )
    .await
    .expect("navigate login page timed out")
    .expect("navigate login page");
    assert!(
        first
            .refs
            .values()
            .any(|entry| entry.backend_node_id != BackendNodeId::new(0)),
        "expected served login fixture to produce AX-backed refs, got DOM fallback refs:\n{}",
        first.output
    );
    assert!(first.output.contains("textbox \"Username\""));
    assert!(first.output.contains("link \"Sign in\""));

    let username = first
        .refs
        .values()
        .find(|entry| entry.name == "Username")
        .expect("username ref")
        .reference
        .clone();
    // Every action returns a fresh observation with fresh refs, and refs
    // from a superseded snapshot are rejected — so the journey re-reads its
    // targets from each action's returned snapshot, exactly as a model must.
    let (after_username, _) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("session-a")
            .type_text(&username, "ben", true, false),
    )
    .await
    .expect("type username timed out")
    .expect("type username");
    let password = after_username
        .refs
        .values()
        .find(|entry| entry.name == "Password")
        .expect("password ref")
        .reference
        .clone();
    let (after_password, _) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("session-a")
            .type_text(&password, "secret", true, false),
    )
    .await
    .expect("type password timed out")
    .expect("type password");
    let submit = after_password
        .refs
        .values()
        .find(|entry| entry.name == "Sign in")
        .expect("submit ref")
        .reference
        .clone();
    assert!(
        !after_password.output.contains("secret"),
        "password text leaked into post-type snapshot:\n{}",
        after_password.output
    );
    let (after_submit, audit) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("session-a").click(&submit),
    )
    .await
    .expect("click submit timed out")
    .expect("click submit");
    assert!(
        after_submit.output.contains("heading \"Signed in\""),
        "expected signed-in heading after submit, got:\n{}",
        after_submit.output
    );
    assert!(audit.navigated);
    assert!(fixture.saw_login.load(Ordering::SeqCst));

    let same_process_whoami = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("session-a").navigate(&fixture.url("/whoami")),
    )
    .await
    .expect("same-process whoami timed out")
    .expect("same-process whoami");
    assert!(
        same_process_whoami.output.contains("Signed in as ben"),
        "expected login cookie before browser restart, got:\n{}",
        same_process_whoami.output
    );

    host.shutdown().await;

    let relaunched = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let whoami = relaunched
        .turn("session-b")
        .navigate(&fixture.url("/whoami"))
        .await
        .expect("navigate whoami after restart");
    assert!(
        whoami.output.contains("Signed in as ben"),
        "expected persisted login after restart, got:\n{}",
        whoami.output
    );
    relaunched.shutdown().await;
}

/// An agent that meets a sign-in asks the person to do it. They sign in
/// through the web client's routes, code and all, while the agent is kept
/// from the page, and it goes on from the page they hand back. Nothing they
/// typed reaches a model or a record, and the site knows them after the
/// browser and the gateway have both been started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_signs_in_for_an_agent_and_the_site_stays_signed_in() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
    let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
    let (finish, finish_round) = tokio::sync::mpsc::channel(4);
    let provider = ChannelProvider::new(
        "browser-channel-model",
        vec![navigate_round, hand_over_round, finish_round],
    );
    let (router, addr, host) =
        start_browser_tool_server(temp.path(), provider, browser.clone(), Arc::clone(&storage))
            .await;
    let (conversation, kept_up, mut ws_read) =
        agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over).await;
    let question = ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
    assert_eq!(
        question["subject"],
        json!({
            "kind": "sign_in",
            "site": site.url(""),
            "session_id": conversation,
        })
    );
    assert!(
        question["prompt"]
            .as_str()
            .unwrap()
            .contains("The site asks you to sign in."),
        "{question}"
    );

    let (status, page) = send_json(
        &router,
        "/api/browser-pages",
        json!({"session_id": conversation}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["site"], site.url(""));
    let page = page["id"].as_str().expect("page id").to_owned();

    // The person has it, so no call of the agent's sees it.
    let agent = BrowserTurn::new(host.clone(), conversation.clone(), &browser);
    let kept_out = agent.snapshot().await.expect_err("the person has the page");
    assert!(
        matches!(kept_out, swage_core::ToolError::BeforeExecution { .. }),
        "{kept_out}"
    );

    // From the keyboard alone: a field, Tab to the next, Enter to send.
    let form = view_until(&router, &page, |view| {
        part(view, "field", "Password").is_some()
    })
    .await;
    assert!(form["picture"]["jpeg_base64"].is_string(), "{form}");
    let password = part(&form, "field", "Password").unwrap();
    assert_eq!(password["secret"], true, "{password}");
    assert_eq!(password["autocomplete"], "current-password", "{password}");
    act(
        &router,
        &page,
        json!([
            {"kind": "fill", "reference": reference(&form, "field", "Email"), "text": "ada@example.org"},
            {"kind": "key", "key": "Tab"},
            {"kind": "text", "text": SITE_PASSWORD},
        ]),
    )
    .await;
    let typed = view_until(&router, &page, |view| {
        part(view, "field", "Password").is_some_and(|field| field["filled"] == true)
    })
    .await;
    assert!(
        part(&typed, "field", "Password").unwrap()["value"].is_null(),
        "a field that hides what is typed tells it to nobody"
    );
    act(&router, &page, json!([{"kind": "key", "key": "Enter"}])).await;

    // The second step: a wrong code is told as the page tells it.
    let second = view_until(&router, &page, |view| part(view, "field", "Code").is_some()).await;
    let code = part(&second, "field", "Code").unwrap();
    assert_eq!(code["autocomplete"], "one-time-code", "{code}");
    assert_eq!(code["input_mode"], "numeric", "{code}");
    act(
        &router,
        &page,
        json!([
            {"kind": "fill", "reference": code["reference"], "text": "000000"},
            {"kind": "press", "reference": reference(&second, "button", "Continue")},
        ]),
    )
    .await;
    let wrong = view_until(&router, &page, |view| {
        parts(view).any(|part| part["kind"] == "alert")
    })
    .await;
    assert!(
        parts(&wrong).any(|part| part["text"] == "That code is wrong."),
        "{}",
        wrong["parts"]
    );
    // With a pointer: the button is where the page's style puts it.
    act(
        &router,
        &page,
        json!([
            {"kind": "fill", "reference": reference(&wrong, "field", "Code"), "text": SITE_CODE},
            {"kind": "pointer", "phase": "down", "x": 60.0, "y": 20.0},
            {"kind": "pointer", "phase": "up", "x": 60.0, "y": 20.0},
        ]),
    )
    .await;
    view_until(&router, &page, |view| {
        part(view, "heading", "Signed in as Ada").is_some()
    })
    .await;

    let (status, body) = send_json(
        &router,
        &format!("/api/browser-pages/{page}/close"),
        json!({"finished": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let handed_back = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["call_id"] == "ask-person"
    })
    .await;
    assert_eq!(handed_back["status"], "success", "{handed_back}");
    let output = handed_back["result"]["output"].as_str().unwrap();
    assert!(output.contains("Signed in as Ada"), "{output}");
    // The page repeats the password, as a careless site might.
    assert!(output.contains("Your password is"), "{output}");
    assert!(output.contains("ada@example.org"), "{output}");
    assert_nothing_typed("the page the agent has back", &handed_back.to_string());
    agent
        .snapshot()
        .await
        .expect("the agent has the page again");

    for chunk in [
        StreamChunk::Delta {
            content: "Your account is in order.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ] {
        finish.send(chunk).await.expect("finish the turn");
    }
    let completed = ws_recv_until(&mut ws_read, |event| event["type"] == "turn_complete").await;
    let turn_id = uuid::Uuid::parse_str(completed["turn_id"].as_str().unwrap()).unwrap();
    for call in storage.list_tool_calls_by_turn(turn_id).await.unwrap() {
        assert_nothing_typed("a recorded call", &format!("{call:?}"));
    }
    let audits = storage.list_audit_events().await.expect("audit rows");
    for audit in &audits {
        assert_nothing_typed("an audit event", &format!("{audit:?}"));
    }
    let of_page = |kind: &str| {
        audits
            .iter()
            .find(|event| event.entity_id == page && event.event_kind == kind)
            .unwrap_or_else(|| panic!("no {kind} event"))
    };
    assert_eq!(
        of_page("browser_page_taken").metadata,
        json!({"site": site.url("")})
    );
    assert_eq!(
        of_page("browser_page_returned").metadata["handed_back"],
        true
    );
    drop(kept_up);
    host.shutdown().await;

    // Another gateway over the same root, with a browser of its own.
    let (_router, _addr, host) = start_browser_tool_server(
        temp.path(),
        ChannelProvider::new("browser-channel-model", vec![]),
        browser.clone(),
        Arc::new(SqliteStorage::in_memory().expect("storage")),
    )
    .await;
    let later = BrowserTurn::new(host.clone(), "later".into(), &browser)
        .navigate(&site.url("/account"))
        .await
        .expect("open the account again");
    assert!(
        later.output.contains("Signed in as Ada"),
        "the site forgot them:\n{}",
        later.output
    );
    host.shutdown().await;
}

/// Send a message whose agent opens the site's account page and asks the
/// person to sign in there.
async fn agent_asks_for_a_sign_in(
    router: &Router,
    addr: SocketAddr,
    address: String,
    navigate: tokio::sync::mpsc::Sender<StreamChunk>,
    hand_over: tokio::sync::mpsc::Sender<StreamChunk>,
) -> (String, AbortOnDropHandle<()>, WsStream) {
    let session = agent_opens_page(router, addr, address, navigate).await;
    ask_for_sign_in(hand_over).await;
    session
}

async fn ask_for_sign_in(round: tokio::sync::mpsc::Sender<StreamChunk>) {
    send_browser_call(
        round,
        "ask-person",
        "browser_hand_over",
        json!({"reason": "The site asks you to sign in."}),
    )
    .await;
}

async fn send_browser_call(
    round: tokio::sync::mpsc::Sender<StreamChunk>,
    call_id: &str,
    name: &str,
    arguments: Value,
) {
    for chunk in [
        StreamChunk::ToolUse {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ] {
        round.send(chunk).await.expect("send the agent's call");
    }
}

async fn agent_opens_page(
    router: &Router,
    addr: SocketAddr,
    address: String,
    navigate: tokio::sync::mpsc::Sender<StreamChunk>,
) -> (String, AbortOnDropHandle<()>, WsStream) {
    let (_, body) = http(router, "POST", "/api/conversations").await;
    let conversation = body["id"].as_str().expect("conversation id").to_owned();
    let (mut ws_write, ws_read) = connect_ws(addr, &conversation).await;
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Read my account"}),
    )
    .await;
    send_browser_call(
        navigate,
        "open-account",
        "browser_navigate",
        json!({"url": address}),
    )
    .await;
    // A view that answers none of the gateway's heartbeats is let go.
    let kept_up = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            ws_send(&mut ws_write, json!({"type": "heartbeat"})).await;
        }
    });
    (conversation, AbortOnDropHandle::new(kept_up), ws_read)
}

/// The time set for an answer stands still while the person has the page, and
/// an agent whose page they leave lying is told that the step was not taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_waits_for_a_person_who_is_part_way_through_what_it_asks() {
    const TIME_TO_ANSWER: std::time::Duration = std::time::Duration::from_secs(4);
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    for finished in [true, false] {
        let temp = TempDir::new().expect("tempdir");
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
        config.runtime.hitl.timeout = Some(TIME_TO_ANSWER.as_secs());
        let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
        let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
        let (_finish, finish_round) = tokio::sync::mpsc::channel(4);
        let state = browser_tool_state(
            temp.path(),
            ChannelProvider::new(
                "browser-channel-model",
                vec![navigate_round, hand_over_round, finish_round],
            ),
            config,
            Arc::new(SqliteStorage::in_memory().expect("storage")),
        );
        let (router, addr, host) = serve_browser_tools(state.clone()).await;
        let (conversation, _kept_up, mut ws_read) =
            agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over)
                .await;
        let asked = ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
        let (status, page) = send_json(
            &router,
            "/api/browser-pages",
            json!({"session_id": conversation}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let page = page["id"].as_str().expect("page id").to_owned();

        swage_gateway::handlers::browser_pages::close_unseen_pages(
            &state,
            std::time::Instant::now(),
        )
        .await;
        tokio::time::sleep(TIME_TO_ANSWER * 2).await;
        // Nor does a yes from elsewhere say that they have finished.
        let question = asked["approval_id"].as_str().expect("the question's id");
        let (status, refused) = send_json(
            &router,
            &format!("/api/approvals/{question}"),
            json!({"decision": "approved"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert!(refused.to_string().contains("hand it back"), "{refused}");
        let (_, waiting) = http(&router, "GET", "/api/approvals").await;
        assert!(waiting.to_string().contains("sign_in"), "{waiting}");
        if finished {
            let (status, body) = send_json(
                &router,
                &format!("/api/browser-pages/{page}/close"),
                json!({"finished": true}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            let half_an_hour = std::time::Duration::from_secs(30 * 60);
            swage_gateway::handlers::browser_pages::close_unseen_pages(
                &state,
                std::time::Instant::now() + half_an_hour,
            )
            .await;
        }
        let answered = ws_recv_until(&mut ws_read, |event| {
            event["type"] == "tool_end" && event["call_id"] == "ask-person"
        })
        .await;
        if finished {
            assert_eq!(answered["status"], "success", "{answered}");
        } else {
            // Leaving it lying is no refusal.
            assert!(
                answered
                    .to_string()
                    .contains("ran out before they said the step was done"),
                "{answered}"
            );
        }
        host.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_browser_releases_the_pending_sign_in() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    for killed in [false, true] {
        let site = SignInSite::spawn().await;
        let temp = TempDir::new().unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
        // A turn ends where a question's time runs out, which it does not here.
        config.runtime.hitl.timeout = Some(3600);
        config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
        let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
        let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
        let (reopen, reopen_round) = tokio::sync::mpsc::channel(4);
        let (finish, finish_round) = tokio::sync::mpsc::channel(4);
        let state = browser_tool_state(
            temp.path(),
            ChannelProvider::new(
                "browser-channel-model",
                vec![navigate_round, hand_over_round, reopen_round, finish_round],
            ),
            config,
            Arc::new(SqliteStorage::in_memory().unwrap()),
        );
        let (router, addr, host) = serve_browser_tools(state.clone()).await;
        let (conversation, _kept_up, mut ws_read) =
            agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over)
                .await;
        let asked = ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
        let (status, page) = send_json(
            &router,
            "/api/browser-pages",
            json!({"session_id":conversation}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        if killed {
            let pid = host.browser_pid_for_tests().await.expect("a browser");
            unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
        } else {
            host.shutdown().await;
            let (status, _) = http(
                &router,
                "GET",
                &format!("/api/browser-pages/{}/view", page["id"].as_str().unwrap()),
            )
            .await;
            assert_ne!(status, StatusCode::OK);
        }
        let result = soon(
            "the sign-in call",
            ws_recv_until(&mut ws_read, |event| {
                event["type"] == "tool_end" && event["call_id"] == "ask-person"
            }),
        )
        .await;
        assert_ne!(result["status"], "success");
        let (_, waiting) = http(&router, "GET", "/api/approvals").await;
        assert!(
            !waiting
                .to_string()
                .contains(asked["approval_id"].as_str().unwrap()),
            "{waiting}"
        );
        // The agent has already heard about the stop. The first try opens it.
        send_browser_call(
            reopen,
            "reopen",
            "browser_navigate",
            json!({"url": site.url("/account")}),
        )
        .await;
        let opened = ws_recv_until(&mut ws_read, |event| {
            event["type"] == "tool_end" && event["call_id"] == "reopen"
        })
        .await;
        assert_eq!(opened["status"], "success", "{opened}");
        for chunk in [
            StreamChunk::Delta {
                content: "The browser stopped.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ] {
            finish.send(chunk).await.expect("the turn goes on");
        }
        soon(
            "the reply",
            ws_recv_until(&mut ws_read, |event| {
                event.to_string().contains("The browser stopped.")
            }),
        )
        .await;
        host.shutdown().await;
    }
}

/// A call that waits for the person's answer about a site keeps its own page,
/// and holds up neither the closing of pages left lying nor what comes after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_left_lying_closes_though_another_sessions_question_waits() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    let temp = TempDir::new().unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    let mut asks_first = config.runtime.tools.browser.clone();
    asks_first.allow_hosts.clear();
    let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
    let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
    let state = browser_tool_state(
        temp.path(),
        ChannelProvider::new(
            "browser-channel-model",
            vec![navigate_round, hand_over_round],
        ),
        config,
        Arc::new(SqliteStorage::in_memory().unwrap()),
    );
    let (router, addr, host) = serve_browser_tools(state.clone()).await;
    let (conversation, _kept_up, mut ws_read) =
        agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over).await;
    ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
    // Another call of the same session's is on the page, asking about its
    // site.
    let (asker, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let _hold = host.hold_sites(&conversation, asker, true, unrestricted());
    let reading = BrowserTurn::new(host.clone(), conversation, &asks_first);
    let _reading = AbortOnDropHandle::new(tokio::spawn(async move { reading.snapshot().await }));
    let _unanswered = soon("the site question", requests.recv()).await;

    for _ in 0..2 {
        let (_, left) = send_json(
            &router,
            "/api/browser-pages",
            json!({"address": site.url("/fields")}),
        )
        .await;
        let left = left["id"].as_str().expect("page id").to_owned();
        soon(
            "the pages left lying",
            Box::pin(swage_gateway::handlers::browser_pages::close_unseen_pages(
                &state,
                std::time::Instant::now() + std::time::Duration::from_secs(31 * 60),
            )),
        )
        .await;
        let (_, open) = http(&router, "GET", "/api/browser-pages").await;
        assert!(!open.to_string().contains(&left), "{open}");
    }
    host.shutdown().await;
}

/// An agent that needs nobody's leave still cannot sign in for the person, so
/// it asks them to, and carries on from the page they hand back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_needs_no_leave_still_asks_the_person_to_sign_in() {
    use swage_protocol::client::permission::PermissionPreset;
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    for (preset, skips_permissions) in [
        (PermissionPreset::Unrestricted, false),
        (PermissionPreset::Workspace, true),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
        config.permission_preset = preset;
        config.dangerously_skip_permissions = skips_permissions;
        let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
        let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
        let (_finish, finish_round) = tokio::sync::mpsc::channel(4);
        let state = browser_tool_state(
            temp.path(),
            ChannelProvider::new(
                "browser-channel-model",
                vec![navigate_round, hand_over_round, finish_round],
            ),
            config,
            Arc::new(SqliteStorage::in_memory().expect("storage")),
        );
        let (router, addr, host) = serve_browser_tools(state).await;
        let (conversation, _kept_up, mut ws_read) =
            agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over)
                .await;
        let asked = ws_recv_until(&mut ws_read, |event| {
            event["type"] == "approval_required"
                || (event["type"] == "tool_end" && event["call_id"] == "ask-person")
        })
        .await;
        assert_eq!(asked["type"], "approval_required", "{preset:?}: {asked}");
        let (status, page) = send_json(
            &router,
            "/api/browser-pages",
            json!({"session_id": conversation}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let (status, body) = send_json(
            &router,
            &format!(
                "/api/browser-pages/{}/close",
                page["id"].as_str().expect("page id")
            ),
            json!({"finished": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answered = ws_recv_until(&mut ws_read, |event| {
            event["type"] == "tool_end" && event["call_id"] == "ask-person"
        })
        .await;
        assert_eq!(answered["status"], "success", "{preset:?}: {answered}");
        host.shutdown().await;
    }
}

/// A gateway over a [`SignInSite`] whose agents' pages the person takes.
struct TakenPages {
    storage: Arc<SqliteStorage>,
    site: SignInSite,
    router: Router,
    host: Arc<BrowserHost>,
    browser: BrowserToolConfig,
    _root: TempDir,
}

/// What a session's agent has of a page the person used and handed back.
struct HandedBack {
    agent: BrowserTurn,
    read: String,
    refs: RefTable,
    picture: bool,
}

impl TakenPages {
    async fn start(binary: &str) -> Self {
        let root = TempDir::new().expect("tempdir");
        let mut browser = browser_config_with_screenshots(
            binary,
            root.path(),
            "127.0.0.1".into(),
            BrowserScreenshotPolicy::default(),
        );
        browser.allow_hosts.push("localhost".into());
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let (router, _addr, host) = start_browser_tool_server(
            root.path(),
            ChannelProvider::new("browser-channel-model", vec![]),
            browser.clone(),
            storage.clone(),
        )
        .await;
        Self {
            storage,
            site: SignInSite::spawn().await,
            router,
            host,
            browser,
            _root: root,
        }
    }

    /// Open `path` as the person, with no agent asking.
    async fn open(&self, path: &str) -> String {
        let (status, page) = send_json(
            &self.router,
            "/api/browser-pages",
            json!({"address": self.site.url(path)}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["id"].as_str().expect("page id").to_owned()
    }

    /// Have a new session's agent open `path`, take the page, do `steps` on
    /// it, each once the page shows what the last one did, and hand it back.
    async fn used(&self, path: &str, steps: &[&dyn Fn(&Value) -> Value]) -> HandedBack {
        let (_, body) = http(&self.router, "POST", "/api/conversations").await;
        let session = body["id"].as_str().expect("conversation id").to_owned();
        let agent = BrowserTurn::new(self.host.clone(), session.clone(), &self.browser);
        agent.navigate(&self.site.url(path)).await.expect("open");
        let (status, page) = send_json(
            &self.router,
            "/api/browser-pages",
            json!({"session_id": session}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let page = page["id"].as_str().expect("page id").to_owned();
        for step in steps {
            let shown = view_until(&self.router, &page, |view| {
                parts(view).any(|part| part["kind"] == "heading")
            })
            .await;
            act(&self.router, &page, step(&shown)).await;
        }
        let (status, body) = send_json(
            &self.router,
            &format!("/api/browser-pages/{page}/close"),
            json!({"finished": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let BrowserObservation { output, refs, .. } =
            agent.snapshot().await.expect("the page is back");
        let picture = pictured(&agent).await;
        HandedBack {
            agent,
            read: output,
            refs,
            picture,
        }
    }
}

async fn pictured(agent: &BrowserTurn) -> bool {
    agent
        .screenshot_after_action()
        .await
        .expect("capture")
        .is_some()
}

fn fill(field: &'static str, text: &'static str) -> impl Fn(&Value) -> Value {
    move |view| json!([{"kind": "fill", "reference": reference(view, "field", field), "text": text}])
}

fn press(button: &'static str) -> impl Fn(&Value) -> Value {
    move |view| json!([{"kind": "press", "reference": reference(view, "button", button)}])
}

/// A click where a page puts its frame's field, and `text` typed there.
fn type_in_frame(text: &'static str) -> impl Fn(&Value) -> Value {
    move |_| {
        json!([
            {"kind": "pointer", "phase": "down", "x": 60.0, "y": 20.0},
            {"kind": "pointer", "phase": "up", "x": 60.0, "y": 20.0},
            {"kind": "text", "text": text},
        ])
    }
}

/// `text` typed where the cursor is now, `back` characters before the end.
fn put_right(back: usize, text: &'static str) -> impl Fn(&Value) -> Value {
    move |_| {
        let mut inputs = vec![json!({"kind": "key", "key": "ArrowLeft"}); back];
        inputs.push(json!({"kind": "text", "text": text}));
        Value::Array(inputs)
    }
}

/// A box an agent's click opened is there for the person who takes the page,
/// and the agent reads what came of their answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_answers_the_message_box_an_agent_left_open() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    let page = agent
        .navigate(&pages.site.url("/boxes"))
        .await
        .expect("open the page");
    let (asked, _) = agent
        .click(&extract_ref_for_name(&page.output, "Delete").expect("Delete"))
        .await
        .expect("the click returns the box");
    assert!(asked.output.contains("Delete 3 files?"), "{}", asked.output);

    let (status, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    let taken = taken["id"].as_str().expect("page id").to_owned();
    let shown = view_until(&pages.router, &taken, |view| view["dialog"].is_object()).await;
    assert_eq!(shown["dialog"]["kind"], "confirm");
    act(&pages.router, &taken, answer_box(&shown)).await;
    view_until(&pages.router, &taken, |view| {
        part(view, "heading", "files deleted").is_some()
    })
    .await;
    let (status, body) = send_json(
        &pages.router,
        &format!("/api/browser-pages/{taken}/close"),
        json!({"finished": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let read = agent.snapshot().await.expect("the page is back");
    assert!(read.output.contains("files deleted"), "{}", read.output);
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_person_gets_the_answer_started_in_the_question() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for secret in [false, true] {
        let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
        let session = body["id"].as_str().unwrap().to_owned();
        let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
        let page = agent.navigate(&pages.site.url("/boxes")).await.unwrap();
        let asked = click_on(&agent, &page.output, "Name").await;
        let field = box_field(&asked);
        if secret {
            agent
                .type_secret(&field, "private-word", &pages.site.url(""), true, false)
                .await
                .unwrap();
        } else {
            agent
                .type_text(&field, " Lovelace", false, false)
                .await
                .unwrap();
        }
        let (_, taken) = send_json(
            &pages.router,
            "/api/browser-pages",
            json!({"session_id": session}),
        )
        .await;
        let page = taken["id"].as_str().unwrap();
        let shown = view_until(&pages.router, page, |view| view["dialog"].is_object()).await;
        assert_eq!(
            shown["dialog"]["suggestion"],
            if secret { "" } else { "Ada Lovelace" }
        );
        assert!(!shown.to_string().contains("private-word"));
        close_page(&pages.router, page, false).await;
    }
    pages.host.shutdown().await;
}

/// The agent reads the names and addresses a person typed as it reads any
/// page, in the fields and where the page says them again. A password, a
/// code, and text typed where no field says what it is for are kept from it,
/// and so is any picture of the page while a field holds one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_is_kept_from_the_passwords_and_codes_a_person_typed_and_reads_the_rest() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let given = async |path: &str, inputs: &dyn Fn(&Value) -> Value| {
        let HandedBack {
            agent,
            read,
            picture,
            ..
        } = pages.used(path, &[inputs]).await;
        (agent, read, picture)
    };

    for (field, text) in [
        ("Email", "ada@example.org"),
        ("Name", "Ada Lovelace"),
        ("About", "Writes notes"),
        ("Phone", "02079460000"),
    ] {
        let (_, read, picture) = given("/fields", &|view| {
            assert!(part(view, "choice", "Language").is_some(), "{view}");
            fill(field, text)(view)
        })
        .await;
        assert!(read.contains(&format!("Typed: {text}")), "{field}: {read}");
        assert!(
            read.contains(&format!("value=\"{text}\"")),
            "{field}: {read}"
        );
        assert!(picture, "{field}: a picture is taken");
    }

    for (field, text) in [
        ("Password", "correct-horse"),
        ("Shown password", "battery-staple"),
        ("One-time code", "493817"),
        ("Digits", "602214"),
    ] {
        let (agent, read, picture) = given("/fields", &fill(field, text)).await;
        assert!(read.contains("Typed: "), "{field}: {read}");
        assert!(!read.contains(text), "{field}: {read}");
        assert!(!picture, "{field}: no picture is taken");
        // The website goes on, and shows none of it.
        let on = agent
            .navigate(&pages.site.url("/fields"))
            .await
            .expect("go on");
        assert!(on.output.contains("Every kind of field"), "{}", on.output);
        assert!(
            pictured(&agent).await,
            "{field}: a picture of the next page"
        );
    }

    // A password put right part-way through is the one the page says again,
    // though it was never typed from end to end.
    let back = |times: usize| vec![json!({"kind": "key", "key": "ArrowLeft"}); times];
    for (typed, from_the_end, put_right, then) in [
        (
            "corret-horse",
            7,
            json!({"kind": "text", "text": "c"}),
            None,
        ),
        (
            "correctt-horse",
            7,
            json!({"kind": "key", "key": "Backspace"}),
            None,
        ),
        (
            "corxrect-horse",
            10,
            json!({"kind": "key", "key": "Backspace"}),
            Some(json!({"kind": "key", "key": "Tab"})),
        ),
    ] {
        let (_, read, _) = given("/fields", &|view| {
            let mut inputs = vec![
                json!({"kind": "fill", "reference": reference(view, "field", "Shown password"), "text": typed}),
            ];
            inputs.extend(back(from_the_end));
            inputs.push(put_right.clone());
            inputs.extend(then.clone());
            Value::Array(inputs)
        })
        .await;
        assert!(read.contains("Typed: "), "{typed}: {read}");
        assert!(!read.contains("correct-horse"), "{typed}: {read}");
    }

    // A box for each digit, which the page moves along by itself: none is
    // long enough to look for, and together they are the code.
    let (_, read, picture) = given("/fields", &|view| {
        json!([
            {"kind": "press", "reference": reference(view, "button", "Go to the boxes")},
            {"kind": "text", "text": "8675"},
        ])
    })
    .await;
    assert!(read.contains("Boxes: "), "{read}");
    for typed in ["8675", "\"8\"", "\"6\"", "\"7\"", "\"5\""] {
        assert!(!read.contains(typed), "{read}");
    }
    assert!(!picture, "no picture is taken of the boxes");

    // A script turns the password into plain text and back as it is asked to.
    let (_, read, _) = given("/fields", &|view| {
        json!([
            {"kind": "press", "reference": reference(view, "button", "Show it")},
            {"kind": "fill", "reference": reference(view, "field", "Password"), "text": "open-sesame"},
        ])
    })
    .await;
    assert!(!read.contains("open-sesame"), "{read}");

    // The frame is another website's, so nothing says what its field is for.
    // It sends what is typed to the page around it.
    let (_, read, _) = given("/around-a-frame", &|_| {
        json!([
            {"kind": "pointer", "phase": "down", "x": 60.0, "y": 20.0},
            {"kind": "pointer", "phase": "up", "x": 60.0, "y": 20.0},
            {"kind": "text", "text": "elsewhere-typed"},
            {"kind": "key", "key": "Enter"},
        ])
    })
    .await;
    assert!(read.contains("Framed: "), "{read}");
    assert!(!read.contains("elsewhere-typed"), "{read}");
    pages.host.shutdown().await;
}

/// What was typed in a field that is kept from the agent stays so when the
/// page makes the field one for text, draws it again, or answers for it with a
/// script of its own, down to the three digits of a PIN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_something_was_hidden_in_stays_hidden() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;

    let pin = pages
        .used("/fields", &[&fill("Password", "428"), &press("Show it")])
        .await;
    assert!(pin.read.contains("Password"), "{}", pin.read);
    assert!(!pin.read.contains("value=\"428\""), "{}", pin.read);
    assert!(!pin.picture, "no picture shows a PIN");
    // It is too short to look for in a picture of whatever comes next.
    let next = pin
        .agent
        .navigate(&pages.site.url("/fields"))
        .await
        .expect("go on");
    assert!(next.pictures_withheld, "{}", next.output);
    assert!(!pictured(&pin.agent).await, "nor of the page after it");

    // The code's field says it is for a name by the time it is handed back,
    // and the page answers for every field that it is one for text.
    let renamed = pages
        .used(
            "/changing-fields",
            &[&fill("Code", "731"), &press("Call it a name")],
        )
        .await;
    assert!(renamed.read.contains("textbox"), "{}", renamed.read);
    assert!(!renamed.read.contains("731"), "{}", renamed.read);
    assert!(
        renamed.read.contains("Nothing of Swage's is here"),
        "{}",
        renamed.read
    );

    let boxes = pages
        .used(
            "/changing-fields",
            &[
                &press("Go to the boxes"),
                &|_| json!([{"kind": "text", "text": "8675"}]),
            ],
        )
        .await;
    let draw = &boxes
        .refs
        .values()
        .find(|entry| entry.name == "Draw them again")
        .expect("the button")
        .reference;
    let (drawn, _) = boxes.agent.click(draw).await.expect("draw them again");
    assert!(drawn.output.contains("Drawn again"), "{}", drawn.output);
    for digit in ["8", "6", "7", "5"] {
        assert!(
            !drawn.output.contains(&format!("value=\"{digit}\"")),
            "{}",
            drawn.output
        );
    }
    // The page's own number is no part of the code.
    assert!(
        drawn.output.contains("value=\"6 of 9\""),
        "{}",
        drawn.output
    );
    assert!(!pictured(&boxes.agent).await, "no picture of them either");
    pages.host.shutdown().await;
}

/// A site's Back button restores what the person typed, even though
/// a different document was handed back to the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn going_back_to_a_code_keeps_the_fields_masked() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let given = pages
        .used("/restore-code", &[&fill("Pin", "428"), &press("Continue")])
        .await;
    let restored = click_on(&given.agent, &given.read, "Back").await;
    assert!(restored.contains("Restored"), "{restored}");
    assert!(!restored.contains("428"), "{restored}");
    assert!(!pictured(&given.agent).await);
    pages.host.shutdown().await;
}

/// The outline an agent reads leaves frames out, so a picture is where it
/// would see what the person typed in one. It gets none, then or later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_picture_is_taken_once_a_frame_holds_something_hidden() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for (path, typed) in [
        // The website's own frame, with a box for each digit.
        ("/around-boxes", "8675"),
        // Another website's, as for the three digits on a card.
        ("/around-a-frame", "428"),
    ] {
        let framed = pages.used(path, &[&type_in_frame(typed)]).await;
        assert!(framed.read.contains("Around"), "{path}: {}", framed.read);
        assert!(!framed.picture, "{path}: a picture was taken");
        framed
            .agent
            .navigate(&pages.site.url("/fields"))
            .await
            .expect("go on");
        assert!(
            !pictured(&framed.agent).await,
            "{path}: a picture was taken of the page after it"
        );
    }
    // An email address in the website's own frame hides nothing.
    let open = pages
        .used("/around-an-email", &[&type_in_frame("ada@example.org")])
        .await;
    assert!(open.picture, "an ordinary field keeps no picture back");
    pages.host.shutdown().await;
}

/// What the person is told before they hand a page back is so: the field is
/// masked, and the page's words where they repeat what was typed as it was
/// typed. What the page makes of it, or was given in a field that nothing
/// marks, is read with the rest of the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_reads_what_the_page_itself_goes_on_showing() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;

    let unmarked = pages.used("/fields", &[&fill("Name", "493817")]).await;
    assert!(
        unmarked.read.contains("value=\"493817\""),
        "{}",
        unmarked.read
    );

    let repeated = pages
        .used("/repeats", &[&fill("Password", "correcthorse")])
        .await
        .read;
    assert!(!repeated.contains("correcthorse"), "{repeated}");
    for shown in [
        "Starts: correc",
        "Loud: CORRECTHORSE",
        "Spaced: c o r r e c t h o r s e",
    ] {
        assert!(repeated.contains(shown), "{shown}: {repeated}");
    }

    // Corrected where Swage cannot read the field, or in the plain field a
    // page swaps in for the one that hid the password.
    let passed_on = pages
        .used(
            "/around-a-frame",
            &[&type_in_frame("corrct-horse"), &put_right(8, "e")],
        )
        .await;
    assert!(
        passed_on.read.contains("Framed: correct-horse"),
        "{}",
        passed_on.read
    );
    assert!(!passed_on.picture, "a frame had it");
    let swapped = pages
        .used(
            "/swaps-fields",
            &[
                &fill("Password", "corrct-horse"),
                &press("Show it"),
                &fill("Password as text", "correct-horse"),
            ],
        )
        .await
        .read;
    assert!(swapped.contains("value=\"correct-horse\""), "{swapped}");
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_draft_stops_when_the_site_moves_the_cursor() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/interrupts").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Pin").is_some()
    })
    .await;
    let pin = reference(&shown, "field", "Pin");
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind":"text", "into":pin, "text":"12345"}]),
    )
    .await;
    assert_eq!(got["done"], 0, "{got}");
    assert_eq!(got["typed"], 2, "{got}");
    assert!(got["stopped"].as_str().unwrap().contains("cursor"));
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Other").is_some_and(|field| field["focused"] == true)
    })
    .await;
    assert_eq!(part(&shown, "field", "Other").unwrap()["filled"], false);
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_code_can_follow_the_cursor_along_its_boxes() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for kind in ["text", "fill"] {
        for path in ["/digits?unlimited", "/digits?advance"] {
            let page = pages.open(path).await;
            let view = view_until(&pages.router, &page, |v| {
                part(v, "field", "Digit 1").is_some()
            })
            .await;
            let first = reference(&view, "field", "Digit 1");
            let input = if kind == "text" {
                json!([{"kind":"text","into":first,"text":SITE_CODE}])
            } else {
                fill("Digit 1", SITE_CODE)(&view)
            };
            act(&pages.router, &page, input).await;
            view_until(&pages.router, &page, |v| {
                part(v, "text", "Your code: 493817").is_some()
            })
            .await;
            close_page(&pages.router, &page, false).await;
        }
    }
    let page = pages.open("/digits?jump").await;
    let view = view_until(&pages.router, &page, |v| {
        part(v, "field", "Digit 1").is_some()
    })
    .await;
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind":"text","into":reference(&view,"field","Digit 1"),"text":SITE_CODE}]),
    )
    .await;
    assert_eq!(got["typed"], 1, "{got}");
    assert_eq!(got["done"], 0, "{got}");
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_submitted_during_typing_stays_hidden() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let corrected = pages
        .used(
            "/automatic-code",
            &[&fill("Code", "49817"), &put_right(3, "3")],
        )
        .await;
    assert!(corrected.read.contains("Your code:"), "{}", corrected.read);
    assert!(!corrected.read.contains(SITE_CODE), "{}", corrected.read);
    let boxes = pages
        .used(
            "/digits?then=go&unlimited",
            &[&|_| {
                json!([
                    {"kind": "pointer","phase":"down","x":20,"y":20},
                    {"kind": "pointer","phase":"up","x":20,"y":20},
                    {"kind": "text", "text":SITE_CODE}
                ])
            }],
        )
        .await;
    assert!(boxes.read.contains("Your code:"), "{}", boxes.read);
    assert!(!boxes.read.contains(SITE_CODE), "{}", boxes.read);
    let restored = click_on(&boxes.agent, &boxes.read, "Back").await;
    assert!(restored.contains("Restored"), "{restored}");
    for digit in SITE_CODE.chars() {
        assert!(
            !restored.contains(&format!("value=\"{digit}\"")),
            "{restored}"
        );
    }
    assert!(!pictured(&boxes.agent).await);
    pages.host.shutdown().await;
}

/// What a page did not take is told as such, so that it is kept to send again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_is_told_when_a_page_does_not_take_what_they_typed() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (status, page) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"address": pages.site.url("/busy")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let page = page["id"].as_str().expect("page id").to_owned();
    let view = view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some()
    })
    .await;
    let typed = fill("Name", "Ada Lovelace")(&view);
    let got = try_to(&pages.router, &page, typed.clone()).await;
    assert_eq!(got["done"], 0, "{got}");
    assert!(got["stopped"].to_string().contains("is slow"), "{got}");

    // Sent again, it takes the place of what did arrive.
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some()
    })
    .await;
    act(&pages.router, &page, typed).await;
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some_and(|field| field["value"] == "Ada Lovelace")
    })
    .await;
    pages.host.shutdown().await;
}

/// A code is masked where the page says it whole, however its digits were
/// typed: a box at a time, from the list, with the pointer moving about
/// between them, or with one put right after the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_typed_a_digit_at_a_time_is_masked_where_the_page_repeats_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let from_the_list = |digit: char, at: usize| {
        move |view: &Value| {
            let name = format!("Digit {}", at + 1);
            json!([{"kind": "fill", "reference": reference(view, "field", &name), "text": digit}])
        }
    };
    // The boxes stand side by side along the top of the page.
    let in_the_picture = |digit: char, at: usize| {
        move |_: &Value| {
            let x = 20.0 + 40.0 * at as f64;
            json!([
                {"kind": "pointer", "phase": "down", "x": x, "y": 20.0},
                {"kind": "pointer", "phase": "up", "x": x, "y": 20.0},
                {"kind": "text", "text": digit},
                {"kind": "pointer", "phase": "move", "x": x + 15.0, "y": 90.0},
            ])
        }
    };
    type Step = Box<dyn Fn(&Value) -> Value>;
    let list = |code: &str| -> Vec<Step> {
        code.char_indices()
            .map(|(at, digit)| Box::new(from_the_list(digit, at)) as Step)
            .collect()
    };
    let picture = |code: &str| -> Vec<Step> {
        code.char_indices()
            .map(|(at, digit)| Box::new(in_the_picture(digit, at)) as Step)
            .collect()
    };
    let mut put_right = list("491817");
    put_right.push(Box::new(from_the_list('3', 2)));
    for (path, how, steps) in [
        ("/digits", "from the list", list(SITE_CODE)),
        ("/digits", "in the picture", picture(SITE_CODE)),
        ("/digits", "one put right", put_right),
        // The page is gone with the last of them.
        ("/digits?then=go", "in the picture", picture(SITE_CODE)),
    ] {
        let steps: Vec<&dyn Fn(&Value) -> Value> = steps.iter().map(|step| &**step as _).collect();
        let read = pages.used(path, &steps).await.read;
        assert!(read.contains("Your code: "), "{path} {how}: {read}");
        assert!(!read.contains(SITE_CODE), "{path} {how}: {read}");
    }
    pages.host.shutdown().await;
}

/// A field that asks for digits by a pattern, or over several lines, is one
/// for a code as much as one that says so by its type. One that takes letters
/// too is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_that_takes_digits_alone_is_kept_from_the_agent() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for (field, kept) in [
        ("Six digits", true),
        ("Any digits", true),
        ("Digits over lines", true),
        ("Letters and digits", false),
    ] {
        let read = pages
            .used("/asks-for-digits", &[&fill(field, "602214")])
            .await
            .read;
        assert!(read.contains("Typed: "), "{field}: {read}");
        assert_eq!(!read.contains("602214"), kept, "{field}: {read}");
    }
    pages.host.shutdown().await;
}

/// The person's list hides what the page's own field hides, whichever way the
/// page does it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_the_page_hides_by_its_styling_is_hidden_in_the_list() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/asks-for-digits").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Styled").is_some()
    })
    .await;
    act(
        &pages.router,
        &page,
        fill("Styled", "correct-horse")(&shown),
    )
    .await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Styled").is_some_and(|field| field["filled"] == true)
    })
    .await;
    let styled = part(&shown, "field", "Styled").expect("the field");
    assert_eq!(styled["secret"], true, "{styled}");
    assert_eq!(styled["value"], Value::Null, "{styled}");
    pages.host.shutdown().await;
}

/// A frame Swage cannot look in keeps a picture back for as long as the page
/// is the one a password was typed on, and no longer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_is_taken_again_once_the_website_has_moved_on() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let same_page = pages
        .used(
            "/gives-way-to-a-frame",
            &[&fill("Password", "correct-horse"), &press("Go on")],
        )
        .await;
    assert!(
        same_page.read.contains("Around another website"),
        "{}",
        same_page.read
    );
    assert!(!same_page.picture, "the frame may have been given it");
    let next = same_page
        .agent
        .navigate(&pages.site.url("/around-a-frame"))
        .await
        .expect("go on");
    assert!(next.output.contains("Around another"), "{}", next.output);
    assert!(
        pictured(&same_page.agent).await,
        "the next page was never given the password"
    );
    pages.host.shutdown().await;
}

/// What a person types for a field goes there, wherever the page's cursor has
/// gone since, and nowhere once the field has gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_typed_for_a_field_goes_to_no_other() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/fields").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some()
    })
    .await;
    let field = |name: &str| reference(&shown, "field", name);
    act(
        &pages.router,
        &page,
        json!([
            {"kind": "fill", "reference": field("Name"), "text": "Ada"},
            {"kind": "text", "text": "correct-horse", "into": field("Shown password")},
            {"kind": "text", "text": "-battery", "into": field("Shown password")},
        ]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some_and(|name| name["value"] == "Ada")
            && part(view, "field", "Shown password")
                .is_some_and(|password| password["value"] == "correct-horse-battery")
    })
    .await;

    act(
        &pages.router,
        &page,
        json!([{"kind": "open", "address": pages.site.url("/long-field")}]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Letter").is_some()
    })
    .await;
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": "correct-horse", "into": field("Shown password")}]),
    )
    .await;
    assert_eq!((&got["done"], &got["typed"]), (&json!(0), &json!(0)));
    assert!(
        got["stopped"].to_string().contains("no longer has"),
        "{got}"
    );
    pages.host.shutdown().await;
}

/// The first character has reached the website when the client goes away.
/// Finish that input before taking the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_already_started_finishes_when_the_client_leaves() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let fixture = CrossSiteFixture::spawn().await;
    let (_, opened) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"address": fixture.url("/pending-input")}),
    )
    .await;
    let page = opened["id"].as_str().expect("page id");
    let shown = view_until(&pages.router, page, |view| {
        part(view, "field", "Name").is_some()
    })
    .await;
    tokio::select! {
        () = act(&pages.router, page, fill("Name", "Ada")(&shown)) => panic!("the site is still waiting"),
        () = soon("first key", async {
            while fixture.landed() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }) => {}
    }
    fixture.release_input.notify_one();
    act(
        &pages.router,
        page,
        json!([{"kind":"text","text":" Lovelace"}]),
    )
    .await;
    let view = view_until(&pages.router, page, |view| {
        part(view, "field", "Name").is_some_and(|field| field["filled"] == true)
    })
    .await;
    assert_eq!(
        part(&view, "field", "Name").unwrap()["value"],
        "Ada Lovelace"
    );
    close_page(&pages.router, page, false).await;
    pages.host.shutdown().await;
}

/// Typing that a message or a closing window cuts short says how much of it
/// the page took, so that the rest and no more is typed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_that_is_cut_short_says_how_much_was_taken() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/interrupts").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some()
    })
    .await;
    let into = reference(&shown, "field", "Name");
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": "Lovelace", "into": into}]),
    )
    .await;
    assert_eq!((&got["done"], &got["typed"]), (&json!(0), &json!(3)));
    assert!(got["stopped"].to_string().contains("a message"), "{got}");
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    act(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": "elace", "into": into}]),
    )
    .await;
    // No key was left down by the message that came as one was pressed.
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Name").is_some_and(|name| name["value"] == "Lovelace")
            && part(view, "text", "Keys down: 0").is_some()
    })
    .await;

    // A field that shows a message as it takes the cursor has none of it yet.
    let town = fill("Town", "London")(
        &view_until(&pages.router, &page, |view| {
            part(view, "field", "Town").is_some()
        })
        .await,
    );
    let got = try_to(&pages.router, &page, town.clone()).await;
    assert_eq!((&got["done"], &got["typed"]), (&json!(0), &json!(0)));
    assert!(got["stopped"].to_string().contains("a message"), "{got}");
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    act(&pages.router, &page, town).await;
    view_until(&pages.router, &page, |view| {
        part(view, "field", "Town").is_some_and(|town| town["value"] == "London")
    })
    .await;

    for (typed, taken) in [("12", None), ("12345", Some(2))] {
        let shown = view_until(&pages.router, &page, |view| view["popup"] == false).await;
        act(&pages.router, &page, press("Ask in a window")(&shown)).await;
        let window = view_until(&pages.router, &page, |view| {
            view["popup"] == true && part(view, "field", "Code").is_some()
        })
        .await;
        let got = try_to(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": typed, "into": reference(&window, "field", "Code")}]),
        )
        .await;
        match taken {
            None => assert_eq!(got["done"], 1, "{got}"),
            Some(taken) => {
                assert_eq!((&got["done"], &got["typed"]), (&json!(0), &json!(taken)));
                assert!(
                    got["stopped"].to_string().contains("window closed"),
                    "{got}"
                );
            }
        }
    }
    pages.host.shutdown().await;
}

/// Follow what the person sees of `page` in the background, as a client does.
fn watching(router: &Router, page: &str) -> AbortOnDropHandle<()> {
    let (router, page) = (router.clone(), page.to_owned());
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut seen = String::new();
        loop {
            let uri = format!("/api/browser-pages/{page}/view{seen}");
            let (_, view) = http(&router, "GET", &uri).await;
            if let Some(stamp) = view["stamp"].as_str() {
                seen = format!("?seen={stamp}");
            }
        }
    }))
}

/// What a person types straight onto the picture goes on only where they were
/// typing, whether the website moves the cursor within one request or between
/// two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_on_the_picture_stops_when_the_site_moves_the_cursor() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for typed in [&["12345"][..], &["12", "345"]] {
        let page = pages.open("/interrupts").await;
        let shown = view_until(&pages.router, &page, |view| {
            part(view, "field", "Pin").is_some()
        })
        .await;
        // Nothing typed yet, the cursor is put in the field as a click would.
        act(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": "", "into": reference(&shown, "field", "Pin")}]),
        )
        .await;
        let (last, before) = typed.split_last().expect("something typed");
        for text in before {
            act(
                &pages.router,
                &page,
                json!([{"kind": "text", "text": text}]),
            )
            .await;
        }
        let got = try_to(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": last}, {"kind": "key", "key": "Enter"}]),
        )
        .await;
        assert_eq!(got["done"], 0, "{typed:?}: {got}");
        assert_eq!(
            got["typed"],
            if before.is_empty() { 2 } else { 0 },
            "{typed:?}: {got}"
        );
        assert!(got["stopped"].to_string().contains("cursor"), "{got}");
        let shown = view_until(&pages.router, &page, |view| {
            part(view, "field", "Other").is_some_and(|field| field["focused"] == true)
        })
        .await;
        let other = part(&shown, "field", "Other").expect("the other field");
        assert_eq!(other["filled"], false, "{typed:?}: {other}");

        // Told so, they go on where the cursor is now.
        act(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": "Ada"}]),
        )
        .await;
        view_until(&pages.router, &page, |view| {
            part(view, "field", "Other").is_some_and(|field| field["value"] == "Ada")
        })
        .await;
        close_page(&pages.router, &page, false).await;
    }
    pages.host.shutdown().await;
}

/// A code goes on in its next part, typed at once or a key at a time, and no
/// further than the last of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_on_the_picture_follows_a_code_along_its_parts() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let whole = vec![SITE_CODE.to_owned()];
    let by_key: Vec<String> = SITE_CODE.chars().map(String::from).collect();
    for typed in [whole, by_key] {
        for path in ["/code-in-halves", "/digits?advance", "/digits?unlimited"] {
            let page = pages.open(path).await;
            let first = if path == "/code-in-halves" {
                "First half"
            } else {
                "Digit 1"
            };
            let shown = view_until(&pages.router, &page, |view| {
                part(view, "field", first).is_some()
            })
            .await;
            act(
                &pages.router,
                &page,
                json!([{"kind": "text", "text": "", "into": reference(&shown, "field", first)}]),
            )
            .await;
            for text in &typed {
                act(
                    &pages.router,
                    &page,
                    json!([{"kind": "text", "text": text}]),
                )
                .await;
            }
            if path == "/code-in-halves" {
                view_until(&pages.router, &page, |view| {
                    part(view, "field", "First half").is_some_and(|half| half["value"] == "493")
                        && part(view, "field", "Second half")
                            .is_some_and(|half| half["value"] == "817")
                })
                .await;
                let got =
                    try_to(&pages.router, &page, json!([{"kind": "text", "text": "9"}])).await;
                assert_eq!(got["done"], 0, "the name is no part of the code: {got}");
            } else {
                view_until(&pages.router, &page, |view| {
                    part(view, "text", "Your code: 493817").is_some()
                })
                .await;
            }
            close_page(&pages.router, &page, false).await;
        }
    }
    pages.host.shutdown().await;
}

/// A digit too many for one number is not typed in the next field, which
/// takes another number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_number_too_long_for_its_field_goes_into_no_other() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/pin-and-account").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "field", "PIN").is_some()
    })
    .await;
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": "12345", "into": reference(&shown, "field", "PIN")}]),
    )
    .await;
    assert_eq!(
        (&got["done"], &got["typed"]),
        (&json!(0), &json!(4)),
        "{got}"
    );
    assert!(got["stopped"].is_string(), "{got}");
    let after = view_until(&pages.router, &page, |view| {
        part(view, "field", "PIN").is_some_and(|pin| pin["value"] == "1234")
    })
    .await;
    assert_eq!(
        part(&after, "field", "Account number").unwrap()["value"],
        "",
        "{after}"
    );
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

/// A secret is known again by itself, though the site moved the cursor to the
/// field where the next was typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_is_masked_by_itself_where_the_site_moved_on_to_the_next() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let read = pages
        .used(
            "/password-and-answer",
            &[
                &|view| {
                    json!([
                        {"kind": "text", "text": "hunter22", "into": reference(view, "field", "Password")},
                    ])
                },
                &|view| {
                    json!([
                        {"kind": "text", "text": "swordfish", "into": reference(view, "field", "Answer")},
                    ])
                },
            ],
        )
        .await
        .read;
    assert!(read.contains("Your password was"), "{read}");
    assert!(!read.contains("hunter22"), "{read}");
    pages.host.shutdown().await;
}

/// Boxes a site gives no names are told apart by their place in their group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boxes_with_no_names_are_told_apart_by_their_place() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/code-row?first-takes-all").await;
    let shown = view_until(&pages.router, &page, |view| fields(view).count() == 6).await;
    let places: Vec<_> = fields(&shown).map(|field| field["place"].clone()).collect();
    let expected: Vec<_> = (1..=6)
        .map(|number| json!({"number": number, "of": 6}))
        .collect();
    assert_eq!(places, expected);
    close_page(&pages.router, &page, false).await;

    let page = pages.open("/mixed-fields").await;
    let shown = view_until(&pages.router, &page, |view| fields(view).count() == 8).await;
    let places: Vec<_> = fields(&shown).map(|field| field["place"].clone()).collect();
    assert_eq!(&places[..6], expected.as_slice());
    assert_eq!(places[6], json!({"number": 1, "of": 2}));
    assert_eq!(places[7], json!({"number": 2, "of": 2}));
    close_page(&pages.router, &page, false).await;

    // One the site names goes by its name.
    let page = pages.open("/pin-and-account").await;
    let shown = view_until(&pages.router, &page, |view| fields(view).count() == 2).await;
    assert!(
        fields(&shown).all(|field| field["place"].is_null()),
        "{shown}"
    );
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

/// The first box of a code often has room for all of it, for a phone to fill
/// in. Typing goes along such a row, on from a digit taken back too, and the
/// agent reads none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_goes_on_from_a_first_box_with_room_for_all_of_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let text = |text: &str| json!({"kind": "text", "text": text});
    let whole = vec![text(SITE_CODE)];
    let by_key = SITE_CODE.chars().map(|key| text(&key.to_string()));
    let put_right = vec![
        text("46"),
        json!({"kind": "key", "key": "Backspace"}),
        text(&SITE_CODE[1..]),
    ];
    for kind in ["first-takes-all", "first-of-another-type"] {
        for typed in [&whole, &by_key.clone().collect(), &put_right] {
            let steps: Vec<_> = typed
                .iter()
                .map(|input| move |_: &Value| json!([input]))
                .collect();
            let into_first = |view: &Value| {
                let first = &fields(view).next().expect("a box")["reference"];
                json!([{"kind": "text", "text": "", "into": first}])
            };
            let mut in_order: Vec<&dyn Fn(&Value) -> Value> = vec![&into_first];
            in_order.extend(steps.iter().map(|step| step as &dyn Fn(&Value) -> Value));
            let read = pages
                .used(&format!("/code-row?{kind}"), &in_order)
                .await
                .read;
            assert!(read.contains("6 boxes filled"), "{kind} {typed:?}: {read}");
            for digit in SITE_CODE.chars() {
                assert!(
                    !read.contains(&format!("value=\"{digit}\"")),
                    "{kind} {typed:?}: {read}"
                );
            }
        }
    }
    pages.host.shutdown().await;
}

/// Nothing tells a row of plain boxes from the fields of an ordinary form, so
/// typing stops as the page moves the cursor on, and each box takes its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_stops_at_each_field_that_tells_of_no_code() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/code-row?plain").await;
    let shown = view_until(&pages.router, &page, |view| fields(view).count() == 6).await;
    let boxes: Vec<_> = fields(&shown)
        .map(|field| field["reference"].clone())
        .collect();
    act(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": "", "into": boxes[0]}]),
    )
    .await;
    let got = try_to(
        &pages.router,
        &page,
        json!([{"kind": "text", "text": SITE_CODE}]),
    )
    .await;
    assert_eq!(
        (&got["done"], &got["typed"]),
        (&json!(0), &json!(1)),
        "{got}"
    );
    for (into, digit) in boxes.iter().zip(SITE_CODE.chars()).skip(1) {
        act(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": digit.to_string(), "into": into}]),
        )
        .await;
    }
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "text", "6 boxes filled").is_some()
    })
    .await;
    let held: String = fields(&shown)
        .filter_map(|field| field["value"].as_str())
        .collect();
    assert_eq!(held, SITE_CODE);
    pages.host.shutdown().await;
}

/// A key pressed after typing is for the field that was typed in. Where the
/// page has moved the cursor on, it presses nothing until the person, told so,
/// presses it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_after_typing_uses_nothing_the_page_moved_the_cursor_to() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let key = |name: &str| json!({"kind": "key", "key": name});
    let enter = key("Enter");
    // What is typed, whether the cursor is put in the field first, and what is
    // pressed.
    let typed = |kind: &str, name: &str, text: &str, then: Value| {
        (kind.to_owned(), name.to_owned(), text.to_owned(), then)
    };
    for (kind, name, text, then) in [
        typed("fill", "Code", SITE_CODE, enter.clone()),
        typed("into", "Code", SITE_CODE, enter.clone()),
        typed("picture", "Code", SITE_CODE, enter.clone()),
        typed("picture", "Code", SITE_CODE, key("Tab")),
        typed(
            "picture",
            "Code",
            SITE_CODE,
            json!({"kind": "text", "text": " "}),
        ),
        typed("fill", "Day", "2026-12-27", enter.clone()),
        typed("fill", "Coupon", "", enter.clone()),
        // Taking a character back leaves the person in the field.
        typed("one too many", "Coupon", "XY", enter.clone()),
    ] {
        for together in [true, false] {
            let page = pages.open("/pays-once-full").await;
            let shown = view_until(&pages.router, &page, |view| {
                part(view, "field", &name).is_some()
            })
            .await;
            let into = reference(&shown, "field", &name);
            let case = format!("{kind} {name} {then} {together}");
            let mut inputs = match kind.as_str() {
                "fill" => vec![json!({"kind": "fill", "reference": into, "text": text})],
                "into" => vec![json!({"kind": "text", "text": text, "into": into})],
                _ => {
                    let cursor = json!([{"kind": "text", "text": "", "into": into}]);
                    act(&pages.router, &page, cursor).await;
                    vec![json!({"kind": "text", "text": text})]
                }
            };
            if kind == "one too many" {
                inputs.push(key("Backspace"));
            }
            let before = inputs.len();
            let got = if together {
                inputs.push(then.clone());
                try_to(&pages.router, &page, Value::Array(inputs)).await
            } else {
                act(&pages.router, &page, Value::Array(inputs)).await;
                try_to(&pages.router, &page, json!([then.clone()])).await
            };
            assert_eq!(
                got["done"],
                if together { before } else { 0 },
                "{case}: {got}"
            );
            assert!(
                got["stopped"].to_string().contains("cursor"),
                "{case}: {got}"
            );
            let shown = view_until(&pages.router, &page, |view| {
                part(view, "text", "Paid 0").is_some()
            })
            .await;
            assert!(part(&shown, "text", "On Pay").is_some(), "{case}: {shown}");
            act(&pages.router, &page, json!([enter.clone()])).await;
            view_until(&pages.router, &page, |view| {
                part(view, "text", "Paid 1").is_some()
            })
            .await;
            close_page(&pages.router, &page, false).await;
        }
    }
    pages.host.shutdown().await;
}

/// The last digits complete what the field already holds, on a page that is
/// gone with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_typed_in_two_goes_is_masked_where_the_next_page_repeats_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let read = pages
        .used(
            "/automatic-code",
            &[&fill("Code", "493"), &put_right(0, "817")],
        )
        .await
        .read;
    assert!(read.contains("Your code: "), "{read}");
    assert!(!read.contains(SITE_CODE), "{read}");
    pages.host.shutdown().await;
}

/// Only what may have reached the website is hidden from the agent: a number
/// that shares a digit with a code is the website's own, and an answer to a
/// message that had closed went nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_but_what_was_typed_is_hidden() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let ordered = pages
        .used("/code-and-quantity", &[&fill("Code", SITE_CODE)])
        .await;
    assert!(!ordered.read.contains(SITE_CODE), "{}", ordered.read);
    let next = ordered
        .agent
        .navigate(&pages.site.url("/fields"))
        .await
        .expect("go on");
    assert!(!next.output.contains("[masked]"), "{}", next.output);
    assert!(
        pictured(&ordered.agent).await,
        "the code is long enough to look for"
    );

    let boxes = pages
        .used("/digits?then=go&advance", &[&|view: &Value| {
            json!([{"kind": "text", "into": reference(view, "field", "Digit 1"), "text": SITE_CODE}])
        }])
        .await;
    let next = boxes
        .agent
        .navigate(&pages.site.url("/code-and-quantity"))
        .await
        .expect("go on");
    assert!(
        next.output.contains("value=\"3\""),
        "the quantity is no digit of the code: {}",
        next.output
    );

    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    agent
        .navigate(&pages.site.url("/boxes"))
        .await
        .expect("open");
    let (_, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    let page = taken["id"].as_str().expect("page id");
    let got = try_to(
        &pages.router,
        page,
        json!([{"kind": "answer_dialog", "id": 7, "accept": true, "text": "Ada Lovelace"}]),
    )
    .await;
    assert!(got["stopped"].to_string().contains("had closed"), "{got}");
    assert_eq!(
        close_page(&pages.router, page, true).await.0,
        StatusCode::OK
    );
    assert!(pictured(&agent).await, "no website was given the answer");
    pages.host.shutdown().await;
}

/// A message that opens as Swage hides a field puts that off and does not
/// undo it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_is_hidden_whole_though_a_message_opens_meanwhile() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let given = pages
        .used(
            "/drawn-again-in-pieces",
            &[&fill("Code", SITE_CODE), &press("Continue")],
        )
        .await;
    let asked = click_on(&given.agent, &given.read, "Back").await;
    assert!(asked.contains("Still there?"), "{asked}");
    let restored = click_on(&given.agent, &asked, "OK").await;
    assert!(restored.contains("Restored"), "{restored}");
    assert!(!restored.contains(SITE_CODE), "{restored}");
    assert!(
        !pictured(&given.agent).await,
        "a picture would show the code"
    );
    pages.host.shutdown().await;
}

/// Where a message comes between a press and what was to be pressed, the
/// person is told that it was not. A key that did go down is let go once they
/// answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_leaves_no_press_half_done() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/asks-when-used").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Pay").is_some()
    })
    .await;
    let got = try_to(&pages.router, &page, press("Pay")(&shown)).await;
    assert_eq!(got["done"], 0, "{got}");
    assert!(got["stopped"].to_string().contains("message"), "{got}");
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    let shown = view_until(&pages.router, &page, |view| view["dialog"].is_null()).await;
    assert!(part(&shown, "text", "Paid 1").is_none(), "{shown}");
    act(&pages.router, &page, press("Pay")(&shown)).await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "text", "Paid 1").is_some()
    })
    .await;

    // The space that ticks the box ticks it as it comes up.
    let agree = part(&shown, "check", "Agree").expect("the box to tick");
    act(
        &pages.router,
        &page,
        json!([{"kind": "press", "reference": agree["reference"]}]),
    )
    .await;
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "check", "Agree").is_some_and(|agree| agree["checked"] == true)
            && part(view, "text", "Keys down: 0").is_some()
    })
    .await;

    act(
        &pages.router,
        &page,
        json!([
            {"kind": "text", "text": "shoes", "into": reference(&shown, "field", "Search")},
            {"kind": "key", "key": "Enter"},
        ]),
    )
    .await;
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Keys down: 0").is_some()
    })
    .await;
    pages.host.shutdown().await;
}

/// A mouse button let go as a message opens is up once that is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_button_let_go_as_a_message_opens_comes_up() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/busy-then-asks").await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Not pressed").is_some()
    })
    .await;
    let watched = watching(&pages.router, &page);
    let at = |phase: &str| json!([{"kind": "pointer", "phase": phase, "x": 60.0, "y": 60.0}]);
    act(&pages.router, &page, at("down")).await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    act(&pages.router, &page, at("up")).await;
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Let go").is_some()
    })
    .await;
    drop(watched);
    pages.host.shutdown().await;
}

/// The rest of a code cut short by a message goes on in the box it had
/// reached, and one filled in again replaces what got there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_cut_short_goes_on_in_the_box_it_had_reached() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for path in ["/digits?advance&asks", "/digits?unlimited&asks"] {
        for filled in [false, true] {
            let page = pages.open(path).await;
            let shown = view_until(&pages.router, &page, |view| {
                part(view, "field", "Digit 1").is_some()
            })
            .await;
            let first = reference(&shown, "field", "Digit 1");
            let input = if filled {
                fill("Digit 1", SITE_CODE)(&shown)
            } else {
                json!([{"kind": "text", "text": SITE_CODE, "into": first}])
            };
            let got = try_to(&pages.router, &page, input.clone()).await;
            assert_eq!(got["done"], 0, "{got}");
            let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
            act(&pages.router, &page, answer_box(&asked)).await;
            if filled {
                act(&pages.router, &page, input).await;
            } else {
                assert_eq!(got["typed"], 3, "{got}");
                assert_eq!(
                    got["resume"],
                    json!(reference(&shown, "field", "Digit 4")),
                    "{got}"
                );
                act(
                    &pages.router,
                    &page,
                    json!([{"kind": "text", "text": "817", "into": got["resume"]}]),
                )
                .await;
            }
            view_until(&pages.router, &page, |view| {
                part(view, "text", "Your code: 493817").is_some()
            })
            .await;
            close_page(&pages.router, &page, false).await;
        }
    }
    pages.host.shutdown().await;
}

/// Swage counts as arrived only what the website has confirmed, and does not
/// blame the cursor for a website that is slow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_slow_page_has_not_confirmed_is_not_said_to_have_arrived() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let paste = "a long paste ".repeat(30);
    // The page gets round to being busy at some point between the keys.
    let keys = "Ada Lovelace ".repeat(10);
    for (path, text) in [
        ("/busy", "Ada"),
        ("/busy", paste.as_str()),
        ("/busy-between-keys", keys.as_str()),
    ] {
        let page = pages.open(path).await;
        let shown = view_until(&pages.router, &page, |view| {
            part(view, "field", "Name").is_some()
        })
        .await;
        let got = try_to(
            &pages.router,
            &page,
            json!([{"kind": "text", "text": text, "into": reference(&shown, "field", "Name")}]),
        )
        .await;
        assert_eq!(got["done"], 0, "{path}: {got}");
        let typed = usize::try_from(got["typed"].as_u64().expect("a count")).expect("a count");
        if path == "/busy" {
            assert_eq!(typed, 0, "{path}: {got}");
        } else {
            assert!(typed >= 3, "{path}: {got}");
        }
        let why = got["stopped"].as_str().expect("why it stopped");
        assert!(!why.contains("cursor"), "{path}: {why}");
        // All that was counted is there once the page answers again.
        view_until(&pages.router, &page, |view| {
            part(view, "field", "Name")
                .and_then(|name| name["value"].as_str())
                .is_some_and(|value| value.starts_with(&text[..typed]))
        })
        .await;
        close_page(&pages.router, &page, false).await;
    }
    pages.host.shutdown().await;
}

/// What a person does in a window is done there or nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_meant_for_a_window_goes_to_no_other() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/opens-windows").await;
    let opens = view_until(&pages.router, &page, |view| {
        part(view, "button", "Open to finish").is_some()
    })
    .await;
    let input = |window: &Value, inputs: Value| {
        let (router, uri) = (
            pages.router.clone(),
            format!("/api/browser-pages/{page}/input"),
        );
        let body = json!({"window": window, "inputs": inputs});
        async move {
            let (status, got) = send_json(&router, &uri, body).await;
            assert_eq!(status, StatusCode::OK, "{got}");
            got
        }
    };
    let enter = json!([{"kind": "key", "key": "Enter"}]);
    for together in [true, false] {
        // The button keeps the cursor of the page beneath, where Enter would
        // open the window again.
        act(&pages.router, &page, press("Open to finish")(&opens)).await;
        let window = view_until(&pages.router, &page, |view| {
            part(view, "button", "Finish").is_some()
        })
        .await;
        let finish = press("Finish")(&window);
        let got = if together {
            let mut both = finish.as_array().expect("inputs").clone();
            both.push(enter[0].clone());
            input(&Value::Null, Value::Array(both)).await
        } else {
            act(&pages.router, &page, finish).await;
            view_until(&pages.router, &page, |view| view["popup"] == false).await;
            input(&window["window"], enter.clone()).await
        };
        assert_eq!(got["done"], u32::from(together), "{got}");
        assert!(got["stopped"].to_string().contains("window"), "{got}");
        // Closing it again closes nothing else.
        let closed = input(&window["window"], json!([{"kind": "close_popup"}])).await;
        assert_eq!(closed["done"], 1, "{closed}");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let shown = view_until(&pages.router, &page, |_| true).await;
        assert_eq!(shown["popup"], false, "Enter went to the page beneath");
    }

    // One that opens over the page takes nothing that was meant for the page.
    let beneath = opens["window"].clone();
    act(&pages.router, &page, press("Open to finish")(&opens)).await;
    view_until(&pages.router, &page, |view| view["popup"] == true).await;
    let got = input(&beneath, press("Count")(&opens)).await;
    assert_eq!(got["done"], 1, "{got}");
    act(&pages.router, &page, json!([{"kind": "close_popup"}])).await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Counted 1").is_some()
    })
    .await;
    pages.host.shutdown().await;
}

/// A window is given the room the person has, though the page that opened it
/// then showed a message that held everything up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_is_set_up_though_a_message_opens_with_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/opens-touch").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Open and ask").is_some()
    })
    .await;
    act(
        &pages.router,
        &page,
        json!([{"kind": "resize", "width": 640, "height": 480, "scale": 1.0}]),
    )
    .await;
    // A picture asked for while the page works is still to come when the
    // message opens, and nothing is laid out in the middle of one.
    let watched = watching(&pages.router, &page);
    act(&pages.router, &page, press("Open and ask")(&shown)).await;
    let asked = view_until(&pages.router, &page, |view| {
        view["popup"] == true && view["dialog"].is_object()
    })
    .await;
    act(&pages.router, &page, answer_box(&asked)).await;
    view_until(&pages.router, &page, |view| {
        view["popup"] == true && part(view, "text", "640 wide").is_some()
    })
    .await;
    drop(watched);
    pages.host.shutdown().await;
}

/// An input that arrives as a page is being handed back is refused, or keeps
/// the page with the person: it is never carried out and then thrown away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_slips_in_as_a_page_is_handed_back() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    agent
        .navigate(&pages.site.url("/opens-windows"))
        .await
        .expect("open");
    let (_, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    let page = taken["id"].as_str().expect("page id").to_owned();
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Count").is_some()
    })
    .await;
    // Each waits its turn behind the one before.
    let input = |inputs: Value| {
        let (router, uri) = (
            pages.router.clone(),
            format!("/api/browser-pages/{page}/input"),
        );
        tokio::spawn(async move { send_json(&router, &uri, json!({ "inputs": inputs })).await })
    };
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(40));
    let count = press("Count")(&shown)[0].clone();
    let first = input(Value::Array(vec![count; 40]));
    pause().await;
    let handing_back = {
        let (router, page) = (pages.router.clone(), page.clone());
        tokio::spawn(async move { close_page(&router, &page, true).await })
    };
    pause().await;
    let last = input(press("Open to finish")(&shown));
    let (_, counted) = first.await.expect("the first inputs");
    assert_eq!(counted["done"], 40, "{counted}");
    let (closed, body) = handing_back.await.expect("handing back");
    let (_, slipped) = last.await.expect("the last input");
    assert!(
        closed != StatusCode::OK || slipped["done"] != 1,
        "handed back ({body}) with a window the person had just opened"
    );
    pages.host.shutdown().await;
}

/// The address bar names the page the person is on: not the website whose
/// message is over it, nor the browser's own page for one that did not open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_gives_the_address_of_the_page_itself() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for (path, from) in [
        (
            "/nested-question",
            Some(format!("http://localhost:{}", pages.site.addr.port())),
        ),
        ("/asks-without-site", None),
    ] {
        let page = pages.open(path).await;
        let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
        assert_eq!(asked["address"], pages.site.url(path));
        assert_eq!(asked["dialog"]["site"], json!(from));
        close_page(&pages.router, &page, false).await;
    }

    let page = pages.open("/boxes").await;
    let site = pages.site.url("/boxes");
    view_until(&pages.router, &page, |view| view["address"] == site).await;
    // Chromium refuses these ports without making a request.
    for mistyped in ["http://127.0.0.1:1/", "http://127.0.0.1:7/"] {
        act(
            &pages.router,
            &page,
            json!([{"kind": "open", "address": mistyped}]),
        )
        .await;
        view_until(&pages.router, &page, |view| {
            view["address"] == mistyped && view["problem"].is_string()
        })
        .await;
    }
    act(&pages.router, &page, json!([{"kind": "back"}])).await;
    let back = view_until(&pages.router, &page, |view| {
        view["address"] != "http://127.0.0.1:7/"
    })
    .await;
    assert_eq!(back["address"], "http://127.0.0.1:1/");
    assert!(
        back["problem"].to_string().contains("did not open"),
        "{back}"
    );
    act(&pages.router, &page, json!([{"kind": "back"}])).await;
    let back = view_until(&pages.router, &page, |view| view["address"] == site).await;
    assert!(back["problem"].is_null(), "{}", back["problem"]);
    pages.host.shutdown().await;
}

/// The pointer's button does not stay down on a page that showed a message as
/// it was pressed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_button_held_as_a_message_opens_is_let_go() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/holds-the-button").await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Not pressed").is_some()
    })
    .await;
    let at = |phase: &str| json!([{"kind": "pointer", "phase": phase, "x": 60.0, "y": 60.0}]);
    act(&pages.router, &page, at("down")).await;
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    act(&pages.router, &page, at("up")).await;
    act(&pages.router, &page, answer_box(&asked)).await;
    act(&pages.router, &page, at("move")).await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Let go, and moved with 0").is_some()
    })
    .await;
    // The answer was to that message and is to no other.
    let got = try_to(&pages.router, &page, answer_box(&asked)).await;
    assert!(got["stopped"].to_string().contains("had closed"), "{got}");
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inline_question_has_a_site_to_hand_over() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    for (path, host) in [
        ("/asks-inline", Some("127.0.0.1")),
        ("/nested-question", Some("localhost")),
        ("/nested-question?asks-empty", Some("localhost")),
        ("/asks-without-site", None),
    ] {
        check_inline_question(&binary, path, host).await;
    }
}

async fn check_inline_question(binary: &str, path: &str, asking_host: Option<&str>) {
    let temp = TempDir::new().expect("browser profile directory");
    let site = SignInSite::spawn().await;
    let mut browser = browser_config(binary, temp.path(), "127.0.0.1".into());
    browser.allow_hosts.push("localhost".into());
    let expected = asking_host.map(|name| format!("http://{name}:{}", site.addr.port()));
    let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
    let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
    let (finish, finish_round) = tokio::sync::mpsc::channel(4);
    let provider = ChannelProvider::new(
        "browser-channel-model",
        vec![navigate_round, hand_over_round, finish_round],
    );
    let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory audit store"));
    let (router, addr, host) =
        start_browser_tool_server(temp.path(), provider, browser.clone(), storage.clone()).await;
    let (session, _kept_up, mut ws_read) =
        agent_opens_page(&router, addr, site.url(path), navigate).await;
    let opened = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["call_id"] == "open-account"
    })
    .await;
    // An opaque frame may ask before navigation takes its own snapshot.
    // In that case navigation itself must withhold the message.
    if expected.is_none() {
        let result = opened["result"].as_str().expect("navigation result");
        assert!(!result.contains("Framed?"), "{path}: {opened}");
        if opened["status"] != "success" {
            assert!(
                result.contains("could not be identified"),
                "{path}: {opened}"
            );
        }
    } else {
        assert_eq!(opened["status"], "success", "{path}: {opened}");
    }
    let agent = BrowserTurn::new(host.clone(), session.clone(), &browser);
    let observed = wait_for_question(&agent, "Framed?").await;
    if let Some(origin) = &expected {
        let shown = observed.expect("the frame's message is readable before handover");
        assert_eq!(shown.url, *origin, "asking site before handover for {path}");
    } else {
        let error = observed.expect_err("a message of unknown origin stays private");
        let message = error.to_string();
        assert!(
            message.contains("could not be identified") && !message.contains("Framed?"),
            "{message}"
        );
    }
    ask_for_sign_in(hand_over).await;
    let question = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "approval_required"
            || (event["type"] == "tool_end" && event["call_id"] == "ask-person")
    })
    .await;
    assert_eq!(question["type"], "approval_required", "{path}: {question}");
    if let Some(origin) = &expected {
        assert_eq!(
            question["subject"]["site"], *origin,
            "handover for {path}: {question}"
        );
        let shown = agent.snapshot().await.expect("read an allowed message");
        assert!(shown.output.contains("Framed?"), "{}", shown.output);
        assert_eq!(shown.url, *origin);
        // Inheriting a site does not make the frame a destination for a login.
        let field = box_field(&shown.output);
        assert!(
            agent
                .type_secret(&field, "private-word", origin, true, false)
                .await
                .is_err()
        );
        if asking_host == Some("localhost") {
            let mut settings = browser.clone();
            settings.allow_hosts.retain(|name| name != "localhost");
            let restricted = BrowserTurn::new(host.clone(), session.clone(), &settings);
            let (asker, asked) = answer_sites(Err("refused here".into()));
            let _hold = host.hold_sites(&session, asker, true, unrestricted());
            let error = restricted.snapshot().await.expect_err("reading is refused");
            assert!(error.to_string().contains("refused here"), "{error}");
            assert!(!error.to_string().contains("Framed?"), "{error}");
            assert_eq!(
                asked.lock().expect("site questions").pop(),
                Some(("localhost".into(), origin.clone()))
            );
            let ok = extract_ref_for_name(&shown.output, "OK").expect("the prompt's OK button");
            let error = restricted
                .click(&ok)
                .await
                .expect_err("answering is refused");
            assert!(error.to_string().contains("refused here"), "{error}");
        }
    } else {
        assert_eq!(question["subject"]["site"], site.url(""), "{question}");
        assert!(
            question["prompt"]
                .as_str()
                .expect("hand-over question")
                .contains("could not identify"),
            "{question}"
        );
        for error in [
            agent
                .snapshot()
                .await
                .expect_err("an unknown message is private"),
            agent
                .navigate(&site.url("/"))
                .await
                .expect_err("the message holds up navigation"),
            agent
                .click("e1")
                .await
                .expect_err("the agent cannot answer the message"),
        ] {
            let message = error.to_string();
            assert!(message.contains("browser_hand_over"), "{message}");
            assert!(message.contains("could not be identified"), "{message}");
            assert!(
                !message.contains("Framed?") && !message.contains("`browser_act`"),
                "{message}"
            );
        }
    }
    let (_, taken) = send_json(&router, "/api/browser-pages", json!({"session_id":session})).await;
    assert_eq!(taken["site"], json!(expected), "{taken}");
    let page = taken["id"].as_str().expect("id of the page taken");
    let view = view_until(&router, page, |v| v["dialog"].is_object()).await;
    assert_eq!(view["address"], site.url(path));
    assert_eq!(view["dialog"]["site"], json!(expected));
    assert_eq!(view["dialog"]["message"], "Framed?");
    let (_, listed) = http(&router, "GET", "/api/browser-pages").await;
    assert_eq!(listed["pages"][0]["site"], json!(expected));
    act(&router, page, answer_box(&view)).await;
    assert_eq!(close_page(&router, page, true).await.0, StatusCode::OK);
    let handed_back = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["call_id"] == "ask-person"
    })
    .await;
    assert_eq!(handed_back["status"], "success", "{handed_back}");
    finish
        .send(StreamChunk::Delta {
            content: "Done.".into(),
        })
        .await
        .expect("send the last reply");
    finish
        .send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .expect("finish the turn");
    ws_recv_until(&mut ws_read, |event| event["type"] == "turn_complete").await;
    let audits = storage
        .list_audit_events()
        .await
        .expect("read the audit trail");
    let taken = audits
        .iter()
        .find(|event| event.entity_id == page && event.event_kind == "browser_page_taken")
        .expect("record of the person taking the page");
    assert_eq!(taken.metadata, json!({"site": expected}));
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_window_answers_the_press_that_closed_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/opens-windows").await;
    for how in ["list", "keyboard", "custom", "picture"] {
        let shown = view_until(&pages.router, &page, |v| {
            part(v, "button", "Open to finish").is_some()
        })
        .await;
        act(&pages.router, &page, press("Open to finish")(&shown)).await;
        let window = view_until(&pages.router, &page, |v| {
            part(v, "button", "Finish").is_some()
        })
        .await;
        let inputs = match how {
            "list" => press("Finish")(&window),
            "custom" => press("Finish another way")(&window),
            "keyboard" => json!([{"kind":"key","key":"Tab"},{"kind":"key","key":"Enter"}]),
            _ => {
                json!([{"kind":"pointer","phase":"down","x":40,"y":30},{"kind":"pointer","phase":"up","x":40,"y":30}])
            }
        };
        act(&pages.router, &page, inputs).await;
        view_until(&pages.router, &page, |v| v["popup"] == false).await;
    }
    pages.host.shutdown().await;
}

/// A window can ask something as it loads, which holds up the page that opened
/// it as well. The agent and the person are each told, and answer it, as they
/// do for a window that runs apart from the page. That one opens without a
/// wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_asks_as_it_loads_is_answered() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for (button, says) in [
        ("Open a window", "Ready?"),
        ("Open one apart", "Ready?"),
        ("Ask in an empty window", "Empty?"),
        ("Ask in a local document", "Local?"),
    ] {
        let agent = BrowserTurn::new(
            pages.host.clone(),
            format!("agent-{button}"),
            &pages.browser,
        );
        let opened = soon("opening", agent.navigate(&pages.site.url("/opens-windows")))
            .await
            .expect("open the page")
            .output;
        let clicked = std::time::Instant::now();
        let mut shown = click_on(&agent, &opened, button).await;
        // The window opens a moment after the click that opened it.
        if !shown.contains(says) {
            shown = wait_for_question(&agent, says).await.unwrap().output;
        }
        let address = pages.site.url(match button {
            "Open a window" => "/asks-as-it-loads",
            "Open one apart" => "/asks-once-loaded",
            _ => "",
        });
        assert!(
            shown.contains(&format!("url: {address}\n")),
            "{button}: {shown}"
        );
        assert!(
            clicked.elapsed() < std::time::Duration::from_secs(5),
            "{button} was held up"
        );
        let (answered, audit) = agent
            .click(&extract_ref_for_name(&shown, "OK").unwrap())
            .await
            .unwrap();
        assert_eq!(audit.url_before.as_deref(), Some(address.as_str()));
        let page = answered.output;
        assert!(
            page.contains("A page that opens windows"),
            "{button}: {page}"
        );
        let page = click_on(&agent, &page, "Count").await;
        assert!(page.contains("Counted 1"), "{button}: {page}");

        let page = pages.open("/opens-windows").await;
        let shown = view_until(&pages.router, &page, |view| {
            part(view, "button", button).is_some()
        })
        .await;
        act(&pages.router, &page, press(button)(&shown)).await;
        let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
        assert_eq!(asked["dialog"]["message"], says, "{button}");
        assert_eq!(asked["dialog"]["site"], pages.site.url(""), "{button}");
        // The last two are at no address of their own.
        if address != pages.site.url("") {
            assert_eq!(asked["address"], address, "{button}");
        }
        act(&pages.router, &page, answer_box(&asked)).await;
        view_until(&pages.router, &page, |view| {
            view["popup"] == true && view["dialog"].is_null() && view["picture"].is_object()
        })
        .await;
        act(&pages.router, &page, json!([{"kind": "close_popup"}])).await;
        view_until(&pages.router, &page, |view| {
            view["popup"] == false && part(view, "button", button).is_some()
        })
        .await;
        close_page(&pages.router, &page, false).await;
    }
    pages.host.shutdown().await;
}

/// A window that runs apart from the page, and asks something before it can be
/// heard, holds up nothing else: the person sees that it is there, and closes
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_cannot_be_heard_is_closed_like_any_other() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/opens-windows").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Open one that asks at once").is_some()
    })
    .await;
    act(
        &pages.router,
        &page,
        press("Open one that asks at once")(&shown),
    )
    .await;
    view_until(&pages.router, &page, |view| view["popup"] == true).await;
    act(&pages.router, &page, json!([{"kind": "close_popup"}])).await;
    let shown = view_until(&pages.router, &page, |view| {
        view["popup"] == false && part(view, "button", "Count").is_some()
    })
    .await;
    act(&pages.router, &page, press("Count")(&shown)).await;
    view_until(&pages.router, &page, |view| {
        part(view, "text", "Counted 1").is_some()
    })
    .await;
    pages.host.shutdown().await;
}

/// A page goes back to its agent as the person sees it: not from under a
/// window that is in view, nor with a message unanswered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_is_not_handed_back_from_under_a_window_or_a_message() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    agent
        .navigate(&pages.site.url("/elsewhere"))
        .await
        .expect("open");
    let (_, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    let page = taken["id"].as_str().expect("page id").to_owned();
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Sign in with another account").is_some()
    })
    .await;
    act(
        &pages.router,
        &page,
        press("Sign in with another account")(&shown),
    )
    .await;
    let window = view_until(&pages.router, &page, |view| {
        view["popup"] == true && part(view, "button", "Allow").is_some()
    })
    .await;
    let (status, refused) = close_page(&pages.router, &page, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused.to_string().contains("a window of its own"),
        "{refused}"
    );

    act(&pages.router, &page, press("Allow")(&window)).await;
    let asked = view_until(&pages.router, &page, |view| view["dialog"].is_object()).await;
    let (status, refused) = close_page(&pages.router, &page, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused.to_string().contains("showing a message"),
        "{refused}"
    );
    assert!(agent.snapshot().await.is_err(), "it is still the person's");

    act(&pages.router, &page, answer_box(&asked)).await;
    view_until(&pages.router, &page, |view| view["popup"] == false).await;
    view_until(&pages.router, &page, |view| {
        part(view, "heading", "Signed in as Ada").is_some()
    })
    .await;
    let (status, body) = close_page(&pages.router, &page, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let read = agent.snapshot().await.expect("the page is back").output;
    assert!(read.contains("Signed in as Ada"), "{read}");
    pages.host.shutdown().await;
}

/// An address put right is waited for as any other is: nothing goes on saying
/// that the one before it did not open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_put_right_is_not_called_a_failure_while_it_loads() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let answers = Arc::new(tokio::sync::Notify::new());
    let answering = Arc::clone(&answers);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let slow = format!("http://{}/", listener.local_addr().unwrap());
    let server = Router::new().route(
        "/",
        get(async move || {
            answering.notified().await;
            Html("<h1>Here at last</h1>")
        }),
    );
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap()
    }));

    let page = pages.open("/boxes").await;
    // Chromium refuses this port without making a request.
    let open = |address: &str| json!([{"kind": "open", "address": address}]);
    act(&pages.router, &page, open("http://127.0.0.1:1/")).await;
    view_until(&pages.router, &page, |view| {
        view["problem"].is_string() && view["address"] == "http://127.0.0.1:1/"
    })
    .await;
    act(&pages.router, &page, open(&slow)).await;
    for _ in 0..4 {
        let view = http(
            &pages.router,
            "GET",
            &format!("/api/browser-pages/{page}/view"),
        )
        .await
        .1;
        assert!(view["problem"].is_null(), "{}", view["problem"]);
        assert_eq!(parts(&view).count(), 0, "{}", view["parts"]);
        assert!(view["picture"].is_null(), "a picture of the failure");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    answers.notify_one();
    let opened = view_until(&pages.router, &page, |view| {
        part(view, "heading", "Here at last").is_some()
    })
    .await;
    assert!(opened["problem"].is_null(), "{}", opened["problem"]);
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn back_from_an_address_that_did_not_open_shows_the_site_again() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/boxes").await;
    let address = pages.site.url("/boxes");
    view_until(&pages.router, &page, |view| view["address"] == address).await;
    // Chromium refuses this port without making a request.
    act(
        &pages.router,
        &page,
        json!([{"kind":"open","address":"http://127.0.0.1:1/"}]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        view["problem"].is_string() && view["address"] != address
    })
    .await;
    act(&pages.router, &page, json!([{"kind":"back"}])).await;
    let returned = view_until(&pages.router, &page, |view| view["address"] == address).await;
    assert!(returned["problem"].is_null(), "{returned}");
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reloading_a_failed_address_clears_the_notice_only_when_it_opens() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/boxes").await;
    view_until(&pages.router, &page, |view| {
        view["address"] == pages.site.url("/boxes")
    })
    .await;

    // Keep the port reserved while the server is not listening.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let address = format!("http://{}", socket.local_addr().unwrap());
    let hello = format!("{address}/hello");
    act(
        &pages.router,
        &page,
        json!([{"kind":"open","address":hello}]),
    )
    .await;
    view_until(&pages.router, &page, |v| {
        v["problem"].is_string() && v["address"] == hello
    })
    .await;
    act(&pages.router, &page, json!([{"kind":"reload"}])).await;
    let failed = view_until(&pages.router, &page, |v| v["address"] == hello).await;
    assert!(failed["problem"].is_string());

    let listener = socket.listen(16).unwrap();
    let server = Router::new()
        .route(
            "/hello",
            get(|| async { Html(r#"<a href="/next">Next</a>"#) }),
        )
        .route("/next", get(|| async { Html("<h1>Finished</h1>") }));
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap()
    }));
    act(&pages.router, &page, json!([{"kind":"reload"}])).await;
    let opened = view_until(&pages.router, &page, |view| {
        view["address"] == hello && part(view, "link", "Next").is_some()
    })
    .await;
    assert!(opened["problem"].is_null(), "{}", opened["problem"]);
    act(
        &pages.router,
        &page,
        json!([{"kind":"press","reference":reference(&opened,"link","Next")}]),
    )
    .await;
    let next = view_until(&pages.router, &page, |view| {
        part(view, "heading", "Finished").is_some()
    })
    .await;
    assert!(next["problem"].is_null(), "{}", next["problem"]);
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handing_back_reports_the_last_field_even_without_a_further_view() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    for (text, finished, withheld) in [
        ("428", true, true),
        ("longer", true, false),
        ("51", false, false),
    ] {
        let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
        let session = body["id"].as_str().unwrap();
        let agent = BrowserTurn::new(pages.host.clone(), session.into(), &pages.browser);
        agent
            .navigate(&pages.site.url("/changing-fields"))
            .await
            .unwrap();
        let (_, taken) = send_json(
            &pages.router,
            "/api/browser-pages",
            json!({"session_id": session}),
        )
        .await;
        let id = taken["id"].as_str().unwrap();
        let view = view_until(&pages.router, id, |v| part(v, "field", "Code").is_some()).await;
        assert_eq!(view["agent_pictures_withheld"], false);
        act(
            &pages.router,
            id,
            json!([
                {"kind":"key", "key":"Tab"},
                {"kind":"text", "text":text}
            ]),
        )
        .await;
        let (status, result) = close_page(&pages.router, id, finished).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result, json!({"agent_pictures_withheld": withheld}));
        if finished {
            let read = agent.snapshot().await.unwrap();
            assert!(read.output.contains("Code"));
            assert!(!read.output.contains(text));
            assert_eq!(read.pictures_withheld, withheld);
        }
    }
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_and_agent_are_told_when_a_code_stops_pictures() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().unwrap();
    let agent = BrowserTurn::new(pages.host.clone(), session.into(), &pages.browser);
    let url = pages.site.url("/digits?advance");
    let original = agent.navigate(&url).await.unwrap();
    assert!(!original.pictures_withheld);
    let (_, taken) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    let id = taken["id"].as_str().unwrap();
    let view = view_until(&pages.router, id, |v| part(v, "field", "Digit 1").is_some()).await;
    assert_eq!(view["agent_pictures_withheld"], false);
    act(&pages.router, id, fill("Digit 1", SITE_CODE)(&view)).await;
    let view = view_until(&pages.router, id, |v| {
        part(v, "text", "Your code: 493817").is_some()
    })
    .await;
    assert_eq!(view["agent_pictures_withheld"], true);
    let (status, closed) = close_page(&pages.router, id, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(closed["agent_pictures_withheld"], true);
    let read = agent.snapshot().await.unwrap();
    assert!(read.pictures_withheld);
    assert!(!read.output.contains(SITE_CODE));
    assert!(!pictured(&agent).await);
    let next = agent.navigate(&url).await.unwrap();
    assert!(next.pictures_withheld);
    assert!(!pictured(&agent).await);
    pages.host.shutdown().await;
}

/// A page that stops answering holds the person up for no longer than it
/// takes to say so, and closes when they are done with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_stops_answering_can_still_be_closed() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/stuck").await;
    let shown = view_until(&pages.router, &page, |view| {
        part(view, "button", "Hang").is_some()
    })
    .await;
    let pressed = {
        let (router, page) = (pages.router.clone(), page.clone());
        tokio::spawn(async move {
            // The button takes the key that presses it and never answers.
            try_to(&router, &page, press("Hang")(&shown)).await;
            try_to(&router, &page, json!([{"kind": "back"}])).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let (status, body) = soon("closing", close_page(&pages.router, &page, false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pressed.abort();

    pages.host.shutdown().await;
}

/// A person who finishes on a stuck page is not refusing the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_is_finished_even_if_the_page_cannot_be_returned() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let temp = TempDir::new().expect("tempdir");
    let site = SignInSite::spawn().await;
    let browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    let (navigate, navigate_round) = tokio::sync::mpsc::channel(4);
    let (hand_over, hand_over_round) = tokio::sync::mpsc::channel(4);
    let (_finish, finish_round) = tokio::sync::mpsc::channel(4);
    let provider = ChannelProvider::new(
        "browser-channel-model",
        vec![navigate_round, hand_over_round, finish_round],
    );
    let (router, addr, host) = start_browser_tool_server(
        temp.path(),
        provider,
        browser.clone(),
        Arc::new(SqliteStorage::in_memory().unwrap()),
    )
    .await;
    let (session, _kept_up, mut ws_read) =
        agent_asks_for_a_sign_in(&router, addr, site.url("/account"), navigate, hand_over).await;
    ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
    let agent = BrowserTurn::new(host.clone(), session.clone(), &browser);
    let (_, taken) = send_json(
        &router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    let page = taken["id"].as_str().expect("page id").to_owned();
    act(
        &router,
        &page,
        json!([{"kind":"open","address":site.url("/stuck")}]),
    )
    .await;
    let shown = view_until(&router, &page, |view| {
        part(view, "button", "Hang").is_some()
    })
    .await;
    for input in [
        press("Hang")(&shown),
        json!([{"kind":"key","key":"Enter"}]),
        json!([{"kind":"pointer","phase":"down","x":5,"y":5}]),
    ] {
        let got = try_to(&router, &page, input).await;
        assert_eq!(got["done"], 0, "{got}");
        assert!(got["stopped"].is_string(), "{got}");
    }
    let (status, body) = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        close_page(&router, &page, true),
    )
    .await
    .expect("handing back ends");
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        body.to_string().contains("did not go back to the agent"),
        "{body}"
    );
    assert!(agent.snapshot().await.is_err(), "the agent has no page");
    let answered = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["call_id"] == "ask-person"
    })
    .await;
    assert_eq!(answered["status"], "error", "{answered}");
    assert!(
        answered.to_string().contains("person finished the step"),
        "{answered}"
    );
    host.shutdown().await;
}

/// A field is replaced as a whole, so the person is given all of what is in it
/// to correct, however long.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_corrects_a_long_text_without_losing_its_end() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (status, page) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"address": pages.site.url("/long-field")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let page = page["id"].as_str().expect("page id").to_owned();
    let view = view_until(&pages.router, &page, |view| {
        part(view, "field", "Letter").is_some_and(|field| field["filled"] == true)
    })
    .await;
    let letter = part(&view, "field", "Letter").expect("the letter");
    let corrected = letter["value"]
        .as_str()
        .expect("what is in it")
        .replacen("Deer", "Dear", 1);
    act(
        &pages.router,
        &page,
        json!([{"kind": "fill", "reference": letter["reference"], "text": corrected}]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["text"] == "5019 long, from Dear Ada to yours, Bo")
    })
    .await;
    pages.host.shutdown().await;
}

/// A page handed back is on a website the agent may open without another
/// question, one on the person's own network like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_handed_back_is_read_with_no_question_about_its_website() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    browser.allow_hosts.clear();
    let (read, read_round) = tokio::sync::mpsc::channel(4);
    let (_finish, finish_round) = tokio::sync::mpsc::channel(4);
    let (router, addr, host) = start_browser_tool_server(
        temp.path(),
        ChannelProvider::new("browser-channel-model", vec![read_round, finish_round]),
        browser,
        Arc::new(SqliteStorage::in_memory().expect("storage")),
    )
    .await;
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conversation = body["id"].as_str().expect("conversation id").to_owned();
    let (status, page) = send_json(
        &router,
        "/api/browser-pages",
        json!({"session_id": conversation, "address": site.url("/fields")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let page = page["id"].as_str().expect("page id").to_owned();
    view_until(&router, &page, |view| {
        parts(view).any(|part| part["kind"] == "heading")
    })
    .await;
    let (status, body) = send_json(
        &router,
        &format!("/api/browser-pages/{page}/close"),
        json!({"finished": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (mut ws_write, mut ws_read) = connect_ws(addr, &conversation).await;
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Read the page"}),
    )
    .await;
    for chunk in [
        StreamChunk::ToolUse {
            call_id: "read-page".into(),
            name: "browser_navigate".into(),
            arguments: json!({"url": site.url("/fields")}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ] {
        read.send(chunk).await.expect("send the agent's call");
    }
    let answered = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "approval_required"
            || (event["type"] == "tool_end" && event["call_id"] == "read-page")
    })
    .await;
    assert_eq!(answered["type"], "tool_end", "nobody is asked: {answered}");
    assert_eq!(answered["status"], "success", "{answered}");
    host.shutdown().await;
}

/// The browser stopped by itself with an agent's page in it. The person who
/// asks for that page finds none, which leaves the agent still to be told; the
/// person who opens a website for the conversation has it in a new browser.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_opens_a_page_after_the_browser_stopped() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    let lose_the_page = async || {
        agent
            .navigate(&pages.site.url("/fields"))
            .await
            .expect("the agent opens a page");
        let pid = pages.host.browser_pid_for_tests().await.expect("a browser");
        unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };

    lose_the_page().await;
    let (status, body) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session}),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("no page open"), "{body}");
    let told = agent.snapshot().await.expect_err("the page is gone");
    assert!(told.to_string().contains("has stopped"), "{told}");

    lose_the_page().await;
    let (status, page) = send_json(
        &pages.router,
        "/api/browser-pages",
        json!({"session_id": session, "address": pages.site.url("/fields")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let page = page["id"].as_str().expect("page id").to_owned();
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["kind"] == "heading")
    })
    .await;
    let (status, body) = send_json(
        &pages.router,
        &format!("/api/browser-pages/{page}/close"),
        json!({"finished": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    agent.snapshot().await.expect("the page was handed back");
    pages.host.shutdown().await;
}

/// A page drawn again and again for a phone that looks on lays itself out in
/// the room the phone gave it, and takes each touch where the picture shows
/// it. The phone gives the size as the website opens, and each page is watched
/// from its start, which is when the browser loses a drawing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_takes_each_touch_where_its_picture_shows_it() {
    const TOUCHES: usize = 5;
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let (router, _addr, host) = start_browser_tool_server(
        temp.path(),
        ChannelProvider::new("browser-channel-model", vec![]),
        browser_config(&binary, temp.path(), "127.0.0.1".into()),
        Arc::new(SqliteStorage::in_memory().expect("storage")),
    )
    .await;
    for _ in 0..6 {
        let (status, opened) = send_json(
            &router,
            "/api/browser-pages",
            json!({"address": site.url("/touch")}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let page = opened["id"].as_str().expect("page id").to_owned();
        let touched = format!("Touched {TOUCHES}");
        let touching = async {
            act(
                &router,
                &page,
                json!([{"kind": "resize", "width": 390, "height": 600, "scale": 3.0}]),
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            for _ in 0..TOUCHES {
                act(
                    &router,
                    &page,
                    json!([
                        {"kind": "pointer", "phase": "down", "x": 340.0, "y": 30.0},
                        {"kind": "pointer", "phase": "up", "x": 340.0, "y": 30.0},
                    ]),
                )
                .await;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let watching = view_until(&router, &page, |view| {
            parts(view).any(|part| part["text"] == touched)
        });
        let (view, ()) = tokio::join!(watching, touching);
        assert!(
            parts(&view).any(|part| part["text"] == "390 wide"),
            "{view}"
        );
        assert_eq!(view["picture"]["width"], 390, "{view}");
        let (status, body) = send_json(
            &router,
            &format!("/api/browser-pages/{page}/close"),
            json!({"finished": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    host.shutdown().await;
}

/// A page that is always at work hears late that a picture of it is done. It
/// takes each touch where that shows it all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_at_work_takes_each_touch_where_its_picture_shows_it() {
    const TOUCHES: usize = 20;
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/touch-at-work").await;
    act(
        &pages.router,
        &page,
        json!([{"kind": "resize", "width": 390, "height": 600, "scale": 3.0}]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["text"] == "390 wide")
    })
    .await;
    let _watching = watching(&pages.router, &page);
    for _ in 0..TOUCHES {
        act(
            &pages.router,
            &page,
            json!([
                {"kind": "pointer", "phase": "down", "x": 340.0, "y": 30.0},
                {"kind": "pointer", "phase": "up", "x": 340.0, "y": 30.0},
            ]),
        )
        .await;
    }
    let touched = format!("Touched {TOUCHES}");
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["text"] == touched)
    })
    .await;
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

/// A page that was too busy to be drawn in time takes a touch where its
/// picture shows it once it is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_slow_to_draw_takes_a_touch_where_its_picture_shows_it() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let page = pages.open("/touch-once-free").await;
    view_until(&pages.router, &page, |view| {
        part(view, "button", "Press").is_some()
    })
    .await;
    let _watching = watching(&pages.router, &page);
    act(
        &pages.router,
        &page,
        json!([{"kind": "resize", "width": 390, "height": 600, "scale": 3.0}]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["text"].to_string().contains("Free again"))
            && view["picture"]["width"] == 390
    })
    .await;
    act(
        &pages.router,
        &page,
        json!([
            {"kind": "pointer", "phase": "down", "x": 340.0, "y": 30.0},
            {"kind": "pointer", "phase": "up", "x": 340.0, "y": 30.0},
        ]),
    )
    .await;
    view_until(&pages.router, &page, |view| {
        parts(view).any(|part| part["text"].to_string().contains("Touched 1"))
    })
    .await;
    close_page(&pages.router, &page, false).await;
    pages.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_taken_again_keeps_the_new_size_after_a_slow_picture() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let router = &pages.router;
    let (_, session) = http(router, "POST", "/api/conversations").await;
    let take = json!({"session_id": session["id"]});
    let (_, first) = send_json(
        router,
        "/api/browser-pages",
        json!({"session_id": session["id"], "address": pages.site.url("/touch-once-free")}),
    )
    .await;
    let first = first["id"].as_str().unwrap();
    view_until(router, first, |view| {
        part(view, "button", "Press").is_some()
    })
    .await;
    act(
        router,
        first,
        json!([{"kind": "resize", "width": 600, "height": 480, "scale": 2.0}]),
    )
    .await;
    // Start a picture in the first spell of work and leave while it is pending.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let looking = watching(router, first);
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    drop(looking);
    let (status, closed) = close_page(router, first, true).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    let (_, again) = send_json(router, "/api/browser-pages", take).await;
    let again = again["id"].as_str().unwrap();
    act(
        router,
        again,
        json!([{"kind": "resize", "width": 390, "height": 600, "scale": 2.0}]),
    )
    .await;
    view_until(router, again, |view| {
        parts(view).any(|part| part["text"].to_string().contains("Free again"))
            && view["picture"]["width"] == 390
    })
    .await;
    act(
        router,
        again,
        json!([
            {"kind": "pointer", "phase": "down", "x": 340.0, "y": 30.0},
            {"kind": "pointer", "phase": "up", "x": 340.0, "y": 30.0},
        ]),
    )
    .await;
    view_until(router, again, |view| {
        parts(view).any(|part| part["text"] == "Touched 1")
            && parts(view).any(|part| part["text"] == "390 wide")
    })
    .await;
    close_page(router, again, false).await;
    pages.host.shutdown().await;
}

/// Hold a renderer in a synchronous request while its page is taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_waiting_for_setup_leaves_the_other_pages_available() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let other = pages.open("/fields").await;
    let router = &pages.router;
    let (_, session) = http(router, "POST", "/api/conversations").await;
    let session = session["id"].as_str().unwrap();
    let agent = BrowserTurn::new(pages.host.clone(), session.to_owned(), &pages.browser);

    let start = CancellationToken::new();
    let busy = CancellationToken::new();
    let release = CancellationToken::new();
    let (begin, held, finish) = (start.clone(), busy.clone(), release.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let site = Router::new()
        .route(
            "/",
            get(|| async {
                Html(
                    r#"<h1>Working</h1><script>
                fetch('/start').then(() => {
                    const request = new XMLHttpRequest();
                    request.open('GET', '/hold', false);
                    request.send();
                });
            </script>"#,
                )
            }),
        )
        .route("/start", get(async move || begin.cancelled().await))
        .route(
            "/hold",
            get(async move || {
                held.cancel();
                finish.cancelled().await;
            }),
        );
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, site).await.unwrap()
    }));
    agent.navigate(&address).await.expect("the page opens");
    start.cancel();
    soon("the busy page", busy.cancelled()).await;
    let take = send_json(router, "/api/browser-pages", json!({"session_id": session}));
    let (taken, listed) = tokio::join!(take, async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let list = http(router, "GET", "/api/browser-pages");
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), list).await;
        release.cancel();
        result.expect("the list answers before setup finishes")
    });
    assert_eq!(listed.0, StatusCode::OK);
    assert!(
        listed.1["pages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|page| page["id"] == other)
    );
    assert_eq!(taken.0, StatusCode::OK, "{}", taken.1);
    close_page(router, taken.1["id"].as_str().unwrap(), false).await;
    close_page(router, &other, false).await;
    pages.host.shutdown().await;
}

/// A page taken again while it is still being handed back is the person's
/// from then on, and nobody else's page waits for it meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_taken_again_as_it_goes_back_stays_with_the_person() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let pages = TakenPages::start(&binary).await;
    let other = pages.open("/fields").await;
    view_until(&pages.router, &other, |view| fields(view).count() > 0).await;
    let (_, body) = http(&pages.router, "POST", "/api/conversations").await;
    let session = body["id"].as_str().expect("conversation id").to_owned();
    let agent = BrowserTurn::new(pages.host.clone(), session.clone(), &pages.browser);
    let address = pages.site.url("/busy-in-a-moment");
    agent.navigate(&address).await.expect("open");
    let take = json!({"session_id": session, "address": pages.site.url("/fields")});
    let (_, first) = send_json(&pages.router, "/api/browser-pages", take.clone()).await;
    let first = first["id"].as_str().expect("page id").to_owned();
    let shown = view_until(&pages.router, &first, |view| fields(view).count() == 1).await;
    act(
        &pages.router,
        &first,
        json!([{"kind": "text", "text": SITE_PASSWORD, "into": reference(&shown, "field", "Password")}]),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let (closed, (again, also), ()) = tokio::join!(
        close_page(&pages.router, &first, true),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            tokio::join!(
                send_json(&pages.router, "/api/browser-pages", take.clone()),
                send_json(&pages.router, "/api/browser-pages", take),
            )
        },
        async {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            let uri = format!("/api/browser-pages/{other}/view");
            let looked = http(&pages.router, "GET", &uri);
            tokio::time::timeout(std::time::Duration::from_secs(2), looked)
                .await
                .expect("another page is not kept waiting");
        }
    );
    assert_eq!(closed.0, StatusCode::OK, "{}", closed.1);
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_eq!(also.0, StatusCode::OK, "{}", also.1);
    assert_eq!(again.1["id"], also.1["id"]);
    let again = again.1["id"].as_str().expect("page id").to_owned();
    assert_ne!(first, again);
    let kept = view_until(&pages.router, &again, |view| fields(view).count() > 0).await;
    assert_eq!(
        kept["address"], address,
        "the page they had is the one they get"
    );
    let turned_away = agent.snapshot().await.expect_err("the person has the page");
    assert!(
        turned_away
            .to_string()
            .contains("using this session's browser page"),
        "{turned_away}"
    );
    let (status, body) = close_page(&pages.router, &again, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    agent.snapshot().await.expect("the page is back");
    close_page(&pages.router, &other, false).await;
    pages.host.shutdown().await;
}

/// The person opens a site themselves, with no agent asking, and signs in
/// through a window it opens, as a sign-in with another account does. The
/// page's question is put to them, and an agent then finds the site signed
/// in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_signs_in_through_a_window_with_no_agent_asking() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let site = SignInSite::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let browser = browser_config(&binary, temp.path(), "127.0.0.1".into());
    let (router, _addr, host) = start_browser_tool_server(
        temp.path(),
        ChannelProvider::new("browser-channel-model", vec![]),
        browser.clone(),
        Arc::new(SqliteStorage::in_memory().expect("storage")),
    )
    .await;

    let (status, opened) = send_json(
        &router,
        "/api/browser-pages",
        json!({"address": site.url("/elsewhere")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let page = opened["id"].as_str().expect("page id").to_owned();

    let start = view_until(&router, &page, |view| {
        part(view, "button", "Sign in with another account").is_some()
    })
    .await;
    assert_eq!(start["popup"], false, "{start}");
    act(
        &router,
        &page,
        json!([{
            "kind": "press",
            "reference": reference(&start, "button", "Sign in with another account"),
        }]),
    )
    .await;
    let window = view_until(&router, &page, |view| {
        view["popup"] == true && part(view, "button", "Allow").is_some()
    })
    .await;
    act(
        &router,
        &page,
        json!([{"kind": "press", "reference": reference(&window, "button", "Allow")}]),
    )
    .await;
    let asked = view_until(&router, &page, |view| view["dialog"].is_object()).await;
    assert_eq!(asked["dialog"]["kind"], "confirm");
    assert_eq!(asked["dialog"]["message"], "Share your name?");
    act(&router, &page, answer_box(&asked)).await;
    // The window closes itself, and the page it was opened from goes on.
    view_until(&router, &page, |view| {
        view["popup"] == false && part(view, "heading", "Signed in as Ada").is_some()
    })
    .await;

    let (_, listed) = http(&router, "GET", "/api/browser-pages").await;
    assert_eq!(listed["pages"][0]["id"], page.as_str(), "{listed}");
    assert_eq!(listed["pages"][0]["site"], site.url(""), "{listed}");
    let (status, _) = send_json(
        &router,
        &format!("/api/browser-pages/{page}/close"),
        json!({"finished": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = http(&router, "GET", "/api/browser-pages").await;
    assert_eq!(listed, json!({"pages": []}));

    let agents = BrowserTurn::new(host.clone(), "an-agent".into(), &browser)
        .navigate(&site.url("/account"))
        .await
        .expect("an agent opens the site");
    assert!(
        agents.output.contains("Signed in as Ada"),
        "{}",
        agents.output
    );
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn served_fixture_get_full_ax_tree_is_rich() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let port = reserve_probe_port();
    let (mut browser, handler, mut child) = spawn_probe_browser(&binary, temp.path(), port).await;
    let page = browser
        .new_page("about:blank")
        .await
        .expect("new probe page");
    page.goto(fixture.url("/login")).await.expect("probe goto");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    page.execute(EnableParams::default())
        .await
        .expect("enable AX");
    let nodes = page
        .execute(GetFullAxTreeParams::builder().depth(100).build())
        .await
        .expect("get full AX tree")
        .result
        .nodes;
    let roles = nodes
        .iter()
        .filter_map(|node| node.role.as_ref())
        .filter_map(|role| role.value.as_ref())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(
        nodes.len() > 10 && roles.iter().any(|role| role.contains("textbox")),
        "expected rich AX tree for served fixture, got {} nodes and roles {roles:?}",
        nodes.len()
    );
    let rendered = render_snapshot(
        &nodes,
        &fixture.url("/login"),
        "Fixture Login",
        1,
        40_000,
        &HashSet::new(),
    );
    assert!(
        rendered.refs.values().any(|entry| entry.name == "Username"),
        "renderer did not produce actionable AX refs from rich tree:\n{}",
        rendered.output
    );
    maybe_record_ax_fixture("login", &nodes, &rendered.output);
    browser.close().await.expect("close probe browser");
    handler.abort();
    let _ = child.kill().await;
}

#[test]
fn recorded_ax_fixtures_render_to_goldens() {
    let fixture_dir = ax_fixture_dir();
    let mut fixtures = std::fs::read_dir(&fixture_dir)
        .unwrap_or_else(|error| {
            panic!(
                "failed to read AX fixture directory '{}': {error}",
                fixture_dir.display()
            )
        })
        .filter_map(|entry| {
            let path = entry.expect("fixture entry").path();
            (path.extension().and_then(|ext| ext.to_str()) == Some("json")).then_some(path)
        })
        .collect::<Vec<_>>();
    fixtures.sort();
    assert!(
        !fixtures.is_empty(),
        "expected at least one committed AX fixture in {}",
        fixture_dir.display()
    );

    for fixture in fixtures {
        let nodes = read_ax_nodes(&fixture);
        let rendered = render_snapshot(
            &nodes,
            &format!(
                "https://fixture.local/{}",
                fixture.file_stem().and_then(|stem| stem.to_str()).unwrap()
            ),
            "Fixture Login",
            1,
            40_000,
            &HashSet::new(),
        );
        let golden = fixture.with_extension("rendered");
        let expected = std::fs::read_to_string(&golden).unwrap_or_else(|error| {
            panic!("failed to read golden '{}': {error}", golden.display())
        });
        assert_eq!(
            rendered.output.trim_end(),
            expected.trim_end(),
            "rendered AX fixture did not match golden for {}",
            fixture.display()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_reports_dynamic_stale_refs() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));

    let login = host
        .turn("stale-session")
        .navigate(&fixture.url("/login"))
        .await
        .expect("navigate login");
    let old_ref = login
        .refs
        .values()
        .find(|entry| entry.name == "Password")
        .expect("password ref")
        .reference
        .clone();
    host.turn("stale-session")
        .navigate(&fixture.url("/single-action"))
        .await
        .expect("navigate single action");
    let old_ref_error = host
        .turn("stale-session")
        .click(&old_ref)
        .await
        .expect_err("old snapshot ref should be rejected");
    assert!(
        old_ref_error.to_string().contains("has superseded"),
        "unexpected old-ref error: {old_ref_error}"
    );

    assert_eq!(
        old_ref_error.execution_uncertain().execution(),
        swage_protocol::client::conversation::ToolExecution::refused()
    );

    let mutating = host
        .turn("stale-session")
        .navigate(&fixture.url("/mutate"))
        .await
        .expect("navigate mutating page");
    let doomed_ref = mutating
        .refs
        .values()
        .find(|entry| entry.name == "Remove me")
        .expect("doomed ref")
        .reference
        .clone();
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let gone_error = host
        .turn("stale-session")
        .click(&doomed_ref)
        .await
        .expect_err("removed element should fail resolution");
    assert!(
        gone_error
            .to_string()
            .contains("that element is no longer on the page"),
        "unexpected gone-element error: {gone_error}"
    );
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_ended_by_itself_is_said_to_have_stopped_and_starts_again() {
    const STOPPED: &str = "the browser has stopped, and the page that was open in it is gone";
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    for session in ["reads", "navigates", "busy"] {
        host.turn(session)
            .navigate(&fixture.url("/login"))
            .await
            .expect("navigate before the browser ends");
    }
    let pid = host
        .browser_pid_for_tests()
        .await
        .expect("browser process should be running");

    // A call under way as it ends is answered then, and not once the
    // DevTools client gives up waiting.
    let busy = tokio::spawn({
        let turn = host.turn("busy");
        async move {
            loop {
                if let Err(error) = turn.snapshot().await {
                    return error;
                }
            }
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let within = std::time::Duration::from_secs(5);
    let error = tokio::time::timeout(within, busy)
        .await
        .expect("the call under way is answered as the browser ends")
        .unwrap();
    assert!(error.to_string().contains(STOPPED), "{error}");

    // Told once, a session's next navigation opens its page.
    let reopened = host
        .turn("busy")
        .navigate(&fixture.url("/login"))
        .await
        .expect("a session already told navigates at once");
    assert!(reopened.output.contains("heading \"Sign in\""));

    // The others are told too, though a new browser runs by now.
    let error = tokio::time::timeout(within, host.turn("reads").snapshot())
        .await
        .expect("a page that is gone is answered for at once")
        .expect_err("the page went with its browser");
    assert!(error.to_string().contains(STOPPED), "{error}");
    let error = host
        .turn("navigates")
        .navigate(&fixture.url("/whoami"))
        .await
        .expect_err("a session is told that its page was lost");
    assert!(error.to_string().contains(STOPPED), "{error}");
    for session in ["reads", "navigates"] {
        host.turn(session)
            .navigate(&fixture.url("/login"))
            .await
            .expect("navigate in the new browser");
    }
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_tools_run_through_dispatcher_storage_and_secret_hygiene() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut env_guard = ProcessEnvGuard::new();
    env_guard.set_swage_home(temp.path());
    env_guard.set_managed_secret_key(42);
    let mut browser_config = browser_config_with_screenshots(
        &binary,
        temp.path(),
        fixture.host(),
        BrowserScreenshotPolicy::default(),
    );
    browser_config.max_snapshot_bytes = 700;
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let secrets =
        SecretManager::new(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>);
    let secret = secrets
        .create_secret(CreateSecretRequest {
            name: "Fixture password".into(),
            material_kind: "password".into(),
            owner_kind: "user".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("resolved-fixture-password".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .expect("create secret");
    secrets
        .create_secret(CreateSecretRequest {
            name: "Overlapping secret".into(),
            material_kind: "password".into(),
            owner_kind: "user".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("resolved-fixture-password-longer".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .expect("register the longer secret");
    let (tx1, rx1) = tokio::sync::mpsc::channel(8);
    let (tx2, rx2) = tokio::sync::mpsc::channel(8);
    let (tx3, rx3) = tokio::sync::mpsc::channel(8);
    let (tx4, rx4) = tokio::sync::mpsc::channel(8);
    let provider = ChannelProvider::new("browser-channel-model", vec![rx1, rx2, rx3, rx4]);
    let (router, addr, browser_host) =
        start_browser_tool_server(temp.path(), provider, browser_config, Arc::clone(&storage))
            .await;

    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().expect("conversation id").to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Use the browser"}),
    )
    .await;

    tx1.send(StreamChunk::ToolUse {
        call_id: "browser-nav".into(),
        name: "browser_navigate".into(),
        arguments: json!({"url": fixture.url("/long-login")}),
    })
    .await
    .expect("send navigate chunk");
    tx1.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .expect("finish navigate round");
    drop(tx1);

    let navigate_end = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["tool"] == "browser_navigate"
    })
    .await;
    let navigate_text = navigate_end["result"]["output"]
        .as_str()
        .expect("navigate output");
    let password_ref = extract_ref_for_name(navigate_text, "Password")
        .expect("password ref in navigate tool output");

    tx2.send(StreamChunk::ToolUse {
        call_id: "browser-secret-type".into(),
        name: "browser_act".into(),
        arguments: json!({"action": "type", "ref": password_ref, "text": secret.reference, "replace": true}),
    })
    .await
    .expect("send type chunk");
    tx2.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .expect("finish type round");
    drop(tx2);

    let approval = ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
    assert_eq!(approval["tool_name"], "browser_act");
    assert_eq!(approval["tool_arguments"]["action"], "type");
    let site = fixture.url("");
    assert_eq!(
        approval["subject"],
        json!({
            "kind": "secret",
            "secret_id": secret.id,
            "name": "Fixture password",
            "site": site
        })
    );
    let prompt = approval["prompt"].as_str().expect("question");
    assert!(
        prompt.contains("“Fixture password”") && prompt.contains(&fixture.url("/long-login")),
        "the question names the secret and the page: {prompt}"
    );
    let approval_id = approval["approval_id"].as_str().expect("approval id");
    ws_send(
        &mut ws_write,
        json!({
            "type": "approval_decision",
            "approval_id": approval_id,
            "decision": "approved",
            "scope": "session"
        }),
    )
    .await;

    let type_end = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["tool"] == "browser_act"
    })
    .await;
    assert_no_secret("browser_act type tool_end event", &type_end.to_string());

    let marker = swage_core::REDACTED_SECRET;
    assert_eq!(
        type_end["result"]["url"],
        format!("{}?echo={marker}", fixture.url("/long-login"))
    );
    let echo_ref = extract_ref_for_name(
        type_end["result"]["output"].as_str().expect("type output"),
        &format!("Echoed in button {marker}"),
    )
    .expect("the redacted button still has its reference");
    secrets
        .rotate_secret(
            secret.id,
            RotateSecretRequest {
                value: Some("resolved-fixture".into()),
                external_reference: None,
                metadata: None,
            },
        )
        .await
        .expect("rotate the secret to a shorter value");
    assert!(
        storage
            .registered_secret_values()
            .current()
            .contains(&"resolved-fixture-password".to_owned()),
        "the page has the old value, which is hidden for as long as it can show it"
    );

    // The page still holds the old value, so the scroll writes no screenshot.
    tx3.send(StreamChunk::ToolUse {
        call_id: "browser-scroll-after-secret".into(),
        name: "browser_act".into(),
        arguments: json!({"action": "scroll", "ref": echo_ref}),
    })
    .await
    .expect("send scroll chunk");
    tx3.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .expect("finish scroll round");
    drop(tx3);
    let approval = ws_recv_until(&mut ws_read, |event| event["type"] == "approval_required").await;
    assert_eq!(approval["tool_name"], "browser_act");
    assert_eq!(approval["tool_arguments"]["action"], "scroll");
    assert_eq!(
        approval["subject"],
        json!({"kind": "tool_call", "tool": "browser_act", "action": "scroll"})
    );
    ws_send(
        &mut ws_write,
        json!({
            "type": "approval_decision",
            "approval_id": approval["approval_id"],
            "decision": "approved"
        }),
    )
    .await;
    let scroll_end = ws_recv_until(&mut ws_read, |event| {
        event["type"] == "tool_end" && event["tool"] == "browser_act"
    })
    .await;
    assert_eq!(scroll_end["status"], "success", "{scroll_end}");
    assert_eq!(
        scroll_end["result"]["url"],
        format!("{}?echo={marker}", fixture.url("/long-login"))
    );
    assert_eq!(
        scroll_end["result"]["title"],
        format!("Echoed in title {marker}")
    );
    assert_no_secret("browser_act scroll tool_end event", &scroll_end.to_string());

    tx4.send(StreamChunk::Delta {
        content: "Done".into(),
    })
    .await
    .expect("send final text");
    tx4.send(StreamChunk::Done {
        finish_reason: Some(FinishReason::Stop),
    })
    .await
    .expect("finish final round");
    drop(tx4);
    let turn_complete = ws_recv_until(&mut ws_read, |event| event["type"] == "turn_complete").await;
    let turn_id = uuid::Uuid::parse_str(turn_complete["turn_id"].as_str().expect("turn id"))
        .expect("turn uuid");

    let calls = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("tool call rows");
    assert_eq!(
        calls.len(),
        3,
        "expected navigate, type and scroll calls: {calls:#?}"
    );
    let scroll_call = calls
        .iter()
        .find(|call| call.tool == "browser_act" && call.call_id == "browser-scroll-after-secret")
        .expect("browser_act scroll call row");
    let scroll_result = serde_json::from_str::<Value>(scroll_call.result.as_deref().unwrap())
        .expect("scroll result JSON");
    assert!(
        scroll_result.get("images").is_none(),
        "a screenshot was written while the page held the typed secret: {scroll_result}"
    );
    let type_call = calls
        .iter()
        .find(|call| call.tool == "browser_act" && call.call_id == "browser-secret-type")
        .expect("browser_act type call row");
    assert!(
        type_call.arguments.contains("secret://"),
        "tool arguments should preserve the secret reference"
    );
    assert_no_secret(
        "browser_act type tool_calls.result",
        type_call.result.as_deref().unwrap_or(""),
    );

    let audits = storage.list_audit_events().await.expect("audit rows");
    let type_audit = audits
        .iter()
        .find(|event| event.entity_kind == "browser" && event.event_kind == "browser_type")
        .expect("browser_type audit event");
    assert_eq!(
        type_audit.metadata["title_after"],
        format!("Echoed in title {}", swage_core::REDACTED_SECRET)
    );
    let scroll_audit = audits
        .iter()
        .find(|event| event.entity_kind == "browser" && event.event_kind == "browser_scroll")
        .expect("browser_scroll audit event");
    assert_eq!(
        scroll_audit.metadata["target_name"],
        format!("Echoed in button {marker}")
    );
    assert_eq!(
        scroll_audit.metadata["url_before"],
        scroll_end["result"]["url"]
    );
    assert_eq!(
        scroll_audit.metadata["url_after"],
        scroll_end["result"]["url"]
    );
    for audit in &audits {
        assert_no_secret(
            "audit row",
            &format!("{} {}", audit.summary, audit.metadata),
        );
    }

    let type_result = type_call
        .result
        .as_deref()
        .expect("browser_act type result");
    let parsed_type_result = serde_json::from_str::<Value>(type_result).expect("type result JSON");
    assert!(
        parsed_type_result.get("images").is_none(),
        "browser_act must not capture post-type screenshots under the default actions policy: {type_result}"
    );
    let snapshot_path = parsed_type_result["full_snapshot"]
        .as_str()
        .map(ToString::to_string)
        .expect("browser_act type should spill full snapshot artifact");
    let artifact_path = find_artifact_under(temp.path(), &snapshot_path).unwrap_or_else(|| {
        panic!(
            "snapshot artifact path did not exist under test temp; relative path: {snapshot_path}; result: {type_result}"
        )
    });
    let artifact = tokio::fs::read_to_string(&artifact_path)
        .await
        .expect("read spilled snapshot artifact");
    assert_no_secret("snapshot artifact", &artifact);
    assert!(artifact.contains(&format!("Echoed in body {}", swage_core::REDACTED_SECRET)));
    assert!(artifact.contains(&format!("Echoed in title {marker}")));
    assert!(artifact.contains(&format!("Echoed longer {marker}")));
    assert!(!artifact.contains(&format!("Echoed longer {marker}-longer")));

    browser_host.shutdown().await;
}

/// A provider's key named in the browser's text is refused before anyone is
/// asked, though Settings keeps it at the global scope, and so is a secret
/// kept for another site; neither reaches the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_whose_scope_does_not_cover_the_page_is_never_typed() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let mut env_guard = ProcessEnvGuard::new();
    env_guard.set_swage_home(temp.path());
    env_guard.set_managed_secret_key(42);
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let secrets =
        SecretManager::new(Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>);
    let mut references = Vec::new();
    for (name, material_kind, scope_kind, scope_id) in [
        ("provider:main:api-key", "provider_key", "global", None),
        (
            "Elsewhere",
            "password",
            "site",
            Some("https://elsewhere.example"),
        ),
    ] {
        let secret = secrets
            .create_secret(CreateSecretRequest {
                name: name.into(),
                material_kind: material_kind.into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: scope_kind.into(),
                scope_id: scope_id.map(str::to_owned),
                metadata: None,
                value: Some(format!("value of {name}")),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .expect("create secret");
        references.push(secret.reference);
    }

    let mut senders = Vec::new();
    let mut rounds = Vec::new();
    for _ in 0..4 {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        senders.push(tx);
        rounds.push(rx);
    }
    let mut rounds_to_send = senders.into_iter();
    let call =
        async |tx: tokio::sync::mpsc::Sender<StreamChunk>, id: &str, name: &str, arguments| {
            tx.send(StreamChunk::ToolUse {
                call_id: id.into(),
                name: name.into(),
                arguments,
            })
            .await
            .expect("send the call");
            tx.send(StreamChunk::Done {
                finish_reason: None,
            })
            .await
            .expect("finish the round");
        };
    let (router, addr, browser_host) = start_browser_tool_server(
        temp.path(),
        ChannelProvider::new("browser-channel-model", rounds),
        browser_config(&binary, temp.path(), fixture.host()),
        Arc::clone(&storage),
    )
    .await;
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conversation = body["id"].as_str().expect("conversation id").to_owned();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conversation).await;
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Use the browser"}),
    )
    .await;

    call(
        rounds_to_send.next().unwrap(),
        "open",
        "browser_navigate",
        json!({"url": fixture.url("/typed-field")}),
    )
    .await;
    let opened = ws_recv_until(&mut ws_read, |event| event["type"] == "tool_end").await;
    let field = extract_ref_for_name(
        opened["result"]["output"].as_str().expect("page"),
        "Account",
    )
    .expect("field ref");

    for (reference, reason) in references.iter().zip([
        "is a model provider's key",
        "is kept for https://elsewhere.example",
    ]) {
        call(
            rounds_to_send.next().unwrap(),
            reference,
            "browser_act",
            json!({"action": "type", "ref": field, "text": reference}),
        )
        .await;
        let refused = ws_recv_until(&mut ws_read, |event| {
            event["type"] == "tool_end" || event["type"] == "approval_required"
        })
        .await;
        assert_eq!(refused["type"], "tool_end", "nobody is asked: {refused}");
        assert_eq!(refused["status"], "error", "{refused}");
        assert!(
            refused["result"].to_string().contains(reason),
            "the refusal gives its reason: {refused}"
        );
    }
    call(
        rounds_to_send.next().unwrap(),
        "read",
        "browser_snapshot",
        json!({}),
    )
    .await;
    let after = ws_recv_until(&mut ws_read, |event| event["type"] == "tool_end").await;
    let account = |event: &Value| {
        let output = event["result"]["output"].as_str().expect("page");
        let line = output
            .lines()
            .find(|line| line.contains("\"Account\""))
            .unwrap_or_else(|| panic!("no field in {output}"));
        line.split(" ref=").next().unwrap().to_owned()
    };
    assert_eq!(account(&after), account(&opened), "the field is as it was");
    let events = storage.list_audit_events().await.expect("audit rows");
    let secret_events = |kind: &str| {
        events
            .iter()
            .filter(|event| event.entity_kind == "secret" && event.event_kind == kind)
            .count()
    };
    assert_eq!(secret_events("accessed"), 0, "no value was read");
    assert_eq!(secret_events("access_failed"), 2);
    drop(rounds_to_send);
    browser_host.shutdown().await;
}

/// A secret allowed for one site is not entered in a field of another, by
/// either way the browser reaches a field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_is_entered_only_in_a_field_of_the_site_it_is_for() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let site = fixture.url("");
    for path in ["/typed-field", "/hidden-field"] {
        let turn = host.turn(&format!("one-site{}", path.replace('/', "-")));
        let page = turn.navigate(&fixture.url(path)).await.expect("open");
        let field = page
            .refs
            .values()
            .find(|entry| entry.name.contains("Account") && entry.role != "LabelText")
            .unwrap_or_else(|| panic!("no field in {}", page.output));
        assert_eq!(
            field.selector.is_some(),
            path == "/hidden-field",
            "each way of reaching a field is tried: {}",
            page.output
        );
        let refused = turn
            .type_secret(
                &field.reference,
                "the-secret-value",
                "https://other.example",
                true,
                false,
            )
            .await
            .expect_err("a field of another site takes no secret");
        assert!(
            refused.to_string().contains("not on the site"),
            "{path}: {refused}"
        );
        let (typed, _) = turn
            .type_secret(&field.reference, "the-secret-value", &site, true, false)
            .await
            .unwrap_or_else(|error| panic!("{path}: the site itself takes it: {error}"));
        assert!(!typed.output.contains("the-secret-value"));
    }
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ax_typed_field_stays_masked_when_snapshot_falls_back_to_dom() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));

    let first = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        host.turn("mask-session")
            .navigate(&fixture.url("/fallback-mask")),
    )
    .await
    .expect("navigate fallback mask page timed out")
    .expect("navigate fallback mask page");
    let token = first
        .refs
        .values()
        .find(|entry| entry.name == "Token")
        .expect("AX token ref");
    assert_ne!(
        token.backend_node_id,
        BackendNodeId::new(0),
        "test must type through an AX-backed ref before forcing DOM fallback:\n{}",
        first.output
    );

    host.turn("mask-session")
        .type_text(&token.reference, "dom-fallback-secret", true, false)
        .await
        .expect("type token");
    let fallback = host
        .turn("mask-session")
        .snapshot()
        .await
        .expect("fallback snapshot");
    assert!(
        fallback
            .refs
            .values()
            .all(|entry| entry.backend_node_id == BackendNodeId::new(0)),
        "expected forced DOM fallback refs after typing, got:\n{}",
        fallback.output
    );
    assert!(
        !fallback.output.contains("dom-fallback-secret"),
        "AX-masked field leaked after DOM fallback:\n{}",
        fallback.output
    );
    assert!(
        fallback.output.contains("value=\"[masked]\""),
        "DOM fallback did not keep the AX-applied mask:\n{}",
        fallback.output
    );
    let below_fold = fallback
        .refs
        .values()
        .find(|entry| entry.name == "Below fold")
        .expect("the DOM fallback issued a ref for the off-screen button");
    assert!(below_fold.selector.is_some());
    let (scrolled, audit) = host
        .turn("mask-session")
        .scroll(None, Some(&below_fold.reference))
        .await
        .expect("scroll to the DOM ref");
    assert_eq!(scrolled.title, "Reached below fold");
    assert_eq!(audit.target.unwrap().name, "Below fold");
    host.shutdown().await;
}

/// The website answers typing with a message, so what hides the field has to
/// wait for the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typed_field_stays_masked_though_a_message_came_as_it_was_hidden() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let fixture = FixtureServer::spawn().await;
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), fixture.host()));
    let agent = host.turn("asked-session");
    let first = agent
        .navigate(&fixture.url("/fallback-mask?asks"))
        .await
        .expect("open the page");
    let token = extract_ref_for_name(&first.output, "Token").expect("the field");
    let (asked, _) = agent
        .type_text(&token, "dom-fallback-secret", true, false)
        .await
        .expect("type");
    assert!(asked.output.contains("Typed?"), "{}", asked.output);
    click_on(&agent, &asked.output, "OK").await;
    let fallback = agent.snapshot().await.expect("read").output;
    assert!(fallback.contains("Below fold"), "{fallback}");
    assert!(!fallback.contains("dom-fallback-secret"), "{fallback}");
    host.shutdown().await;
}

#[test]
fn browser_permission_bundles_split_read_from_actions() {
    let defaults = ToolPermissionConfig::default();
    let read_only = PermissionConfig {
        allow: vec!["browsing".to_string()],
        deny: Vec::new(),
        bundles: defaults.bundles.into_iter().collect(),
        require_approval: Vec::new(),
        ..Default::default()
    };
    assert!(check_permission(&read_only, "browser_snapshot").is_ok());
    assert!(check_permission(&read_only, "browser_navigate").is_ok());
    assert!(check_permission(&read_only, "browser_hand_over").is_ok());
    assert!(check_permission(&read_only, "browser_act").is_err());
    let actions = PermissionConfig {
        allow: vec!["browser_actions".into()],
        ..read_only
    };
    assert!(check_permission(&actions, "browser_act").is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "hand-run live check against the public web; never run in CI"]
async fn live_form_post_to_a_decided_site_keeps_its_body() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        "/form",
        get(|| async {
            Html(r#"<title>Form</title><main><form method="post" action="https://httpbingo.org/post"><input type="hidden" name="proof" value="preset-review"><button type="submit">Send</button></form></main>"#)
        }),
    );
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
            .expect("form fixture");
    });
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(&binary, temp.path(), "127.0.0.1".into()));
    let (asker, asked) = answer_sites(Ok(()));
    let _hold = host.hold_sites("live-post", asker, true, unrestricted());
    let form = host
        .turn("live-post")
        .navigate(&format!("http://127.0.0.1:{port}/form"))
        .await
        .unwrap();
    let send = extract_ref_for_name(&form.output, "Send").expect("send button ref");
    let (after, _) = host
        .turn("live-post")
        .click(&send)
        .await
        .expect("click send");
    println!("{}", after.output);
    assert_eq!(asked.lock().unwrap()[0].0, "httpbingo.org");
    assert!(after.output.contains("preset-review"), "{}", after.output);
    host.shutdown().await;
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "hand-run live smoke against the public web; never run in CI"]
async fn live_smoke_public_site() {
    let _browser_guard = BROWSER_TEST_LOCK.lock().await;
    let Some(binary) = browser_binary_or_skip() else {
        return;
    };
    let temp = TempDir::new().expect("tempdir");
    let host = FixtureBrowser::new(browser_config(
        &binary,
        temp.path(),
        "example.com".to_string(),
    ));
    let snapshot = host
        .turn("live-smoke")
        .navigate("https://example.com/")
        .await
        .expect("navigate example.com");
    println!("{}", snapshot.output);
    assert!(snapshot.output.contains("Example Domain"));
    host.shutdown().await;
}

fn browser_config(binary: &str, root: &std::path::Path, host: String) -> BrowserToolConfig {
    browser_config_with_screenshots(binary, root, host, BrowserScreenshotPolicy::Off)
}

fn browser_config_with_screenshots(
    binary: &str,
    root: &std::path::Path,
    host: String,
    screenshots: BrowserScreenshotPolicy,
) -> BrowserToolConfig {
    BrowserToolConfig {
        binary_path: Some(isolated_browser_binary(binary, root, &[])),
        page_idle_secs: 30,
        process_idle_secs: 30,
        max_snapshot_bytes: 40_000,
        screenshots,
        allow_hosts: vec![host],
    }
}

struct FixtureBrowser {
    host: Arc<BrowserHost>,
    settings: BrowserToolConfig,
}

impl FixtureBrowser {
    fn new(settings: BrowserToolConfig) -> Self {
        let binary = settings
            .binary_path
            .as_deref()
            .expect("fixture sets an isolated Chromium launcher");
        let root = std::path::Path::new(binary)
            .parent()
            .expect("fixture launcher lives under the browser test root");
        let host = BrowserHost::new(BrowserConfig::from_tool_config(&settings, root));
        Self { host, settings }
    }

    fn turn(&self, session: &str) -> BrowserTurn {
        BrowserTurn::new(self.host.clone(), session.into(), &self.settings)
    }
}

impl std::ops::Deref for FixtureBrowser {
    type Target = BrowserHost;

    fn deref(&self) -> &Self::Target {
        &self.host
    }
}

/// Chromium keeps crash reports and certificate stores outside its profile.
/// Give those child-process paths the same lifetime as the browser fixture.
fn isolated_browser_binary(binary: &str, root: &std::path::Path, arguments: &[&str]) -> String {
    use std::os::unix::fs::PermissionsExt;

    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let mut script = String::from("#!/bin/sh\n");
    for key in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let directory = root.join("browser-environment").join(key);
        std::fs::create_dir_all(&directory).expect("create isolated browser environment");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("restrict isolated browser environment permissions");
        script.push_str(&format!(
            "export {key}={}\n",
            quote(directory.to_str().expect("UTF-8 browser environment path"))
        ));
    }
    script.push_str(&format!("exec {}", quote(binary)));
    for argument in arguments {
        script.push_str(&format!(" {}", quote(argument)));
    }
    script.push_str(" \"$@\"\n");
    let launcher = root.join("chromium-isolated");
    std::fs::write(&launcher, script).expect("write isolated browser launcher");
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700))
        .expect("make isolated browser launcher executable");
    launcher
        .to_str()
        .expect("UTF-8 browser launcher path")
        .to_owned()
}

fn browser_binary_or_skip() -> Option<String> {
    if let Some(candidate) = [
        std::env::var("SWAGE_BROWSER_BIN").ok(),
        which("chromium"),
        which("google-chrome-stable"),
        which("chromium-browser"),
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return Some(candidate);
    }
    assert!(
        std::env::var("SWAGE_BROWSER_TESTS").as_deref() != Ok("required"),
        "SWAGE_BROWSER_TESTS=required but no Chromium binary was found"
    );
    eprintln!("skipping browser journey: no Chromium binary found");
    None
}

fn which(binary: &str) -> Option<String> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|path| path.join(binary))
            .find(|path| path.is_file())
            .map(|path| path.display().to_string())
    })
}

async fn start_browser_tool_server(
    root: &std::path::Path,
    provider: impl LlmProvider + 'static,
    browser: BrowserToolConfig,
    storage: Arc<SqliteStorage>,
) -> (Router, SocketAddr, Arc<BrowserHost>) {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.browser = browser;
    let state = browser_tool_state(root, provider, config, storage);
    serve_browser_tools(state).await
}

fn browser_tool_state(
    root: &std::path::Path,
    provider: impl LlmProvider + 'static,
    mut config: swage_config::ResolvedConfig,
    storage: Arc<SqliteStorage>,
) -> AppState {
    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(
        swage_gateway::tool::browser::browser_tools(None),
    );
    // Exercise explicit tool approval under the attended workspace preset.
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "browser_act".to_string(),
        )];
    AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        dispatcher,
        None,
        root.to_path_buf(),
    )
}

async fn serve_browser_tools(state: AppState) -> (Router, SocketAddr, Arc<BrowserHost>) {
    let browser = state
        .browser_host_for_tests()
        .await
        .expect("the fixture gateway owns a browser host");
    let router = build_router(state);
    let (addr, _server) = start_live_server(router.clone()).await;
    (router, addr, browser)
}

async fn http(router: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request body"),
        )
        .await
        .expect("HTTP request");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response bytes");
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn send_json(router: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request body"),
        )
        .await
        .expect("HTTP request");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response bytes");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Do `inputs` on a page the person has open.
async fn act(router: &Router, page: &str, inputs: Value) {
    let done = inputs.as_array().map(Vec::len);
    let got = try_to(router, page, inputs).await;
    assert_eq!(got["stopped"], Value::Null, "{got}");
    assert_eq!(got["done"], json!(done), "{got}");
}

/// Do `inputs` on a page the person has open, as far as it takes them.
async fn try_to(router: &Router, page: &str, inputs: Value) -> Value {
    let (status, body) = send_json(
        router,
        &format!("/api/browser-pages/{page}/input"),
        json!({ "inputs": inputs }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Answer the message a view shows.
fn answer_box(shown: &Value) -> Value {
    json!([{"kind": "answer_dialog", "id": shown["dialog"]["id"], "accept": true}])
}

async fn close_page(router: &Router, page: &str, finished: bool) -> (StatusCode, Value) {
    send_json(
        router,
        &format!("/api/browser-pages/{page}/close"),
        json!({ "finished": finished }),
    )
    .await
}

/// What a page the person has open shows once it shows what is wanted.
async fn view_until(router: &Router, page: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = Value::Null;
    loop {
        let query = match last["stamp"].as_str() {
            Some(stamp) => format!("?seen={stamp}"),
            None => String::new(),
        };
        let uri = format!("/api/browser-pages/{page}/view{query}");
        let (status, view) = tokio::time::timeout_at(deadline, http(router, "GET", &uri))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the page never showed what was wanted; it shows {} and {}",
                    last["dialog"], last["parts"]
                )
            });
        assert_eq!(status, StatusCode::OK, "{view}");
        if wanted(&view) {
            return view;
        }
        last = view;
    }
}

fn parts(view: &Value) -> impl Iterator<Item = &Value> {
    view["parts"].as_array().expect("parts").iter()
}

fn fields(view: &Value) -> impl Iterator<Item = &Value> {
    parts(view).filter(|part| part["kind"] == "field")
}

/// The part of `kind` that is called `name`.
fn part<'a>(view: &'a Value, kind: &str, name: &str) -> Option<&'a Value> {
    parts(view).find(|part| part["kind"] == kind && (part["label"] == name || part["text"] == name))
}

fn reference(view: &Value, kind: &str, name: &str) -> String {
    part(view, kind, name)
        .and_then(|part| part["reference"].as_str())
        .unwrap_or_else(|| panic!("no {kind} called {name} in {}", view["parts"]))
        .to_owned()
}

/// What the person types on [`SignInSite`].
const SITE_PASSWORD: &str = "correct-horse-battery";
const SITE_CODE: &str = "493817";

fn assert_nothing_typed(surface: &str, text: &str) {
    for typed in [SITE_PASSWORD, SITE_CODE] {
        assert!(
            !text.contains(typed),
            "{surface} holds what was typed:\n{text}"
        );
    }
}

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

async fn connect_ws(addr: SocketAddr, conversation_id: &str) -> (WsSink, WsStream) {
    let url = format!("ws://{addr}/api/conversations/{conversation_id}/ws");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect WebSocket");
    ws.split()
}

async fn ws_send(sink: &mut WsSink, payload: Value) {
    sink.send(tungstenite::Message::Text(payload.to_string().into()))
        .await
        .expect("send WebSocket event");
}

async fn ws_recv(stream: &mut WsStream) -> Value {
    loop {
        match stream.next().await {
            Some(Ok(tungstenite::Message::Text(text))) => {
                return serde_json::from_str(&text).expect("valid WebSocket JSON");
            }
            Some(Ok(tungstenite::Message::Close(_))) => panic!("WebSocket closed"),
            Some(Err(error)) => panic!("WebSocket error: {error}"),
            None => panic!("WebSocket ended"),
            _ => continue,
        }
    }
}

async fn ws_recv_until(stream: &mut WsStream, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout_at(deadline, ws_recv(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for WebSocket event; seen: {seen:#?}"));
        if predicate(&event) {
            return event;
        }
        seen.push(event);
    }
}

fn extract_ref_for_name(snapshot_text: &str, name: &str) -> Option<String> {
    snapshot_text.lines().find_map(|line| {
        if !line.contains(&format!("\"{name}\"")) {
            return None;
        }
        line.split_whitespace()
            .find_map(|part| part.strip_prefix("ref=").map(ToString::to_string))
    })
}

fn assert_no_secret(surface: &str, text: &str) {
    assert!(
        !text.contains("resolved-fixture-password"),
        "{surface} leaked resolved secret:\n{text}"
    );
}

fn find_artifact_under(root: &std::path::Path, relative: &str) -> Option<std::path::PathBuf> {
    let suffix = std::path::Path::new(relative);
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if path.ends_with(suffix) && path.is_file() {
            return Some(path);
        }
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.ends_with(suffix) {
                return Some(path);
            }
        }
    }
    None
}

fn ax_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("browser")
        .join("ax")
}

fn maybe_record_ax_fixture(
    name: &str,
    nodes: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode],
    rendered: &str,
) {
    if std::env::var("SWAGE_RECORD_AX_FIXTURES").as_deref() != Ok("1") {
        return;
    }
    let fixture_dir = ax_fixture_dir();
    std::fs::create_dir_all(&fixture_dir).unwrap_or_else(|error| {
        panic!(
            "failed to create AX fixture directory '{}': {error}",
            fixture_dir.display()
        )
    });
    let json_path = fixture_dir.join(format!("{name}.json"));
    let rendered_path = fixture_dir.join(format!("{name}.rendered"));
    let json = serde_json::to_string_pretty(nodes).expect("serialise AX fixture");
    let stable_rendered = rendered.replacen(
        rendered.lines().next().unwrap_or_default(),
        &format!("url: https://fixture.local/{name}"),
        1,
    );
    std::fs::write(&json_path, format!("{json}\n")).unwrap_or_else(|error| {
        panic!(
            "failed to write AX fixture '{}': {error}",
            json_path.display()
        )
    });
    std::fs::write(&rendered_path, format!("{stable_rendered}\n")).unwrap_or_else(|error| {
        panic!(
            "failed to write AX rendered golden '{}': {error}",
            rendered_path.display()
        )
    });
}

fn read_ax_nodes(path: &Path) -> Vec<chromiumoxide::cdp::browser_protocol::accessibility::AxNode> {
    let json = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read AX fixture '{}': {error}", path.display()));
    serde_json::from_str(&json)
        .unwrap_or_else(|error| panic!("failed to parse AX fixture '{}': {error}", path.display()))
}

fn reserve_probe_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .expect("reserve probe port")
        .port()
}

async fn spawn_probe_browser(
    binary: &str,
    root: &std::path::Path,
    port: u16,
) -> (Browser, tokio::task::JoinHandle<()>, Child) {
    let profile = root.join("profiles").join("probe");
    tokio::fs::create_dir_all(&profile)
        .await
        .expect("probe profile");
    let child = swage_gateway::browser::chromium_command(
        std::path::Path::new(&isolated_browser_binary(binary, root, &[])),
        &profile,
        false,
    )
    .arg(format!("--remote-debugging-port={port}"))
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn probe Chromium");
    let endpoint = format!("http://127.0.0.1:{port}");
    wait_for_probe_devtools(&endpoint).await;
    let (browser, mut events) = Browser::connect(endpoint).await.expect("connect probe CDP");
    let handler = tokio::spawn(async move {
        while let Some(event) = events.next().await {
            if let Err(error) = event {
                eprintln!("probe CDP event failed: {error}");
            }
        }
    });
    (browser, handler, child)
}

async fn wait_for_probe_devtools(endpoint: &str) {
    let client = reqwest::Client::new();
    let version_url = format!("{endpoint}/json/version");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(response) = client.get(&version_url).send().await
            && response.status().is_success()
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "probe Chromium did not open DevTools endpoint"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

struct FixtureServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    saw_login: Arc<AtomicBool>,
}

impl FixtureServer {
    async fn spawn() -> Self {
        let saw_login = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .route("/article", get(read_only_article))
            .route("/article-contents", get(article_with_contents))
            .route("/login", get(login_page).post(login_post))
            .route("/prefilled", get(prefilled_form))
            .route("/prefilled-result", get(prefilled_result))
            .route("/long-login", get(long_login_page))
            .route("/typed-field", get(typed_field_page))
            .route("/hidden-field", get(hidden_field_page))
            .route("/guarded-field", get(guarded_field_page))
            .route("/typed-area", get(typed_area_page))
            .route("/framed-field", get(framed_field_page))
            .route(
                "/same-origin-framed-field",
                get(same_origin_framed_field_page),
            )
            .route("/frame-sink", get(frame_sink_page))
            .route("/shadow-field", get(shadow_field_page))
            .route("/help", get(help_page))
            .route("/fallback-mask", get(fallback_mask_page))
            .route("/single-action", get(single_action_page))
            .route("/boxes", get(boxes_page))
            .route("/box-on-load", get(box_on_load_page))
            .route(
                "/opens-unsent",
                get(|| async {
                    Html(r#"<button onclick="open('/unsent','_blank','width=400,height=300')">Open form</button>"#)
                }),
            )
            .route("/unsent", get(unsent_page))
            .route(
                "/still-open",
                get(|| async {
                    STILL_OPEN.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .route("/mutate", get(mutate_page))
            .route("/set-cookie", get(set_cookie))
            .route("/signed-in", get(signed_in))
            .route("/whoami", get(whoami))
            .with_state(Arc::clone(&saw_login));
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fixture");
        let addr = listener.local_addr().expect("fixture address");
        let shutdown = CancellationToken::new();
        let shutdown_for_task = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown_for_task.cancelled().await;
                })
                .await
                .expect("fixture server");
        });
        Self {
            addr,
            shutdown,
            saw_login,
        }
    }

    fn host(&self) -> String {
        self.addr.ip().to_string()
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn read_only_article() -> Html<String> {
    let discussion = "<section><p>Herons find food in shallow water.</p></section>".repeat(60);
    Html(format!(
        "<title>Herons</title><main><article><h1>Herons</h1>         <p>Herons are long-legged wading birds.</p>{discussion}         <p>The last heron takes flight.</p></article></main>"
    ))
}

async fn article_with_contents() -> Html<String> {
    let related = (1..=300)
        .map(|i| format!(r#"<li><a href="/related/{i}">Related article {i}</a></li>"#))
        .collect::<String>();
    Html(format!(
        r##"<!doctype html>
        <title>Local wildlife</title>
        <main>
            <h1>Local wildlife</h1>
            <p>Herons find food in shallow water.</p>
            <aside><ul>{related}</ul></aside>
            <nav aria-label="Contents">
                <button onclick="document.getElementById('contents').hidden = false">
                    Show contents
                </button>
                <ul id="contents" hidden><li><a href="#nests">Nesting sites</a></li></ul>
            </nav>
            <h2 id="nests">Nesting sites</h2>
        </main>"##
    ))
}

async fn prefilled_form() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <form action="/prefilled-result">
            <label for="name">Name</label>
            <input id="name" name="name" value="first ">
            <button type="button" onclick="document.getElementById('titles').hidden = false">
                Show title
            </button>
            <div id="titles" hidden>
                <label for="title">Title</label>
                <select id="title" name="title">
                    <option value="">None</option>
                    <option value="Dr">Doctor</option>
                </select>
            </div>
            <button>Send</button>
        </form>"#,
    )
}

#[derive(serde::Deserialize)]
struct PrefilledSubmission {
    title: String,
    name: String,
}

async fn prefilled_result(Query(form): Query<PrefilledSubmission>) -> Html<&'static str> {
    if form.title == "Dr" && form.name == "first surname" {
        Html("<h1>Received Dr first surname</h1>")
    } else {
        Html("<h1>Unexpected title or name</h1>")
    }
}

async fn login_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Fixture Login</title>
        <h1>Sign in</h1>
        <form method="post" action="/login">
            <label>Username <input name="username" autocomplete="username"></label>
            <label>Password <input name="password" type="password" autocomplete="current-password"></label>
            <a href="/set-cookie">Sign in</a>
        </form>"#,
    )
}

// `page`, saying whether Chromium restored it from the pages it keeps or
// loaded it.
fn telling_how_it_came(page: &str) -> Html<String> {
    Html(format!(
        r#"{page}
        <p id="arrival"></p>
        <script>
            addEventListener('pageshow', event => {{
                document.getElementById('arrival').textContent =
                    event.persisted ? 'Restored by Chromium' : 'Loaded from the site';
            }});
        </script>"#
    ))
}

// A visible text field, a link away and a button that does nothing.
async fn typed_field_page() -> Html<String> {
    telling_how_it_came(
        r#"<!doctype html>
        <title>Typed field</title>
        <label>Account <input name="account"></label>
        <button type="button">More</button>
        <a href="/help">Help</a>"#,
    )
}

// A field the accessibility tree leaves out, so the browser reaches it by
// selector.
async fn hidden_field_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Hidden field</title>
        <main aria-hidden="true">
            <input name="account" aria-label="Account">
        </main>"#,
    )
}

// A field whose button hands its value to a frame on another site, which
// shows it, and clears the field.
async fn framed_field_page(headers: HeaderMap) -> Html<String> {
    let host = headers
        .get("host")
        .and_then(|host| host.to_str().ok())
        .expect("host header")
        .replace("127.0.0.1", "localhost");
    framed_field(&format!("http://{host}/frame-sink"))
}

// The same, with the frame on the page's own origin.
async fn same_origin_framed_field_page() -> Html<String> {
    framed_field("/frame-sink")
}

fn framed_field(frame: &str) -> Html<String> {
    telling_how_it_came(&format!(
        r#"<!doctype html>
        <title>Framed field</title>
        <label>Account <input name="account"></label>
        <button type="button" onclick="const field = document.querySelector('input'); frames[0].postMessage(field.value, '*'); field.value = '';">More</button>
        <a href="/help">Help</a>
        <iframe title="Sink" src="{frame}"></iframe>"#
    ))
}

// A field whose button moves its value into a closed shadow root, which
// shows it, and clears the field.
async fn shadow_field_page() -> Html<String> {
    telling_how_it_came(
        r#"<!doctype html>
        <title>Shadow field</title>
        <label>Account <input name="account"></label>
        <button type="button" onclick="const field = document.querySelector('input'); shadowField.value = field.value; field.value = '';">More</button>
        <a href="/help">Help</a>
        <div id="host"></div>
        <script>
            const root = document.getElementById('host').attachShadow({ mode: 'closed' });
            root.innerHTML = '<input style="width: 30ch">';
            var shadowField = root.querySelector('input');
        </script>"#,
    )
}

async fn frame_sink_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <input id="sink" style="width: 30ch">
        <script>addEventListener('message', event => { sink.value = event.data; });</script>"#,
    )
}

// A text area in place of the field.
async fn typed_area_page() -> Html<String> {
    telling_how_it_came(
        r#"<!doctype html>
        <title>Typed area</title>
        <label>Account <textarea name="account"></textarea></label>
        <button type="button">More</button>
        <a href="/help">Help</a>"#,
    )
}

// The same field, under a script that strips any styling put on it.
async fn guarded_field_page() -> Html<String> {
    telling_how_it_came(
        r#"<!doctype html>
        <title>Guarded field</title>
        <label>Account <input name="account"></label>
        <button type="button">More</button>
        <a href="/help">Help</a>
        <script>
            const field = document.querySelector('input');
            new MutationObserver(() => {
                if (field.getAttribute('style')) field.removeAttribute('style');
            }).observe(field, { attributes: true, attributeFilter: ['style'] });
        </script>"#,
    )
}

// A page to leave a form for, with a way back to it.
async fn help_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Help</title>
        <p>Help page</p>
        <button type="button" onclick="history.back()">Back</button>"#,
    )
}

// The long page puts the snapshot over budget so the secret-hygiene journey
// exercises the full-snapshot spill path.
async fn long_login_page() -> Html<String> {
    Html(format!(
        r#"{}<p id="echo"></p><button id="echo-button"></button><p id="longer"></p><section><p>{}</p></section>
        <script>
          document.querySelector('[name=password]').addEventListener('input', event => {{
            document.title = 'Echoed in title ' + event.target.value;
            document.querySelector('#echo').textContent = 'Echoed in body ' + event.target.value;
            document.querySelector('#echo-button').textContent = 'Echoed in button ' + event.target.value;
            document.querySelector('#longer').textContent = 'Echoed longer ' + event.target.value + '-longer';
            history.replaceState(null, '', '?echo=' + encodeURIComponent(event.target.value));
          }});
        </script>"#,
        login_page().await.0,
        "Signing in keeps your account available for later visits. ".repeat(80)
    ))
}

async fn login_post(State(saw_login): State<Arc<AtomicBool>>) -> impl IntoResponse {
    saw_login.store(true, Ordering::SeqCst);
    (
        StatusCode::SEE_OTHER,
        [
            (
                "set-cookie",
                "swage_fixture_user=ben; Path=/; Max-Age=3600; SameSite=Lax",
            ),
            ("location", "/signed-in"),
        ],
        Html(""),
    )
}

async fn fallback_mask_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Fallback Mask</title>
        <main id="ax-region">
            <label>Token <input name="token" autocomplete="off"></label>
        </main>
        <script>
        document.querySelector('input[name="token"]').addEventListener('input', () => {
            if (location.search === '?asks' && !window.asked) {
                window.asked = true;
                alert('Typed?');
            }
            document.querySelector('#ax-region').setAttribute('aria-hidden', 'true');
            document.querySelector('#ax-region').style.display = 'none';
            const button = document.createElement('button');
            button.textContent = 'Below fold';
            button.style.marginTop = '2500px';
            button.setAttribute('aria-hidden', 'true');
            document.body.append(button);
            new IntersectionObserver(([entry]) => {
                if (entry.isIntersecting) document.title = 'Reached below fold';
            }).observe(button);
        });
        </script>"#,
    )
}

async fn single_action_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Single Action</title>
        <h1>One action</h1>
        <button>Only current action</button>"#,
    )
}

/// A button for each kind of message box, with what came of it said in the
/// heading.
async fn boxes_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Boxes</title>
        <h1 id="said">Nothing answered</h1>
        <button onclick="alert('Saved.'); say('notice read')">Notice</button>
        <button onclick="say(confirm('Delete 3 files?') ? 'files deleted' : 'files kept')">Delete</button>
        <button onclick="say('called ' + prompt('What is your name?', 'Ada'))">Name</button>
        <button onclick="if (confirm('Send it?')) { alert('Sent.'); say('sent and told') }">Send</button>
        <button onclick="setTimeout(() => { alert('Time is up.'); say('time was up') }, 2500)">Wait</button>
        <script>
        function say(text) { document.getElementById('said').textContent = text; }
        </script>"#,
    )
}

async fn box_on_load_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Welcome</title>
        <script>alert('We use cookies.');</script>
        <h1>The page itself</h1>"#,
    )
}

/// Asks before it is left once anything has been done on it.
/// How often the unsent form has said that it is open.
static STILL_OPEN: AtomicUsize = AtomicUsize::new(0);

async fn unsent_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Unsent</title>
        <h1>Unsent form</h1>
        <label for="note">Note</label>
        <input id="note">
        <script>
        addEventListener('beforeunload', event => {
            event.preventDefault();
            event.returnValue = 'unsent';
        });
        setInterval(() => fetch('/still-open'), 100);
        </script>"#,
    )
}

async fn mutate_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Mutating Page</title>
        <main aria-hidden="true">
            <h1>Mutating page</h1>
            <button id="doomed">Remove me</button>
        </main>
        <script>
        setTimeout(() => document.querySelector('#doomed')?.remove(), 1500);
        </script>"#,
    )
}

async fn signed_in() -> Html<&'static str> {
    Html("<title>Signed in</title><h1>Signed in</h1>")
}

async fn set_cookie(State(saw_login): State<Arc<AtomicBool>>) -> impl IntoResponse {
    saw_login.store(true, Ordering::SeqCst);
    (
        StatusCode::SEE_OTHER,
        [
            (
                "set-cookie",
                "swage_fixture_user=ben; Path=/; Max-Age=3600; SameSite=Lax",
            ),
            ("location", "/signed-in"),
        ],
        Html(""),
    )
}

async fn whoami(headers: HeaderMap) -> impl IntoResponse {
    let cookie = headers
        .get("cookie")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if cookie.contains("swage_fixture_user=ben") {
        Html("<title>Whoami</title><h1>Signed in as ben</h1>").into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

/// A site with an account behind a password and then a code, or behind a
/// window of its own. It knows who is signed in by a cookie that names no
/// date to end on, as most sites' do.
struct SignInSite {
    addr: SocketAddr,
    shutdown: CancellationToken,
}

const PASSWORD_GIVEN: &str = "sign_in_site=password-given";
const SIGNED_IN: &str = "sign_in_site=signed-in";

#[derive(serde::Deserialize)]
struct PasswordStep {
    email: String,
    password: String,
}

#[derive(serde::Deserialize)]
struct CodeStep {
    code: String,
}

impl SignInSite {
    async fn spawn() -> Self {
        let app = Router::new()
            .route("/account", get(account_page))
            .route("/sign-in", get(password_page).post(password_step))
            .route("/code", get(code_page).post(code_step))
            .route("/elsewhere", get(elsewhere_page))
            .route("/window", get(window_page))
            .route("/fields", get(fields_page))
            .route("/around-a-frame", get(around_a_frame_page))
            .route("/framed", get(framed_page))
            .route("/changing-fields", get(changing_fields_page))
            .route("/repeats", get(repeats_page))
            .route("/swaps-fields", get(swaps_fields_page))
            .route("/long-field", get(long_field_page))
            .route("/busy", get(busy_page))
            .route("/busy-in-a-moment", get(busy_in_a_moment_page))
            .route("/around-boxes", get(|| around_own_frame("/framed-boxes")))
            .route("/framed-boxes", get(framed_boxes_page))
            .route(
                "/around-an-email",
                get(|| around_own_frame("/framed-email")),
            )
            .route("/framed-email", get(framed_email_page))
            .route("/touch", get(touch_page))
            .route("/touch-once-free", get(touch_once_free_page))
            .route("/touch-at-work", get(touch_at_work_page))
            .route("/pin-and-account", get(pin_and_account_page))
            .route("/password-and-answer", get(password_and_answer_page))
            .route("/opens-touch", get(|| async {
                Html(r#"<title>Opens a window</title>
                    <button onclick="open('/touch', '_blank', 'width=300,height=300')">Open</button>
                    <button onclick="port2.postMessage(null)">Open and ask</button>
                    <script>
                    const { port1, port2 } = new MessageChannel();
                    port1.onmessage = () => {
                        open('/touch', '_blank', 'noopener,width=300,height=300');
                        const until = Date.now() + 1500;
                        while (Date.now() < until);
                        alert('Go on in the window');
                    };
                    </script>"#)
            }))
            .route("/boxes", get(boxes_page))
            .route("/digits", get(digits_page))
            .route("/restore-code", get(|| async {
                Html(r#"<h1 id="title">Code</h1>
                    <label>Pin <input inputmode="numeric" id="pin"></label>
                    <button onclick="sessionStorage.pin=pin.value; location.assign('/continue')">Continue</button>
                    <script>if(sessionStorage.pin) { pin.value=sessionStorage.pin; document.getElementById('title').textContent='Restored' }</script>"#)
            }))
            .route("/continue", get(|| async {
                Html(r#"<h1>Finished</h1>
                    <button onclick="location.assign(location.search ? '/drawn-again-in-pieces' : '/restore-code')">Back</button>"#)
            }))
            .route("/automatic-code", get(|| async {
                Html(r#"<h1>Enter code</h1><label>Code <input inputmode="numeric"
                    oninput="if(this.value.length===6) location.assign('/digits?code='+this.value)"></label>"#)
            }))
            .route("/asks-for-digits", get(asks_for_digits_page))
            .route("/gives-way-to-a-frame", get(gives_way_to_a_frame_page))
            .route("/interrupts", get(interrupts_page))
            .route("/closes-itself", get(closes_itself_page))
            .route("/holds-the-button", get(holds_the_button_page))
            .route("/opens-windows", get(opens_windows_page))
            .route("/nested-question", get(|| async {
                Html(r#"<iframe></iframe><script>frames[0].location = 'http://localhost:' + location.port + (location.search || '/asks-inline').replace('?', '/')</script>"#)
            }))
            .route("/asks-without-site", get(|| async {
                Html(r#"<iframe src="data:text/html,%3Cscript%3EsetTimeout(()=>prompt('Framed%3F'),300)%3C/script%3E"></iframe>"#)
            }))
            .route("/asks-empty", get(|| async {
                Html(r#"<iframe></iframe><script>setTimeout(() => frames[0].prompt('Framed?'), 300)</script>"#)
            }))
            .route("/asks-inline", get(|| async {
                Html(r#"<iframe srcdoc="<script>setTimeout(() => prompt('Framed?'), 300)</script>"></iframe>"#)
            }))
            .route("/close-on-press", get(|| async {
                Html(r#"<button style="width:150px;height:70px" onclick="window.close()">Finish</button>
                    <div role="button" onclick="window.close()">Finish another way</div>"#)
            }))
            .route("/asks-as-it-loads", get(asks_as_it_loads_page))
            .route("/asks-once-loaded", get(asks_once_loaded_page))
            .route("/asks-when-used", get(asks_when_used_page))
            .route("/busy-then-asks", get(busy_then_asks_page))
            .route("/busy-between-keys", get(busy_between_keys_page))
            .route("/code-in-halves", get(code_in_halves_page))
            .route("/code-row", get(code_row_page))
            .route("/mixed-fields", get(|| async {
                let boxes = r#"<input maxlength="1" inputmode="numeric">"#.repeat(6);
                Html(format!("<form>{boxes}<input><input></form>"))
            }))
            .route("/pays-once-full", get(pays_once_full_page))
            .route("/code-and-quantity", get(code_and_quantity_page))
            .route("/drawn-again-in-pieces", get(drawn_again_in_pieces_page))
            .route("/stuck", get(stuck_page))
            .route("/allow", get(|| async { sent_on(SIGNED_IN, "/allowed") }))
            .route("/allowed", get(allowed_page));
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the sign-in site");
        let addr = listener.local_addr().expect("the sign-in site's address");
        let shutdown = CancellationToken::new();
        let stopped = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .expect("serve the sign-in site");
        });
        Self { addr, shutdown }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for SignInSite {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn sent_on(cookie: &str, to: &'static str) -> impl IntoResponse {
    (
        StatusCode::SEE_OTHER,
        [
            ("set-cookie", format!("{cookie}; Path=/; HttpOnly")),
            ("location", to.to_owned()),
        ],
    )
}

fn holds(headers: &HeaderMap, cookie: &str) -> bool {
    headers
        .get("cookie")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|held| held.contains(cookie))
}

async fn account_page(headers: HeaderMap) -> impl IntoResponse {
    if holds(&headers, SIGNED_IN) {
        Html(format!(
            "<!doctype html><title>Account</title><h1>Signed in as Ada</h1>\
             <p>ada@example.org</p><p>Your password is {SITE_PASSWORD}</p>"
        ))
        .into_response()
    } else {
        Redirect::to("/sign-in").into_response()
    }
}

async fn password_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Sign in</title>
        <h1>Sign in</h1>
        <form method="post" action="/sign-in">
            <label>Email <input name="email" type="email" autocomplete="username"></label>
            <label>Password <input name="password" type="password" autocomplete="current-password"></label>
            <button>Sign in</button>
        </form>"#,
    )
}

async fn password_step(axum::Form(step): axum::Form<PasswordStep>) -> impl IntoResponse {
    if step.email == "ada@example.org" && step.password == SITE_PASSWORD {
        sent_on(PASSWORD_GIVEN, "/code").into_response()
    } else {
        Redirect::to("/sign-in").into_response()
    }
}

fn code_form(alert: &str) -> Html<String> {
    Html(format!(
        r#"<!doctype html>
        <title>Enter the code</title>
        <style>button {{ position: fixed; left: 0; top: 0; width: 120px; height: 40px }}
        main {{ margin-top: 60px }}</style>
        <main>
            {alert}
            <form method="post" action="/code">
                <label>Code <input name="code" inputmode="numeric" autocomplete="one-time-code"></label>
                <button>Continue</button>
            </form>
        </main>"#
    ))
}

async fn code_page(headers: HeaderMap) -> impl IntoResponse {
    if holds(&headers, PASSWORD_GIVEN) {
        code_form("").into_response()
    } else {
        Redirect::to("/sign-in").into_response()
    }
}

async fn code_step(
    headers: HeaderMap,
    axum::Form(step): axum::Form<CodeStep>,
) -> impl IntoResponse {
    if !holds(&headers, PASSWORD_GIVEN) {
        Redirect::to("/sign-in").into_response()
    } else if step.code == SITE_CODE {
        sent_on(SIGNED_IN, "/account").into_response()
    } else {
        code_form(r#"<p role="alert">That code is wrong.</p>"#).into_response()
    }
}

async fn elsewhere_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Welcome</title>
        <button onclick="open('/window', 'sign-in', 'width=400,height=500')">
            Sign in with another account
        </button>
        <script>
        addEventListener('message', () => location.assign('/account'));
        </script>"#,
    )
}

async fn window_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Another account</title>
        <button onclick="if (confirm('Share your name?')) location.assign('/allow')">Allow</button>"#,
    )
}

async fn allowed_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Allowed</title>
        <script>
        opener.postMessage('signed in', location.origin);
        close();
        </script>"#,
    )
}

/// A field of each kind, and what is typed in them said again by the page.
async fn fields_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Fields</title>
        <h1>Every kind of field</h1>
        <p id="typed"></p><p id="boxes"></p>
        <label>Email <input type="email"></label>
        <label>Name <input></label>
        <label>About <textarea></textarea></label>
        <label>Language <select><option>English</option><option>French</option></select></label>
        <label>Phone <input type="tel" autocomplete="tel"></label>
        <label>Password <input id="password" type="password"></label>
        <button onclick="password.type = 'text'">Show it</button>
        <label>Shown password <input autocomplete="current-password"></label>
        <label>One-time code <input autocomplete="one-time-code"></label>
        <label>Digits <input inputmode="numeric"></label>
        <button onclick="box[0].focus()">Go to the boxes</button>
        <div>
            <input name="box" aria-label="First" maxlength="1"><input name="box" aria-label="Second" maxlength="1">
            <input name="box" aria-label="Third" maxlength="1"><input name="box" aria-label="Fourth" maxlength="1">
        </div>
        <script>
        const box = document.getElementsByName("box");
        addEventListener("input", (event) => {
            const boxes = Array.from(box);
            const at = boxes.indexOf(event.target);
            if (at < 0) {
                typed.textContent = "Typed: " + event.target.value;
                return;
            }
            boxes[at + 1]?.focus();
            document.getElementById("boxes").textContent = "Boxes: " + boxes.map((one) => one.value).join("");
        });
        </script>"#,
    )
}

/// A box for each digit of a code, which the page says whole: on itself, or,
/// where it is asked to go on, on the page the last digit takes it to.
async fn digits_page(Query(asked): Query<HashMap<String, String>>) -> Html<String> {
    if let Some(code) = asked.get("code") {
        return Html(format!(
            r#"<!doctype html><title>Taken</title><h1>Taken</h1><p>Your code: {code}</p>
            <button onclick="location.assign('/digits?unlimited')">Back</button>"#
        ));
    }
    let limit = if asked.contains_key("unlimited") {
        ""
    } else {
        "maxlength=1"
    };
    let boxes: String = (0..6)
        .map(|at| {
            format!(
                r#"<input aria-label="Digit {}" {limit} inputmode="numeric" style="left: {}px">"#,
                at + 1,
                at * 40
            )
        })
        .collect();
    let goes = asked.contains_key("then");
    let advance = asked.contains_key("advance") || asked.contains_key("unlimited");
    let jump = asked.contains_key("jump");
    let asks = asked.contains_key("asks");
    Html(format!(
        r#"<!doctype html>
        <title>Digits</title>
        <style>input {{ position: fixed; top: 0; width: 36px; height: 36px; box-sizing: border-box }}
        body {{ margin-top: 60px }}</style>
        {boxes}
        <h1>A box for each digit</h1>
        <p id="whole"></p>
        <script>
        if (sessionStorage.digits) {{
            document.querySelectorAll("input").forEach((box, at) => box.value = sessionStorage.digits[at]);
            whole.textContent = "Restored";
        }}
        addEventListener("input", (event) => {{
            if ({asks} && event.target.ariaLabel === "Digit 3" && !window.asked) {{
                window.asked = true;
                alert("Half way");
            }}
            if ({advance}) event.target.nextElementSibling?.focus();
            if ({jump}) document.querySelectorAll("input")[4].focus();
            const code = Array.from(document.querySelectorAll("input"), (box) => box.value).join("");
            whole.textContent = "Your code: " + code;
            if ({goes} && code.length === 6) {{
                sessionStorage.digits = code;
                location.assign("/digits?code=" + code);
            }}
        }});
        </script>"#
    ))
}

async fn asks_for_digits_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Asks for digits</title>
        <h1>Digits, asked for in other ways</h1>
        <label>Six digits <input pattern="[0-9]{6}"></label>
        <label>Any digits <input pattern="\d*"></label>
        <label>Digits over lines <textarea inputmode="numeric"></textarea></label>
        <label>Letters and digits <input pattern="[A-Z0-9 ]+"></label>
        <label>Styled <input style="-webkit-text-security: disc"></label>
        <p id="typed"></p>
        <script>
        addEventListener("input", (event) => { typed.textContent = "Typed: " + event.target.value; });
        </script>"#,
    )
}

/// A password's field that another website's frame takes the place of.
async fn gives_way_to_a_frame_page(headers: HeaderMap) -> Html<String> {
    let port = headers["host"]
        .to_str()
        .expect("the host this site was asked for by")
        .rsplit(':')
        .next()
        .expect("the site's port");
    Html(format!(
        r#"<!doctype html>
        <title>Gives way to a frame</title>
        <h1 id="heading">Sign in</h1>
        <div id="step">
            <label>Password <input type="password"></label>
            <button onclick="heading.textContent = 'Around another website';
                step.innerHTML = '<iframe src=&quot;http://localhost:{port}/framed&quot;></iframe>'">Go on</button>
        </div>"#
    ))
}

/// Shows a message at the third character typed in one field and as another
/// takes the cursor, and asks for a code in a window that closes at the
/// second.
async fn interrupts_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <label>Pin <input type="password" oninput="if(this.value.length===2) other.focus()"></label>
        <label>Other <input id="other"></label>
        <title>Interrupts</title>
        <label>Name <input id="name"></label>
        <label>Town <input onfocus="this.onfocus = null; alert('In full, please')"></label>
        <button onclick="open('/closes-itself', '_blank', 'width=400,height=300')">Ask in a window</button>
        <p id="down"></p>
        <script>
        const field = document.getElementById("name");
        const keys = new Set();
        const tell = () => { down.textContent = "Keys down: " + keys.size; };
        addEventListener("keydown", (event) => { keys.add(event.code); tell(); });
        addEventListener("keyup", (event) => { keys.delete(event.code); tell(); });
        field.addEventListener("input", () => { if (field.value.length === 3) alert("Three already"); });
        </script>"#,
    )
}

async fn closes_itself_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Closes itself</title>
        <label>Code <input id="code"></label>
        <script>
        code.addEventListener("input", () => { if (code.value.length === 2) close(); });
        </script>"#,
    )
}

async fn holds_the_button_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Holds the button</title>
        <style>html, body { height: 100% }</style>
        <p id="told">Not pressed</p>
        <script>
        let once = false;
        let went = "Held";
        addEventListener("mousedown", () => { if (!once) { once = true; alert("Pressed"); } });
        addEventListener("mouseup", () => { went = "Let go"; });
        addEventListener("mousemove", (event) => {
            if (once) told.textContent = went + ", and moved with " + event.buttons;
        });
        </script>"#,
    )
}

/// Opens windows that ask something: one of its own as it loads, one that is
/// not told what opened it once it has, and an empty one it asks in itself.
async fn opens_windows_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Opens windows</title>
        <h1>A page that opens windows</h1>
        <button onclick="open('/asks-as-it-loads', 'one', 'width=400,height=300')">Open a window</button>
        <button onclick="open('/asks-once-loaded', '_blank', 'noopener,width=400,height=300')">Open one apart</button>
        <button onclick="open('/asks-as-it-loads', '_blank', 'noopener,width=400,height=300')">Open one that asks at once</button>
        <button onclick="const one = open('', 'two', 'width=400,height=300'); one.alert('Empty?')">Ask in an empty window</button>
        <button onclick="open(window.URL.createObjectURL(new Blob(['&lt;script&gt;alert(&quot;Local?&quot;)&lt;/script&gt;'], {type:'text/html'})), '_blank', 'width=400,height=300')">Ask in a local document</button>
        <button onclick="open('/close-on-press', '_blank', 'width=400,height=300')">Open to finish</button>
        <button onclick="count.textContent = 'Counted ' + ++counted">Count</button>
        <p id="count"></p>
        <script>let counted = 0;</script>"#,
    )
}

async fn asks_as_it_loads_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Asks as it loads</title>
        <script>alert("Ready?");</script>
        <h1>Loaded</h1>"#,
    )
}

async fn asks_once_loaded_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Asks once loaded</title>
        <h1>Loaded</h1>
        <script>setTimeout(() => alert("Ready?"), 500);</script>"#,
    )
}

async fn stuck_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Stuck</title>
        <button onclick="while (true);">Hang</button>"#,
    )
}

/// Fields the page changes once they are filled, with scripts that answer for
/// a field's kind and look for anything Swage left where they could see it.
async fn changing_fields_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Changing fields</title>
        <h1>Fields that change</h1>
        <label>Code <input id="code" type="password"></label>
        <button onclick="code.type = 'text'; code.autocomplete = 'name'; look()">Call it a name</button>
        <label>Step <input value="6 of 9"></label>
        <button onclick="document.querySelector('[data-box]').focus()">Go to the boxes</button>
        <div id="boxes"></div>
        <button onclick="draw(typed); told.textContent = 'Drawn again'">Draw them again</button>
        <p id="told"></p>
        <script>
        let typed = ["", "", "", ""];
        const boxes = document.getElementById("boxes");
        const draw = (values) => {
            boxes.innerHTML = values.map((value, at) =>
                `<input data-box="${at}" aria-label="Digit ${at + 1}" maxlength="1" value="${value}">`).join("");
        };
        draw(typed);
        boxes.addEventListener("input", (event) => {
            typed[event.target.dataset.box] = event.target.value;
            event.target.nextElementSibling?.focus();
        });
        const before = new Set(Object.getOwnPropertyNames(globalThis));
        const look = () => {
            const found = Object.getOwnPropertyNames(globalThis).filter((name) => /swage/i.test(name));
            told.textContent = found.length ? "Found " + found : "Nothing of Swage's is here";
        };
        Object.defineProperty(HTMLInputElement.prototype, "type", { get: () => "text", set(type) { this.setAttribute("type", type); } });
        WeakSet.prototype.has = () => false;
        </script>"#,
    )
}

/// A password said again in part, in capitals and spaced out.
async fn repeats_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Repeats</title>
        <h1>A page that repeats a password</h1>
        <label>Password <input type="password"></label>
        <p id="whole"></p><p id="starts"></p><p id="loud"></p><p id="spaced"></p>
        <script>
        addEventListener("input", ({ target: { value } }) => {
            whole.textContent = "Whole: " + value;
            starts.textContent = "Starts: " + value.slice(0, 6);
            loud.textContent = "Loud: " + value.toUpperCase();
            spaced.textContent = "Spaced: " + [...value].join(" ");
        });
        </script>"#,
    )
}

/// A plain field that takes the place of the one for the password.
async fn swaps_fields_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Swaps fields</title>
        <h1>A page that swaps its fields</h1>
        <input id="hides" type="password" aria-label="Password">
        <input id="shows" hidden aria-label="Password as text">
        <button onclick="shows.value = hides.value; hides.hidden = true; shows.hidden = false">Show it</button>"#,
    )
}

/// A field that has a long text in it, which the page can say the end of.
async fn long_field_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>A long text</title>
        <h1>A long text to correct</h1>
        <label>Letter <textarea id="letter"></textarea></label>
        <p id="told"></p>
        <script>
        letter.value = "Deer Ada, " + "word ".repeat(1000) + "yours, Bo";
        letter.addEventListener("input", () => {
            told.textContent = `${letter.value.length} long, from ${letter.value.slice(0, 8)} to ${letter.value.slice(-9)}`;
        });
        </script>"#,
    )
}

/// Takes no more typing for a while after the first character.
async fn busy_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Busy</title>
        <label>Name <input id="name"></label>
        <script>
        addEventListener("input", () => {
            const until = Date.now() + 7000;
            while (Date.now() < until);
        }, { once: true });
        </script>"#,
    )
}

/// Answers nothing for a while, soon after something is typed.
async fn busy_in_a_moment_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Busy in a moment</title>
        <h1>Busy in a moment</h1>
        <label>Password <input type="password"></label>
        <script>
        addEventListener("input", () => setTimeout(() => {
            const until = Date.now() + 3000;
            while (Date.now() < until);
        }, 300), { once: true });
        </script>"#,
    )
}

/// A frame of the website's own, at the top of the page.
async fn around_own_frame(source: &'static str) -> Html<String> {
    Html(format!(
        r#"<!doctype html>
        <title>Around a frame</title>
        <style>iframe {{ position: fixed; left: 0; top: 0; width: 300px; height: 60px; border: 0 }}
        body {{ margin-top: 80px }}</style>
        <iframe title="A step" src="{source}"></iframe>
        <h1>Around the website's own frame</h1>"#
    ))
}

async fn framed_boxes_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <style>body { margin: 0 } input { width: 60px; height: 40px }</style>
        <input maxlength="1"><input maxlength="1"><input maxlength="1"><input maxlength="1">
        <script>
        addEventListener("input", (event) => event.target.nextElementSibling?.focus?.());
        </script>"#,
    )
}

async fn framed_email_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <style>body { margin: 0 } input { width: 280px; height: 40px }</style>
        <input type="email" aria-label="Email">"#,
    )
}

/// Another website's frame, with what is typed in it said again by the page
/// around it.
async fn around_a_frame_page(headers: HeaderMap) -> Html<String> {
    let port = headers["host"]
        .to_str()
        .expect("the host this site was asked for by")
        .rsplit(':')
        .next()
        .expect("the site's port");
    Html(format!(
        r#"<!doctype html>
        <title>Around another website</title>
        <style>iframe {{ position: fixed; left: 0; top: 0; width: 300px; height: 60px; border: 0 }}
        body {{ margin-top: 80px }}</style>
        <iframe title="Another website" src="http://localhost:{port}/framed"></iframe>
        <h1>Around another website</h1>
        <p id="framed"></p>
        <script>
        addEventListener("message", (event) => {{ framed.textContent = "Framed: " + event.data; }});
        </script>"#
    ))
}

/// A button at the edge of whatever room the page has, counting its presses.
async fn touch_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Touch</title>
        <style>button { position: fixed; right: 20px; top: 10px; width: 60px; height: 40px }</style>
        <p id="wide"></p><p id="touched"></p>
        <button onclick="touched.textContent = 'Touched ' + ++presses">Press</button>
        <script>
        let presses = 0;
        const say = () => { wide.textContent = innerWidth + " wide"; };
        addEventListener("resize", say);
        say();
        </script>"#,
    )
}

/// The same button, on a page that is at work nearly all the time.
async fn touch_at_work_page() -> Html<String> {
    let Html(touch) = touch_page().await;
    Html(touch.replace(
        "</script>",
        r#"setInterval(() => {
            const until = Date.now() + 40;
            while (Date.now() < until);
            work.textContent = "Work " + Date.now();
        }, 45);
        </script><p id="work"></p>"#,
    ))
}

/// The same button, on a page too busy to draw itself for a second at a time
/// once it is given its room, and free again a few seconds later.
async fn touch_once_free_page() -> Html<String> {
    let Html(touch) = touch_page().await;
    Html(touch.replace(
        "</script>",
        r#"addEventListener("resize", () => {
            let spells = 4;
            const work = () => {
                const until = Date.now() + 1000;
                while (Date.now() < until);
                if (--spells > 0) setTimeout(work, 30);
                else document.body.append("Free again");
            };
            setTimeout(work, 200);
        }, { once: true });
        </script>"#,
    ))
}

/// Two numbers of different lengths, which are no one code though the page
/// moves the cursor from the first to the second.
async fn pin_and_account_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>PIN and account</title>
        <label>PIN <input id="pin" maxlength="4" inputmode="numeric"></label>
        <label>Account number <input id="account" maxlength="8" inputmode="numeric"></label>
        <script>
        pin.addEventListener("input", () => { if (pin.value.length === 4) account.focus(); });
        </script>"#,
    )
}

/// Two secrets, the cursor moved on from the first once it is whole, and the
/// first said again by the page.
async fn password_and_answer_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Password and answer</title>
        <h1>Two secrets</h1>
        <label>Password <input id="first" type="password"></label>
        <label>Answer <input id="second" type="password"></label>
        <p id="told"></p>
        <script>
        first.addEventListener("input", () => { if (first.value.length === 8) second.focus(); });
        second.addEventListener("input", () => { told.textContent = "Your password was " + first.value; });
        </script>"#,
    )
}

/// Fields and controls that answer being used with a message, once each.
async fn asks_when_used_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Asks when used</title>
        <h1>Asks when used</h1>
        <button onfocus="this.onfocus = null; alert('Before the press')"
            onclick="paid.textContent = 'Paid ' + ++times">Pay</button>
        <label><input type="checkbox" id="agree" onkeydown="this.onkeydown = null; alert('As a key goes down')"> Agree</label>
        <label>Search <input id="search" onkeydown="if (event.key === 'Enter' && !this.asked) { this.asked = true; alert('As Enter goes down') }"></label>
        <p id="paid"></p><p id="down"></p>
        <script>
        let times = 0;
        const keys = new Set();
        const tell = () => { down.textContent = "Keys down: " + keys.size; };
        addEventListener("keydown", (event) => { keys.add(event.code); tell(); });
        addEventListener("keyup", (event) => { keys.delete(event.code); tell(); });
        </script>"#,
    )
}

/// Is busy for a moment once pressed, and then shows a message.
async fn busy_then_asks_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Busy, then asks</title>
        <style>html, body { height: 100% }</style>
        <p id="told">Not pressed</p>
        <script>
        let pressed = false;
        const { port1, port2 } = new MessageChannel();
        port1.onmessage = () => {
            const until = Date.now() + 1500;
            while (Date.now() < until);
            alert("Pressed");
        };
        addEventListener("mousedown", () => {
            if (pressed) return;
            pressed = true;
            port2.postMessage(null);
        });
        addEventListener("mouseup", () => { told.textContent = "Let go"; });
        </script>"#,
    )
}

/// Stops answering for a while once it has taken three characters.
async fn busy_between_keys_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Busy between keys</title>
        <label>Name <input id="name"></label>
        <script>
        const { port1, port2 } = new MessageChannel();
        port1.onmessage = () => {
            const until = Date.now() + 7000;
            while (Date.now() < until);
        };
        let keys = 0;
        addEventListener("keyup", () => { if (++keys === 3) port2.postMessage(null); });
        </script>"#,
    )
}

/// Six fields that the page moves along by itself, a character in each, and
/// back from an empty one.
async fn code_row_page(RawQuery(kind): RawQuery) -> Html<String> {
    let kind = kind.expect("which kind of row");
    let (first, other) = match kind.as_str() {
        "first-takes-all" => (
            r#"maxlength="6" inputmode="numeric" autocomplete="one-time-code""#,
            r#"maxlength="1" inputmode="numeric""#,
        ),
        "first-of-another-type" => (
            r#"maxlength="6" autocomplete="one-time-code""#,
            r#"type="tel" maxlength="1""#,
        ),
        "plain" => ("", ""),
        other => panic!("no row is marked {other}"),
    };
    let others = format!("<input {other}>").repeat(5);
    Html(format!(
        r#"<!doctype html>
        <title>Code</title>
        <h1>A character in each</h1>
        <input {first}>{others}
        <p id="told"></p>
        <script>
        const fields = [...document.querySelectorAll("input")];
        const next = (field, by) => fields[fields.indexOf(field) + by];
        addEventListener("input", (event) => {{
            if (event.target.value) next(event.target, 1)?.focus();
            told.textContent = fields.filter((field) => field.value.length === 1).length + " boxes filled";
        }});
        addEventListener("keydown", (event) => {{
            if (event.key === "Backspace" && !event.target.value) next(event.target, -1)?.focus();
        }});
        </script>"#
    ))
}

/// Moves the cursor to the button that pays as soon as a field is as it wants
/// it.
async fn pays_once_full_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Pays once full</title>
        <label>Code <input id="code" inputmode="numeric" autocomplete="one-time-code"></label>
        <label>Day <input id="day" type="date"></label>
        <label>Coupon <input id="coupon" value="TEN"></label>
        <button id="pay">Pay</button>
        <p id="paid">Paid 0</p><p id="on"></p>
        <script>
        let payments = 0;
        pay.onclick = () => { paid.textContent = "Paid " + ++payments; };
        pay.onfocus = () => { on.textContent = "On Pay"; };
        addEventListener("input", (event) => {
            const back = event.inputType === "deleteContentBackward";
            if (code.value.length === 6 || day.value || !coupon.value || back) pay.focus();
        });
        </script>"#,
    )
}

/// A code asked for in two fields of three digits, which the page moves
/// between, and a name the page goes on to once both are full.
async fn code_in_halves_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>A code in halves</title>
        <h1>A code in halves</h1>
        <label>First half <input id="first" maxlength="3" inputmode="numeric"></label>
        <label>Second half <input id="second" maxlength="3" inputmode="numeric"></label>
        <label>Name <input id="who"></label>
        <script>
        first.addEventListener("input", () => { if (first.value.length === 3) second.focus(); });
        second.addEventListener("input", () => { if (second.value.length === 3) who.focus(); });
        </script>"#,
    )
}

/// A code in one field, beside a number that is no part of it.
async fn code_and_quantity_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Code and quantity</title>
        <h1>Confirm your order</h1>
        <label>Code <input autocomplete="one-time-code"></label>
        <label>Quantity <input type="number" value="3"></label>"#,
    )
}

/// A field for a code that is drawn again, in pieces, when the website is
/// gone back to, and that shows a message the moment it is looked at.
async fn drawn_again_in_pieces_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <title>Drawn again</title>
        <h1 id="title">Enter your code</h1>
        <div contenteditable role="textbox" aria-label="Code" inputmode="numeric" class="code"></div>
        <button onclick="sessionStorage.code = field.innerText; location.assign('/continue?drawn-again')">Continue</button>
        <script>
        const field = document.querySelector(".code");
        const code = sessionStorage.code;
        if (code) {
            title.textContent = "Restored";
            field.innerHTML = `<b>${code.slice(0, 3)}</b>${code.slice(3)}`;
            let asked = false;
            Object.defineProperty(field, "id", { get() {
                if (!asked) { asked = true; alert("Still there?"); }
                return "";
            } });
        }
        </script>"#,
    )
}

async fn framed_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
        <style>body { margin: 0 } input { width: 280px; height: 40px }</style>
        <input aria-label="Framed field">
        <script>
        addEventListener("input", (event) => parent.postMessage(event.target.value, "*"));
        </script>"#,
    )
}
