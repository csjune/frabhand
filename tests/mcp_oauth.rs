//! Exercise the actual CLI, loopback callback, PKCE and refresh lock without real accounts.
use axum::{
    Form, Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use uuid::Uuid;

#[derive(Default)]
struct Peer {
    base: String,
    challenge: Mutex<String>,
    active: Mutex<String>,
    refresh: String,
    renewals: AtomicUsize,
    calls: AtomicUsize,
    deny: AtomicBool,
    fail_refresh: AtomicBool,
    short: AtomicBool,
}

async fn rpc(
    State(peer): State<Arc<Peer>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let supplied = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let active = peer.active.lock().unwrap();
    if peer.deny.load(SeqCst) || active.is_empty() || supplied != format!("Bearer {active}") {
        return (StatusCode::UNAUTHORIZED,[("www-authenticate",format!(
            "Basic realm=\"one,two\", Bearer resource_metadata=\"{}/resource\", scope=\"read write\"",peer.base))])
            .into_response();
    }
    let result = match message["method"].as_str().unwrap() {
        "initialize" => json!({"protocolVersion":"2025-06-18"}),
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        "tools/list" => {
            peer.calls.fetch_add(1, SeqCst);
            json!({"tools":[{"name":"example"}]})
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})).into_response()
}

async fn grant(
    State(peer): State<Arc<Peer>>,
    Form(fields): Form<HashMap<String, String>>,
) -> Response {
    assert_eq!(fields["resource"], format!("{}/mcp", peer.base));
    assert_eq!(fields["client_id"], "public-client");
    let first = fields["grant_type"] == "authorization_code";
    if first {
        assert!(fields["code"] == "approved");
        let hash = B64.encode(Sha256::digest(fields["code_verifier"].as_bytes()));
        assert!(hash == *peer.challenge.lock().unwrap());
    } else {
        assert_eq!(fields["grant_type"], "refresh_token");
        assert!(fields["refresh_token"] == peer.refresh);
        peer.renewals.fetch_add(1, SeqCst);
        if peer.fail_refresh.load(SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    let mut active = peer.active.lock().unwrap();
    *active = Uuid::new_v4().to_string();
    let ttl = if peer.short.load(SeqCst) { 45 } else { 3600 };
    let mut reply = json!({"access_token":*active,"expires_in":ttl,"token_type":"Bearer"});
    if first {
        reply["refresh_token"] = json!(peer.refresh);
    }
    Json(reply).into_response()
}

async fn server() -> (Arc<Peer>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let peer = Arc::new(Peer {
        base,
        refresh: Uuid::new_v4().to_string(),
        ..Default::default()
    });
    let resource = get(|State(p): State<Arc<Peer>>| async move {
        Json(
            json!({"resource":format!("{}/mcp",p.base),"authorization_servers":[format!("{}/issuer",p.base)]}),
        )
    });
    let metadata = get(|State(p): State<Arc<Peer>>| async move {
        Json(
            json!({"issuer":format!("{}/issuer",p.base),"authorization_endpoint":format!("{}/auth",p.base),
            "token_endpoint":format!("{}/token",p.base),"registration_endpoint":format!("{}/register",p.base),
            "code_challenge_methods_supported":["S256"]}),
        )
    });
    let register = post(|Json(req): Json<Value>| async move {
        assert_eq!(req["scope"], "read write");
        assert_eq!(req["token_endpoint_auth_method"], "none");
        Json(json!({"client_id":"public-client"}))
    });
    let router = Router::new()
        .route("/mcp", post(rpc))
        .route("/resource", resource)
        .route("/.well-known/oauth-authorization-server/issuer", metadata)
        .route("/register", register)
        .route("/token", post(grant))
        .with_state(peer.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (peer, task)
}

fn cli(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(home)
        .env("FRABHAND_HOME", home)
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("FREEHAND_RS_ACP_MCP")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .arg("mcp");
    cmd
}

async fn run(home: &Path, args: &[&str], ok: bool) -> String {
    let result = cli(home).args(args).output().await.unwrap();
    assert_eq!(
        result.status.success(),
        ok,
        "unexpected MCP command outcome: {}",
        args[0]
    );
    String::from_utf8([result.stdout, result.stderr].concat()).unwrap()
}

async fn login(home: &Path, peer: &Peer) {
    let endpoint = format!("{}/mcp", peer.base);
    run(home, &["add", "demo", "--url", &endpoint], true).await;
    let mut child = cli(home)
        .args(["login", "demo", "--no-browser", "--timeout", "10"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let link = loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("missing browser URL");
        if line.starts_with("http://127.0.0.1:") {
            break reqwest::Url::parse(&line).unwrap();
        }
    };
    assert_eq!(link.path(), "/auth");
    let params: HashMap<_, _> = link.query_pairs().into_owned().collect();
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["resource"], endpoint);
    assert_eq!(params["scope"], "read write");
    *peer.challenge.lock().unwrap() = params["code_challenge"].clone();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for state in ["wrong", &params["state"]] {
        let response = client
            .get(&params["redirect_uri"])
            .query(&[("state", state), ("code", "approved")])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().is_success(), state != "wrong");
    }
    assert!(child.wait().await.unwrap().success());
    assert!(run(home, &["list"], true).await.contains("(signed in)"));
}

#[tokio::test]
async fn login_renew_once_across_processes_and_forget() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let (peer, task) = server().await;
        login(home, &peer).await;
        let tools = &["tools", "demo", "--json"];
        assert!(run(home, tools, true).await.contains("example"));
        peer.active.lock().unwrap().clear();
        let (a, b) = tokio::join!(run(home, tools, true), run(home, tools, true));
        assert!(a.contains("example") && b.contains("example"));
        assert_eq!(peer.renewals.load(SeqCst), 1);
        assert_eq!(peer.calls.load(SeqCst), 3);
        peer.deny.store(true, SeqCst);
        assert!(run(home, tools, false).await.contains("401"));
        assert_eq!(peer.renewals.load(SeqCst), 2);
        run(home, &["logout", "demo"], true).await;
        assert!(!run(home, &["list"], true).await.contains("(signed in)"));
        assert!(
            run(home, tools, false)
                .await
                .contains("frabhand mcp login demo")
        );
        task.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_proactive_refresh_keeps_a_valid_login_and_manual_headers_win() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let (peer, task) = server().await;
    peer.short.store(true, SeqCst);
    peer.fail_refresh.store(true, SeqCst);
    login(home, &peer).await;
    assert!(
        run(home, &["tools", "demo"], true)
            .await
            .contains("example")
    );
    let renewals = peer.renewals.load(SeqCst);
    assert!(renewals > 0);
    let endpoint = format!("{}/mcp", peer.base);
    run(
        home,
        &[
            "add",
            "demo",
            "--url",
            &endpoint,
            "--header",
            "aUtHoRiZaTiOn=manual",
        ],
        true,
    )
    .await;
    assert!(run(home, &["tools", "demo"], false).await.contains("401"));
    assert!(
        run(home, &["login", "demo", "--no-browser"], false)
            .await
            .contains("Authorization")
    );
    assert_eq!(peer.renewals.load(SeqCst), renewals);
    run(home, &["remove", "demo"], true).await;
    assert!(
        run(home, &["logout", "demo"], true)
            .await
            .contains("Not signed in")
    );
    task.abort();
}
