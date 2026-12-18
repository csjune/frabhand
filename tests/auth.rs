//! Exercise OAuth against a local callback and token server. A fake exchange makes state and
//! PKCE validation observable without real account credentials.

use axum::{Form, Json, Router, extract::State, routing::post};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::{Client, StatusCode, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};

#[derive(Clone)]
struct Exchange {
    origin: String,
    nonce: String,
    challenge: String,
    redirect: String,
}

async fn exchange(
    State(expected): State<Exchange>,
    Form(form): Form<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let matches = |name, value: &str| form.get(name).is_some_and(|v| v == value);
    if !matches("client_id", "local-test-client")
        || !matches("grant_type", "authorization_code")
        || !matches("code", "local-test-code")
        || !matches("redirect_uri", &expected.redirect)
        || !matches("resource", frabhand::config::OPENAI_BASE)
        || !form.get("code_verifier").is_some_and(|v| {
            (43..=128).contains(&v.len())
                && B64.encode(Sha256::digest(v.as_bytes())) == expected.challenge
        })
    {
        return (StatusCode::BAD_REQUEST, Json(json!({})));
    }
    let claims = json!({
        "iss": expected.origin,
        "aud": "local-test-client",
        "nonce": expected.nonce,
        "exp": frabhand::session::now() + 3600.0,
        "sub": "local-test-account",
    });
    (
        StatusCode::OK,
        Json(json!({
            "id_token": format!("test.{}.test", B64.encode(claims.to_string())),
            "access_token": "local-access-marker",
            "refresh_token": "local-refresh-marker",
            "expires_in": 3600,
            "scope": "openid chatgpt.tokens.use.direct",
        })),
    )
}

fn cmd(home: &Path, origin: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(home)
        .env("FRABHAND_HOME", home)
        .env("FREEHAND_AUTH_BASE", origin)
        .env("NO_PROXY", "127.0.0.1")
        .kill_on_drop(true);
    cmd
}

async fn login(wrong_nonce: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let mut login = cmd(home.path(), &origin)
        .args(["login", "--port", "0", "--no-browser"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(login.stderr.take().unwrap()).lines();
    assert!(output.next_line().await.unwrap().is_some());
    let authorize = Url::parse(
        &output
            .next_line()
            .await
            .unwrap()
            .expect("missing sign-in URL"),
    )
    .unwrap();
    assert_eq!(authorize.origin().ascii_serialization(), origin);
    assert_eq!(authorize.path(), "/api/accounts/authorize");
    let query: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(
        query["scope"]
            .split_whitespace()
            .any(|scope| scope == "chatgpt.tokens.use.direct")
    );
    let redirect = Url::parse(&query["redirect_uri"]).unwrap();
    assert_eq!(redirect.scheme(), "http");
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_eq!(redirect.path(), "/auth/callback");
    let router = Router::new()
        .route("/api/accounts/oauth/token", post(exchange))
        .with_state(Exchange {
            origin: origin.clone(),
            nonce: if wrong_nonce {
                "wrong-nonce".into()
            } else {
                query["nonce"].clone()
            },
            challenge: query["code_challenge"].clone(),
            redirect: redirect.to_string(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().no_proxy().build().unwrap();
    for (state, status) in [
        ("wrong-state", StatusCode::BAD_REQUEST),
        (&query["state"], StatusCode::OK),
    ] {
        let response = http
            .get(redirect.clone())
            .query(&[
                ("state", state),
                ("code", "local-test-code"),
                ("client_id", "local-test-client"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    assert_eq!(login.wait().await.unwrap().success(), !wrong_nonce);
    server.abort();
    if wrong_nonce {
        assert!(!home.path().join("auth.json").exists());
    }
    let status = cmd(home.path(), &origin)
        .arg("status")
        .output()
        .await
        .unwrap();
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status,
        json!({"chatgpt": !wrong_nonce, "api_keys_saved": []})
    );
}

#[tokio::test]
async fn oauth_login_checks_state_pkce_and_nonce_before_saving() {
    timeout(Duration::from_secs(15), async {
        login(false).await;
        login(true).await;
    })
    .await
    .expect("local OAuth test timed out");
}
