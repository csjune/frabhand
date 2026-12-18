//! Cross the executable boundary to test exit codes, emitted events, and durable session changes.
//! Provider replies are scripted on loopback so failures and retries can be checked deterministically.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Server {
    url: String,
    task: thread::JoinHandle<Vec<Value>>,
}

fn request(connection: &mut TcpStream) -> (String, Value) {
    read_request(connection, |_| {})
}

fn read_request(connection: &mut TcpStream, mut inspect: impl FnMut(&str)) -> (String, Value) {
    // Windows inherits the listener's nonblocking mode; the reader relies on the timeout below.
    connection.set_nonblocking(false).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut br = BufReader::new(connection);
    let mut method = String::new();
    br.read_line(&mut method).unwrap();
    let mut len = 0;
    loop {
        let mut line = String::new();
        br.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        inspect(&line);
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    br.read_exact(&mut body).unwrap();
    (
        method,
        serde_json::from_slice(&body).unwrap_or_else(|_| json!(String::from_utf8_lossy(&body))),
    )
}

fn reply(connection: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    write!(
        connection,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
        Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn server(expected_path: &str, replies: Vec<(&'static str, &'static str, String)>) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let expected_path = format!("POST {expected_path}");
    let task = thread::spawn(move || {
        let mut requests = vec![];
        let until = Instant::now() + Duration::from_secs(10);
        for (status, content_type, body) in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                    {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("mock server did not get expected request: {e}"),
                }
            };
            let (method, data) = request(&mut stream);
            assert!(
                method.starts_with(&expected_path),
                "actual request: {method}"
            );
            requests.push(data);
            reply(&mut stream, status, content_type, &body);
        }
        requests
    });
    Server { url, task }
}

fn cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(dir)
        .env("FRABHAND_HOME", dir.join("home"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("FREEHAND_AUTH_BASE")
        .env("NO_PROXY", "127.0.0.1");
    cmd
}

#[test]
fn syntax_notices_are_accessible_without_a_session() {
    let root = tempfile::tempdir().unwrap();
    let result = cmd(root.path()).arg("--syntax-licenses").output().unwrap();
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("two-face") && text.contains("Permission is hereby granted"));
    assert!(!root.path().join("home").exists());
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("data: {e}\r\n\r\n"))
        .collect()
}

#[test]
fn no_builtin_worktree_management() {
    let tmp = tempfile::tempdir().unwrap();
    let help = cmd(tmp.path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("worktree"));
    let removed = cmd(tmp.path())
        .args(["worktree", "new", "feature"])
        .output()
        .unwrap();
    assert_eq!(removed.status.code(), Some(2));
}

#[test]
fn cli_reports_the_frabhand_name() {
    let temp = tempfile::tempdir().unwrap();
    let version = cmd(temp.path()).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("frabhand ", env!("CARGO_PKG_VERSION"), " [CUSTOM]"),
    );
}

#[test]
fn line_mode_identifies_the_custom_build_without_polluting_stdout() {
    let temp = tempfile::tempdir().unwrap();
    let result = cmd(temp.path())
        .args(["--line", "--auth", "none"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("frabhand [CUSTOM]"));
    assert!(result.stdout.is_empty());
    let home = temp.path().join("home");
    assert!(frabhand::session::list(&home, None).unwrap().is_empty());
    assert_eq!(frabhand::session::trash_list(&home).unwrap().len(), 1);
}

fn responses(item: Value) -> String {
    sse(&[
        json!({"type":"response.output_item.done", "output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":7,"output_tokens":3}}}),
    ])
}

#[test]
fn cli_rejects_empty_tasks_and_unknown_session_ids_without_creating_sessions() {
    let temp = tempfile::tempdir().unwrap();
    for task in ["", "  ", "-"] {
        let output = cmd(temp.path())
            .args(["--auth", "none", "-p", task, "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("No task"));
    }
    let output = cmd(temp.path())
        .args(["--resume", "missing-session", "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("frabhand sessions --all"));
    assert!(!temp.path().join("home/sessions").exists());
}

#[test]
fn cli_print_reads_stdin_and_resumes_the_latest_session_without_prompting() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        ["first answer", "second answer", "third answer"]
            .map(|answer| ("200 OK", "text/event-stream", responses(message(answer))))
            .into(),
    );
    let mut child = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-c",
            "-p",
            " - ",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"first from stdin
",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let events = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    assert!(String::from_utf8_lossy(&output.stderr).contains("starting a new one"));
    let first = events(output);
    assert_eq!(first[0]["resumed"], false);
    assert_eq!(first.last().unwrap()["summary"], "first answer");
    for (selector, task, answer) in [
        ("--resume", "second task", "second answer"),
        ("--continue", "third task", "third answer"),
    ] {
        let mut invocation = cmd(temp.path());
        if selector == "--resume" {
            invocation.args([
                "--model",
                "temporary",
                "--provider",
                "anthropic",
                "--api-base",
                "http://127.0.0.1:1/v1",
                "--api-key-env",
                "OTHER",
                "--auth",
                "api-key",
            ]);
        }
        let output = invocation
            .args([selector, "-p", task, "--json"])
            .output()
            .unwrap();
        if selector == "--resume" {
            assert!(String::from_utf8_lossy(&output.stderr).contains(
                "Ignored for a resumed session: --provider, --api-base, --api-key-env, --auth."
            ));
        }
        let continued = events(output);
        assert_eq!(continued[0]["id"], first[0]["id"]);
        assert_eq!(continued[0]["resumed"], true);
        assert_eq!(continued.last().unwrap()["status"], "replied");
        assert_eq!(continued.last().unwrap()["summary"], answer);
    }
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1]["model"], "temporary");
    assert_eq!(requests[2]["model"], requests[0]["model"]);
    let users: Vec<_> = requests[2]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .map(|item| frabhand::instructions::user_text(item["content"][0]["text"].as_str().unwrap()))
        .collect();
    assert_eq!(users, ["first from stdin", "second task", "third task"]);
}

#[test]
fn cli_sessions_reports_empty_lists() {
    let temp = tempfile::tempdir().unwrap();
    for (args, expected) in [
        (&["sessions"][..], "No sessions here yet."),
        (&["sessions", "--all"][..], "No sessions yet."),
    ] {
        let output = cmd(temp.path()).args(args).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn cli_sessions_export_selects_html_by_extension() {
    use frabhand::{config::Config, session::Session};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut session = Session::create(&home, temp.path().canonicalize().unwrap(), cfg).unwrap();
    session.items.push(message("<example>"));
    session.save().unwrap();
    let id = session.info.id.clone();
    drop(session);

    for (name, html) in [
        ("notes.html", true),
        ("notes.HTM", true),
        ("notes.HTML", true),
        ("notes.md", false),
    ] {
        let out = cmd(temp.path())
            .args(["sessions", "export", &id, "-o", name])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("Exported to {name}")
        );
        let text = std::fs::read_to_string(temp.path().join(name)).unwrap();
        assert_eq!(text.starts_with("<!doctype html>"), html);
        assert!(text.contains(if html { "&lt;example&gt;" } else { "<example>" }));
    }
}

#[test]
fn session_login_and_logout_keep_secret_input_out_of_the_conversation() {
    let temp = tempfile::tempdir().unwrap();
    let run = |input: &str| {
        let mut child = cmd(temp.path())
            .arg("--line")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        [out.stdout, out.stderr].concat()
    };
    let sentinel = "offline-input-that-must-not-be-echoed";
    let output = String::from_utf8(run(&format!("/login openai\n{sentinel}\n/quit\n"))).unwrap();
    assert!(output.contains("API key saved"));
    assert!(!output.contains(sentinel));
    let status = || {
        let out = cmd(temp.path()).arg("status").output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(status()["api_keys_saved"], json!(["OPENAI_API_KEY"]));
    let output = String::from_utf8(run("/logout\n/quit\n")).unwrap();
    assert!(output.contains("Removed saved credentials"));
    assert_eq!(status()["api_keys_saved"], json!([]));
    let dir = temp.path().join("home/sessions");
    for row in std::fs::read_dir(dir).unwrap() {
        let transcript = std::fs::read(row.unwrap().path().join("transcript.json")).unwrap();
        assert!(!String::from_utf8_lossy(&transcript).contains(sentinel));
    }
}

#[test]
fn native_resume_switches_provider_and_preserves_tool_history() {
    let home = tempfile::tempdir().unwrap();
    let first = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(json!({"type":"function_call","call_id":"call_first",
            "name":"bash","arguments":r#"{"command":"echo result-42"}"#})),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("First reply")),
            ),
        ],
    );
    let output = cmd(home.path())
        .args([
            "--api-base",
            &first.url,
            "--auth",
            "none",
            "-p",
            "First question",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(first.task.join().unwrap().len(), 2);
    let sessions = home.path().join("home/sessions");
    let dir = std::fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let response =
        json!({"content":[{"type":"text","text":"Second reply"}],"stop_reason":"end_turn"})
            .to_string();
    let second = server(
        "/v1/messages",
        vec![
            ("200 OK", "application/json", response.clone()),
            ("200 OK", "application/json", response),
        ],
    );
    let output = cmd(home.path())
        .args([
            "--continue",
            "--switch-connection",
            "--provider",
            "anthropic",
            "--api-base",
            &second.url,
            "--auth",
            "none",
            "--no-stream",
            "-p",
            "Second question",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = cmd(home.path())
        .args(["--continue", "--no-stream", "-p", "Third question"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = second.task.join().unwrap();
    let history = &calls[0]["messages"];
    assert_eq!(history[1]["content"][0]["type"], "tool_use");
    assert_eq!(history[2]["content"][0]["tool_use_id"], "call_first");
    assert!(
        history[2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("result-42")
    );
    assert!(calls[1]["messages"].to_string().contains("Second reply"));
    assert_eq!(std::fs::read_dir(sessions).unwrap().count(), 1);
    assert!(!dir.join("connection-change.json").exists());
}

fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

#[test]
fn api_rejected_edit_is_recovered_without_discarding_the_users_latest_message() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message("accepted reply")),
            ),
            (
                "400 Bad Request",
                "application/json",
                json!({"error":{"message":"invalid message in edited transcript"}}).to_string(),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("recovered")),
            ),
        ],
    );
    let run = |args: &[&str]| {
        let out = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let initial = run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first",
        "--json",
    ]);
    let event: Value = serde_json::from_str(initial.lines().next().unwrap()).unwrap();
    let id = event["id"].as_str().unwrap();
    let transcript = temp
        .path()
        .join("home/sessions")
        .join(id)
        .join("transcript.json");
    let before = frabhand::session::read_items(transcript.parent().unwrap())
        .unwrap()
        .len();
    let raw = std::fs::read_to_string(&transcript)
        .unwrap()
        .replace("accepted reply", "invalid edit");
    std::fs::write(transcript, raw).unwrap();
    let result = run(&["-c", "-p", "follow up", "--json"]);
    let edits: Vec<Value> = result
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["type"] == "context_edit")
        .collect();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0]["when"], "between turns");
    assert_eq!(edits[0]["before"], before);
    assert_eq!(edits[0]["after"], before);
    assert_eq!(edits[0]["tokens_before"], 7);
    assert_eq!(edits[0]["estimated_tokens_after"], 7);
    assert_eq!(edits[1]["reason"], "transcript_revert");
    let calls = mock.task.join().unwrap();
    assert!(calls[1]["input"].to_string().contains("invalid edit"));
    let recovered = calls[2]["input"].to_string();
    assert!(recovered.contains("follow up") && recovered.contains("accepted reply"));
    assert!(!recovered.contains("invalid edit"));
    let shared = run(&["sessions", "export", id]);
    assert_eq!(shared.matches("accepted reply").count(), 1);
    assert!(shared.contains("follow up") && shared.contains("recovered"));
    assert!(!shared.contains("invalid edit"));
}

#[test]
fn native_sessions_can_be_forked_exported_and_recovered() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("<script>unsafe</script>")),
        )],
    );
    let run = |args: &[&str]| {
        let out = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let result = run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first",
        "--json",
    ]);
    mock.task.join().unwrap();
    let event: Value = serde_json::from_str(result.lines().next().unwrap()).unwrap();
    let original = event["id"].as_str().unwrap();
    assert!(run(&["trace", "--verify", original]).contains("Verified 1 requests"));
    assert!(run(&["trace", "--request", "1", original]).contains("\"input\""));
    let branch = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("on branch")),
        )],
    );
    let forked = run(&[
        "--api-base",
        &branch.url,
        "--switch-connection",
        "-c",
        "--fork",
        "-p",
        "branch message",
        "--json",
    ]);
    let forked: Value = serde_json::from_str(forked.lines().next().unwrap()).unwrap();
    assert_ne!(forked["id"], original);
    assert_eq!(forked["resumed"], true);
    assert!(
        branch.task.join().unwrap()[0]["input"]
            .to_string()
            .contains("unsafe")
    );
    assert!(!run(&["sessions", "export", original]).contains("branch message"));
    let copy = run(&["sessions", "fork", original]);
    let copy = copy.trim();
    assert_ne!(original, copy);
    run(&["sessions", "rename", copy, "My copy"]);
    assert!(run(&["sessions", "list", "--limit", "1"]).contains("My copy"));
    let html = run(&["sessions", "export", copy, "--html"]);
    assert!(html.contains("&lt;script&gt;unsafe&lt;/script&gt;"));
    assert!(!html.contains("<script>"));
    run(&["sessions", "rm", copy, "--yes"]);
    assert!(run(&["sessions", "trash"]).contains(copy));
    assert!(run(&["gc", "--days", "0", "--dry-run"]).contains(copy));
    run(&["sessions", "restore", copy]);
    assert!(run(&["sessions"]).contains(copy));
}

#[test]
#[cfg(unix)]
fn bash_lifecycle_hooks_and_environment_policy_use_user_settings() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.json"), json!({
        "hooks":{
            "on_session_start":"cat > started.json",
            "pre_bash":["cat > before.json", "test ! -e before.json || { echo Policy-blocked >&2; exit 1; }"],
            "post_turn":"cat > ended.json"
        },
        "shell_environment_policy":{"ignore_default_excludes":false,"set":{"PORT_TEST_VALUE":"local"}},
        "status_line":false,
    }).to_string()).unwrap();
    let run = |command: &str, path: &str| {
        let mock = server(
            "/v1/responses",
            vec![
                (
                    "200 OK",
                    "text/event-stream",
                    responses(json!({"type":"function_call","call_id":"one","name":"bash",
                "arguments":json!({"command":command}).to_string()})),
                ),
                ("200 OK", "text/event-stream", responses(message("done"))),
            ],
        );
        let result = cmd(temp.path())
            .env("PORT_TEST_SECRET", "test-placeholder")
            .args(["--api-base", &mock.url, "--auth", "none", "-p", "test"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let requests = mock.task.join().unwrap();
        let reply = requests[1]["input"].as_array().unwrap().last().unwrap()["output"]
            .as_str()
            .unwrap();
        assert!(reply.contains(path), "{reply}");
    };
    run("touch blocked", "Policy-blocked");
    assert!(!temp.path().join("blocked").exists());
    for name in ["started.json", "before.json", "ended.json"] {
        assert!(temp.path().join(name).is_file());
    }
    std::fs::write(home.join("config.json"), json!({
        "shell_environment_policy":{"ignore_default_excludes":false,"set":{"PORT_TEST_VALUE":"local"}},
        "hooks":{"post_bash":"cat > after.json"},"status_line":false
    }).to_string()).unwrap();
    run(
        "test -z \"$PORT_TEST_SECRET\" && echo \"$PORT_TEST_VALUE\"",
        "local\n\n[exit 0 · ",
    );
    assert!(temp.path().join("after.json").is_file());
}

#[test]
fn optional_compaction_archives_old_context_without_adding_tools_to_summary() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("AGENTS.md"), "User instructions for this test.").unwrap();
    std::fs::write(
        home.join("config.json"),
        json!({
            "compaction":{"enabled":true,"threshold_tokens":400,"keep_recent_tokens":25},
            "status_line":false
        })
        .to_string(),
    )
    .unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message(&"old details ".repeat(200))),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("summary of prior work")),
            ),
            ("200 OK", "text/event-stream", responses(message("done"))),
        ],
    );
    let run = |args: &[&str]| {
        let output = cmd(temp.path()).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    run(&[
        "--api-base",
        &mock.url,
        "--auth",
        "none",
        "-p",
        "first request",
    ]);
    let continued = run(&["-c", "-p", "keep this request", "--json"]);
    let events = String::from_utf8(continued.stdout).unwrap();
    assert!(events.contains("\"type\":\"compaction\""), "{events}");
    let requests = mock.task.join().unwrap();
    assert!(
        requests[0]["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<user_instructions")
    );
    assert_eq!(requests[1]["tools"], json!([]));
    let items = requests[2]["input"].as_array().unwrap();
    assert!(
        items[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("summary of prior work")
    );
    assert_eq!(
        items.last().unwrap()["content"][0]["text"],
        "keep this request"
    );
    let info = frabhand::session::find(&home, &temp.path().canonicalize().unwrap(), None).unwrap();
    let found = run(&["sessions", "search", "old details"]);
    let report: Value = serde_json::from_slice(&found.stdout).unwrap();
    assert_eq!(report["matches"][0]["id"], info.id);
    let exported = run(&["sessions", "export", &info.id, "--json"]);
    let mut saved = frabhand::session::Session::open(&home, info).unwrap();
    let history = saved.history_items().unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&exported.stdout).unwrap(),
        history
    );
    assert_eq!(saved.rewind_points().unwrap()[0]["archived"], true);
    saved
        .rewind_conversation(saved.plan_rewind(0).unwrap())
        .unwrap();
    assert!(saved.items.is_empty());
    assert!(saved.history_items().unwrap().is_empty());
    assert!(!saved.dir.join("conversation-before-rewind.json").exists());
}

#[test]
fn interrupted_stream_retries_and_emits_deltas_without_saving_partial_text() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                sse(&[json!({"type":"response.output_text.delta","delta":"partial"})]),
            ),
            (
                "200 OK",
                "text/event-stream",
                sse(&[
                    json!({"type":"response.reasoning_summary_text.delta","delta":"summary"}),
                    json!({"type":"response.output_text.delta","delta":"final"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[message("final")]}}),
                ]),
            ),
        ],
    );
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        json!({
            "reasoning_summary":"concise","service_tier":"priority","parallel_tool_calls":false,
            "prompt_cache_key":false,"stream_max_retries":1,"request_max_retries":0
        })
        .to_string(),
    )
    .unwrap();
    let out = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-p",
            "test",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "text" && e["delta"] == "partial")
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "reasoning" && e["delta"] == "summary")
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "retry" && e["layer"] == "stream")
    );
    assert_eq!(events.last().unwrap()["summary"], "final");
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[0]["reasoning"]["summary"], "concise");
    assert_eq!(requests[0]["service_tier"], "priority");
    assert_eq!(requests[0]["parallel_tool_calls"], false);
    assert!(requests[0].get("prompt_cache_key").is_none());
    let id = events[0]["id"].as_str().unwrap();
    let transcript =
        std::fs::read_to_string(home.join("sessions").join(id).join("transcript.json")).unwrap();
    assert!(!transcript.contains("partial"));
}

#[test]
fn chat_gateway_retries_without_stream_options_and_preserves_explicit_fields() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/chat/completions",
        vec![
            (
                "400 Bad Request",
                "application/json",
                json!({"error":{"message":"stream_options is unsupported"}}).to_string(),
            ),
            (
                "200 OK",
                "application/json",
                json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}).to_string(),
            ),
        ],
    );
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.json"), json!({
        "provider":"openai-chat","model":"deepseek-v4-pro","reasoning_effort":"none","request_extra":{"temperature":0.1}
    }).to_string()).unwrap();
    let out = cmd(temp.path())
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "test"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[0]["stream_options"]["include_usage"], true);
    assert!(requests[1].get("stream_options").is_none());
    assert_eq!(requests[1]["thinking"]["type"], "disabled");
    assert_eq!(requests[1]["temperature"], 0.1);
}

#[test]
fn mid_turn_edits_cannot_remove_the_current_reply_or_parallel_results() {
    let tmp = tempfile::tempdir().unwrap();
    let call = |id: &str, command: &str| {
        json!({"type":"function_call", "name":"bash", "call_id":id,
        "arguments":json!({"command":command}).to_string()})
    };
    let first = call(
        "first",
        r#"cat "$FRABHAND_SESSION/transcript.json" > before.json
printf '%s' '{"items":[{"role":"user","content":"short"}]}' > "$FRABHAND_SESSION/transcript.json"
echo first-result"#,
    );
    let second = call(
        "second",
        r#"cat "$FRABHAND_SESSION/transcript.json" > between.json
echo second-result"#,
    );
    let response = json!({"status":"completed","output":[message("current"),first,second]});
    let done = json!({"status":"completed","output":[message("done")]});
    let mock = server(
        "/v1/responses",
        vec![
            ("200 OK", "application/json", response.to_string()),
            ("200 OK", "application/json", done.to_string()),
        ],
    );
    let out = cmd(tmp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--no-stream",
            "-p",
            "original",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = mock.task.join().unwrap();
    let snapshot = |name: &str| {
        serde_json::from_slice::<Value>(&std::fs::read(tmp.path().join(name)).unwrap()).unwrap()
    };
    assert_eq!(snapshot("before.json")["items"], requests[0]["input"]);
    assert_eq!(
        snapshot("between.json")["items"],
        json!([{"role":"user","content":"short"}])
    );
    let input = requests[1]["input"].as_array().unwrap();
    assert_eq!(input[0]["content"], "short");
    assert_eq!(input[1], message("current"));
    assert_eq!(input[2], first);
    assert_eq!(input[3], second);
    for (index, id) in [(4, "first"), (5, "second")] {
        assert_eq!(input[index]["call_id"], id);
        assert!(
            input[index]["output"]
                .as_str()
                .unwrap()
                .contains(&format!("{id}-result"))
        );
        assert_eq!(input.iter().filter(|part| part["call_id"] == id).count(), 2);
    }
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let changes: Vec<_> = events
        .iter()
        .filter(|v| v["type"] == "context_edit")
        .collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["before"], 1);
    assert_eq!(changes[0]["after"], 1);
    let dir = tmp
        .path()
        .join("home/sessions")
        .join(events[0]["id"].as_str().unwrap());
    assert!(!dir.join("pending-tools.json").exists());
    let replay = frabhand::session::read_replay_items(&dir).unwrap();
    assert_eq!(replay[0], requests[0]["input"][0]);
    assert_eq!(replay[1..6], input[1..6]);
}

#[test]
fn responses_retry_does_not_repeat_a_tool_and_can_continue_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let tool = json!({"type":"function_call","id":"fc1","call_id":"call1","name":"bash",
        "arguments":"{\"command\":\"echo once >> count.txt\"}"});
    let mock = server(
        "/v1/responses",
        vec![
            ("200 OK", "text/event-stream", responses(tool)),
            (
                "429 Too Many Requests",
                "application/json",
                json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("completed")),
            ),
            (
                "200 OK",
                "text/event-stream",
                responses(message("continued")),
            ),
        ],
    );
    let out = cmd(root)
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--model",
            "fake",
            "-p",
            "do task",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| event["type"] == "retry"));
    assert_eq!(events.last().unwrap()["summary"], "completed");
    assert!(!events.iter().any(|event| event["type"] == "snapshot"));
    let tool = events
        .iter()
        .find(|event| event["type"] == "tool_end")
        .unwrap();
    assert_eq!(tool["name"], "bash");
    assert!(tool.get("args").is_none());
    let retry = events
        .iter()
        .find(|event| event["type"] == "retry")
        .unwrap();
    assert_eq!(retry["status"], 429);
    let out = cmd(root)
        .args(["-c", "-p", "what next?", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let output = String::from_utf8(out.stdout).unwrap();
    let summary: Value = serde_json::from_str(output.lines().last().unwrap()).unwrap();
    assert_eq!(summary["summary"], "continued");
    assert_eq!(summary["usage"]["tool_calls"], 1);
    assert_eq!(summary["usage"]["model_calls"], 3);
    assert_eq!(
        std::fs::read_to_string(root.join("count.txt")).unwrap(),
        "once\n"
    );
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1], requests[2]);
    assert!(
        requests[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    let stats = cmd(root).arg("stats").output().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&stats.stdout).unwrap()["input_tokens"],
        21
    );
}

#[test]
fn api_key_quota_error_is_not_polled_and_a_pending_turn_can_be_retried() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                sse(&[
                    json!({"type":"response.failed","response":{"error":{"type":"usage_limit_reached"}}}),
                ]),
            ),
            ("200 OK", "text/event-stream", responses(message("resumed"))),
        ],
    );
    let first = cmd(temp.path())
        .args([
            "--api-base",
            &mock.url,
            "--auth",
            "api-key",
            "--api-key-env",
            "OPENAI_API_KEY",
            "-p",
            "test",
            "--json",
        ])
        .env("OPENAI_API_KEY", "test-placeholder")
        .output()
        .unwrap();
    assert!(!first.status.success());
    let text = String::from_utf8(first.stdout).unwrap();
    assert!(!text.contains("\"type\":\"retry\""));
    let resumed = cmd(temp.path())
        .arg("--resume-pending")
        .env("OPENAI_API_KEY", "test-placeholder")
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(resumed.stdout, b"resumed\n");
    let hits = mock.task.join().unwrap();
    assert_eq!(hits[0], hits[1]);
}

#[test]
fn chat_and_anthropic_parse_streaming_text() {
    let temp = tempfile::tempdir().unwrap();
    for (provider, path, events) in [
        (
            "openai-chat",
            "/v1/chat/completions",
            vec![
                json!({"choices":[{"delta":{"content":"hello "}}]}),
                json!({"choices":[{"delta":{"content":"there"},"finish_reason":"stop"}]}),
            ],
        ),
        (
            "anthropic",
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello there"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_stop"}),
            ],
        ),
    ] {
        let mock = server(path, vec![("200 OK", "text/event-stream", sse(&events))]);
        let out = cmd(temp.path())
            .args([
                "--provider",
                provider,
                "--model",
                "local",
                "--api-base",
                &mock.url,
                "--auth",
                "none",
                "-p",
                "say hello",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{provider}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"hello there\n");
        let requests = mock.task.join().unwrap();
        assert_eq!(requests[0]["stream"], true);
    }
}

#[test]
fn chat_stream_keeps_indexed_reasoning_and_signed_tool_calls() {
    let temp = tempfile::tempdir().unwrap();
    let first = sse(&[
        json!({"choices":[{"delta":{"reasoning":"Think first",
            "reasoning_details":[{"index":0,"type":"reasoning.text","text":"partA"}]}}]}),
        json!({"choices":[{"delta":{"reasoning_details":[{"index":0,"type":"reasoning.text","text":"partB"}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"call_gem","function":{"name":"ba","arguments":"{\"com"},
            "extra_content":{"google":{"thought_signature":"fixture-signature"}}
        }]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"function":{"name":"sh","arguments":"mand\": \"pwd\"}"}
        }]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":45,"cost":0.0042,
            "prompt_tokens_details":{"cached_tokens":900}}}),
    ]);
    let final_reply =
        sse(&[json!({"choices":[{"delta":{"content":"Checked"},"finish_reason":"stop"}]})]);
    let mock = server(
        "/v1/chat/completions",
        vec![
            ("200 OK", "text/event-stream", first),
            ("200 OK", "text/event-stream", final_reply),
        ],
    );
    let output = cmd(temp.path())
        .args([
            "--provider",
            "openai-chat",
            "--api-base",
            &mock.url,
            "--model",
            "offline-gateway",
            "--auth",
            "none",
            "-p",
            "Check this",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = mock.task.join().unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    let sent = messages
        .iter()
        .find(|message| message["tool_calls"].is_array())
        .unwrap();
    assert_eq!(sent["reasoning_content"], "Think first");
    assert_eq!(sent["reasoning_details"][0]["text"], "partApartB");
    assert_eq!(
        sent["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "fixture-signature"
    );
    assert_eq!(
        sent["tool_calls"][0]["function"],
        json!({"name":"bash","arguments":"{\"command\": \"pwd\"}"})
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["usage"]["cached_tokens"], 900);
    assert_eq!(result["usage"]["cost_usd"], 0.0042);
}

#[test]
fn streamed_chat_refusal_finishes_without_retrying_an_empty_reply() {
    let dir = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/chat/completions",
        vec![(
            "200 OK",
            "text/event-stream",
            sse(&[json!({"choices":[{"delta":{"refusal":"Declined."},"finish_reason":"stop"}]})]),
        )],
    );
    let output = cmd(dir.path())
        .args([
            "--provider",
            "openai-chat",
            "--model",
            "local",
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "-p",
            "Check this",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(
        result["status"],
        "stopped_refusal",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(result["usage"]["model_calls"], 1);
    assert_eq!(mock.task.join().unwrap().len(), 1);
}

#[test]
fn web_server_is_not_a_cli_command() {
    let tmp = tempfile::tempdir().unwrap();
    let help = cmd(tmp.path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(
        !String::from_utf8_lossy(&help.stdout)
            .lines()
            .any(|line| line.split_whitespace().next() == Some("web"))
    );
    for args in [&["web"][..], &["web", "--background"]] {
        let removed = cmd(tmp.path()).args(args).output().unwrap();
        assert_eq!(removed.status.code(), Some(2));
        assert!(!tmp.path().join("home").exists());
    }
}

#[test]
fn headless_slash_commands_use_session_project_trust() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join(".freehand/commands")).unwrap();
    std::fs::write(
        root.join(".freehand/commands/notes.md"),
        "Write notes on $ARGUMENTS.",
    )
    .unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            (
                "200 OK",
                "text/event-stream",
                responses(message("untrusted")),
            ),
            ("200 OK", "text/event-stream", responses(message("trusted"))),
            ("200 OK", "text/event-stream", responses(message("resumed"))),
        ],
    );
    for flags in [&[][..], &["--trust-project"][..]] {
        let out = cmd(root)
            .args([
                "--api-base",
                &mock.url,
                "--auth",
                "none",
                "-p",
                "/notes releases",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let home = root.join("home");
    let session = frabhand::session::find(&home, &root.canonicalize().unwrap(), None).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let resumed = cmd(root)
        .current_dir(elsewhere.path())
        .args(["--resume", &session.id, "-p", "/notes saved-workdir"])
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let requests = mock.task.join().unwrap();
    assert!(
        requests[2]["input"]
            .to_string()
            .contains("Write notes on saved-workdir.")
    );
    assert_eq!(
        frabhand::instructions::user_text(
            requests[0]["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
        ),
        "/notes releases"
    );
    assert_eq!(
        frabhand::instructions::user_text(
            requests[1]["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
        ),
        "Write notes on releases."
    );
}

#[test]
fn retired_file_snapshots_are_not_started_by_legacy_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let home = root.join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.json"), r#"{"snapshots":true}"#).unwrap();
    for args in [
        vec!["--snapshots", "--help"],
        vec!["--no-snapshots", "--help"],
        vec!["snapshots", "diff"],
    ] {
        assert_eq!(
            cmd(root).args(args).output().unwrap().status.code(),
            Some(2)
        );
    }
    let mock = server(
        "/v1/responses",
        vec![("200 OK", "text/event-stream", responses(message("done")))],
    );
    let result = cmd(root)
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "hello"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!home.join("snapshots").exists());
    let info = frabhand::session::find(&home, &root.canonicalize().unwrap(), None).unwrap();
    let dir = home.join("sessions").join(info.id);
    assert!(!dir.join("snapshots.json").exists());
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(dir.join("config.json")).unwrap()).unwrap();
    assert!(cfg.get("snapshots").is_none());
    assert_eq!(mock.task.join().unwrap().len(), 1);
}

#[test]
fn gc_cleans_old_outputs_without_deleting_history_or_legacy_files() {
    use frabhand::{config::Config, session};
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let home = cwd.join("home");
    let session = session::Session::create(
        &home,
        cwd.clone(),
        Config::new(Default::default(), Default::default(), false).unwrap(),
    )
    .unwrap();
    let path = session.dir.clone();
    drop(session);
    let info = path.join("session.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&info).unwrap()).unwrap();
    record["updated"] = json!(1);
    fs::write(&info, record.to_string()).unwrap();
    let output = path.join("outputs/1.txt");
    fs::create_dir(output.parent().unwrap()).unwrap();
    fs::write(&output, "old output").unwrap();
    let legacy = home.join("snapshots/legacy/git");
    fs::create_dir_all(&legacy).unwrap();
    let trace = home.join("trace/old-trace");
    fs::create_dir_all(&trace).unwrap();
    let gc = |dry| {
        let mut process = cmd(&cwd);
        process.args(["gc", "--days", "0"]);
        if dry {
            process.arg("--dry-run");
        }
        let out = process.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    gc(true);
    assert!(output.exists() && legacy.exists() && trace.exists());
    gc(false);
    assert!(!output.exists() && !trace.exists());
    assert!(legacy.exists() && path.join("transcript.json").is_file());
}

#[test]
#[cfg(unix)]
fn full_screen_terminal_runs_a_prompt_and_leaves_alternate_screen() {
    use std::{
        fs::File,
        io::ErrorKind,
        os::fd::{AsRawFd, FromRawFd},
        os::unix::process::CommandExt,
    };
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("sample image.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let (go, wait) = std::sync::mpsc::channel();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let next_turn = || loop {
            let (mut conn, _) = listener.accept().unwrap();
            let (method, body) = request(&mut conn);
            if !method.starts_with("GET /v1/models ") {
                assert!(method.starts_with("POST /v1/responses "));
                break (conn, body);
            }
            reply(&mut conn, "200 OK", "application/json", r#"{"data":[]}"#);
        };
        let (mut conn, first) = next_turn();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("viewport reply")),
        );
        let (mut conn, next) = next_turn();
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("follow-up reply")),
        );
        let (mut conn, proposed) = next_turn();
        assert_eq!(proposed["tools"], json!([]));
        reply(
            &mut conn,
            "200 OK",
            "text/event-stream",
            &responses(message("Verify the change")),
        );
        [first, next]
    });
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the two writable descriptors are initialized by openpty, and the window size lives through the call.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(size),
        )
    };
    assert_eq!(result, 0);
    // SAFETY: openpty returned two new, owned descriptors.
    let mut master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    // SAFETY: fcntl only changes the master's file status flags.
    assert_ne!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        -1
    );
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    if cfg!(target_os = "linux") {
        use std::os::unix::fs::PermissionsExt;
        let clipboard = bin.join("wl-paste");
        std::fs::write(
            &clipboard,
            b"#!/bin/sh
cat 'sample image.png'
",
        )
        .unwrap();
        std::fs::set_permissions(clipboard, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut launch = cmd(root.path());
    launch
        .env("PATH", path)
        .env("VISUAL", r#"sh -c 'printf "from editor\n" >> "$1"' --"#)
        .env("TERM", "xterm")
        .args(["--api-base", &url, "--auth", "none"])
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    // Crossterm consults /dev/tty before stdout. Do not inherit the test runner's
    // controlling terminal (and its unrelated size, input stream and raw mode).
    // SAFETY: setsid is async-signal-safe and touches only the child before exec.
    unsafe {
        launch.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = launch.spawn().unwrap();
    // A cell diff may emit just the last character of a new answer, or skip unchanged
    // spaces between words. Check the resulting screen, not the shape of the writes.
    let mut terminal = vt100::Parser::new(
        size.ws_row.try_into().unwrap(),
        size.ws_col.try_into().unwrap(),
        0,
    );
    let mut screen = |master: &mut File, rendered: &mut Vec<u8>, marker: &str| -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        let mut buffer = [0; 8192];
        while Instant::now() < end {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    terminal.process(&buffer[..n]);
                    rendered.extend_from_slice(&buffer[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => (),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("read terminal: {e}"),
            }
            let visible = terminal.screen();
            let found = match marker {
                "\x1b[>1u" | "Session saved" => rendered
                    .windows(marker.len())
                    .any(|b| b == marker.as_bytes()),
                "frabhand [CUSTOM]" => {
                    visible.rows(0, size.ws_col).enumerate().any(|(row, line)| {
                        line.split_once(marker).is_some_and(|(prefix, _)| {
                            let col = unicode_width::UnicodeWidthStr::width(prefix) as u16;
                            visible
                                .cell(row as u16, col)
                                .is_some_and(|cell| cell.bold())
                        })
                    })
                }
                _ => visible.contents().contains(marker),
            };
            if found {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
        // The caller clears the raw writes between stages, so report the last decoded frame here.
        eprintln!(
            "missing terminal marker: {marker:?}\n{}",
            terminal.screen().contents()
        );
        false
    };
    let mut rendered = Vec::new();
    let started = screen(&mut master, &mut rendered, "Ask anything")
        && screen(&mut master, &mut rendered, "\x1b[>1u")
        && screen(&mut master, &mut rendered, "⠈⠳⣄⡀⢀⣀⡤⠞⠁")
        && screen(&mut master, &mut rendered, "frabhand [CUSTOM]")
        && screen(
            &mut master,
            &mut rendered,
            concat!("  v", env!("CARGO_PKG_VERSION")),
        );
    let shortcuts = started
        && master.write_all(b"?").is_ok()
        && screen(&mut master, &mut rendered, "search history")
        && master.write_all(b"\x1b").is_ok();
    rendered.clear();
    let edited = shortcuts
        && screen(&mut master, &mut rendered, "Ask anything")
        && master.write_all(b"/zzzz\r").is_ok()
        && screen(&mut master, &mut rendered, "No command /zzzz.")
        && master.write_all(b"\x03").is_ok()
        && master.write_all(b"/help\r").is_ok()
        && screen(&mut master, &mut rendered, "Ctrl+G edits draft")
        && master.write_all(b"\x12help").is_ok()
        && screen(&mut master, &mut rendered, "Search input history")
        && master.write_all(b"\r\x03").is_ok()
        && master.write_all(b"\x1bpoffline-choice\r").is_ok()
        && screen(&mut master, &mut rendered, "offline-choice")
        // The command is echoed before it finishes; prompts cannot be sent while the shell runs.
        && master.write_all(b"!!printf private-local\r").is_ok()
        && screen(&mut master, &mut rendered, "[exit 0]")
        && screen(&mut master, &mut rendered, "private-local")
        && master
            .write_all(b"\x1b[200~from draft\n\x1b[201~\x1b[A\x1b[B\x07")
            .is_ok()
        && screen(&mut master, &mut rendered, "Draft updated");
    let attached = edited
        && (!cfg!(target_os = "linux")
            || (master.write_all(b"\x16").is_ok()
                && screen(&mut master, &mut rendered, "Clipboard image attached")));
    rendered.clear();
    let running = attached
        && master
            .write_all(b"\x1b[200~from terminal\nwith image \x1b[201~@sam")
            .is_ok()
        && screen(&mut master, &mut rendered, "sample image.png")
        && master.write_all(b"\t").is_ok()
        && screen(&mut master, &mut rendered, "with image @'sample image.png'")
        && master.write_all(b"\r").is_ok()
        && screen(&mut master, &mut rendered, "esc to interrupt");
    rendered.clear();
    let private = running
        && master.write_all(b"!!printf private-%s active\r").is_ok()
        && screen(&mut master, &mut rendered, "private-active");
    rendered.clear();
    let shared = private
        && master.write_all(b"!printf shared-%s active\r").is_ok()
        && screen(&mut master, &mut rendered, "shared-active");
    rendered.clear();
    let answered = shared
        && go.send(()).is_ok()
        && screen(&mut master, &mut rendered, "viewport reply")
        && screen(&mut master, &mut rendered, "follow-up reply")
        && screen(&mut master, &mut rendered, "Worked for");
    rendered.clear();
    let found = answered
        && master.write_all(b"/next\r").is_ok()
        && screen(&mut master, &mut rendered, "Verify the change")
        && master.write_all(b"\t!").is_ok()
        && screen(&mut master, &mut rendered, "Verify the change!")
        && master.write_all(b"\x03").is_ok()
        // A nonempty query replaces the initial hint, sometimes in the same redraw.
        && master.write_all(b"\x06").is_ok()
        && screen(&mut master, &mut rendered, "Find conversation")
        && master.write_all(b"viewport").is_ok()
        && screen(&mut master, &mut rendered, "Enter select · n/N move")
        && master.write_all(b"\x1b").is_ok();
    rendered.clear();
    let quit = found
        && screen(&mut master, &mut rendered, "Ask anything")
        && master.write_all(b"/quit\r").is_ok()
        // Drain the final redraw before waiting so a small PTY buffer cannot block exit.
        && screen(&mut master, &mut rendered, "Session saved");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = if quit {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(15));
        }
    } else {
        let _ = child.kill();
        child.wait().unwrap()
    };
    assert!(
        started && answered && quit && status.success(),
        "{}",
        String::from_utf8_lossy(&rendered)
    );
    assert!(String::from_utf8_lossy(&rendered).contains("\x1b[<1u"));
    assert!(String::from_utf8_lossy(&rendered).contains("\x1b[?1049l"));
    let calls = task.join().unwrap();
    assert!(calls[1]["input"].to_string().contains("shared-active"));
    assert!(!calls[1]["input"].to_string().contains("private-active"));
    assert_eq!(calls[0]["model"], "offline-choice");
    assert!(!calls[0]["input"].to_string().contains("private-local"));
    if cfg!(target_os = "linux") {
        assert_eq!(calls[0]["input"][0]["content"].as_array().unwrap().len(), 3);
    }
    let text = calls[0]["input"][0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        frabhand::instructions::user_text(text),
        "from draft\nfrom editor\nfrom terminal\nwith image @'sample image.png'"
    );
    assert_eq!(calls[0]["input"][0]["content"][1]["type"], "input_image");
    assert!(
        calls[0]["input"][0]["content"][1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
}

#[test]
fn interactive_export_uses_markdown_for_markdown_extensions_and_html_by_default() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let mock = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("Reply <&>")),
        )],
    );
    let initial = cmd(root)
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "Export me"])
        .output()
        .unwrap();
    assert!(initial.status.success(), "{initial:?}");
    assert_eq!(mock.task.join().unwrap().len(), 1);

    let sessions = cmd(root).args(["sessions", "list"]).output().unwrap();
    assert!(sessions.status.success(), "{sessions:?}");
    let text = String::from_utf8(sessions.stdout).unwrap();
    let id = text.split_whitespace().next().unwrap();
    let cli = cmd(root).args(["sessions", "export", id]).output().unwrap();
    assert!(cli.status.success(), "{cli:?}");

    let mut interactive = cmd(root)
        .args(["-c", "--line"])
        .env("HOME", root)
        .env("USERPROFILE", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    interactive
        .stdin
        .take()
        .unwrap()
        .write_all(b"/export notes.md\n/export ~/second.MARKDOWN\n/export\n/quit\n")
        .unwrap();
    let result = interactive.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
    for filename in ["notes.md", "second.MARKDOWN"] {
        assert_eq!(std::fs::read(root.join(filename)).unwrap(), cli.stdout);
    }
    let html = std::fs::read_to_string(root.join(format!("freehand-{id}.html"))).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("Reply &lt;&amp;&gt;"));
}

#[cfg(unix)]
#[test]
fn terminal_auto_reset_shares_account_consent_with_cli_and_can_disable_offline() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let codex = root.join("codex");
    std::fs::write(&codex, r#"#!/bin/sh
while read -r request; do
    case "$request" in
        *'"initialize"'*) echo '{"id":0,"result":{}}';;
        *'"account/read"'*) echo '{"id":1,"result":{"account":{"type":"chatgpt"},"userId":"test-user"}}';;
        *'"account/rateLimits/read"'*)
            echo '{"id":2,"result":{"accountId":"test-workspace","rateLimitResetCredits":{"availableCount":0}}}';;
    esac
done
"#).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = cmd(root)
        .arg("--line")
        .env("PATH", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/auto-reset on\n/auto-reset\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("0 available"));
    let status = cmd(root)
        .arg("auto-reset")
        .env("PATH", root)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("auto-reset: on"));
    let settings = std::fs::read_to_string(root.join("home/config.json")).unwrap();
    assert!(!settings.contains("test-user") && !settings.contains("test-workspace"));
    std::fs::remove_file(codex).unwrap();
    let off = cmd(root).args(["auto-reset", "off"]).output().unwrap();
    assert!(off.status.success());
    assert!(String::from_utf8_lossy(&off.stdout).contains("auto-reset: off"));
}

#[test]
fn a_custom_service_does_not_receive_the_providers_implicit_api_key() {
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream, |line| {
            assert!(!line.to_lowercase().starts_with("authorization:"))
        });
        reply(&mut stream, "401 Unauthorized", "application/json", "{}");
    });
    let output = cmd(temp.path())
        .args(["--api-base", &address, "-p", "local only"])
        .env("OPENAI_API_KEY", "local-placeholder")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--api-key-env"));
    task.join().unwrap();
}

#[test]
fn line_mode_startup_status_is_not_a_model_message() {
    let root = tempfile::tempdir().unwrap();
    let out = cmd(root.path())
        .args([
            "--line",
            "--api-base",
            "http://127.0.0.1:1/v1",
            "--auth",
            "none",
            "/status",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("reasoning_effort"));
    assert!(
        frabhand::session::list(&root.path().join("home"), None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn line_mode_keeps_escaped_shell_and_slash_commands_literal() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        ["one", "two"]
            .map(|text| ("200 OK", "text/event-stream", responses(message(text))))
            .into(),
    );
    let mut child = cmd(temp.path())
        .args(["--line", "--api-base", &mock.url, "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b" !printf example\n /status\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(out.contains("one") && out.contains("two"));
    let requests = mock.task.join().unwrap();
    assert!(
        requests[0]["input"]
            .to_string()
            .contains(" !printf example")
    );
    assert!(requests[1]["input"].to_string().contains(" /status"));
}

#[test]
fn next_prompt_is_optional_and_never_submits_itself_or_adds_a_user_turn() {
    let temp = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        [
            "main reply",
            "Try another test",
            "!not a prompt",
            "last reply",
        ]
        .map(|text| ("200 OK", "text/event-stream", responses(message(text))))
        .into(),
    );
    let mut child = cmd(temp.path())
        .args(["--line", "--api-base", &mock.url, "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/next status\n/next on\nfirst\n/next\n/next off\nsecond\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    let stats = cmd(temp.path()).arg("stats").output().unwrap();
    let report: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(report["calls"], 4);
    assert_eq!(report["input_tokens"], 28);
    assert_eq!(report["projects"][0]["usage"]["calls"], 4);
    assert_eq!(
        report["daily"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["usage"]["calls"].as_u64().unwrap())
            .sum::<u64>(),
        4
    );
    assert!(stdout.contains("Next: Try another test"));
    assert!(!stdout.contains("!not a prompt"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No next prompt available"));
    let requests = mock.task.join().unwrap();
    assert_eq!(requests[1]["tools"], json!([]));
    assert!(requests[1]["input"].to_string().contains("main reply"));
    assert!(
        !requests[3]["input"]
            .to_string()
            .contains("Try another test")
    );
    assert_eq!(
        requests[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["role"] == "user")
            .count(),
        2
    );
}

#[test]
fn line_mode_model_and_effort_picks_override_startup_flags_after_clear() {
    let root = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![("200 OK", "text/event-stream", responses(message("ok")))],
    );
    let mut child = cmd(root.path())
        .args([
            "--line",
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--model",
            "gpt-5",
            "--effort",
            "high",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/model gpt-5.1\n/effort low\n/clear\nnew work\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("ok"));
    let calls = mock.task.join().unwrap();
    assert_eq!(calls[0]["model"], "gpt-5.1");
    assert_eq!(calls[0]["reasoning"]["effort"], "low");
}

#[test]
fn line_mode_does_not_forward_unsent_images_into_another_session() {
    let root = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![("200 OK", "text/event-stream", responses(message("ok")))],
    );
    let mut child = cmd(root.path())
        .args([
            "--line",
            "--api-base",
            &mock.url,
            "--auth",
            "none",
            "--image",
            "absent.png",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/new\nnew message\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("images detached"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("ok"));
    let calls = mock.task.join().unwrap();
    let user = calls[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    let parts = user["content"].as_array().unwrap();
    assert!(parts.iter().any(|part| {
        part["text"]
            .as_str()
            .is_some_and(|s| s.contains("new message"))
    }));
    assert!(!parts.iter().any(|part| part["type"] == "input_image"));
}

#[test]
fn failed_headless_switch_never_redirects_future_history() {
    let root = tempfile::tempdir().unwrap();
    let first = server(
        "/v1/responses",
        ["first", "again"]
            .map(|text| ("200 OK", "text/event-stream", responses(message(text))))
            .into(),
    );
    let second = server(
        "/v1/responses",
        vec![("400 Bad Request", "application/json", "{}".into())],
    );
    let run = |args: &[&str]| cmd(root.path()).args(args).output().unwrap();
    assert!(
        run(&["--api-base", &first.url, "--auth", "none", "-p", "hello"])
            .status
            .success()
    );
    let home = root.path().join("home");
    let cwd = root.path().canonicalize().unwrap();
    for extra in [
        &["--resume-pending"][..],
        &["--image", "missing", "-p", "test"],
        &["-p", "only second"],
    ] {
        let out = cmd(root.path())
            .args([
                "-c",
                "--json",
                "--switch-connection",
                "--api-base",
                &second.url,
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let last: Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap())
                .unwrap();
        assert_eq!(last["type"], "result");
        assert_eq!(last["status"], "error");
        let info = frabhand::session::find(&home, &cwd, None).unwrap();
        assert_eq!(
            frabhand::session::read_config(&home, &info)
                .unwrap()
                .api_base,
            first.url
        );
    }
    assert_eq!(second.task.join().unwrap().len(), 1);
    assert!(run(&["-c", "-p", "again"]).status.success());
    assert!(
        !first.task.join().unwrap()[1]["input"]
            .to_string()
            .contains("only second")
    );
}

#[test]
fn full_fork_can_resume_pending_and_invalid_fork_leaves_no_empty_session() {
    let root = tempfile::tempdir().unwrap();
    let mock = server(
        "/v1/responses",
        vec![
            ("400 Bad Request", "application/json", "{}".into()),
            ("200 OK", "text/event-stream", responses(message("resumed"))),
        ],
    );
    let start = cmd(root.path())
        .args(["--api-base", &mock.url, "--auth", "none", "-p", "pending"])
        .output()
        .unwrap();
    assert!(!start.status.success());
    let resume = || {
        cmd(root.path())
            .args(["-c", "--fork", "--resume-pending"])
            .output()
            .unwrap()
    };
    assert!(resume().status.success());
    let hits = mock.task.join().unwrap();
    assert_eq!(hits[0]["input"], hits[1]["input"]);
    assert!(!resume().status.success());
    let sessions = frabhand::session::list(&root.path().join("home"), None).unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions.iter().filter(|s| s.unfinished).count(), 1);
}

#[test]
fn next_prompt_and_main_turn_share_one_cost_cap() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        json!({
            "max_cost_usd":0.015,"pricing_per_token":{"input":0.001,"output":0.001}
        })
        .to_string(),
    )
    .unwrap();
    let mock = server(
        "/v1/responses",
        ["answer", "next prompt"]
            .map(|s| ("200 OK", "text/event-stream", responses(message(s))))
            .into(),
    );
    let mut cli = cmd(root.path())
        .args(["--line", "--auth", "none", "--api-base", &mock.url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(b"start\n/next\n/next\n/usage\n/exit\n")
        .unwrap();
    let out = cli.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("max_cost_usd"));
    assert_eq!(mock.task.join().unwrap().len(), 2);
    let out = cmd(root.path())
        .args(["-c", "-p", "must not call", "--json"])
        .output()
        .unwrap();
    let last: Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(last["status"], "stopped_max_cost");
    assert_eq!(last["usage"]["billed_calls"], 2);
    assert_eq!(last["usage"]["cost_usd"], 0.02);
}

#[test]
fn resume_freehand_in_line_mode_uses_local_endpoint_only_after_user_input() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("py/sessions/demo");
    std::fs::create_dir_all(&source).unwrap();
    for (name, data) in [
        (
            "session.json",
            json!({"id":"demo","cwd":root,"title":"가져올 세션"}),
        ),
        (
            "config.json",
            json!({"provider":"openai-responses","api_base":"https://unused.invalid/v1"}),
        ),
        (
            "transcript.json",
            json!({"items":[
            {"type":"message","role":"user","content":"original question"},
            {"type":"message","role":"assistant","content":"original reply"}]}),
        ),
    ] {
        std::fs::write(source.join(name), data.to_string()).unwrap();
    }
    let svc = server(
        "/v1/responses",
        vec![(
            "200 OK",
            "text/event-stream",
            responses(message("continued")),
        )],
    );
    let mut child = cmd(&root)
        .env("FREEHAND_HOME", root.join("py"))
        .args(["--line", "--api-base", &svc.url, "--auth", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/resume\n/resume freehand:demo\nwhat next?\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[FreeHand] 가져올 세션"));
    assert!(stdout.contains("Imported freehand-demo"));
    assert!(stdout.contains("http://127.0.0.1:"));
    let requests = svc.task.join().unwrap();
    let input = requests[0]["input"].to_string();
    for text in ["original question", "original reply", "what next?"] {
        assert!(input.contains(text));
    }
}
