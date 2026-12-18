//! Check Vertex route and credential refresh behavior with local fixtures so provider-specific
//! requests can be verified without a Google account or live endpoint.

#![cfg(unix)]
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn cmd(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(cwd)
        .env("FRABHAND_HOME", cwd.join("home"))
        .env("CLOUDSDK_CONFIG", cwd.join("gcloud-config"))
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .env("NO_PROXY", "127.0.0.1");
    cmd
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn presets_preserve_unrelated_settings_and_reject_other_origins() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("home")).unwrap();
    fs::write(root.join("home/config.json"), r#"{"untouched":true}"#).unwrap();
    ok(cmd(root)
        .args([
            "login",
            "vertex-claude",
            "--project",
            "my-project",
            "--location",
            "us-east5",
        ])
        .output()
        .unwrap());
    let result: Value =
        serde_json::from_slice(&fs::read(root.join("home/config.json")).unwrap()).unwrap();
    assert_eq!(result["untouched"], true);
    assert_eq!(result["provider"], "anthropic");
    assert_eq!(result["auth"], "google");
    assert_eq!(
        result["api_base"],
        "https://us-east5-aiplatform.googleapis.com/v1/projects/my-project/locations/us-east5"
    );
    let out = cmd(root)
        .args([
            "--api-base",
            "https://aiplatform.googleapis.com.example.test/v1/projects/p/locations/global",
            "doctor",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Vertex AI HTTPS endpoints"));
    assert!(!root.join("home/auth.json").exists());
}

#[tokio::test]
async fn routes_match_gemini_and_claude_and_401_fetches_adc_again() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_owned();
    let adc = root.join("external.json");
    fs::write(&adc, r#"{"type":"external_account"}"#).unwrap();
    let python = root.join("google-python");
    fs::write(
        &python,
        r#"#!/bin/sh
set -eu
[ "$1" = '-I' ] && [ "$2" = '-c' ] && [ "$4" = "$GOOGLE_APPLICATION_CREDENTIALS" ]
case "$3" in *load_credentials_from_file*) ;; *) exit 1 ;; esac
count=0
if [ -f "$TEST_VERTEX_COUNTER" ]; then read -r count < "$TEST_VERTEX_COUNTER"; fi
count=$((count+1))
printf '%s\n' "$count" > "$TEST_VERTEX_COUNTER"
printf 'offline-placeholder-%s' "$count"
"#,
    )
    .unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let serve = |State(calls): State<Arc<AtomicUsize>>,
                 path: Uri,
                 headers: HeaderMap,
                 Json(data): Json<Value>| async move {
        let call = calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            headers["authorization"],
            format!("Bearer offline-placeholder-{}", call + 1)
        );
        assert!(!headers.contains_key("x-api-key"));
        if call <= 1 {
            assert!(path.path().ends_with("/endpoints/openapi/chat/completions"));
            assert_eq!(data["model"], "google/gemini-4-neon");
            if call == 0 {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error":{"code":"expired"}})),
                )
                    .into_response();
            }
            let message = json!({"role":"assistant","content":"gemini ok"});
            return Json(json!({"choices":[{"message":message,"finish_reason":"stop"}]}))
                .into_response();
        }
        assert!(
            path.path()
                .ends_with("/publishers/anthropic/models/claude-opus-5-5@20251201:rawPredict")
        );
        assert!(data.get("model").is_none());
        assert_eq!(data["anthropic_version"], "vertex-2023-10-16");
        Json(json!({"content":[{"type":"text","text":"claude ok"}],"stop_reason":"end_turn"}))
            .into_response()
    };
    let app = Router::new()
        .fallback(post(serve))
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!(
        "http://{}/v1/projects/my-project/locations/global",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    tokio::task::spawn_blocking(move || {
        let run = |provider: &str, endpoint: &str, model: &str| {
            cmd(&root)
                .env("GOOGLE_APPLICATION_CREDENTIALS", &adc)
                .env("FREEHAND_GOOGLE_PYTHON", &python)
                .env("TEST_VERTEX_COUNTER", root.join("counter"))
                .args([
                    "--provider",
                    provider,
                    "--api-base",
                    endpoint,
                    "--auth",
                    "google",
                    "--model",
                    model,
                    "--no-stream",
                    "-p",
                    "reply",
                ])
                .output()
                .unwrap()
        };
        assert_eq!(
            ok(run(
                "openai-chat",
                &format!("{address}/endpoints/openapi"),
                "google/gemini-4-neon"
            )),
            "gemini ok\n"
        );
        assert_eq!(
            ok(run("anthropic", &address, "claude-opus-5-5@20251201")),
            "claude ok\n"
        );
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    server.abort();
}
