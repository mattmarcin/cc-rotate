//! The relay against a local fake of Anthropic's API that records every request it gets.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ccr_core::relay::RelayConfig;
use ccr_core::store::{AccountIdentity, AccountState, kind};
use ccr_core::swap::{SwapOutcome, SwapRequest};
use ccr_core::usage_check::CheckOutcome;
use ccr_core::{Paths, Store};
use ccr_relay::{
    Choice, Logins, Options, RelayEvents, Renewals, StoreEvents, StoreLogins, StoreSwaps, Swapped,
    Swaps, Upstream,
};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};
use zeroize::Zeroizing;

const S: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// One request as the fake upstream got it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Default)]
struct FakeState {
    seen: Mutex<Vec<Seen>>,
    release: Notify,
    cancelled_at: Mutex<Option<Instant>>,
    /// Tokens whose model requests are refused at a usage limit.
    limited: Mutex<Vec<String>>,
    /// Holds each refusal until as many requests reached it.
    limit_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Tokens whose model requests are refused as not signed in.
    unauthorized: Mutex<Vec<String>>,
}

impl FakeState {
    fn limit(&self, tokens: &[&str]) {
        *self.limited.lock().unwrap() = tokens.iter().map(|t| t.to_string()).collect();
    }
    fn refuse_login(&self, tokens: &[&str]) {
        *self.unauthorized.lock().unwrap() = tokens.iter().map(|t| t.to_string()).collect();
    }
}

/// Epoch seconds an hour and a day from now, for reset headers.
fn resets() -> (i64, i64) {
    let now = ccr_core::time::now_s();
    (now + 3600, now + 86_400)
}

const LIMIT_BODY: &str =
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"limit reached"}}"#;

const UNAUTHORIZED_BODY: &str =
    r#"{"type":"error","error":{"type":"authentication_error","message":"invalid token"}}"#;

/// A model response stream that reports its usage: Fable 5.2, 1,000 tokens in, 2,000 read from
/// the cache, 500 written to it for an hour, 300 out.
const USAGE_STREAM: &str = concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"id":"msg_1","model":"claude-fable-5-2","usage":{"input_tokens":1000,"cache_creation_input_tokens":500,"cache_read_input_tokens":2000,"output_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":500}}}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
    "\n\nevent: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":300}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
);

/// What `USAGE_STREAM` costs at Fable 5.2's prices ($8 in, $40 out, $0.20 read, $16 an hour's
/// write, per million tokens).
const USAGE_STREAM_USD: f64 = (1000.0 * 8.0 + 300.0 * 40.0 + 2000.0 * 0.2 + 500.0 * 16.0) / 1e6;

struct Fake {
    addr: SocketAddr,
    state: Arc<FakeState>,
}

impl Fake {
    fn seen(&self) -> Vec<Seen> {
        self.state.seen.lock().unwrap().clone()
    }
}

type FakeBody = BoxBody<Bytes, Infallible>;

/// A body whose chunks come from a channel; the sender sees an error once the body is dropped.
fn chunk_stream(rx: mpsc::Receiver<Bytes>) -> FakeBody {
    struct ChanBody(mpsc::Receiver<Bytes>);
    impl hyper::body::Body for ChanBody {
        type Data = Bytes;
        type Error = Infallible;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            self.0.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b))))
        }
    }
    BodyExt::boxed(ChanBody(rx))
}

async fn fake_handle(
    req: Request<Incoming>,
    state: Arc<FakeState>,
) -> Result<Response<FakeBody>, Infallible> {
    let method = req.method().to_string();
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let headers = req.headers().clone();
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let body = req.into_body().collect().await.unwrap().to_bytes();
    state.seen.lock().unwrap().push(Seen {
        method,
        path: path.clone(),
        headers,
        body,
    });
    let (r5h, r7d) = resets();
    if state.unauthorized.lock().unwrap().contains(&token) {
        return Ok(Response::builder()
            .status(401)
            .header("content-type", "application/json")
            .header("request-id", "req_401")
            .header("x-token", token.as_str())
            .body(BodyExt::boxed(Full::new(Bytes::from(UNAUTHORIZED_BODY))))
            .unwrap());
    }
    if state.limited.lock().unwrap().contains(&token) {
        let barrier = state.limit_barrier.lock().unwrap().clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
        }
        return Ok(Response::builder()
            .status(429)
            .header("content-type", "application/json")
            .header("request-id", "req_limit")
            .header("retry-after", "60")
            .header("x-token", token.as_str())
            .header("anthropic-ratelimit-unified-status", "rejected")
            .header("anthropic-ratelimit-unified-5h-utilization", "1.0")
            .header("anthropic-ratelimit-unified-5h-reset", r5h.to_string())
            .body(BodyExt::boxed(Full::new(Bytes::from(LIMIT_BODY))))
            .unwrap());
    }
    for code in [529u16, 429] {
        if path.contains(&format!("status={code}")) {
            return Ok(Response::builder()
                .status(code)
                .header("request-id", "req_err")
                .header("x-token", token.as_str())
                .body(BodyExt::boxed(Full::new(Bytes::from("{\"error\":1}"))))
                .unwrap());
        }
    }
    let sse = |body: FakeBody| {
        Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .header("request-id", "req_sse")
            .body(body)
            .unwrap()
    };
    if path.contains("sse=gated") {
        let (tx, rx) = mpsc::channel(4);
        let st = state.clone();
        tokio::spawn(async move {
            tx.send(Bytes::from("event: a\n\n")).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(10), st.release.notified()).await;
            let _ = tx.send(Bytes::from("event: z\n\n")).await;
        });
        return Ok(sse(chunk_stream(rx)));
    }
    if path.contains("sse=forever") {
        let (tx, rx) = mpsc::channel(1);
        let st = state.clone();
        tokio::spawn(async move {
            for i in 0..400 {
                if tx
                    .send(Bytes::from(format!("data: {i}\n\n")))
                    .await
                    .is_err()
                {
                    *st.cancelled_at.lock().unwrap() = Some(Instant::now());
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
        return Ok(sse(chunk_stream(rx)));
    }
    if path.contains("sse=compressed") {
        // Claimed compressed: the relay must not read it as text.
        return Ok(Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .header("content-encoding", "br")
            .body(BodyExt::boxed(Full::new(Bytes::from(USAGE_STREAM))))
            .unwrap());
    }
    if path.contains("sse=usage") {
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            // Split mid-line, as the network may.
            let (a, b) = USAGE_STREAM.split_at(USAGE_STREAM.len() / 3);
            let (b, c) = b.split_at(b.len() / 2);
            for part in [a, b, c] {
                let _ = tx.send(Bytes::from(part)).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        return Ok(sse(chunk_stream(rx)));
    }
    if path.contains("sse=slow") {
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            for i in 0..3 {
                let _ = tx.send(Bytes::from(format!("data: {i}\n\n"))).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
        return Ok(sse(chunk_stream(rx)));
    }
    Ok(Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .header("request-id", "req_1")
        .header("x-token", token.as_str())
        .header("anthropic-ratelimit-unified-status", "allowed")
        .header("anthropic-ratelimit-unified-5h-utilization", "0.25")
        .header("anthropic-ratelimit-unified-5h-reset", r5h.to_string())
        .header("anthropic-ratelimit-unified-7d-utilization", "0.5")
        .header("anthropic-ratelimit-unified-7d-reset", r7d.to_string())
        .header("connection", "keep-alive")
        .body(BodyExt::boxed(Full::new(Bytes::from("{\"ok\":true}"))))
        .unwrap())
}

async fn fake_upstream() -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(FakeState::default());
    let st = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let st = st.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| fake_handle(req, st.clone()));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    Fake { addr, state }
}

/// Logins whose choice a test can change.
/// `refresh` gives what `refreshed` holds, or the current choice when it holds nothing.
struct Switch {
    choice: Mutex<Result<Choice, String>>,
    refreshed: Mutex<Option<Choice>>,
    renewals: Mutex<Vec<i64>>,
    refreshes: Mutex<Vec<i64>>,
}

impl Switch {
    fn new(choice: Choice) -> Arc<Switch> {
        Arc::new(Switch::with(Ok(choice)))
    }
    fn failing(why: &str) -> Arc<Switch> {
        Arc::new(Switch::with(Err(why.to_string())))
    }
    fn with(choice: Result<Choice, String>) -> Switch {
        Switch {
            choice: Mutex::new(choice),
            refreshed: Mutex::new(None),
            renewals: Mutex::new(Vec::new()),
            refreshes: Mutex::new(Vec::new()),
        }
    }
    fn set(&self, choice: Choice) {
        *self.choice.lock().unwrap() = Ok(choice);
    }
    fn set_refreshed(&self, choice: Choice) {
        *self.refreshed.lock().unwrap() = Some(choice);
    }
    fn renewals(&self) -> Vec<i64> {
        self.renewals.lock().unwrap().clone()
    }
    fn refreshes(&self) -> Vec<i64> {
        self.refreshes.lock().unwrap().clone()
    }
}

impl Logins for Switch {
    fn for_model(&self) -> anyhow::Result<Choice> {
        match &*self.choice.lock().unwrap() {
            Ok(c) => Ok(c.clone()),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        }
    }
    fn renew(&self, account: i64) {
        self.renewals.lock().unwrap().push(account);
    }
    fn refresh(&self, account: i64) -> anyhow::Result<Choice> {
        self.refreshes.lock().unwrap().push(account);
        match &*self.refreshed.lock().unwrap() {
            Some(c) => Ok(c.clone()),
            None => self.for_model(),
        }
    }
}

fn token(account: i64, t: &str) -> Choice {
    Choice::Token {
        account,
        token: Zeroizing::new(t.to_string()),
    }
}

type ResponseCall = (
    i64,
    Option<String>,
    Option<String>,
    u16,
    Vec<(String, String)>,
);

type OnRefusal = Box<dyn Fn(i64) -> Swapped + Send + Sync>;

#[derive(Default)]
struct Recorder {
    responses: Mutex<Vec<ResponseCall>>,
    lines: Mutex<Vec<String>>,
    /// What `refused_at_limit` does; `Swapped::No` when unset.
    on_refusal: Mutex<Option<OnRefusal>>,
    refusals: Mutex<Vec<i64>>,
    /// What `dead_login` does; `Swapped::No` when unset.
    on_dead_login: Mutex<Option<OnRefusal>>,
    dead_logins: Mutex<Vec<i64>>,
    resent: Mutex<Vec<(i64, i64)>>,
    unreachable: Mutex<Vec<String>>,
    costs: Mutex<Vec<(i64, Option<String>, f64)>>,
}

impl Recorder {
    fn on_refusal(&self, f: impl Fn(i64) -> Swapped + Send + Sync + 'static) {
        *self.on_refusal.lock().unwrap() = Some(Box::new(f));
    }
    fn refusals(&self) -> Vec<i64> {
        self.refusals.lock().unwrap().clone()
    }
    fn on_dead_login(&self, f: impl Fn(i64) -> Swapped + Send + Sync + 'static) {
        *self.on_dead_login.lock().unwrap() = Some(Box::new(f));
    }
    fn dead_logins(&self) -> Vec<i64> {
        self.dead_logins.lock().unwrap().clone()
    }
    fn resent(&self) -> Vec<(i64, i64)> {
        self.resent.lock().unwrap().clone()
    }
    fn statuses(&self) -> Vec<(i64, u16)> {
        self.responses
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.0, r.3))
            .collect()
    }
}

impl RelayEvents for Recorder {
    fn response(
        &self,
        account: i64,
        session: Option<&str>,
        model: Option<&str>,
        status: u16,
        headers: &[(String, String)],
    ) {
        self.responses.lock().unwrap().push((
            account,
            session.map(str::to_string),
            model.map(str::to_string),
            status,
            headers.to_vec(),
        ));
    }
    fn log(&self, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn refused_at_limit(&self, account: i64) -> Swapped {
        self.refusals.lock().unwrap().push(account);
        match &*self.on_refusal.lock().unwrap() {
            Some(f) => f(account),
            None => Swapped::No,
        }
    }
    fn dead_login(&self, account: i64) -> Swapped {
        self.dead_logins.lock().unwrap().push(account);
        match &*self.on_dead_login.lock().unwrap() {
            Some(f) => f(account),
            None => Swapped::No,
        }
    }
    fn resent(&self, from: i64, to: i64) {
        self.resent.lock().unwrap().push((from, to));
    }
    fn unreachable(&self, kind: &str) {
        self.unreachable.lock().unwrap().push(kind.to_string());
    }
    fn cost(&self, account: i64, session: Option<&str>, usd: f64) {
        self.costs
            .lock()
            .unwrap()
            .push((account, session.map(str::to_string), usd));
    }
}

struct Relay<E = Recorder> {
    cfg: RelayConfig,
    events: Arc<E>,
    client: Client<HttpConnector, Full<Bytes>>,
    /// `serve`, which resolves when the relay leaves.
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl<E> Relay<E> {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/r/{S}{path}", self.cfg.port)
    }

    async fn send(&self, req: Request<Full<Bytes>>) -> Response<Incoming> {
        self.client.request(req).await.unwrap()
    }
}

impl Relay<Recorder> {
    fn lines(&self) -> Vec<String> {
        self.events.lines.lock().unwrap().clone()
    }
}

async fn relay_to(addr: SocketAddr, logins: Arc<dyn Logins>) -> Relay {
    relay_with(addr, logins, Arc::new(Recorder::default())).await
}

async fn relay_with<E: RelayEvents + 'static>(
    addr: SocketAddr,
    logins: Arc<dyn Logins>,
    events: Arc<E>,
) -> Relay<E> {
    relay_holding(addr, logins, events, Options::default()).await
}

async fn relay_holding<E: RelayEvents + 'static>(
    addr: SocketAddr,
    logins: Arc<dyn Logins>,
    events: Arc<E>,
    options: Options,
) -> Relay<E> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = RelayConfig {
        port: listener.local_addr().unwrap().port(),
        secret: S.into(),
    };
    let upstream = Upstream::for_test(format!("http://{addr}").parse().unwrap()).unwrap();
    let task = tokio::spawn(ccr_relay::serve(
        listener,
        cfg.clone(),
        options,
        upstream,
        logins,
        events.clone(),
    ));
    let client = Client::builder(TokioExecutor::new()).build_http();
    Relay {
        cfg,
        events,
        client,
        task,
    }
}

fn model_request<E>(relay: &Relay<E>, query: &str, auth: Option<&str>) -> Request<Full<Bytes>> {
    let mut b = Request::post(relay.url(&format!("/v1/messages{query}")))
        .header("content-type", "application/json")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("x-claude-code-session-id", "sess-1")
        .header("x-multi", "one")
        .header("x-multi", "two");
    if let Some(a) = auth {
        b = b.header("authorization", a);
    }
    b.body(Full::new(Bytes::from(
        r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}]}"#,
    )))
    .unwrap()
}

async fn body_of(resp: Response<Incoming>) -> Bytes {
    resp.into_body().collect().await.unwrap().to_bytes()
}

fn values<'a>(h: &'a HeaderMap, name: &str) -> Vec<&'a [u8]> {
    h.get_all(name).iter().map(|v| v.as_bytes()).collect()
}

/// Every header the client sent, apart from those the relay replaces, arrives with the same values.
fn assert_same_headers_except(sent: &HeaderMap, got: &HeaderMap, except: &[&str]) {
    for name in sent.keys() {
        if except.contains(&name.as_str()) {
            continue;
        }
        assert_eq!(
            values(sent, name.as_str()),
            values(got, name.as_str()),
            "header {name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn model_request_gets_pool_token() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let req = model_request(&relay, "?beta=true", Some("Bearer home"));
    let sent_headers = req.headers().clone();
    let resp = relay.send(req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["request-id"], "req_1");
    assert!(resp.headers().get("connection").is_none());
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");

    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    let got = &seen[0];
    assert_eq!(got.method, "POST");
    assert_eq!(got.path, "/v1/messages?beta=true");
    assert_eq!(
        values(&got.headers, "authorization"),
        vec![&b"Bearer tok-b"[..]]
    );
    assert_eq!(got.headers["host"], fake.addr.to_string().as_str());
    assert_same_headers_except(&sent_headers, &got.headers, &["authorization", "host"]);
    assert_eq!(
        &got.body[..],
        br#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}]}"#
    );

    let responses = relay.events.responses.lock().unwrap().clone();
    assert_eq!(responses.len(), 1);
    let (account, session, model, status, headers) = &responses[0];
    assert_eq!(*account, 2);
    assert_eq!(session.as_deref(), Some("sess-1"));
    assert_eq!(model.as_deref(), Some("claude-x"));
    assert_eq!(*status, 200);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "anthropic-ratelimit-unified-5h-utilization" && v == "0.25")
    );

    let lines = relay.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    for part in [
        "POST",
        "/v1/messages",
        "200",
        "req_1",
        "account=2",
        "5h-utilization=0.25",
        "7d-utilization=0.5",
        "status=allowed",
    ] {
        assert!(line.contains(part), "{line}");
    }
    for secret in ["tok-b", "home", S, "beta=true", "claude-x", "sess-1"] {
        assert!(!line.contains(secret), "{line} has {secret}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pass_through_keeps_own_login() {
    let fake = fake_upstream().await;
    let logins = Switch::new(token(2, "tok-b"));
    let relay = relay_to(fake.addr, logins.clone()).await;

    let req = Request::head(relay.url("/api/hello"))
        .header("authorization", "Bearer home")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(relay.send(req).await.status(), 200);

    logins.set(Choice::PassThrough { account: 1 });
    let req = model_request(&relay, "", Some("Bearer home"));
    let sent_headers = req.headers().clone();
    assert_eq!(relay.send(req).await.status(), 200);

    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, "HEAD");
    assert_eq!(seen[0].path, "/api/hello");
    assert_eq!(seen[0].headers["authorization"], "Bearer home");
    assert_eq!(seen[1].path, "/v1/messages");
    assert_eq!(
        values(&seen[1].headers, "authorization"),
        vec![&b"Bearer home"[..]]
    );
    assert_same_headers_except(&sent_headers, &seen[1].headers, &["host"]);

    // A request that is not a model request reports no account; the pass-through one reports home.
    let responses = relay.events.responses.lock().unwrap().clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].0, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn api_key_session_unchanged() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;

    let mut req = model_request(&relay, "", None);
    req.headers_mut()
        .insert("x-api-key", "sk-ant-api-key".parse().unwrap());
    let sent_headers = req.headers().clone();
    assert_eq!(relay.send(req).await.status(), 200);

    let req = model_request(&relay, "", Some("Basic abc"));
    assert_eq!(relay.send(req).await.status(), 200);

    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].headers.get("authorization").is_none());
    assert_eq!(seen[0].headers["x-api-key"], "sk-ant-api-key");
    assert_same_headers_except(&sent_headers, &seen[0].headers, &["host"]);
    assert_eq!(
        values(&seen[1].headers, "authorization"),
        vec![&b"Basic abc"[..]]
    );
    assert!(relay.events.responses.lock().unwrap().is_empty());
    for line in relay.lines() {
        assert!(
            !line.contains("sk-ant-api-key") && !line.contains("abc"),
            "{line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn version_answered_locally() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;

    let req = Request::get(relay.url("/__ccr/version"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = relay.send(req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/plain");
    assert_eq!(body_of(resp).await, env!("CARGO_PKG_VERSION").as_bytes());

    // Without the secret it is refused like any other request.
    let port = relay.cfg.port;
    let req = Request::get(format!(
        "http://127.0.0.1:{port}/r/{}/__ccr/version",
        "f".repeat(64)
    ))
    .body(Full::new(Bytes::new()))
    .unwrap();
    assert_eq!(relay.send(req).await.status(), StatusCode::NOT_FOUND);

    // Anthropic is never asked, and no login is attached to anything.
    assert!(fake.seen().is_empty());
    assert!(relay.events.responses.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_never_reaches_upstream() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let port = relay.cfg.port;
    let wrong_secret = "f".repeat(64);
    let cases: Vec<Request<Full<Bytes>>> = vec![
        Request::post(format!(
            "http://127.0.0.1:{port}/r/{wrong_secret}/v1/messages"
        ))
        .header("authorization", "Bearer home")
        .body(Full::new(Bytes::new()))
        .unwrap(),
        Request::post(format!("http://127.0.0.1:{port}/v1/messages"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        Request::post(relay.url("/v1/messages"))
            .header("origin", "https://example.com")
            .body(Full::new(Bytes::new()))
            .unwrap(),
        Request::post(relay.url("/v1/messages"))
            .header("host", format!("localhost:{port}"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
        Request::put(relay.url("/v1/messages"))
            .body(Full::new(Bytes::new()))
            .unwrap(),
    ];
    for req in cases {
        let resp = relay.send(req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(body_of(resp).await.is_empty());
    }

    // An absolute-form request line naming another host is refused too.
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let raw = format!(
        "GET http://evil.example/r/{S}/api/hello HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    tcp.write_all(raw.as_bytes()).await.unwrap();
    let mut out = String::new();
    tcp.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 404"), "{out}");

    assert!(fake.seen().is_empty());
    let lines = relay.lines();
    assert_eq!(lines.len(), 6, "{lines:?}");
    for line in lines {
        assert!(line.contains("refused"), "{line}");
        for detail in [
            wrong_secret.as_str(),
            S,
            "example",
            "localhost",
            "messages",
            "hello",
        ] {
            assert!(!line.contains(detail), "{line} has {detail}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_login_answers_with_an_error_and_forwards_nothing() {
    let fake = fake_upstream().await;
    let logins = Switch::failing("no active account");
    let relay = relay_to(fake.addr, logins).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(fake.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn upstream_down_is_a_bad_gateway() {
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let relay = relay_to(closed, Switch::new(token(2, "tok-b"))).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let lines = relay.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("502") && !lines[0].contains("tok-b"));
    assert_eq!(*relay.events.unreachable.lock().unwrap(), vec!["connect"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_incrementally() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let resp = relay
        .send(model_request(&relay, "?sse=gated", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let mut body = resp.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("the first event should arrive before the last is sent")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(&first[..], b"event: a\n\n");
    fake.state.release.notify_one();
    let rest = tokio::time::timeout(Duration::from_secs(5), body.collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_eq!(&rest[..], b"event: z\n\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn client_disconnect_cancels_upstream() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let resp = relay
        .send(model_request(&relay, "?sse=forever", Some("Bearer home")))
        .await;
    let mut body = resp.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.is_data());
    drop(body);
    drop(relay.client);
    let dropped = Instant::now();
    let deadline = dropped + Duration::from_secs(3);
    let cancelled = loop {
        if let Some(at) = *fake.state.cancelled_at.lock().unwrap() {
            break at;
        }
        assert!(Instant::now() < deadline, "the upstream stream never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        cancelled.duration_since(dropped) < Duration::from_secs(1),
        "took {:?}",
        cancelled.duration_since(dropped)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn swap_mid_stream_keeps_stream() {
    let fake = fake_upstream().await;
    let logins = Switch::new(token(2, "tok-a"));
    let relay = relay_to(fake.addr, logins.clone()).await;
    let resp = relay
        .send(model_request(&relay, "?sse=slow", Some("Bearer home")))
        .await;
    let mut body = resp.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"data: 0\n\n");

    logins.set(token(3, "tok-b"));
    let rest = tokio::time::timeout(Duration::from_secs(5), body.collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    assert_eq!(&rest[..], b"data: 1\n\ndata: 2\n\n");

    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    let seen = fake.seen();
    assert_eq!(seen[0].headers["authorization"], "Bearer tok-a");
    assert_eq!(seen[1].headers["authorization"], "Bearer tok-b");
    let accounts: Vec<i64> = relay
        .events
        .responses
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(accounts, vec![2, 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests() {
    let fake = fake_upstream().await;
    let relay = Arc::new(relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await);
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let relay = relay.clone();
        set.spawn(async move {
            let resp = relay
                .send(model_request(&relay, "", Some("Bearer home")))
                .await;
            (resp.status(), body_of(resp).await)
        });
    }
    let mut n = 0;
    while let Some(r) = set.join_next().await {
        let (status, body) = r.unwrap();
        assert_eq!(status, 200);
        assert_eq!(&body[..], b"{\"ok\":true}");
        n += 1;
    }
    assert_eq!(n, 50);
    let seen = fake.seen();
    assert_eq!(seen.len(), 50);
    assert!(
        seen.iter()
            .all(|s| s.headers["authorization"] == "Bearer tok-b")
    );
}

/// Sends one HTTP/2 request (prior knowledge, no `Host` header) to the relay over a new connection.
async fn h2_request(port: u16, uri: &str) -> StatusCode {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(conn);
    let req = Request::get(uri)
        .version(http::Version::HTTP_2)
        .header("authorization", "Bearer home")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert!(req.headers().get("host").is_none());
    let resp = send.send_request(req).await.unwrap();
    let status = resp.status();
    body_of(resp).await;
    status
}

#[tokio::test(flavor = "multi_thread")]
async fn http2_authority_is_the_host() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let port = relay.cfg.port;

    let status = h2_request(port, &relay.url("/api/hello?x=1")).await;
    assert_eq!(status, StatusCode::OK);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/hello?x=1");
    assert_eq!(seen[0].headers["authorization"], "Bearer home");

    for uri in [
        format!("http://evil.example/r/{S}/api/hello"),
        format!("http://localhost:{port}/r/{S}/api/hello"),
        format!("http://127.0.0.1:{port}/r/{}/api/hello", "f".repeat(64)),
    ] {
        assert_eq!(h2_request(port, &uri).await, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_authorization_headers_get_no_pool_token() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let mut req = model_request(&relay, "", Some("Bearer home"));
    req.headers_mut()
        .append("authorization", "Bearer other".parse().unwrap());
    let sent_headers = req.headers().clone();
    assert_eq!(relay.send(req).await.status(), 200);

    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        values(&seen[0].headers, "authorization"),
        vec![&b"Bearer home"[..], &b"Bearer other"[..]]
    );
    assert_same_headers_except(&sent_headers, &seen[0].headers, &["host"]);
    assert!(relay.events.responses.lock().unwrap().is_empty());
}

/// The authorization values the fake upstream got, in order.
fn tokens_seen(fake: &Fake) -> Vec<String> {
    fake.seen()
        .iter()
        .map(|s| {
            s.headers
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn resend_on_limit() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b"]);
    let logins = Switch::new(token(2, "tok-b"));
    let events = Arc::new(Recorder::default());
    let to_c = logins.clone();
    events.on_refusal(move |account| {
        assert_eq!(account, 2);
        to_c.set(token(3, "tok-c"));
        Swapped::To(3)
    });
    let relay = relay_with(fake.addr, logins, events.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-c");
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");

    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-b", "Bearer tok-c"]);
    let seen = fake.seen();
    assert_eq!(seen[0].body, seen[1].body);
    assert_eq!(seen[0].path, seen[1].path);
    assert_eq!(events.refusals(), vec![2]);
    assert_eq!(events.resent(), vec![(2, 3)]);
    // Both responses' readings were reported, each for the account that served it.
    assert_eq!(events.statuses(), vec![(2, 429), (3, 200)]);
    let lines = relay.lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("429")
            && lines[0].contains("account=2")
            && lines[0].contains("status=rejected")
    );
    assert!(lines[1].contains("200") && lines[1].contains("account=3"));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_swap_returns_refusal() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b"]);
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 429);
    let h = resp.headers();
    assert_eq!(h["anthropic-ratelimit-unified-status"], "rejected");
    assert_eq!(h["retry-after"], "60");
    assert_eq!(h["request-id"], "req_limit");
    assert_eq!(h["x-token"], "tok-b");
    assert_eq!(&body_of(resp).await[..], LIMIT_BODY.as_bytes());
    assert_eq!(fake.seen().len(), 1);
    assert_eq!(relay.events.refusals(), vec![2]);
    assert!(relay.events.resent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn each_account_once() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b", "tok-c"]);
    let logins = Switch::new(token(2, "tok-b"));
    let events = Arc::new(Recorder::default());
    let switch = logins.clone();
    events.on_refusal(move |account| {
        if account == 2 {
            switch.set(token(3, "tok-c"));
            Swapped::To(3)
        } else {
            switch.set(token(2, "tok-b"));
            Swapped::To(2)
        }
    });
    let relay = relay_with(fake.addr, logins, events.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers()["x-token"], "tok-c");
    assert_eq!(&body_of(resp).await[..], LIMIT_BODY.as_bytes());
    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-b", "Bearer tok-c"]);
    assert_eq!(events.refusals(), vec![2, 3]);
    assert_eq!(events.resent(), vec![(2, 3)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn resend_stops_when_the_login_is_one_already_tried() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b"]);
    let events = Arc::new(Recorder::default());
    // The swap says it moved to 3, but the login is still 2's by the time it is read.
    events.on_refusal(|_| Swapped::To(3));
    let relay = relay_with(fake.addr, Switch::new(token(2, "tok-b")), events.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 429);
    assert_eq!(&body_of(resp).await[..], LIMIT_BODY.as_bytes());
    assert_eq!(fake.seen().len(), 1);
    assert!(events.resent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn other_errors_pass() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    for (query, status) in [("?status=529", 529), ("?status=429", 429)] {
        let resp = relay
            .send(model_request(&relay, query, Some("Bearer home")))
            .await;
        assert_eq!(resp.status(), status);
        assert_eq!(&body_of(resp).await[..], b"{\"error\":1}");
    }
    assert_eq!(fake.seen().len(), 2);
    assert!(relay.events.refusals().is_empty());
    assert_eq!(relay.events.statuses(), vec![(2, 529), (2, 429)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_without_a_pool_login_is_never_resent() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b"]);
    let relay = relay_to(fake.addr, Switch::new(token(3, "tok-c"))).await;
    relay.events.on_refusal(|_| Swapped::To(3));
    // A request that keeps the session's own login (two of them here) was refused on no pool
    // account: there is nothing to swap away from.
    let req = Request::post(relay.url("/v1/messages"))
        .header("authorization", "Bearer tok-b")
        .header("authorization", "Bearer tok-b")
        .body(Full::new(Bytes::from("{}")))
        .unwrap();
    assert_eq!(relay.send(req).await.status(), 429);
    assert_eq!(fake.seen().len(), 1);
    assert!(relay.events.refusals().is_empty());
}

/// Counts swaps and runs each with the real `swap::run`, on a store of its own.
struct CountingSwaps {
    inner: StoreSwaps,
    calls: Mutex<Vec<SwapRequest>>,
}

impl Swaps for CountingSwaps {
    fn run(&self, req: &SwapRequest) -> anyhow::Result<SwapOutcome> {
        self.calls.lock().unwrap().push(req.clone());
        self.inner.run(req)
    }
}

/// A pool in a store file in a scratch folder: `b` active, `c` parked, `a` the home account, in
/// that order, each with a stored login whose token is `tok-<name>`. Relay mode is on.
struct Pool {
    _root: tempfile::TempDir,
    paths: Paths,
    a: i64,
    b: i64,
    c: i64,
}

impl Pool {
    fn new() -> Pool {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let profile = root.path().join("profile");
        let home = root.path().join("home");
        for dir in [&data, &profile, &home] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let paths = Paths::new(data.clone(), profile).with_home(home);
        let store = Store::open(&paths.store_db()).unwrap();
        // No check may run a real Claude Code.
        store.set_setting("usage_checks", Some("false")).unwrap();
        store
            .set_setting("use_expiring_weekly", Some("false"))
            .unwrap();
        let nowhere = data.join("no-claude-here").display().to_string();
        store.set_setting("claude_path", Some(&nowhere)).unwrap();
        let mut ids = Vec::new();
        for (name, state) in [
            ("b", AccountState::Active),
            ("c", AccountState::Parked),
            ("a", AccountState::Parked),
        ] {
            let ident = AccountIdentity {
                account_uuid: Some(format!("u{name}")),
                email: Some(format!("{name}@x.test")),
                org_uuid: Some("org-x".into()),
                ..Default::default()
            };
            let id = store.insert_account(name, &ident, state).unwrap();
            store
                .save_credential(
                    id,
                    &serde_json::json!({
                        "accessToken": format!("tok-{name}"),
                        "refreshToken": format!("ref-{name}"),
                        "expiresAt": ccr_core::time::now_ms() + 3_600_000,
                        "scopes": ["user:inference"],
                        "subscriptionType": "max",
                    }),
                    "login",
                )
                .unwrap();
            ids.push(id);
        }
        let (b, c, a) = (ids[0], ids[1], ids[2]);
        ccr_core::relay::set_mode(&store, Some(a)).unwrap();
        Pool {
            _root: root,
            paths,
            a,
            b,
            c,
        }
    }

    fn open(&self) -> Store {
        Store::open(&self.paths.store_db()).unwrap()
    }

    fn counting_swaps(&self) -> Arc<CountingSwaps> {
        Arc::new(CountingSwaps {
            inner: StoreSwaps::new(self.paths.clone()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn events(&self, swaps: Arc<dyn Swaps>) -> Arc<StoreEvents> {
        Arc::new(StoreEvents::new(
            self.open(),
            swaps,
            Arc::new(Recorder::default()),
        ))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn records_reading_for_serving_account() {
    let fake = fake_upstream().await;
    let pool = Pool::new();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let relay = relay_with(fake.addr, Switch::new(token(pool.b, "tok-b")), events).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    body_of(resp).await;

    let store = pool.open();
    let samples = store.account_samples_since(pool.b, 0).unwrap();
    assert_eq!(samples.len(), 1, "{samples:?}");
    let s = &samples[0];
    assert_eq!(s.profile, "relay");
    assert_eq!(s.session_id.as_deref(), Some("sess-1"));
    assert_eq!(s.model.as_deref(), Some("claude-x"));
    let (r5h, r7d) = resets();
    let five = s.window("five_hour").unwrap();
    assert!((five.pct - 25.0).abs() < 1e-9);
    assert!(five.resets_at.is_some_and(|r| (r - r5h).abs() <= 5));
    let seven = s.window("seven_day").unwrap();
    assert!((seven.pct - 50.0).abs() < 1e-9);
    assert!(seven.resets_at.is_some_and(|r| (r - r7d).abs() <= 5));
    assert!(store.account_samples_since(pool.c, 0).unwrap().is_empty());
    // Below every threshold: no swap.
    assert!(swaps.calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_refusals_swap_once() {
    let fake = fake_upstream().await;
    fake.state.limit(&["tok-b"]);
    *fake.state.limit_barrier.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let pool = Pool::new();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let logins = Arc::new(StoreLogins::new(pool.open(), FakeRenewals::new()));
    let relay = Arc::new(relay_with(fake.addr, logins, events).await);

    let mut set = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let relay = relay.clone();
        set.spawn(async move {
            let resp = relay
                .send(model_request(&relay, "", Some("Bearer home")))
                .await;
            let token = resp.headers()["x-token"].to_str().unwrap().to_string();
            (resp.status(), token, body_of(resp).await)
        });
    }
    while let Some(r) = set.join_next().await {
        let (status, token, body) = r.unwrap();
        assert_eq!(status, 200);
        assert_eq!(token, "tok-c");
        assert_eq!(&body[..], b"{\"ok\":true}");
    }

    let calls = swaps.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].from, Some(pool.b));
    assert_eq!(calls[0].to, None);
    assert_eq!(calls[0].reason, ccr_core::scheduler::Reason::LimitRefused);
    assert!(calls[0].wait);

    let mut seen = tokens_seen(&fake);
    seen.sort();
    assert_eq!(
        seen,
        vec![
            "Bearer tok-b",
            "Bearer tok-b",
            "Bearer tok-c",
            "Bearer tok-c"
        ]
    );
    let store = pool.open();
    assert_eq!(store.active_account().unwrap().unwrap().id, pool.c);
    let swapped = store.events_of_kind_since(kind::SWAP, 0).unwrap();
    assert_eq!(swapped.len(), 1);
    assert_eq!(swapped[0].account_from, Some(pool.b));
    assert_eq!(swapped[0].account_to, Some(pool.c));
    assert_eq!(swapped[0].reason.as_deref(), Some("rate_limit"));
    let resends = store.events_of_kind_since(kind::RELAY_RESEND, 0).unwrap();
    assert_eq!(resends.len(), 2);
    for e in &resends {
        assert_eq!((e.account_from, e.account_to), (Some(pool.b), Some(pool.c)));
    }
    // The refusals' readings went to b, the answers' to c.
    assert!(!store.account_samples_since(pool.b, 0).unwrap().is_empty());
    assert!(!store.account_samples_since(pool.c, 0).unwrap().is_empty());
    let _ = pool.a;
}

#[tokio::test(flavor = "multi_thread")]
async fn upstream_down_logs_once() {
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let pool = Pool::new();
    let events = pool.events(pool.counting_swaps());
    let relay = relay_with(closed, Switch::new(token(pool.b, "tok-b")), events).await;
    for _ in 0..2 {
        let resp = relay
            .send(model_request(&relay, "", Some("Bearer home")))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }
    let errors = pool
        .open()
        .events_of_kind_since(kind::RELAY_ERROR, 0)
        .unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let detail = errors[0].detail.clone().unwrap();
    assert_eq!(detail, serde_json::json!({"kind": "connect"}));
}

/// Renewals that record each account asked for and take `delay` to finish, changing nothing.
struct FakeRenewals {
    calls: Mutex<Vec<i64>>,
    delay: Duration,
}

impl FakeRenewals {
    fn new() -> Arc<FakeRenewals> {
        FakeRenewals::slow(Duration::ZERO)
    }
    fn slow(delay: Duration) -> Arc<FakeRenewals> {
        Arc::new(FakeRenewals {
            calls: Mutex::new(Vec::new()),
            delay,
        })
    }
    fn calls(&self) -> Vec<i64> {
        self.calls.lock().unwrap().clone()
    }
}

impl Renewals for FakeRenewals {
    fn renew(&self, account: i64) -> anyhow::Result<CheckOutcome> {
        self.calls.lock().unwrap().push(account);
        std::thread::sleep(self.delay);
        Ok(CheckOutcome::Skipped {
            why: "a test".into(),
        })
    }
}

impl Pool {
    /// Store `account`'s login again with `token`, its access token expiring `in_ms` from now.
    fn expires_in(&self, account: i64, token: &str, in_ms: i64) {
        self.open()
            .save_credential(
                account,
                &serde_json::json!({
                    "accessToken": token,
                    "refreshToken": format!("ref-{token}"),
                    "expiresAt": ccr_core::time::now_ms() + in_ms,
                    "scopes": ["user:inference"],
                    "subscriptionType": "max",
                }),
                "login",
            )
            .unwrap();
    }
}

/// Waits up to 5 s for `cond`.
async fn wait_for(cond: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn holding(ms: u64) -> Options {
    Options {
        login_hold: Duration::from_millis(ms),
        ..Options::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_started_before_expiry() {
    let fake = fake_upstream().await;
    let pool = Pool::new();
    // Ten minutes left, inside the default margin of 900 s.
    pool.expires_in(pool.b, "tok-b", 10 * 60_000);
    let renewals = FakeRenewals::new();
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = relay_to(fake.addr, logins).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    // The current token still works, so the request is not held.
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-b");
    body_of(resp).await;
    wait_for(|| !renewals.calls().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(renewals.calls(), vec![pool.b]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_renewal_far_from_expiry() {
    let fake = fake_upstream().await;
    let pool = Pool::new();
    let renewals = FakeRenewals::new();
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = relay_to(fake.addr, logins).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    body_of(resp).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(renewals.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_once_at_a_time() {
    let fake = fake_upstream().await;
    let pool = Pool::new();
    pool.expires_in(pool.b, "tok-b", 10 * 60_000);
    let renewals = FakeRenewals::slow(Duration::from_millis(300));
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = Arc::new(relay_to(fake.addr, logins).await);
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let relay = relay.clone();
        set.spawn(async move {
            let resp = relay
                .send(model_request(&relay, "", Some("Bearer home")))
                .await;
            let token = resp.headers()["x-token"].to_str().unwrap().to_string();
            (resp.status(), token)
        });
    }
    while let Some(r) = set.join_next().await {
        assert_eq!(r.unwrap(), (StatusCode::OK, "tok-b".to_string()));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    // One that just finished without a new login is not started again at once either.
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(renewals.calls(), vec![pool.b]);
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_refreshes_and_resends() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old"]);
    let logins = Switch::new(token(2, "tok-old"));
    // Something else renewed the login meanwhile.
    logins.set_refreshed(token(2, "tok-new"));
    let relay = relay_to(fake.addr, logins.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-new");
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");
    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-old", "Bearer tok-new"]);
    let seen = fake.seen();
    assert_eq!(seen[0].body, seen[1].body);
    assert_eq!(logins.refreshes(), vec![2]);
    assert!(logins.renewals().is_empty());
    assert!(relay.events.dead_logins().is_empty());
    assert!(relay.events.resent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_resent_once() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old", "tok-new"]);
    let logins = Switch::new(token(2, "tok-old"));
    logins.set_refreshed(token(2, "tok-new"));
    let relay = relay_to(fake.addr, logins.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["x-token"], "tok-new");
    assert_eq!(&body_of(resp).await[..], UNAUTHORIZED_BODY.as_bytes());
    assert_eq!(fake.seen().len(), 2);
    assert!(logins.renewals().is_empty());
    assert!(relay.events.dead_logins().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_holds_until_renewed() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old"]);
    let logins = Switch::new(token(2, "tok-old"));
    let relay = relay_holding(
        fake.addr,
        logins.clone(),
        Arc::new(Recorder::default()),
        holding(5_000),
    )
    .await;
    // The renewal stores a new login a while after it was asked for.
    let renewer = logins.clone();
    tokio::spawn(async move {
        wait_for(|| !renewer.renewals().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        renewer.set_refreshed(token(2, "tok-new"));
    });
    let started = Instant::now();
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-new");
    assert!(started.elapsed() >= Duration::from_millis(700));
    assert!(started.elapsed() < Duration::from_millis(3_000));
    assert_eq!(logins.renewals(), vec![2]);
    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-old", "Bearer tok-new"]);
    assert!(relay.events.dead_logins().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_holds_then_swaps() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old"]);
    let logins = Switch::new(token(2, "tok-old"));
    let events = Arc::new(Recorder::default());
    let to_c = logins.clone();
    events.on_dead_login(move |account| {
        assert_eq!(account, 2);
        to_c.set(token(3, "tok-c"));
        Swapped::To(3)
    });
    let relay = relay_holding(fake.addr, logins.clone(), events.clone(), holding(1_200)).await;
    let started = Instant::now();
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-c");
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");
    assert!(started.elapsed() >= Duration::from_millis(1_200));
    assert_eq!(logins.renewals(), vec![2]);
    // Read once at the 401, then every 500 ms of the hold.
    assert!(logins.refreshes().len() >= 3, "{:?}", logins.refreshes());
    assert_eq!(events.dead_logins(), vec![2]);
    assert!(events.refusals().is_empty());
    assert_eq!(events.resent(), vec![(2, 3)]);
    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-old", "Bearer tok-c"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_without_a_swap_returns_the_401() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old"]);
    let logins = Switch::new(token(2, "tok-old"));
    let relay = relay_holding(
        fake.addr,
        logins.clone(),
        Arc::new(Recorder::default()),
        holding(600),
    )
    .await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["request-id"], "req_401");
    assert_eq!(&body_of(resp).await[..], UNAUTHORIZED_BODY.as_bytes());
    assert_eq!(fake.seen().len(), 1);
    assert_eq!(relay.events.dead_logins(), vec![2]);
    assert!(relay.events.resent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_hold_blocks_nothing_else() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-old"]);
    let logins = Switch::new(token(2, "tok-old"));
    logins.set_refreshed(token(2, "tok-old"));
    let relay = Arc::new(
        relay_holding(
            fake.addr,
            logins.clone(),
            Arc::new(Recorder::default()),
            holding(3_000),
        )
        .await,
    );
    let held = {
        let relay = relay.clone();
        tokio::spawn(async move {
            relay
                .send(model_request(&relay, "", Some("Bearer home")))
                .await
                .status()
        })
    };
    wait_for(|| !logins.renewals().is_empty()).await;
    // Another request of the same account, and one of another account, go out at once.
    for choice in [token(2, "tok-other"), token(3, "tok-c")] {
        logins.set(choice);
        let started = Instant::now();
        let resp = relay
            .send(model_request(&relay, "", Some("Bearer home")))
            .await;
        assert_eq!(resp.status(), 200);
        assert!(started.elapsed() < Duration::from_millis(1_000));
    }
    assert!(!held.is_finished());
    assert_eq!(held.await.unwrap(), 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn passthrough_401_unchanged() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["home"]);
    let logins = Switch::new(Choice::PassThrough { account: 1 });
    let relay = relay_to(fake.addr, logins.clone()).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["x-token"], "home");
    assert_eq!(&body_of(resp).await[..], UNAUTHORIZED_BODY.as_bytes());
    assert_eq!(fake.seen().len(), 1);
    assert!(logins.refreshes().is_empty());
    assert!(logins.renewals().is_empty());
    assert!(relay.events.dead_logins().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unauthorized_holds_back_and_swaps_in_the_store() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-b"]);
    let pool = Pool::new();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let renewals = FakeRenewals::new();
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = relay_holding(fake.addr, logins, events, holding(1_000)).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "tok-c");
    body_of(resp).await;

    assert_eq!(renewals.calls(), vec![pool.b]);
    let store = pool.open();
    assert!(
        ccr_core::usage_check::state(&store, pool.b)
            .unwrap()
            .held_back
    );
    let calls = swaps.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].from, Some(pool.b));
    assert_eq!(calls[0].reason, ccr_core::scheduler::Reason::Unauthorized);
    assert!(calls[0].wait);
    assert_eq!(store.active_account().unwrap().unwrap().id, pool.c);
    // Held back for a check to settle, not marked as needing a new sign-in.
    assert_eq!(
        store.account(pool.b).unwrap().unwrap().state,
        AccountState::Parked
    );
    let swapped = store.events_of_kind_since(kind::SWAP, 0).unwrap();
    assert_eq!(swapped.len(), 1);
    assert_eq!(swapped[0].reason.as_deref(), Some("unauthorized"));
    let resends = store.events_of_kind_since(kind::RELAY_RESEND, 0).unwrap();
    assert_eq!(resends.len(), 1);
    assert_eq!(
        (resends[0].account_from, resends[0].account_to),
        (Some(pool.b), Some(pool.c))
    );
}

/// Whether something accepts a connection on `port`, asked off the runtime's threads.
async fn answers(port: u16) -> bool {
    tokio::task::spawn_blocking(move || ccr_core::relay::answers(port))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn exits_after_upgrade_when_idle() {
    let fake = fake_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    // Stands in for the relay's own program file.
    let program = dir.path().join("cc-rotate-ctl");
    std::fs::write(&program, "version 1").unwrap();
    let options = Options {
        check_every: Duration::from_millis(30),
        program: Some(program.clone()),
        ..Options::default()
    };
    let relay = relay_holding(
        fake.addr,
        Switch::new(token(2, "tok-b")),
        Arc::new(Recorder::default()),
        options,
    )
    .await;
    let port = relay.cfg.port;
    let resp = relay
        .send(model_request(&relay, "?sse=gated", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    let mut body = resp.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"event: a\n\n");

    // An upgrade replaces the program while the stream is open.
    std::fs::write(&program, "version 2, longer").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !relay.lines().iter().any(|l| l.contains("program replaced")) {
        assert!(Instant::now() < until, "the upgrade was never noticed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !relay.task.is_finished(),
        "left while a request was in flight"
    );
    // While it is, the relay serves on, new requests too.
    assert!(
        answers(port).await,
        "stopped accepting with a request in flight"
    );
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!relay.task.is_finished(), "left before the stream ended");

    fake.state.release.notify_one();
    let mut rest = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.unwrap().into_data() {
            rest.extend_from_slice(&data);
        }
    }
    assert_eq!(&rest[..], b"event: z\n\n", "the open stream finished");
    let ended = tokio::time::timeout(Duration::from_secs(5), relay.task)
        .await
        .expect("the relay did not leave once the stream ended");
    ended.unwrap().unwrap();
    assert!(!answers(port).await, "still accepting after it left");
}

/// Relay mode as a test sets it, and how often the relay left for good.
#[derive(Default)]
struct Mode {
    off: std::sync::atomic::AtomicBool,
    retired: std::sync::atomic::AtomicUsize,
}

impl ccr_relay::Lifecycle for Mode {
    fn mode_on(&self) -> bool {
        !self.off.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn retire(&self) -> anyhow::Result<()> {
        self.retired
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_exit_when_off() {
    use std::sync::atomic::Ordering;
    let fake = fake_upstream().await;
    let mode = Arc::new(Mode::default());
    let options = Options {
        check_every: Duration::from_millis(20),
        idle_exit: Duration::from_millis(400),
        lifecycle: mode.clone(),
        ..Options::default()
    };
    let relay = relay_holding(
        fake.addr,
        Switch::new(token(2, "tok-b")),
        Arc::new(Recorder::default()),
        options,
    )
    .await;
    let port = relay.cfg.port;

    // On: idle as long as it likes.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!relay.task.is_finished());

    // A request starts the idle time again, so turning it off now leaves only after that.
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 200);
    body_of(resp).await;
    mode.off.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!relay.task.is_finished(), "left before the idle time");
    assert_eq!(mode.retired.load(Ordering::SeqCst), 0);

    let ended = tokio::time::timeout(Duration::from_secs(5), relay.task)
        .await
        .expect("the relay did not leave when idle");
    ended.unwrap().unwrap();
    assert_eq!(mode.retired.load(Ordering::SeqCst), 1);
    assert!(!answers(port).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_before_serving_still_counts() {
    let fake = fake_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("cc-rotate-ctl");
    std::fs::write(&program, "version 1").unwrap();
    // Taken when the process started; the upgrade lands while it waits for the relay lock.
    let at_start = ccr_relay::fingerprint(&program).unwrap();
    std::fs::write(&program, "version 2, longer").unwrap();
    let options = Options {
        check_every: Duration::from_millis(30),
        program: Some(program.clone()),
        program_at_start: Some(at_start),
        ..Options::default()
    };
    let relay = relay_holding(
        fake.addr,
        Switch::new(token(2, "tok-b")),
        Arc::new(Recorder::default()),
        options,
    )
    .await;
    let ended = tokio::time::timeout(Duration::from_secs(5), relay.task)
        .await
        .expect("kept running the old program");
    ended.unwrap().unwrap();
}

impl Pool {
    /// Turn relay mode off with `b`'s login in the profile, as `relay off` leaves it.
    /// Returns the profile's credentials file as written.
    fn relay_off(&self) -> Vec<u8> {
        ccr_core::relay::set_mode(&self.open(), None).unwrap();
        let doc = serde_json::json!({"claudeAiOauth": {
            "accessToken": "tok-b",
            "refreshToken": "ref-b",
            "expiresAt": ccr_core::time::now_ms() + 3_600_000,
            "scopes": ["user:inference"],
            "subscriptionType": "max",
        }});
        let bytes = serde_json::to_vec(&doc).unwrap();
        std::fs::write(self.paths.credentials_file(), &bytes).unwrap();
        bytes
    }

    fn profile_login(&self) -> Vec<u8> {
        std::fs::read(self.paths.credentials_file()).unwrap()
    }
}

/// With relay mode off the relay only forwards (spec 4): a session started while it was on still
/// sends the home account's login, which a refusal must not file under the active account.
#[tokio::test(flavor = "multi_thread")]
async fn relay_off_limit_refusal_passes_unchanged() {
    let fake = fake_upstream().await;
    fake.state.limit(&["home"]);
    let pool = Pool::new();
    let profile = pool.relay_off();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let renewals = FakeRenewals::new();
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = relay_with(fake.addr, logins, events).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers()["x-token"], "home");
    assert_eq!(&body_of(resp).await[..], LIMIT_BODY.as_bytes());

    assert_eq!(tokens_seen(&fake), vec!["Bearer home"]);
    assert!(swaps.calls.lock().unwrap().is_empty());
    let store = pool.open();
    assert!(
        store
            .events_of_kind_since(kind::SWAP, 0)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .events_of_kind_since(kind::RELAY_RESEND, 0)
            .unwrap()
            .is_empty()
    );
    for id in [pool.a, pool.b, pool.c] {
        assert!(store.account_samples_since(id, 0).unwrap().is_empty());
    }
    assert_eq!(store.active_account().unwrap().unwrap().id, pool.b);
    assert_eq!(pool.profile_login(), profile);
    assert!(renewals.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_off_401_passes_unchanged() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["home"]);
    let pool = Pool::new();
    let profile = pool.relay_off();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let renewals = FakeRenewals::new();
    let logins = Arc::new(StoreLogins::new(pool.open(), renewals.clone()));
    let relay = relay_holding(fake.addr, logins, events, holding(2_000)).await;
    let started = Instant::now();
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["x-token"], "home");
    assert_eq!(&body_of(resp).await[..], UNAUTHORIZED_BODY.as_bytes());
    // Not held for a renewal.
    assert!(started.elapsed() < Duration::from_millis(1_000));

    assert_eq!(tokens_seen(&fake), vec!["Bearer home"]);
    assert!(renewals.calls().is_empty());
    assert!(swaps.calls.lock().unwrap().is_empty());
    let store = pool.open();
    for id in [pool.a, pool.b, pool.c] {
        assert!(!ccr_core::usage_check::state(&store, id).unwrap().held_back);
    }
    assert_eq!(store.active_account().unwrap().unwrap().id, pool.b);
    assert_eq!(pool.profile_login(), profile);
}

/// The store's logins, but the first request goes out with `first`: it was chosen just before
/// relay mode was turned off.
struct ChosenBefore {
    first: Mutex<Option<Choice>>,
    inner: StoreLogins,
}

impl Logins for ChosenBefore {
    fn for_model(&self) -> anyhow::Result<Choice> {
        match self.first.lock().unwrap().take() {
            Some(c) => Ok(c),
            None => self.inner.for_model(),
        }
    }
    fn renew(&self, account: i64) {
        self.inner.renew(account)
    }
    fn refresh(&self, account: i64) -> anyhow::Result<Choice> {
        self.inner.refresh(account)
    }
}

/// A request that left with a pool login just before `relay off` and is refused as not signed in
/// renews nothing, holds nothing back and swaps nothing.
#[tokio::test(flavor = "multi_thread")]
async fn relay_off_401_of_a_pool_login_renews_and_holds_nothing() {
    let fake = fake_upstream().await;
    fake.state.refuse_login(&["tok-c"]);
    let pool = Pool::new();
    let profile = pool.relay_off();
    let swaps = pool.counting_swaps();
    let events = pool.events(swaps.clone());
    let renewals = FakeRenewals::new();
    let logins = Arc::new(ChosenBefore {
        first: Mutex::new(Some(token(pool.c, "tok-c"))),
        inner: StoreLogins::new(pool.open(), renewals.clone()),
    });
    let relay = relay_holding(fake.addr, logins, events, holding(300)).await;
    let resp = relay
        .send(model_request(&relay, "", Some("Bearer home")))
        .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["x-token"], "tok-c");
    body_of(resp).await;

    assert_eq!(tokens_seen(&fake), vec!["Bearer tok-c"]);
    assert!(renewals.calls().is_empty());
    assert!(swaps.calls.lock().unwrap().is_empty());
    let store = pool.open();
    assert!(
        !ccr_core::usage_check::state(&store, pool.c)
            .unwrap()
            .held_back
    );
    assert!(store.account_samples_since(pool.c, 0).unwrap().is_empty());
    assert_eq!(store.active_account().unwrap().unwrap().id, pool.b);
    assert_eq!(pool.profile_login(), profile);
}

/// The costs the relay reported, once `want` of them came (or two seconds passed).
async fn costs_after(relay: &Relay, want: usize) -> Vec<(i64, Option<String>, f64)> {
    for _ in 0..100 {
        let costs = relay.events.costs.lock().unwrap().clone();
        if costs.len() >= want {
            return costs;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    relay.events.costs.lock().unwrap().clone()
}

fn with_agent(mut req: Request<Full<Bytes>>, agent: &str) -> Request<Full<Bytes>> {
    req.headers_mut()
        .insert("user-agent", agent.parse().unwrap());
    req
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_session_response_is_priced_as_it_streams_back() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let mut req = with_agent(
        model_request(&relay, "?sse=usage", Some("Bearer home")),
        "claude-cli/2.1.325 (external, claude-desktop)",
    );
    req.headers_mut().insert(
        "accept-encoding",
        "gzip, deflate, br, zstd".parse().unwrap(),
    );
    let resp = relay.send(req).await;
    assert_eq!(resp.status(), 200);
    // Asked for uncompressed, so it can be read.
    assert_eq!(
        values(&fake.seen()[0].headers, "accept-encoding"),
        vec![&b"identity"[..]]
    );
    // The session gets the stream unchanged.
    assert_eq!(&body_of(resp).await[..], USAGE_STREAM.as_bytes());
    let costs = costs_after(&relay, 1).await;
    assert_eq!(costs.len(), 1, "{costs:?}");
    let (account, session, usd) = &costs[0];
    assert_eq!(*account, 2);
    assert_eq!(session.as_deref(), Some("sess-1"));
    assert!((usd - USAGE_STREAM_USD).abs() < 1e-9, "{usd}");
}

#[tokio::test(flavor = "multi_thread")]
async fn terminal_session_response_is_left_to_its_status_line() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let mut req = with_agent(
        model_request(&relay, "?sse=usage", Some("Bearer home")),
        "claude-cli/2.1.325 (external, cli)",
    );
    req.headers_mut()
        .insert("accept-encoding", "gzip, br".parse().unwrap());
    let resp = relay.send(req).await;
    assert_eq!(&body_of(resp).await[..], USAGE_STREAM.as_bytes());
    // Left as the session asked.
    assert_eq!(
        values(&fake.seen()[0].headers, "accept-encoding"),
        vec![&b"gzip, br"[..]]
    );
    // A response without usage reports nothing either.
    let plain = with_agent(
        model_request(&relay, "", Some("Bearer home")),
        "claude-cli/2.1.325 (external, sdk-cli)",
    );
    assert_eq!(
        &body_of(relay.send(plain).await).await[..],
        b"{\"ok\":true}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(relay.events.costs.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn compressed_response_is_not_read() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(2, "tok-b"))).await;
    let req = with_agent(
        model_request(&relay, "?sse=compressed", Some("Bearer home")),
        "claude-cli/2.1.325 (external, claude-desktop)",
    );
    let resp = relay.send(req).await;
    assert_eq!(resp.headers()["content-encoding"], "br");
    assert_eq!(&body_of(resp).await[..], USAGE_STREAM.as_bytes());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(relay.events.costs.lock().unwrap().is_empty());
}

// The relay as a session's HTTPS proxy (`ccr_core::desktop_proxy`).

const DESKTOP_UA: &str = "claude-cli/2.1.335 (external, claude-desktop)";

/// A relay that answers `CONNECT`, with a new certificate in a folder of its own.
async fn proxy_relay(
    addr: SocketAddr,
    logins: Arc<dyn Logins>,
) -> (Relay, ccr_core::desktop_proxy::Files, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let files = ccr_core::desktop_proxy::files(dir.path());
    let generated = ccr_core::desktop_proxy::generate().unwrap();
    ccr_core::desktop_proxy::write_files(&files, &generated).unwrap();
    let options = Options {
        proxy: Some(files.clone()),
        ..Options::default()
    };
    let relay = relay_holding(addr, logins, Arc::new(Recorder::default()), options).await;
    (relay, files, dir)
}

/// Send a `CONNECT` for `target` and read the answer's head.
async fn connect_through<E>(
    relay: &Relay<E>,
    target: &str,
    password: Option<&str>,
) -> (tokio::net::TcpStream, String) {
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", relay.cfg.port))
        .await
        .unwrap();
    let auth = match password {
        Some(secret) => {
            let cfg = RelayConfig {
                port: relay.cfg.port,
                secret: secret.into(),
            };
            format!(
                "Proxy-Authorization: {}\r\n",
                ccr_core::relay_proto::proxy_authorization("ccr", &cfg)
            )
        }
        None => String::new(),
    };
    tcp.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n").as_bytes())
        .await
        .unwrap();
    let head = read_head(&mut tcp).await;
    (tcp, head)
}

/// Read up to and including an empty line, a byte at a time so nothing after it is taken.
async fn read_head<T: tokio::io::AsyncRead + Unpin>(stream: &mut T) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// TLS to `name` over a tunnel the relay opened, trusting only the proxy's own authority.
async fn tls_over(
    tcp: tokio::net::TcpStream,
    files: &ccr_core::desktop_proxy::Files,
    name: &str,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    use rustls_pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_file_iter(&files.ca).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls_pki_types::ServerName::try_from(name.to_string()).unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
}

/// An HTTP/1.1 client on a connection to `api.anthropic.com` through the relay as a proxy.
async fn api_through<E>(
    relay: &Relay<E>,
    files: &ccr_core::desktop_proxy::Files,
) -> hyper::client::conn::http1::SendRequest<Full<Bytes>> {
    let (tcp, head) = connect_through(relay, "api.anthropic.com:443", Some(S)).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let tls = tls_over(tcp, files, "api.anthropic.com").await.unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(connection);
    sender
}

fn api_request(method: &str, path: &str, user_agent: &str) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", "api.anthropic.com")
        .header("user-agent", user_agent)
        .header("authorization", "Bearer app-token")
        .header("x-claude-code-session-id", "sess-9")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}]}"#,
        )))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn proxied_desktop_model_request_gets_pool_token() {
    let fake = fake_upstream().await;
    let (relay, files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let mut api = api_through(&relay, &files).await;

    let resp = api
        .send_request(api_request("POST", "/v1/messages?beta=true", DESKTOP_UA))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["x-token"], "pool-token");
    assert_eq!(&body_of(resp).await[..], b"{\"ok\":true}");

    // Anything else of the same session keeps the app's own login, on the same connection.
    let resp = api
        .send_request(api_request("GET", "/api/oauth/profile", DESKTOP_UA))
        .await
        .unwrap();
    assert_eq!(resp.headers()["x-token"], "app-token");
    body_of(resp).await;

    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, "/v1/messages?beta=true");
    assert_eq!(seen[0].headers["authorization"], "Bearer pool-token");
    assert_eq!(seen[0].headers["x-claude-code-session-id"], "sess-9");
    assert_eq!(seen[1].path, "/api/oauth/profile");
    assert_eq!(seen[1].headers["authorization"], "Bearer app-token");
    // The reading is recorded for the pool account, as for any relayed session.
    assert_eq!(relay.events.statuses(), vec![(7, 200)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn proxied_request_of_another_claude_code_keeps_its_login() {
    let fake = fake_upstream().await;
    let (relay, files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let mut api = api_through(&relay, &files).await;
    for ua in ["claude-cli/2.1.335 (external, cli)", "curl/8.7.1"] {
        let resp = api
            .send_request(api_request("POST", "/v1/messages", ua))
            .await
            .unwrap();
        assert_eq!(resp.headers()["x-token"], "app-token", "{ua}");
        body_of(resp).await;
    }
    assert!(relay.events.statuses().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn proxied_model_request_is_only_forwarded_with_the_app_account_off() {
    struct Off;
    impl ccr_relay::Lifecycle for Off {
        fn mode_on(&self) -> bool {
            false
        }
    }
    let fake = fake_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let files = ccr_core::desktop_proxy::files(dir.path());
    ccr_core::desktop_proxy::write_files(&files, &ccr_core::desktop_proxy::generate().unwrap())
        .unwrap();
    let options = Options {
        proxy: Some(files.clone()),
        lifecycle: Arc::new(Off),
        ..Options::default()
    };
    let relay = relay_holding(
        fake.addr,
        Switch::new(token(7, "pool-token")),
        Arc::new(Recorder::default()),
        options,
    )
    .await;
    let mut api = api_through(&relay, &files).await;
    let resp = api
        .send_request(api_request("POST", "/v1/messages", DESKTOP_UA))
        .await
        .unwrap();
    assert_eq!(resp.headers()["x-token"], "app-token");
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_needs_the_secret_as_its_password() {
    let fake = fake_upstream().await;
    let (relay, _files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let wrong = "f".repeat(64);
    for password in [None, Some(wrong.as_str())] {
        for target in ["api.anthropic.com:443", &fake.addr.to_string()] {
            let (_tcp, head) = connect_through(&relay, target, password).await;
            assert!(head.starts_with("HTTP/1.1 407 "), "{head}");
            assert!(head.contains("Proxy-Authenticate: Basic"), "{head}");
        }
    }
    assert!(fake.seen().is_empty());
}

/// git asks without the password first, and sends its CONNECT again on the same connection.
#[tokio::test(flavor = "multi_thread")]
async fn connect_can_be_sent_again_with_the_password_on_the_same_connection() {
    let fake = fake_upstream().await;
    let (relay, _files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let target = fake.addr.to_string();
    let (mut tcp, head) = connect_through(&relay, &target, None).await;
    assert!(head.starts_with("HTTP/1.1 407 "), "{head}");
    let auth = ccr_core::relay_proto::proxy_authorization("ccr", &relay.cfg);
    tcp.write_all(
        format!(
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {auth}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let head = read_head(&mut tcp).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(connection);
    let resp = sender
        .send_request(api_request("GET", "/v1/models", DESKTOP_UA))
        .await
        .unwrap();
    assert_eq!(resp.headers()["x-token"], "app-token");
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_to_another_host_is_a_tunnel() {
    let fake = fake_upstream().await;
    let (relay, _files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let (tcp, head) = connect_through(&relay, &fake.addr.to_string(), Some(S)).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(connection);
    // Even a model request of a desktop session: a tunnel is never read.
    let resp = sender
        .send_request(api_request("POST", "/v1/messages", DESKTOP_UA))
        .await
        .unwrap();
    assert_eq!(resp.headers()["x-token"], "app-token");
    assert!(relay.events.statuses().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_to_a_host_that_is_not_there_is_a_bad_gateway() {
    let fake = fake_upstream().await;
    let (relay, _files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let gone = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (_tcp, head) = connect_through(&relay, &gone.to_string(), Some(S)).await;
    assert!(head.starts_with("HTTP/1.1 502 "), "{head}");
    let (_tcp, head) = connect_through(&relay, "not-a-target", Some(S)).await;
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxys_authority_vouches_for_no_other_host() {
    let fake = fake_upstream().await;
    let (relay, files, _dir) = proxy_relay(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let (tcp, _) = connect_through(&relay, "api.anthropic.com:443", Some(S)).await;
    assert!(tls_over(tcp, &files, "claude.ai").await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_is_not_answered_without_a_certificate() {
    let fake = fake_upstream().await;
    let relay = relay_to(fake.addr, Switch::new(token(7, "pool-token"))).await;
    let (_tcp, head) = connect_through(&relay, "api.anthropic.com:443", Some(S)).await;
    assert!(!head.starts_with("HTTP/1.1 200 "), "{head}");
    let (_tcp, head) = connect_through(&relay, &fake.addr.to_string(), Some(S)).await;
    assert!(!head.starts_with("HTTP/1.1 200 "), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn proxied_protocol_switch_is_passed_both_ways() {
    // An upstream that agrees to switch protocols, then echoes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (heads_tx, mut heads) = mpsc::channel::<String>(1);
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        heads_tx.send(head).await.unwrap();
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n",
            )
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
    });
    let (relay, files, _dir) = proxy_relay(addr, Switch::new(token(7, "pool-token"))).await;
    let (tcp, _) = connect_through(&relay, "api.anthropic.com:443", Some(S)).await;
    let mut tls = tls_over(tcp, &files, "api.anthropic.com").await.unwrap();
    tls.write_all(
        b"GET /v1/ws HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: Upgrade\r\nUpgrade: echo\r\nAuthorization: Bearer app-token\r\n\r\n",
    )
    .await
    .unwrap();
    let head = read_head(&mut tls).await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("upgrade: echo"),
        "{head}"
    );
    let sent = heads.recv().await.unwrap().to_ascii_lowercase();
    assert!(sent.starts_with("get /v1/ws http/1.1"), "{sent}");
    assert!(sent.contains("upgrade: echo"), "{sent}");
    assert!(sent.contains("authorization: bearer app-token"), "{sent}");
    tls.write_all(b"ping").await.unwrap();
    let mut back = [0u8; 4];
    tls.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"ping");
}
