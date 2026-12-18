//! Exercise ACP over stdio rather than calling internal handlers so editor-visible replay,
//! cancellation, and turn-scoped MCP access are checked across the real protocol boundary.

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Notify,
    time::timeout,
};

struct Editor {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Editor {
    fn start(cwd: &Path, api: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_frabhand"))
            .current_dir(cwd)
            .env("FRABHAND_HOME", cwd.join("home"))
            .env("NO_PROXY", "127.0.0.1")
            .args(["--api-base", api, "--auth", "none", "--no-stream", "acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    async fn send(&mut self, value: Value) {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn req(&mut self, id: u64, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}))
            .await;
    }

    async fn next(&mut self) -> Value {
        let mut text = String::new();
        let count = timeout(Duration::from_secs(5), self.output.read_line(&mut text))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0);
        serde_json::from_str(&text).unwrap()
    }

    async fn close(self) {
        let Self {
            mut child,
            input,
            output: _,
        } = self;
        drop(input);
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
    }
}

#[tokio::test]
async fn acp_create_prompt_cancel_and_replay() {
    let requested = Arc::new(Notify::new());
    let called = requested.clone();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(payload): Json<Value>| {
            let called = called.clone();
            async move {
                let user = payload["input"].as_array().unwrap().last().unwrap();
                let text =
                    frabhand::instructions::user_text(user["content"][0]["text"].as_str().unwrap());
                if text == "wait" {
                    called.notify_one();
                    std::future::pending::<()>().await;
                }
                assert_eq!(text, "question\n\nfile: example.txt");
                assert_eq!(
                    user["content"][1]["image_url"],
                    concat!("data:image/png;base64,", include_str!("fixtures/pixel.b64"))
                );
                Json(
                    json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"answer"}]}]}),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/v1", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut editor = Editor::start(&cwd, &api);
    editor.req(0, "session/new", json!({"cwd":cwd})).await;
    assert_eq!(editor.next().await["error"]["code"], -32600);
    editor
        .req(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(editor.next().await["result"]["protocolVersion"], 1);
    editor
        .req(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let created = editor.next().await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    editor
        .req(
            3,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"image","mimeType":"image/jpeg",
        "data":include_str!("fixtures/pixel.b64")}]}),
        )
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32602);
    editor
        .req(
            4,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"question"},
        {"type":"resource_link","name":"file","uri":"example.txt"},
        {"type":"image","mimeType":"image/png","data":include_str!("fixtures/pixel.b64")}]}),
        )
        .await;
    let response = editor.next().await;
    assert_eq!(response["method"], "session/update");
    assert_eq!(response["params"]["update"]["content"]["text"], "answer");
    assert_eq!(editor.next().await["result"]["stopReason"], "end_turn");
    editor
        .req(
            5,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"wait"}]}),
        )
        .await;
    timeout(Duration::from_secs(5), requested.notified())
        .await
        .unwrap();
    editor
        .req(
            6,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"busy"}]}),
        )
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32000);
    editor
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    let response = editor.next().await;
    assert_eq!(response["id"], 5);
    assert_eq!(response["result"]["stopReason"], "cancelled");
    editor.close().await;
    let home = cwd.join("home");
    {
        let info = frabhand::session::find(&home, &cwd, Some(sid)).unwrap();
        let mut saved = frabhand::session::Session::open(&home, info).unwrap();
        frabhand::context::trim(&mut saved, 1).unwrap();
        assert!(
            saved.rewind_points().unwrap()[0]["archived"]
                .as_bool()
                .unwrap()
        );
    }
    let mut editor = Editor::start(&cwd, &api);
    editor
        .req(7, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(editor.next().await["id"], 7);
    editor
        .req(8, "session/load", json!({"sessionId":sid,"cwd":cwd}))
        .await;
    for kind in [
        "user_message_chunk",
        "user_message_chunk",
        "agent_message_chunk",
        "user_message_chunk",
    ] {
        assert_eq!(
            editor.next().await["params"]["update"]["sessionUpdate"],
            kind
        );
    }
    assert_eq!(editor.next().await["result"], json!({}));
    editor.close().await;
    mock.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn editor_mcp_configuration_is_turn_scoped_and_not_saved() {
    use axum::{http::HeaderMap, response::IntoResponse};
    let exe = env!("CARGO_BIN_EXE_frabhand").replace('\'', "'\\''");
    let app = Router::new().route("/v1/responses", post(move |Json(data): Json<Value>| {
        let command = format!("'{exe}' mcp call editor-work hello");
        async move {
            let input = data["input"].as_array().unwrap().iter().rev()
                .find(|item| item["role"] != "developer").unwrap();
            if input["type"] == "function_call_output" {
                assert!(input["output"].as_str().unwrap().contains("scoped result"));
                return Json(json!({"status":"completed","output":[{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"done"}]}]}));
            }
            assert!(data["input"][0]["content"][0]["text"].as_str().unwrap().contains("editor-work"));
            Json(json!({"status":"completed","output":[{"type":"function_call","call_id":"f1","name":"bash",
                "arguments":json!({"command":command}).to_string()}]}))
        }
    })).route("/mcp", post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
        assert_eq!(headers["x-demo-header"], "${HOME}");
        let result = match msg["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18"}),
            "notifications/initialized" => return axum::http::StatusCode::ACCEPTED.into_response(),
            "tools/call" => {
                assert_eq!(msg["params"]["name"], "hello");
                json!({"content":[{"type":"text","text":"scoped result"}]})
            }
            _ => panic!("unexpected MCP request"),
        };
        Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut editor = Editor::start(&cwd, &format!("{url}/v1"));
    editor
        .req(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(
        editor.next().await["result"]["agentCapabilities"]["mcpCapabilities"]["http"],
        true
    );
    let spec = json!({"type":"http", "name":"editor-work", "url":format!("{url}/mcp"),
        "headers":[{"name":"x-demo-header","value":"${HOME}"}]});
    editor
        .req(
            2,
            "session/new",
            json!({"cwd":cwd,"mcpServers":[spec,spec]}),
        )
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32602);
    editor
        .req(3, "session/new", json!({"cwd":cwd,"mcpServers":[spec]}))
        .await;
    let created = editor.next().await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    editor
        .req(
            4,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}),
        )
        .await;
    assert_eq!(
        editor.next().await["params"]["update"]["sessionUpdate"],
        "tool_call"
    );
    loop {
        let next = editor.next().await;
        let update = &next["params"]["update"];
        assert_eq!(update["sessionUpdate"], "tool_call_update");
        if update["status"] == "completed" {
            break;
        }
        assert_eq!(update["status"], "in_progress");
    }
    assert_eq!(
        editor.next().await["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(editor.next().await["result"]["stopReason"], "end_turn");
    editor.close().await;
    let mut replay = Editor::start(&cwd, &format!("{url}/v1"));
    replay
        .req(5, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(replay.next().await["id"], 5);
    replay
        .req(
            6,
            "session/load",
            json!({"sessionId":sid,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    for kind in [
        "user_message_chunk",
        "tool_call",
        "tool_call_update",
        "agent_message_chunk",
    ] {
        assert_eq!(
            replay.next().await["params"]["update"]["sessionUpdate"],
            kind
        );
    }
    assert_eq!(replay.next().await["id"], 6);
    replay.close().await;
    let home = cwd.join("home");
    assert!(!home.join("config.json").exists());
    for name in ["config.json", "session.json", "trace.jsonl"] {
        let saved = std::fs::read_to_string(home.join("sessions").join(sid).join(name)).unwrap();
        assert!(!saved.contains("x-demo-header"));
        assert!(!saved.contains(&format!("{url}/mcp")));
    }
    mock.abort();
}

#[tokio::test]
async fn replay_shows_the_conversation_not_model_edits_or_status_notes() {
    use frabhand::{agent::Agent, config::Config, session::Session};
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let home = cwd.join("home");
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(&home, cwd.clone(), cfg).unwrap();
    session.items = vec![
        json!({"role":"user","content":"question"}),
        json!({"role":"assistant","content":"answer"}),
        json!({"role":"user","content":[{"type":"text","text":"[harness] status"}]}),
        json!({"role":"developer","content":Agent::shell_note("echo test","test")}),
    ];
    session.save().unwrap();
    session
        .edit_transcript(async |path| {
            std::fs::write(path, r#"[{"role":"user","content":"model-only"}]"#)?;
            Ok(())
        })
        .await
        .unwrap();
    let sid = session.info.id.clone();
    drop(session);
    let mut editor = Editor::start(&cwd, "http://127.0.0.1:1/v1");
    editor
        .req(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(editor.next().await["id"], 1);
    editor
        .req(2, "session/load", json!({"sessionId":sid,"cwd":cwd}))
        .await;
    for text in ["question", "answer", "echo test\n\ntest"] {
        assert_eq!(
            editor.next().await["params"]["update"]["content"]["text"],
            text
        );
    }
    assert_eq!(editor.next().await["result"], json!({}));
    editor.close().await;
}
