//! Session storage compatibility and local performance measurements. All data lives in a temporary home.
use frabhand::{
    config::Config,
    session::{self, Session},
};
use serde_json::{Value, json};
use std::{fs, hint::black_box, io::Write, path::Path, process::Command, time::Instant};

fn new_session(home: &Path) -> Session {
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    Session::create(home, home.to_owned(), cfg).unwrap()
}

fn metadata(home: &Path, id: &str, cwd: &Path, updated: usize) {
    let dir = home.join("sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let info = json!({"id":id,"cwd":cwd,"created":1,"updated":updated,"status":"done","calls":0});
    fs::write(dir.join("session.json"), info.to_string()).unwrap();
}

fn measure<T>(label: &str, iterations: u32, mut action: impl FnMut() -> T) {
    black_box(action());
    let mut times = [0; 11];
    for elapsed in &mut times {
        let start = Instant::now();
        for _ in 0..iterations {
            black_box(action());
        }
        *elapsed = start.elapsed().as_nanos() / u128::from(iterations);
    }
    times.sort_unstable();
    println!("{label}: {} ns", times[5]);
}

#[test]
#[ignore = "manual release benchmark; run alone with --ignored --nocapture"]
fn measure_session_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut s = new_session(home);
    let id = s.info.id.clone();
    for index in 1..512 {
        metadata(home, &format!("1700000000-{index:032x}"), home, index);
    }
    for (kind, key) in [("exact", id.as_str()), ("prefix", &id[..22])] {
        measure(kind, 4, || {
            let row = session::find(home, home, Some(key)).unwrap();
            assert_eq!(row.id, id);
        });
    }
    let text = "한글 output sample\n".repeat(24);
    s.items = (0..2048)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            json!({"role":role,"content":[{"type":"text","text":text}]})
        })
        .collect();
    let mut body = json!({"model":"example","messages":s.items});
    println!(
        "request bytes: {}",
        serde_json::to_vec(&body).unwrap().len()
    );
    measure("save", 1, || s.save().unwrap());
    measure("request_trace", 1, || {
        s.prepare_and_trace_request(1, &mut body, "turn").unwrap()
    });
    let info = s.info.clone();
    drop(s);
    measure("open", 1, || Session::open(home, info.clone()).unwrap());
}

#[test]
#[ignore = "manual release benchmark; isolated CLI and synthetic trace"]
fn measure_trace_stats() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let home = root.join("app");
    let s = new_session(&home);
    let item = json!({"role":"user","content":"한글 sample\n".repeat(24)});
    let request = json!({"type":"request","body":{"messages":vec![item; 1024]}}).to_string();
    let response = json!({"type":"response","model":"local","usage":{"input_tokens":123}});
    let mut trace = fs::File::create(s.dir.join("trace.jsonl")).unwrap();
    for _ in 0..64 {
        writeln!(trace, "{request}\n{response}").unwrap();
    }
    println!("trace bytes: {}", trace.metadata().unwrap().len());
    drop(trace);
    drop(s);
    measure("stats CLI", 1, || {
        let result = Command::new(env!("CARGO_BIN_EXE_frabhand"))
            .current_dir(&home)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("FRABHAND_HOME", &home)
            .args(["stats", "--all"])
            .output()
            .unwrap();
        assert!(result.status.success());
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["input_tokens"], 64 * 123);
    });
}

#[test]
fn lookup_prefers_exact_ids_and_only_counts_valid_directories() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let other = home.join("elsewhere");
    metadata(home, "a", &other, 1);
    metadata(home, "abc", home, 2);
    metadata(home, "abd", home, 3);
    metadata(home, "abx-bad", home, 4);
    let sessions = home.join("sessions");
    fs::rename(sessions.join("abx-bad"), sessions.join("abc-wrong-id")).unwrap();
    fs::create_dir(sessions.join("abc-invalid")).unwrap();
    fs::write(sessions.join("abc-invalid/session.json"), "{").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(sessions.join("abd"), sessions.join("abc-symlink")).unwrap();
    let find = |prefix| session::find(home, home, Some(prefix)).map(|info| info.id);
    assert_eq!(find("a").unwrap(), "a");
    assert_eq!(find("abc").unwrap(), "abc");
    assert!(
        find("ab")
            .unwrap_err()
            .to_string()
            .contains("more than one")
    );
    assert!(find("abc-").is_err());
    assert!(find("../sessions/a").is_err());
    assert_eq!(session::find(home, home, None).unwrap().id, "abd");
    assert_eq!(session::find(home, &other, None).unwrap().id, "a");
    fs::remove_dir_all(sessions.join("abc")).unwrap();
    assert_eq!(find("ab").unwrap(), "abd");
}

#[test]
fn stored_transcript_and_buffered_trace_keep_legacy_bytes_and_hashes() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let mut s = new_session(root.path());
    let mut body = json!({"content":"\n한글 \"\\🦀".repeat(8192), "extra":[null,0.75,true]});
    s.items = vec![body.clone()];
    s.save().unwrap();
    let old_hash = |v: &Value| format!("{:x}", Sha256::digest(serde_json::to_vec(v).unwrap()));
    assert_eq!(
        serde_json::to_value(&s.info).unwrap()["transcript_hash"],
        old_hash(&json!(s.items))
    );
    let expected = serde_json::to_vec_pretty(&json!({"items":s.items})).unwrap();
    assert_eq!(fs::read(s.dir.join("transcript.json")).unwrap(), expected);
    let path = s.dir.join("trace.jsonl");
    s.prepare_and_trace_request(2, &mut body, "turn").unwrap();
    let request =
        json!({"body":body,"type":"request","purpose":"turn","call":2,"sha256":old_hash(&body)});
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{request}\n"));
    let response = json!({"type":"response","call":2});
    s.trace(&response).unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!("{request}\n{response}\n")
    );
}

#[test]
fn trace_cli_counts_only_requests_and_checks_trailing_records() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = new_session(home);
    let id = s.info.id.clone();
    let file = s.dir.join("trace.jsonl");
    s.trace(&json!({"type":"request","body":{"old":true}}))
        .unwrap();
    s.trace(&json!({"type":"response"})).unwrap();
    s.prepare_and_trace_request(8, &mut json!({"new":true}), "turn")
        .unwrap();
    drop(s);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_frabhand"))
            .current_dir(home)
            .env("FRABHAND_HOME", home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .arg("trace")
            .arg(&id)
            .args(args)
            .output()
            .unwrap()
    };
    let verified = run(&["--verify"]);
    assert!(verified.status.success());
    assert!(String::from_utf8_lossy(&verified.stdout).contains("Verified 1 requests. 1 older"));
    let result = run(&["--request", "2"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        json!({"new":true})
    );
    assert!(!run(&["--request", "0"]).status.success());
    let mut append = fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(append, "{}", json!({"type":"request","sha256":"wrong"})).unwrap();
    let invalid = run(&["--verify"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("request 3 differs"));
    writeln!(append, "{{").unwrap();
    let damaged = run(&["--request", "1"]);
    assert!(!damaged.status.success());
    assert!(damaged.stdout.is_empty());
}

#[test]
fn trace_stores_long_shared_history_once_and_preserves_a_legacy_final_line() {
    let root = tempfile::tempdir().unwrap();
    let s = new_session(root.path());
    let path = s.dir.join("trace.jsonl");
    let legacy = r#"{"type":"request","body":{"old":true}}"#;
    fs::write(&path, legacy).unwrap();
    let mut body = json!({"instructions":"system".repeat(500),"tools":["bash"],"input":[]});
    let mut full_bytes = legacy.len() + 1;
    for call in 1..=50 {
        body["input"].as_array_mut().unwrap().push(json!({
            "type":"function_call_output", "call_id":call, "output":"sample output\n".repeat(800)
        }));
        s.prepare_and_trace_request(call, &mut body, "turn")
            .unwrap();
        let full = json!({"body":body,"type":"request","call":call,"purpose":"turn",
            "sha256":session::fingerprint(&body).unwrap()});
        full_bytes += serde_json::to_vec(&full).unwrap().len() + 1;
    }
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(format!("{legacy}\n").as_bytes()));
    println!(
        "50 requests: {full_bytes} full bytes, {} stored bytes",
        bytes.len()
    );
    assert!(bytes.len() < full_bytes / 10);
    let mut count = 0;
    session::visit_trace(&path, |row| {
        if count > 0 {
            assert_eq!(
                row["body"]["input"].as_array().unwrap(),
                &body["input"].as_array().unwrap()[..count]
            );
        }
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 51);
}

#[test]
fn trace_deltas_round_trip_mixed_logs_retries_edits_and_reopens() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let s = new_session(home);
    let id = s.info.id.clone();
    let path = s.dir.join("trace.jsonl");
    let prefix = "한글 🦀\n".repeat(4096);
    let mut first =
        json!({"input":[prefix,"old"], "instructions":"system", "tools":[1], "remove":1});
    let mut next =
        json!({"input":[prefix,"new"], "instructions":"system", "tools":[2], "added":null});
    let mut chat = json!({"messages":[prefix], "stream":false});
    let mut longer = json!({"messages":[prefix, "more"], "stream":true});
    let response = json!({"type":"response","call":1,"usage":{"input_tokens":7}});
    s.trace(&json!({"type":"request","body":{"legacy":true}}))
        .unwrap();
    s.prepare_and_trace_request(1, &mut first, "turn").unwrap();
    s.trace(&response).unwrap();
    let original = fs::read(&path).unwrap();
    let info = s.info.clone();
    drop(s);
    let s = Session::open(home, info).unwrap();
    s.prepare_and_trace_request(2, &mut next, "turn").unwrap();
    s.trace(&json!({"type":"error","call":2})).unwrap();
    s.prepare_and_trace_request(2, &mut next, "turn").unwrap();
    s.prepare_and_trace_request(3, &mut chat, "turn").unwrap();
    s.prepare_and_trace_request(4, &mut longer, "turn").unwrap();
    s.prepare_and_trace_request(5, &mut chat, "compaction")
        .unwrap();
    s.prepare_and_trace_request(6, &mut json!({"messages":[]}), "turn")
        .unwrap();
    drop(s);
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.as_bytes().starts_with(&original));
    let rows = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows[3]["delta"]["keep"], 1);
    assert_eq!(rows[5]["delta"]["append"], json!([]));
    assert_eq!(rows[6]["body"], chat);
    assert_eq!(rows[7]["delta"]["append"], json!(["more"]));
    assert_eq!(rows[8]["delta"]["keep"], 1);
    assert_eq!(rows[9]["body"], json!({"messages":[]}));
    assert_eq!(raw.matches("🦀").count(), 2 * 4096);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_frabhand"))
            .current_dir(home)
            .env("FRABHAND_HOME", home)
            .arg("trace")
            .arg(&id)
            .args(args)
            .output()
            .unwrap()
    };
    let verified = run(&["--verify"]);
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stderr)
    );
    assert!(String::from_utf8_lossy(&verified.stdout).contains("Verified 7 requests. 1 older"));
    let selected = run(&["--request", "4"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&selected.stdout).unwrap(),
        next
    );
    let full = run(&[]);
    assert!(full.status.success());
    let output: Vec<Value> = serde_json::Deserializer::from_slice(&full.stdout)
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(output.len(), rows.len());
    assert!(output.iter().all(|row| row.get("delta").is_none()));
    assert_eq!(output[2], response);
    assert_eq!(output[3]["body"], next);
    assert_eq!(output[7]["body"], longer);
    assert_eq!(output[8]["body"], chat);
    assert_eq!(output[8]["purpose"], "compaction");
    fs::write(&path, raw.replace("\"keep\":1", "\"keep\":999")).unwrap();
    let invalid = run(&["--request", "1"]);
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    fs::write(&path, raw.replace("\"new\"", "\"tampered\"")).unwrap();
    assert!(!run(&["--verify"]).status.success());
    fs::write(&path, raw.lines().skip(3).collect::<Vec<_>>().join("\n")).unwrap();
    assert!(!run(&["--verify"]).status.success());
}

#[test]
fn interrupted_connection_switch_reopens_with_the_original_history() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = new_session(temp.path());
    let previous = s.config.api_base.clone();
    let mut cfg = s.config.clone();
    cfg.api_base = "http://127.0.0.1:1/v1".into();
    cfg.auth = frabhand::config::Auth::None;
    s.begin_switch(cfg).unwrap();
    let info = s.info.clone();
    drop(s);
    let s = Session::open(temp.path(), info).unwrap();
    assert_eq!(s.config.api_base, previous);
    assert!(!s.dir.join("pending-switch.json").exists());
}

#[test]
fn native_ids_are_checked_against_directory_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let id = "1700000000-12345678901234567890123456789012";
    metadata(home, id, home, 12);
    assert_eq!(session::find(home, home, Some(id)).unwrap().id, id);
    let dir = home.join("sessions").join(id);
    let forged = home.join("sessions").join(id.replace('1', "9"));
    fs::rename(&dir, &forged).unwrap();
    assert!(session::find(home, home, Some(&id.replace('1', "9"))).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(forged, dir).unwrap();
        assert!(session::find(home, home, Some(id)).is_err());
    }
}

#[test]
fn resume_skips_untouched_sessions_but_keeps_explicit_lookup_and_pending_work() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut older = new_session(home);
    older.items.push(json!({"role":"user","content":"hello"}));
    older.save().unwrap();
    let mut empty = new_session(home);
    let id = &empty.info.id;
    assert_eq!(session::list(home, None).unwrap().len(), 2);
    assert_eq!(session::find(home, home, Some(id)).unwrap().id, *id);
    assert_eq!(session::find(home, home, None).unwrap().id, older.info.id);
    assert_eq!(session::resumable(home, None).unwrap().len(), 1);
    empty.info.unfinished = true;
    empty.save().unwrap();
    assert_eq!(session::resumable(home, None).unwrap().len(), 2);
    empty.info.unfinished = false;
    empty.rename("named").unwrap();
    assert_eq!(session::find(home, home, None).unwrap().id, empty.info.id);
    let mut rewound = new_session(home);
    rewound.items.push(json!({"role":"user","content":"first"}));
    rewound
        .rewind_conversation(rewound.plan_rewind(0).unwrap())
        .unwrap();
    assert!(rewound.items.is_empty());
    assert_eq!(session::find(home, home, None).unwrap().id, rewound.info.id);
    assert_eq!(session::resumable(home, None).unwrap().len(), 3);
}

#[test]
fn empty_fork_fails_before_creating_another_session() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let s = new_session(home);
    assert!(s.fork_at(0).is_err());
    assert_eq!(session::list(home, None).unwrap().len(), 1);
    assert!(session::trash_list(home).unwrap().is_empty());
}

#[test]
fn terminal_cleanup_only_trashes_new_untouched_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let create = || {
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        Session::create_terminal(home, home.to_owned(), cfg).unwrap()
    };
    let empty = create();
    let id = empty.info.id.clone();
    assert!(empty.close_terminal());
    assert!(session::list(home, None).unwrap().is_empty());
    assert_eq!(session::trash_list(home).unwrap()[0].id, id);
    session::restore_trashed(home, &id).unwrap();
    let restored = Session::open(home, session::find(home, home, Some(&id)).unwrap()).unwrap();
    assert!(!restored.close_terminal());
    assert!(!new_session(home).close_terminal());
    for reason in [
        "named", "pinned", "pending", "draft", "rewound", "edited", "broken", "sent",
    ] {
        let mut s = create();
        let dir = s.dir.clone();
        match reason {
            "named" => s.rename("keep").unwrap(),
            "pinned" => s.info.pinned = true,
            "pending" => s.info.unfinished = true,
            "draft" => fs::write(dir.join("draft.json"), "{}").unwrap(),
            "rewound" => fs::write(dir.join("conversation-before-rewind.json"), "{}").unwrap(),
            "edited" => fs::write(
                dir.join("transcript.json"),
                r#"{"items":[{"role":"user","content":"hello"}]}"#,
            )
            .unwrap(),
            "broken" => fs::write(dir.join("transcript.json"), "{").unwrap(),
            "sent" => s.items.push(json!({"role":"user","content":"hello"})),
            _ => unreachable!(),
        }
        assert!(!s.close_terminal(), "{reason}");
        assert!(dir.is_dir(), "{reason}");
    }
    assert!(session::trash_list(home).unwrap().is_empty());
}

#[test]
fn malformed_edits_are_preserved_and_only_matching_backups_can_repair_a_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = new_session(tmp.path());
    s.items.push(json!({"role":"user","content":"original"}));
    s.save().unwrap();
    let path = s.dir.join("transcript.json");
    let backup = s.dir.join("transcript.last_good.json");
    let bad = b"{unfinished";
    fs::write(&path, bad).unwrap();
    assert!(s.reload_items().is_err());
    assert_eq!(session::read_items(&s.dir).unwrap(), s.items);
    assert!(s.dir.read_dir().unwrap().flatten().any(|f| {
        f.file_name()
            .to_string_lossy()
            .starts_with("transcript.invalid-")
            && fs::read(f.path()).unwrap() == bad
    }));
    fs::write(&path, b"[1]").unwrap();
    fs::write(&backup, b"[]").unwrap();
    let info = s.info.clone();
    let original = s.items.clone();
    drop(s);
    assert!(Session::open(tmp.path(), info.clone()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"[1]");
    session::write_json(&backup, &original).unwrap();
    let mut s = Session::open(tmp.path(), info).unwrap();
    assert_eq!(s.items, original);
    assert_eq!(session::read_items(&s.dir).unwrap(), original);
    fs::write(&path, br#"[{"role":"user","content":"edited"}]"#).unwrap();
    s.reload_items().unwrap();
    assert_eq!(s.items[0]["content"], "edited");
}

#[test]
fn context_edits_preserve_only_the_display_history_across_resume_copy_and_fork() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = new_session(tmp.path());
    let pair = |n| {
        [
            json!({"role":"user","content":format!("q{n}")}),
            json!({"role":"assistant","content":format!("a{n}")}),
        ]
    };
    let original: Vec<Value> = (1..=4).flat_map(pair).collect();
    s.items = original[..6].to_vec();
    s.save().unwrap();
    let path = s.dir.join("transcript.json");
    // Removing a middle turn must not duplicate the retained suffix in replay.
    let trimmed = [pair(1), pair(3)].concat();
    session::write_json(&path, &trimmed).unwrap();
    s.reload_items().unwrap();
    assert_eq!(s.history_items().unwrap(), trimmed);
    assert_eq!(&*s.replay_items().unwrap(), &original[..6]);
    session::write_json(&path, &pair(3)).unwrap();
    s.reload_items().unwrap();
    s.items.extend(pair(4));
    s.save().unwrap();
    let info = s.info.clone();
    drop(s);
    let mut s = Session::open(tmp.path(), info).unwrap();
    assert_eq!(s.history_items().unwrap(), original[4..]);
    assert_eq!(s.rewind_points().unwrap().len(), 2);
    assert_eq!(session::read_replay_items(&s.dir).unwrap(), original);
    let mut fork = s.fork_at(s.items.len()).unwrap();
    assert_eq!(&*fork.replay_items().unwrap(), &original);
    assert_eq!(fork.history_items().unwrap(), original[4..]);
    s.rewind_conversation(s.plan_rewind(1).unwrap()).unwrap();
    assert_eq!(&*s.replay_items().unwrap(), &original[..6]);
    assert_eq!(s.history_items().unwrap(), pair(3));
    frabhand::context::trim(&mut fork, 1).unwrap();
    assert_eq!(&*fork.replay_items().unwrap(), &original);
    assert_eq!(fork.items, pair(4));
}

#[test]
fn a_rewind_before_a_display_edit_cannot_resurrect_it_in_a_new_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = new_session(tmp.path());
    let question = |n| json!({"role":"user","content":format!("q{n}")});
    s.items = (0..4).map(question).collect();
    s.save().unwrap();
    session::write_json(&s.dir.join("transcript.json"), &s.items[..3].to_vec()).unwrap();
    s.reload_items().unwrap();
    let fork = s.fork_at(1).unwrap();
    assert_eq!(&*fork.replay_items().unwrap(), &[question(0)]);
    s.rewind_conversation(s.plan_rewind(1).unwrap()).unwrap();
    s.items.extend((4..7).map(question));
    s.save().unwrap();
    assert_eq!(&*s.replay_items().unwrap(), &s.items);
}

#[test]
fn rewind_leaves_legacy_recovery_files_untouched_and_does_not_create_new_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for legacy in [false, true] {
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut s = Session::create_terminal(home, home.to_owned(), cfg).unwrap();
        s.items.push(json!({"role":"user", "content":"hello"}));
        s.save().unwrap();
        let path = s.dir.join("conversation-before-rewind.json");
        let previous = br#"{"items":[{"role":"user","content":"earlier"}]}"#;
        if legacy {
            fs::write(&path, previous).unwrap();
        }
        s.rewind_conversation(s.plan_rewind(0).unwrap()).unwrap();
        let id = s.info.id.clone();
        let meta = s.dir.join("session.json");
        assert!(!s.close_terminal());
        if legacy {
            // Older sessions had no rewind flag and relied on the recovery file for visibility.
            let mut info: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
            info.as_object_mut().unwrap().remove("rewound");
            session::write_json(&meta, &info).unwrap();
        }
        let selected = session::find(home, home, None).unwrap();
        assert_eq!(selected.id, id);
        let reopened = Session::open(home, selected).unwrap();
        assert!(reopened.history_items().unwrap().is_empty());
        if legacy {
            assert_eq!(fs::read(path).unwrap(), previous);
        } else {
            assert!(!path.exists());
        }
    }
}
