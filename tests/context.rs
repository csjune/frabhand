//! Check context trimming, restoration, and rewind against persisted sessions. Tool-call pairs
//! must survive archive boundaries even after the active provider changes.

use frabhand::{
    config::{Config, Provider, Settings},
    context,
    provider::ApiError,
    session::Session,
};
use serde_json::{Value, json};

#[test]
fn trim_keeps_complete_tool_roundtrips_and_requires_unchanged_context_to_restore() {
    let root = tempfile::tempdir().unwrap();
    let cfg = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let mut session = Session::create(root.path(), root.path().to_owned(), cfg).unwrap();
    let user = |text: &str| json!({"role":"user","content":[{"type":"input_text","text":text}]});
    let old = vec![
        user("old"),
        json!({"type":"function_call","call_id":"old_call"}),
        json!({"type":"function_call_output","call_id":"old_call","output":"finished"}),
        user("new"),
        json!({"type":"function_call","call_id":"new_call"}),
        json!({"type":"function_call_output","call_id":"new_call","output":"finished"}),
    ];
    session.items = old.clone();
    session.save().unwrap();
    let trim = context::trim(&mut session, 1).unwrap();
    let archive = trim["archive"].as_str().unwrap();
    assert_eq!(session.items, old[3..]);
    assert_eq!(session.history_items().unwrap(), old);
    let fork = session.fork_at(session.items.len()).unwrap();
    assert_eq!(fork.history_items().unwrap(), old);
    context::restore(&mut session, archive).unwrap();
    assert_eq!(session.items, old);
    assert_eq!(session.history_items().unwrap(), old);
    let again = context::trim(&mut session, 1).unwrap();
    session.items.push(user("later"));
    session.save().unwrap();
    assert!(context::restore(&mut session, again["archive"].as_str().unwrap()).is_err());
    assert_eq!(session.items.last(), Some(&user("later")));
}

#[test]
fn trim_can_be_restored_after_switching_a_native_session_provider() {
    let home = tempfile::tempdir().unwrap();
    let initial = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let mut session = Session::create(home.path(), home.path().to_owned(), initial).unwrap();
    let original: Vec<_> = ["First question", "Second question"]
        .into_iter()
        .map(|text| frabhand::provider::user_body(Provider::OpenaiResponses, text, &[]))
        .collect();
    session.items = original.clone();
    session.save().unwrap();
    let trimmed = context::trim(&mut session, 1).unwrap();
    let settings = Settings {
        provider: Some(Provider::Anthropic),
        ..Settings::default()
    };
    let changed = session.config.with_overrides(settings).unwrap();
    session.switch_config(changed).unwrap();
    context::restore(&mut session, trimmed["archive"].as_str().unwrap()).unwrap();
    assert_eq!(
        session.items,
        frabhand::provider::convert(&original, Provider::OpenaiResponses, Provider::Anthropic)
            .unwrap()
    );
}

#[test]
fn rewind_into_an_archive_keeps_only_earlier_history_across_resume() {
    let root = tempfile::tempdir().unwrap();
    let cfg = Config::new(Settings::default(), Settings::default(), false).unwrap();
    let mut session = Session::create(root.path(), root.path().to_owned(), cfg).unwrap();
    let source = session.config.provider;
    let user = |text| frabhand::provider::user_body(source, text, &[]);
    let first = vec![
        user("same question"),
        json!({"type":"function_call","call_id":"call","name":"bash","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call","output":"finished"}),
    ];
    let mut history = first.clone();
    history.extend([
        user("second"),
        user("same question"),
        user("fourth"),
        user("fifth"),
    ]);
    session.items = history[..5].to_vec();
    session.save().unwrap();
    context::trim(&mut session, 1).unwrap();
    session.items.extend(history[5..].iter().cloned());
    session.save().unwrap();
    context::trim(&mut session, 1).unwrap();
    let changed = session
        .config
        .with_overrides(Settings {
            provider: Some(Provider::Anthropic),
            ..Settings::default()
        })
        .unwrap();
    session.switch_config(changed).unwrap();
    let display = session.history_items().unwrap();
    assert_eq!(
        session
            .rewind_points()
            .unwrap()
            .iter()
            .map(|row| row["archived"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!(true),
            json!(true),
            json!(true),
            json!(true),
            json!(false)
        ]
    );

    assert!(session.plan_rewind(5).is_err());
    session
        .rewind_conversation(session.plan_rewind(3).unwrap())
        .unwrap();
    let rewound = session.history_items().unwrap();
    assert_eq!(&rewound[..4], &display[..4]);
    assert_eq!(&rewound[4..], session.items);
    assert_eq!(
        session.items,
        frabhand::provider::convert(&[user("same question")], source, Provider::Anthropic).unwrap()
    );
    let selected = session.info.clone();
    drop(session);
    let mut session = Session::open(root.path(), selected).unwrap();
    assert_eq!(session.history_items().unwrap(), rewound);

    session
        .rewind_conversation(session.plan_rewind(1).unwrap())
        .unwrap();
    assert_eq!(
        session.items,
        frabhand::provider::convert(&first, source, Provider::Anthropic).unwrap()
    );
    session.items.push(frabhand::provider::user_body(
        Provider::Anthropic,
        "new branch",
        &[],
    ));
    session.save().unwrap();
    let history = session.history_items().unwrap();
    assert_eq!(history, session.items);
    assert!(!session.dir.join("conversation-before-rewind.json").exists());
}

#[test]
fn context_errors_are_distinguished_from_rate_limits() {
    let body = json!({"error":{"code":"context_length_exceeded"}});
    let err = |status: u16, body: Value| ApiError {
        status,
        body,
        retry_after: None,
    };
    assert!(err(400, body.clone()).context_full());
    assert!(!err(413, Value::Null).context_full());
    assert!(err(413, body.clone()).context_full());
    assert!(err(413, json!({"code":"copilot_prompt_limit"})).context_full());
    assert!(err(503, json!({"message":"Maximum context length exceeded"})).context_full());
    assert!(!err(429, body).context_full());
    assert!(!err(400, json!({"error":{"message":"Bad model path"}})).context_full());
}

#[test]
fn an_older_trim_cannot_discard_a_later_identical_exchange() {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
    let turn = |text| {
        [
            json!({"role":"user","content":text}),
            json!({"role":"assistant","content":"same"}),
        ]
    };
    s.items = [turn("first"), turn("repeat")].concat();
    s.save().unwrap();
    let first = context::trim(&mut s, 1).unwrap();
    s.items.extend(turn("later"));
    s.items.extend(turn("repeat"));
    s.save().unwrap();
    let expected = s.history_items().unwrap();
    let latest = context::trim(&mut s, 1).unwrap();
    let archive = first["archive"].as_str().unwrap();
    assert!(context::restore(&mut s, archive).is_err());
    assert_eq!(s.history_items().unwrap(), expected);
    assert_eq!(
        frabhand::session::read_replay_items(&s.dir).unwrap(),
        expected
    );
    context::restore(&mut s, latest["archive"].as_str().unwrap()).unwrap();
    assert_eq!(s.history_items().unwrap(), expected);
    assert!(context::restore(&mut s, archive).is_err());
}

#[test]
fn damaged_archives_cannot_replace_the_live_conversation_or_forge_exports() {
    use std::fs;
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
    let mut s = Session::create(home.path(), home.path().to_owned(), cfg).unwrap();
    let original = vec![
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":"first reply"}),
        json!({"role":"user","content":"keep"}),
    ];
    s.items = original.clone();
    s.save().unwrap();
    let trim = context::trim(&mut s, 1).unwrap();
    let id = trim["archive"].as_str().unwrap();
    let path = s.dir.join("context-archives").join(format!("{id}.json"));
    let archive: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(archive["sha256"].as_str().unwrap().len(), 64);
    let files = ["session.json", "transcript.json", "trace.jsonl"];
    let saved = || files.map(|name| fs::read(s.dir.join(name)).unwrap());
    let before = saved();
    let mut legacy = archive.clone();
    legacy.as_object_mut().unwrap().remove("sha256");
    legacy.as_object_mut().unwrap().remove("version");
    // Structural checks also protect pre-checksum archives.
    for base in [&archive, &legacy] {
        for (field, value) in [
            ("cut", Value::Null),
            ("cut", json!(0)),
            ("cut", json!(4)),
            ("cut", json!(1)),
            ("previous", json!(["unrelated"])),
            ("items", json!([])),
            (
                "items",
                json!([original[0],original[1],{"role":"user","content":"changed"}]),
            ),
        ] {
            let mut broken = base.clone();
            broken[field] = value;
            fs::write(&path, serde_json::to_vec(&broken).unwrap()).unwrap();
            assert!(s.history_items().is_err());
            assert!(s.plan_rewind(0).is_err());
            assert!(context::restore(&mut s, id).is_err());
            assert_eq!(s.items, original[2..]);
            assert_eq!(
                before,
                files.map(|name| fs::read(s.dir.join(name)).unwrap())
            );
        }
    }
    for key in ["items", "status", "checksum", "missing"] {
        let mut damaged = archive.clone();
        match key {
            "items" => damaged["items"][0]["content"] = json!("wrong archived text"),
            "status" => damaged[key] = json!("interrupted"),
            "checksum" => damaged["sha256"] = json!("0".repeat(64)),
            _ => {
                damaged.as_object_mut().unwrap().remove("sha256");
            }
        }
        fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
        assert!(s.replay_items().is_err());
        assert!(context::restore(&mut s, id).is_err());
        assert_eq!(s.items, original[2..]);
    }
    fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(s.history_items().unwrap(), original);
    context::restore(&mut s, id).unwrap();
    assert_eq!(s.items, original);
}
