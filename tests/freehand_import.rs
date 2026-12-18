//! Synthetic Python homes only. These tests must never enumerate the developer's FreeHand sessions.
use frabhand::session::{self, Session};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn write(path: impl AsRef<Path>, value: Value) {
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
fn fixture(root: &Path, id: &str, cwd: &Path) -> PathBuf {
    let dir = root.join("python/sessions").join(id);
    fs::create_dir_all(dir.join(".state")).unwrap();
    write(
        dir.join("session.json"),
        json!({"id":id,"cwd":cwd,"project":cwd,"title":"이전 대화",
        "created":"2024-03-01T00:00:00+0900", "updated":1710000000.0}),
    );
    write(
        dir.join("config.json"),
        json!({"model":"gpt-6.3-astra","provider":"openai-responses",
        "reasoning_effort":"max","api_base":"https://not-imported.invalid/v1","project_instructions":true,
        "hooks":{"post_turn":["should-not-run"]},"workdir":"/other","request_extra":{"extra":true}}),
    );
    write(
        dir.join(".state/meta.json"),
        json!({"status":"idle","model_calls":2,"input_tokens":123,
        "output_tokens":32,"cached_tokens":9,"cost_usd":0.25,"tool_calls":1}),
    );
    fs::write(dir.join("prompt.md"), "not the local prompt").unwrap();
    write(
        dir.join("transcript.json"),
        json!({"items":[
            {"role":"user","type":"message","content":[{"type":"input_text","text":"first question"}]},
            {"type":"function_call","call_id":"one","name":"bash","arguments":"{}"},
            {"type":"function_call_output","call_id":"one","output":"saved result"},
            {"role":"assistant","type":"message","content":[{"type":"output_text","text":"first answer"}]}
        ]}),
    );
    dir
}
fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frabhand"));
    cmd.current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("FRABHAND_HOME", root.join("rust"))
        .env("FREEHAND_HOME", root.join("python"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY");
    cmd
}
fn import(root: &Path, args: &[&str]) -> Output {
    cli(root)
        .args(["import", "freehand"])
        .args(args)
        .output()
        .unwrap()
}
fn rows(out: Output) -> Vec<Value> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn open(home: &Path, id: &str) -> Session {
    let info = session::find(home, home, Some(&format!("freehand-{id}"))).unwrap();
    Session::open(home, info).unwrap()
}

#[test]
fn preview_and_import_preserve_history_without_copying_the_python_connection() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().canonicalize().unwrap();
    let id = "20240301-000000-123456";
    let dir = fixture(root, id, root);
    let original = fs::read(dir.join("transcript.json")).unwrap();
    write(dir.join("snapshots.json"), json!([]));
    let listing = rows(import(root, &["--list"]));
    assert_eq!(listing[0]["title"], "이전 대화");
    let report = rows(import(root, &["--dry-run", "--all"]));
    assert_eq!(report[0]["status"], "would_import");
    assert_eq!(report[0]["snapshots_excluded"], true);
    assert!(!root.join("rust").exists());
    let report = rows(import(root, &["20240301-0000"]));
    assert_eq!(report[0]["id"], format!("freehand-{id}"));
    assert_eq!(report[0]["origin"], "https://api.openai.com");
    let home = root.join("rust");
    let mut s = open(&home, id);
    assert_eq!(s.info.created, 1709218800.0);
    assert_eq!(s.info.updated, 1710000000.0);
    assert_eq!(s.info.cwd, *root);
    assert_eq!(s.info.title.as_deref(), Some("이전 대화"));
    assert_eq!(s.info.title_source, Some(session::TitleSource::Imported));
    s.set_generated_title("late title").unwrap();
    assert_eq!(s.info.title.as_deref(), Some("이전 대화"));
    assert_eq!(s.info.calls, 2);
    assert_eq!(s.info.usage.input_tokens, 123);
    assert_eq!(s.info.usage.cost_usd, 0.25);
    assert_eq!(s.info.tool_calls, 1);
    assert_eq!(s.items[2]["output"], "saved result");
    assert_eq!(s.config.model, "gpt-6.3-astra");
    assert_eq!(s.config.reasoning_effort.as_deref(), Some("max"));
    assert!(!s.config.trusted);
    assert!(s.config.request.request_extra.is_empty());
    assert!(!s.prompt.contains("not the local prompt"));
    assert!(
        s.prompt
            .contains(s.dir.join("transcript.json").to_str().unwrap())
    );
    assert!(!s.dir.join("snapshots.json").exists());
    assert!(!home.join("config.json").exists());
    assert!(!home.join("auth.json").exists());
    assert!(!dir.join(".state/session.lock").exists());
    s.rename("keep new title").unwrap();
    assert_eq!(rows(import(root, &[id]))[0]["status"], "already_imported");
    drop(s);
    let s = open(&home, id);
    assert_eq!(s.info.title.as_deref(), Some("keep new title"));
    s.trash().unwrap();
    assert_eq!(
        rows(import(root, &["--all"]))[0]["status"],
        "already_imported"
    );
    assert_eq!(fs::read(dir.join("transcript.json")).unwrap(), original);
}

#[test]
fn project_scope_profiles_and_in_use_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().canonicalize().unwrap();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fixture(root, "one", root);
    fixture(root, "two", &other);
    let running = fixture(root, "run", root);
    write(
        running.join(".state/meta.json"),
        json!({"status":"running"}),
    );
    let busy = fixture(root, "locked", root);
    let guard = fs::File::create(busy.join(".state/session.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&guard).unwrap();
    assert!(!import(root, &["locked"]).status.success());
    assert!(!import(root, &["run"]).status.success());
    let selected = rows(import(
        root,
        &["--from", "python", "--project", ".", "--profile", "work"],
    ));
    assert_eq!(selected.len(), 3);
    assert_eq!(
        selected.iter().filter(|s| s["status"] == "skipped").count(),
        2
    );
    let home = root.join("rust/profiles/work");
    assert_eq!(session::list(&home, None).unwrap().len(), 1);
    assert_eq!(open(&home, "one").info.cwd, *root);
    assert!(session::list(&root.join("rust"), None).unwrap().is_empty());
    drop(guard);
    assert_eq!(rows(import(root, &["locked"]))[0]["status"], "imported");
}

#[test]
fn unique_prefix_and_no_partial_publish_for_bad_input() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let a = fixture(root, "case-a", root);
    let b = fixture(root, "case-b", root);
    assert!(!import(root, &["case-"]).status.success());
    assert!(!import(root, &["--all", "case-a"]).status.success());
    assert!(!import(root, &["../case-a"]).status.success());
    fs::write(a.join("transcript.json"), "{").unwrap();
    write(
        b.join("transcript.json"),
        json!([{"role":"user","content":[{"type":"input_image","image_url":"file:///not-an-attachment"}]}]),
    );
    assert!(!import(root, &["case-a"]).status.success());
    assert!(!import(root, &["case-b"]).status.success());
    let all = rows(import(root, &["--all"]));
    assert!(all.iter().all(|r| r["status"] == "skipped"));
    assert!(session::list(&root.join("rust"), None).unwrap().is_empty());
    #[cfg(unix)]
    {
        fs::remove_file(a.join("transcript.json")).unwrap();
        std::os::unix::fs::symlink(a.join("session.json"), a.join("transcript.json")).unwrap();
        assert!(!import(root, &["case-a"]).status.success());
    }
}

#[test]
fn converts_providers_and_verifies_image_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = fixture(root, "pic", root);
    let image = include_bytes!("fixtures/pixel.png");
    let key = "5d5469045f7c10d731427e0117396cc5a8fb2229a643ddf44b805f2eb8f3cc7a";
    let blobs = dir.join("image-blobs");
    fs::create_dir(&blobs).unwrap();
    fs::write(blobs.join(key), b"corrupt").unwrap();
    write(
        dir.join("config.json"),
        json!({"provider":"openai-chat","model":"legacy"}),
    );
    write(
        dir.join("transcript.json"),
        json!([
            {"role":"user","content":[{"type":"text","text":"look"},
                {"type":"image_url","image_url":{"url":format!("freehand-image:{key}")}}]},
            {"role":"assistant","content":"old reply"}
        ]),
    );
    assert!(!import(root, &["pic", "--dry-run"]).status.success());
    fs::write(blobs.join(key), image).unwrap();
    let response = rows(import(root, &["pic"]));
    assert_eq!(response[0]["converted"], true);
    assert_eq!(response[0]["images"], 1);
    fs::remove_file(blobs.join(key)).unwrap();
    let s = open(&root.join("rust"), "pic");
    assert_eq!(s.items[0]["content"][1]["type"], "input_image");
    assert_eq!(s.items[1]["content"][0]["text"], "old reply");
    assert_eq!(frabhand::image_blobs::load(&s.dir, key).unwrap(), image);
}

#[test]
fn compacted_archive_is_searchable_but_not_sent_as_live_context() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = fixture(root, "compact", root);
    let old = json!({"type":"message","role":"user","content":"old text"});
    let retained = json!({"type":"message","role":"user","content":"retained"});
    let summary = concat!(
        "The conversation history before this point was compacted into the following summary:",
        "\n\n<summary>\ns\n</summary>",
    );
    let active = json!([{"type":"message","role":"user","content":summary},retained,
        {"type":"message","role":"assistant","content":"more"}]);
    let archive = dir.join("log/outputs/compaction-0003-12345678.json");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    write(&archive, json!({"items":[old,retained]}));
    write(
        dir.join("log/journal.jsonl"),
        json!({"kind":"compaction","archive":archive,"old_items":2,"new_items":2}),
    );
    write(dir.join("transcript.json"), json!({"items":active}));
    let report = rows(import(root, &["compact"]));
    assert_eq!(report[0]["archives"], 1);
    assert_eq!(report[0]["incomplete_history"], false);
    let s = open(&root.join("rust"), "compact");
    assert_eq!(s.items[0]["content"], summary);
    let history = s.history_items().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0], old);
    assert_eq!(history[1], retained);
    write(archive, json!({"items":[old,old]}));
    let report = rows(import(root, &["--profile", "different", "compact"]));
    assert_eq!(report[0]["archives"], 0);
    assert_eq!(report[0]["incomplete_history"], true);
}

#[test]
fn the_source_can_never_be_its_own_import_target() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("python");
    let original = fixture(root, "original", root);
    for home in [source.clone(), original.join("child")] {
        let output = cli(root)
            .env("FRABHAND_HOME", home)
            .args(["import", "freehand", "original"])
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
    assert!(!original.join("child").exists());
    assert_eq!(fs::read_dir(source.join("sessions")).unwrap().count(), 1);
}

#[test]
fn numbered_startup_picker_can_import_freehand_without_a_model_call() {
    use std::{io::Write, process::Stdio};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fixture(&root, "pick", &root);
    let mut child = cli(&root)
        .args(["--auth", "none", "--line", "--resume"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"1\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let screen = String::from_utf8_lossy(&out.stderr);
    assert!(screen.contains("freehand:pick") && screen.contains("https://api.openai.com"));
    assert_eq!(open(&root.join("rust"), "pick").items.len(), 4);
}

#[test]
fn importing_an_untitled_session_does_not_mark_a_question_as_a_display_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = fixture(&root, "untitled", &root);
    write(
        dir.join("session.json"),
        json!({"id":"untitled","cwd":root}),
    );
    rows(import(&root, &["untitled"]));
    let s = open(&root.join("rust"), "untitled");
    assert_eq!(s.info.title.as_deref(), Some("first question"));
    assert_eq!(s.info.title_source, None);
    assert!(!s.info.title_set_by_user);
}

#[test]
fn opening_legacy_import_verifies_metadata_in_sessions_or_trash_without_reordering() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let original = fixture(&root, "legacy", &root);
    rows(import(&root, &["legacy"]));
    let dir = root.join("rust/sessions/freehand-legacy");
    let path = dir.join("session.json");
    let transcript = fs::read(dir.join("transcript.json")).unwrap();
    let mut legacy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("title_source");
    legacy["extension"] = json!("preserve");
    let reopen = |value: &Value| {
        write(&path, value.clone());
        let out = cli(&root)
            .args(["sessions", "export", "freehand-legacy"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read(dir.join("transcript.json")).unwrap(), transcript);
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()
    };
    let mut marked = legacy.clone();
    marked["title_source"] = json!("imported");
    assert_eq!(reopen(&legacy), marked);
    let trash = root.join("python/trash/legacy");
    fs::create_dir_all(&trash).unwrap();
    fs::rename(original.join("session.json"), trash.join("session.json")).unwrap();
    // A live but invalid record is not permission to use the record in trash.
    assert_eq!(reopen(&legacy), legacy);
    fs::remove_dir_all(&original).unwrap();
    assert_eq!(reopen(&legacy), marked);
    for (key, replacement) in [
        ("title", json!("first question")),
        ("title_set_by_user", json!(true)),
        ("title_source", json!("generated")),
    ] {
        let mut other = legacy.clone();
        other[key] = replacement;
        assert_eq!(reopen(&other), other);
    }
    for (id, cwd) in [("wrong", root.clone()), ("legacy", root.join("different"))] {
        write(
            trash.join("session.json"),
            json!({"id":id,"cwd":cwd,"title":"이전 대화"}),
        );
        assert_eq!(reopen(&legacy), legacy);
    }
    fs::remove_dir_all(trash).unwrap();
    assert_eq!(reopen(&legacy), legacy);
}
