//! Only synthetic traces in a disposable profile. Never touch a running user's sessions.
use frabhand::{
    config::Config,
    session::{self, Session},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_frabhand"))
        .current_dir(home)
        .env("FRABHAND_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .arg("trace")
        .args(args)
        .output()
        .unwrap()
}

fn success(home: &Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn legacy(home: &Path) -> Session {
    let config = Config::new(Default::default(), Default::default(), false).unwrap();
    let s = Session::create(home, home.to_owned(), config).unwrap();
    s.trace(&json!({"type":"request", "body":{"old":true}}))
        .unwrap();
    let mut body = json!({"model":"example", "input":["한글".repeat(4000)]});
    for call in 1..=3 {
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"text":call}));
        s.trace(
            &json!({"type":"request","call":call,"custom":true,"body":body,"purpose":"turn",
            "sha256":session::fingerprint(&body).unwrap()}),
        )
        .unwrap();
        s.trace(&json!({"type":"response","call":call,"usage":{"input_tokens":call}}))
            .unwrap();
    }
    s.trace(&json!({"type":"error","call":4})).unwrap();
    s.prepare_and_trace_request(4, &mut body, "turn").unwrap();
    s
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
}

#[test]
fn compact_preserves_expanded_events_and_can_resume_without_leaving_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = legacy(home);
    let dir = s.dir.clone();
    let path = dir.join("trace.jsonl");
    let id = s.info.id.clone();
    let before = files(&dir);
    let original = fs::read(&path).unwrap();
    let expanded = success(home, &[&id]);
    assert_eq!(files(&dir), before);
    assert_eq!(fs::read(&path).unwrap(), original);
    drop(s);
    assert_eq!(success(home, &[&id]), expanded);
    assert_eq!(files(&dir), before);
    let compact = fs::read(&path).unwrap();
    assert!(compact.len() < original.len() / 2);
    assert_eq!(success(home, &[&id]), expanded);
    assert!(success(home, &[&id, "--verify"]).contains("Verified 4 requests. 1 older"));
    assert_eq!(files(&dir), before);
    assert_eq!(fs::read(&path).unwrap(), compact);
    let mut body: Value = serde_json::from_str(&success(home, &[&id, "--request", "5"])).unwrap();
    body["input"].as_array_mut().unwrap().push(json!("new"));
    let s = Session::open(home, session::find(home, home, Some(&id)).unwrap()).unwrap();
    s.prepare_and_trace_request(5, &mut body, "turn").unwrap();
    drop(s);
    assert!(success(home, &[&id, "--verify"]).contains("Verified 5 requests. 1 older"));
    assert_eq!(files(&dir), before);
}

#[test]
fn opening_a_session_upgrades_valid_traces_but_keeps_damaged_ones_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let info = legacy(home).info;
    let dir = home.join("sessions").join(&info.id);
    let path = dir.join("trace.jsonl");
    let before = files(&dir);
    let original = fs::read_to_string(&path).unwrap();
    let corrupt = original.replacen("한글", "edited", 1);
    for bad in [corrupt.as_str(), "{broken"] {
        fs::write(&path, bad).unwrap();
        drop(Session::open(home, info.clone()).unwrap());
        assert!(!run(home, &[&info.id, "--verify"]).status.success());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        assert_eq!(files(&dir), before);
    }
    fs::write(&path, &original).unwrap();
    drop(Session::open(home, info.clone()).unwrap());
    assert_eq!(files(&dir), before);
    assert!(fs::metadata(&path).unwrap().len() < original.len() as u64 / 2);
    drop(Session::open(home, info).unwrap());
    assert_eq!(files(&dir), before);
}

#[test]
fn image_digests_are_checked_without_inlining_blobs_into_the_converted_log() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut s = legacy(home);
    let url = concat!("data:image/png;base64,", include_str!("fixtures/pixel.b64"));
    s.items = vec![json!({"role":"user","content":[{"type":"input_image","image_url":url}]})];
    s.save().unwrap();
    let mut wire = json!({"input":s.items});
    s.prepare_and_trace_request(5, &mut wire, "turn").unwrap();
    assert_eq!(wire["input"][0]["content"][0]["image_url"], url);
    let id = s.info.id.clone();
    let dir = s.dir.clone();
    drop(s);
    let trace = dir.join("trace.jsonl");
    let original = fs::read(&trace).unwrap();
    let before = files(&dir);
    let blobs = dir.join("image-blobs");
    let missing = dir.join("held-images");
    fs::rename(&blobs, &missing).unwrap();
    let without_images = files(&dir);
    assert!(!run(home, &[&id, "--verify"]).status.success());
    assert_eq!(files(&dir), without_images);
    assert_eq!(fs::read(&trace).unwrap(), original);
    fs::rename(missing, blobs).unwrap();
    success(home, &[&id, "--verify"]);
    assert_eq!(files(&dir), before);
    let compact = fs::read_to_string(trace).unwrap();
    assert!(compact.contains("freehand-image:") && !compact.contains(url));
    assert!(success(home, &[&id, "--request", "6"]).contains(url));
}

#[test]
fn no_manual_switch_or_automatic_replacement_of_symlinked_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = legacy(home);
    let id = s.info.id.clone();
    let dir = s.dir.clone();
    drop(s);
    let before = files(&dir);
    for args in [
        vec!["--compact", "--all", &id],
        vec!["--compact", "--verify", &id],
        vec!["--dry-run", &id],
    ] {
        assert_eq!(run(home, &args).status.code(), Some(2));
    }
    assert_eq!(files(&dir), before);
    #[cfg(unix)]
    {
        let path = dir.join("trace.jsonl");
        let target = home.join("outside");
        fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        success(home, &[&id, "--verify"]);
        assert!(path.is_symlink());
        assert_eq!(files(&dir), before);
    }
}

#[test]
fn large_trace_conversion_waits_for_trace_access_and_preserves_every_event() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = legacy(home);
    s.trace(&json!({"type":"response", "text":"x".repeat(1_100_000)}))
        .unwrap();
    let path = s.dir.join("trace.jsonl");
    let original = fs::read(&path).unwrap();
    let expected = success(home, &[&s.info.id]);
    let info = s.info.clone();
    drop(s);
    drop(Session::open(home, info.clone()).unwrap());
    assert!(fs::read(&path).unwrap() == original);
    assert!(success(home, &[&info.id]) == expected);
    let converted = fs::read(&path).unwrap();
    assert!(converted.len() < original.len());
    drop(Session::open(home, info.clone()).unwrap());
    assert!(success(home, &[&info.id]) == expected);
    assert!(fs::read(&path).unwrap() == converted);
}

#[test]
fn unchanged_trace_skips_conversion_but_replacement_and_damage_are_not_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = legacy(home);
    let path = s.dir.join("trace.jsonl");
    let original = fs::read(&path).unwrap();
    let info = s.info.clone();
    let stamp = home.join("resume-cache").join(format!("{}.trace", info.id));
    drop(s);
    let open = || drop(Session::open(home, info.clone()).unwrap());
    open();
    let converted = fs::read(&path).unwrap();
    assert!(converted.len() < original.len());
    let checked = fs::metadata(&stamp).unwrap().modified().unwrap();
    open();
    assert_eq!(fs::metadata(&stamp).unwrap().modified().unwrap(), checked);
    fs::write(&path, b"{broken").unwrap();
    open();
    assert!(!run(home, &[&info.id, "--verify"]).status.success());
    assert_eq!(fs::metadata(&stamp).unwrap().modified().unwrap(), checked);
    session::write_atomic(&path, &original).unwrap();
    open();
    assert!(fs::read(&path).unwrap() == converted);
}
