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
    assert!(err(413, Value::Null).context_full());
    assert!(!err(429, body).context_full());
    assert!(!err(400, json!({"error":{"message":"Bad model path"}})).context_full());
}
