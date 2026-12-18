//! Exercise MCP clients through fake stdio and HTTP peers so pagination, tool output, and
//! persistent process lifetime can be checked without external servers.

use serde_json::{Value, json};
#[cfg(unix)]
use std::{fs, io::Write, process::Stdio};
use std::{path::Path, process::Command};

fn cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(root)
        .env("FRABHAND_HOME", root)
        .env("NO_PROXY", "127.0.0.1")
        .arg("mcp");
    cmd
}

#[test]
#[cfg(unix)]
fn stdio_handshake_pagination_and_tool_results() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("config.json"), r#"{"unrecognized":{"value":42}}"#).unwrap();
    let script = r#"
        read -r request
        [[ $request == *'"method":"initialize"'* && $DEMO_LABEL == expanded ]] || exit 9
        printf '%s\n' 'MCP boot message' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        [[ $initialized == *'"method":"notifications/initialized"'* ]] || exit 10
        read -r request
        if [[ $request == *'"method":"tools/list"'* ]]; then
            printf '%s\n' '{"jsonrpc":"2.0","id":"p","method":"ping"}'
            read -r ping
            [[ $ping == *'"id":"p"'* && $ping == *'"result":{}'* ]] || exit 11
            echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"first"}],"nextCursor":"next"}}'
            read -r page
            [[ $page == *'"cursor":"next"'* ]] || exit 12
            echo '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"second","inputSchema":{"type":"object"}}]}}'
        elif [[ $request == *'"method":"tools/call"'* && $request == *'"value":3'* ]]; then
            echo '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"three"}]}}'
        else
            echo '{"jsonrpc":"2.0","id":2,"result":{"isError":true,"content":[{"type":"text","text":"bad"}]}}'
        fi
    "#;
    let out = cmd(root)
        .args([
            "add",
            "example",
            "--env",
            "DEMO_LABEL=${MCP_TEST_LABEL}",
            "--",
            "bash",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config: Value =
        serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["unrecognized"]["value"], 42);
    assert_eq!(
        config["mcp_servers"]["example"]["env"]["DEMO_LABEL"],
        "${MCP_TEST_LABEL}"
    );
    let output = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["tools", "example", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let items: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(items[0]["name"], "first");
    assert_eq!(items[1]["inputSchema"]["type"], "object");

    let mut child = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["call", "example", "second", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"value":3}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"three\n");
    let out = cmd(root)
        .env("MCP_TEST_LABEL", "expanded")
        .args(["call", "example", "second"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"bad\n");
    assert!(
        cmd(root)
            .args(["remove", "example"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(frabhand::mcp::servers(root).unwrap().is_empty());
}

#[tokio::test]
async fn http_negotiates_session_and_reads_multiline_events() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    let app = Router::new().route(
        "/mcp",
        post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
            assert_eq!(headers["x-test-label"], "demo");
            if msg["method"] == "initialize" {
                assert!(!headers.contains_key("mcp-session-id"));
                return (
                    [("mcp-session-id", "session-id")],
                    Json(json!({"jsonrpc":"2.0", "id":msg["id"],
                "result":{"protocolVersion":"2025-03-26"}})),
                )
                    .into_response();
            }
            assert_eq!(headers["mcp-session-id"], "session-id");
            assert_eq!(headers["mcp-protocol-version"], "2025-03-26");
            if msg["method"] == "notifications/initialized" {
                return StatusCode::ACCEPTED.into_response();
            }
            assert_eq!(msg["method"], "tools/list");
            (
                [("content-type", "text/event-stream")],
                format!(
                    ": heartbeat\r\n\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{},\r\n\
             data: \"result\":{{\"tools\":[{{\"name\":\"weather\"}}]}}}}\r\n\r\n",
                    msg["id"]
                ),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let out = cmd(temp.path())
        .args([
            "add",
            "local",
            "--url",
            &url,
            "--header",
            "x-test-label=demo",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The editor broker uses Unix sockets. On Windows, exercise a configured HTTP server via the real shell.
    #[cfg(windows)]
    {
        use frabhand::{agent::UserShell, config::Config, session::Session};
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let session = Session::create(temp.path(), temp.path().to_owned(), cfg).unwrap();
        let exe = env!("CARGO_BIN_EXE_frabhand").replace('\'', "''");
        let command = format!(
            "$env:FRABHAND_HOME = (Get-Location).Path; $env:NO_PROXY = '127.0.0.1'; \
             & '{exe}' mcp tools local --json --timeout 5"
        );
        let result = UserShell::new(&session)
            .run(&command, |_| {})
            .await
            .unwrap();
        assert!(
            result.contains("weather") && result.ends_with("[exit 0]"),
            "{result}"
        );
    }
    let out = tokio::task::spawn_blocking(move || {
        cmd(temp.path())
            .args(["tools", "local", "--json", "--timeout", "5"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0]["name"],
        "weather"
    );
    server.abort();
}

#[test]
#[cfg(unix)]
fn persistent_stdio_keeps_state_after_tool_errors_and_restarts_after_idle_exit() {
    let temp = tempfile::Builder::new().prefix("fh-mcp").tempdir().unwrap();
    let root = temp.path();
    let script = r#"
        read -r request
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        id=1
        while IFS= read -r request; do
            id=$((id + 1))
            if [[ $request == *'"tools/list"'* ]]; then
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"count_stateful"}]}}\n' "$id"
            elif [[ $request == *'"name":"missing"'* ]]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown tool"}}\n' "$id"
            else
                printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s %s"}]}}\n' \
                    "$id" "$$" "$id"
            fi
        done
    "#;
    let out = cmd(root)
        .args([
            "add",
            "stateful",
            "--persistent",
            "--",
            "bash",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let call = |tool| {
        cmd(root)
            .args(["call", "stateful", tool, "--timeout", "3"])
            .output()
            .unwrap()
    };
    let count = || {
        let response = call("count");
        assert!(
            response.status.success(),
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        let text = String::from_utf8(response.stdout).unwrap();
        let (pid, seq) = text.trim().split_once(' ').unwrap();
        (pid.parse::<u32>().unwrap(), seq.parse::<u32>().unwrap())
    };
    let (pid, seq) = count();
    assert_eq!(seq, 2);
    let failed = call("missing");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("-32602"));
    assert_eq!(count(), (pid, 4));
    let mut line = Command::new(env!("CARGO_BIN_EXE_frabhand"))
        .current_dir(root)
        .env("FRABHAND_HOME", root)
        .args(["--line", "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    line.stdin
        .take()
        .unwrap()
        .write_all(b"/mcp stateful\n/exit\n")
        .unwrap();
    let result = line.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&result.stdout).contains("count_stateful"));
    assert_eq!(count(), (pid, 6));

    let socket = fs::read_dir(root.join("mcp"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        !socket.exists(),
        "the idle daemon left its socket after the child exited"
    );
    let (new_pid, seq) = count();
    assert!(
        cmd(root)
            .args(["remove", "stateful"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_ne!(new_pid, pid);
    assert_eq!(seq, 2);
}

#[tokio::test]
async fn http_redirects_never_replay_configured_headers() {
    use axum::{
        Router,
        http::StatusCode,
        routing::{any, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let target = hits.clone();
    let app = Router::new()
        .route(
            "/mcp",
            post(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/other")]) }),
        )
        .route(
            "/other",
            any(move || async move {
                target.fetch_add(1, Ordering::SeqCst);
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || {
        let root = tempfile::tempdir().unwrap();
        assert!(
            cmd(root.path())
                .args(["add", "local", "--url", &url, "--header", "x-label=demo"])
                .output()
                .unwrap()
                .status
                .success()
        );
        cmd(root.path())
            .args(["tools", "local", "--timeout", "5"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    server.abort();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("307") && error.contains("redirects are not followed"),
        "{error}"
    );
    assert!(!error.contains("/other"));
}

#[cfg(windows)]
#[test]
fn stdio_resolves_cmd_shim_via_pathext() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let script = root.join("demo-mcp.ps1");
    std::fs::write(
        &script,
        "$r1 = [Console]::In.ReadLine()\r\n\
         if ($r1 -notlike '*\"method\":\"initialize\"*') { exit 9 }\r\n\
         [Console]::Out.WriteLine(\
         '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\"}}')\r\n\
         [Console]::Out.Flush()\r\n\
         $r2 = [Console]::In.ReadLine()\r\n\
         if ($r2 -notlike '*\"method\":\"notifications/initialized\"*') { exit 10 }\r\n\
         $r3 = [Console]::In.ReadLine()\r\n\
         if ($r3 -notlike '*\"method\":\"tools/list\"*') { exit 11 }\r\n\
         [Console]::Out.WriteLine(\
         '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"win_tool\"}]}}')\r\n\
         [Console]::Out.Flush()\r\n",
    )
    .unwrap();
    let shim = root.join("demo-mcp.cmd");
    std::fs::write(
        &shim,
        "@echo off\r\n\
         pwsh.exe -NoProfile -NonInteractive -File \"%~dp0demo-mcp.ps1\"\r\n",
    )
    .unwrap();
    let path_env = std::env::join_paths(
        std::iter::once(root.to_path_buf()).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();
    let add = cmd(root)
        .env("PATH", &path_env)
        .args(["add", "winshim", "--", "demo-mcp"])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let tools = cmd(root)
        .env("PATH", &path_env)
        .args(["tools", "winshim", "--json", "--timeout", "10"])
        .output()
        .unwrap();
    assert!(
        tools.status.success(),
        "{}",
        String::from_utf8_lossy(&tools.stderr)
    );
    let items: Value = serde_json::from_slice(&tools.stdout).unwrap();
    assert_eq!(items[0]["name"], "win_tool");
}

#[tokio::test]
async fn http_answers_server_ping_before_result_is_available() {
    use axum::{Json, Router, body::Body, http::StatusCode, response::IntoResponse, routing::post};
    use futures_util::{StreamExt, stream};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;
    let gate = Arc::new(Notify::new());
    let app = Router::new().route("/mcp",post(move |Json(msg):Json<Value>| {
        let gate=gate.clone();
        async move {
            match msg["method"].as_str() {
                Some("initialize") => Json(json!({"jsonrpc":"2.0","id":msg["id"],
                    "result":{"protocolVersion":"2025-06-18"}})).into_response(),
                Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
                Some("tools/list") => {
                    let ping=stream::once(async {Ok::<_,std::io::Error>(
                        "data: {\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":\"p\"}\n\n".to_owned())});
                    let result = stream::once(async move {
                        gate.notified().await;
                        let reply=json!({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"ok"}]}});
                        Ok(format!("data: {reply}\n\n"))
                    });
                    ([("content-type","text/event-stream")],Body::from_stream(ping.chain(result))).into_response()
                }
                None if msg["id"]=="p" && msg["result"]==json!({}) => {
                    gate.notify_one();
                    StatusCode::ACCEPTED.into_response()
                }
                _ => StatusCode::BAD_REQUEST.into_response()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let spec = frabhand::mcp::Spec {
        url: Some(format!("http://{}/mcp", listener.local_addr().unwrap())),
        ..Default::default()
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut conn = frabhand::mcp::Connection::open(http, spec, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(conn.tools().await.unwrap()[0]["name"], "ok");
    server.abort();
}

#[cfg(unix)]
#[test]
fn persistent_queue_never_dispatches_an_expired_call() {
    let temp = tempfile::Builder::new().prefix("mcp").tempdir().unwrap();
    let root = temp.path();
    let script = r#"
        read -r request
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
        read -r initialized
        id=1
        while IFS= read -r request; do
            id=$((id + 1))
            if [[ $request == *'"name":"hold"'* ]]; then
                touch busy
                for ((i=0; i<300; i++)); do [[ -f release ]] && break; sleep 0.03; done
            elif [[ $request == *'"name":"expired"'* ]]; then
                touch unexpected
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok"}]}}\n' "$id"
        done
    "#;
    assert!(
        cmd(root)
            .args(["add", "queue", "--persistent", "--", "bash", "-c", script])
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut first = cmd(root)
        .args(["call", "queue", "hold", "--timeout", "15"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..500 {
        if root.join("busy").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(root.join("busy").exists());
    let late = cmd(root)
        .args(["call", "queue", "expired", "--timeout", "0.15"])
        .output()
        .unwrap();
    fs::write(root.join("release"), "").unwrap();
    let first_status = first.wait().unwrap();
    let after = cmd(root).args(["call", "queue", "ready"]).output().unwrap();
    let removed = cmd(root).args(["remove", "queue"]).output().unwrap();
    assert!(first_status.success() && after.status.success() && removed.status.success());
    assert!(!late.status.success());
    assert!(!root.join("unexpected").exists());
}

#[test]
#[cfg(unix)]
fn persistent_server_uses_project_root_or_explicit_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let a = root.join("alpha");
    let b = root.join("beta");
    let child = a.join("sub");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(&b).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&a)
            .status()
            .unwrap()
            .success()
    );
    let script = r#"read -r request
    echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}'
    read -r initialized
    id=1
    while IFS= read -r request; do
        id=$((id+1))
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s %s"}]}}\n' \
            "$id" "${PWD##*/}" "$id"
    done"#;
    let call = |folder: &Path| {
        let out = cmd(root)
            .current_dir(folder)
            .args(["call", "local", "where", "--timeout", "3"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let mut spec = json!({"command":"bash","args":["-c",script],"persistent":true});
    let save = |spec: &Value| {
        frabhand::session::write_json(
            &root.join("config.json"),
            &json!({"mcp_servers":{"local":spec}}),
        )
        .unwrap()
    };
    let stop = |folder: &Path| {
        assert!(
            cmd(root)
                .current_dir(folder)
                .args(["remove", "local"])
                .status()
                .unwrap()
                .success()
        )
    };
    save(&spec);
    assert_eq!(call(&child), "alpha 2");
    assert_eq!(call(&a), "alpha 3");
    assert_eq!(call(&b), "beta 2");
    stop(&b);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while fs::read_dir(root.join("mcp"))
        .unwrap()
        .flatten()
        .any(|f| f.path().extension().is_some_and(|s| s == "sock"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "sibling project daemon still published"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    save(&spec);
    stop(&a);
    spec["cwd"] = json!(b);
    save(&spec);
    assert_eq!(call(&a), "beta 2");
    assert_eq!(call(&child), "beta 3");
    stop(&a);
}
