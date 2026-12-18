//! An edit acts on completed tool exchanges, not on individual JSON records.
use frabhand::{
    config::{Config, Provider, Settings},
    session::{self, Session},
};
use serde_json::{Value, json};
use std::path::Path;

fn create(home: &Path, provider: Provider, items: &[Value]) -> Session {
    let settings = Settings {
        provider: Some(provider),
        ..Default::default()
    };
    let cfg = Config::new(settings, Settings::default(), false).unwrap();
    let mut s = Session::create(home, home.to_owned(), cfg).unwrap();
    s.items = items.to_vec();
    s.save().unwrap();
    s
}

fn edit(s: &mut Session, edited: &[Value], expected: &[Value]) {
    let original = s.items.clone();
    session::write_json(&s.dir.join("transcript.json"), &edited).unwrap();
    s.reload_items().unwrap();
    assert_eq!(s.items, expected);
    assert_eq!(session::read_items(&s.dir).unwrap(), expected);
    assert_eq!(&*s.replay_items().unwrap(), original);
    s.reload_items().unwrap();
    assert_eq!(s.items, expected);
}

fn call(id: &str) -> Value {
    json!({"type":"function_call","call_id":id,"name":"bash","arguments":"{}"})
}
fn output(id: &str) -> Value {
    json!({"type":"function_call_output","call_id":id,"output":"result"})
}

#[test]
fn deleting_either_half_removes_only_its_pair_and_allows_summaries() {
    let tmp = tempfile::tempdir().unwrap();
    let text = json!({"role":"assistant","content":"summary"});
    let original = [
        call("1"),
        text.clone(),
        call("2"),
        call("3"),
        output("3"),
        output("1"),
        output("2"),
    ];
    let mut s = create(tmp.path(), Provider::OpenaiResponses, &original);
    let mut summary = output("3");
    summary["output"] = json!("shortened");
    let edited = [
        text.clone(),
        call("2"),
        call("3"),
        summary.clone(),
        output("1"),
    ];
    edit(&mut s, &edited, &[text, call("3"), summary]);
}

#[test]
fn reopen_normalizes_external_edits_before_repair_and_keeps_display_history() {
    let tmp = tempfile::tempdir().unwrap();
    let original = [call("1"), output("1"), call("2"), output("2")];
    let s = create(tmp.path(), Provider::OpenaiResponses, &original);
    session::write_json(&s.dir.join("transcript.last_good.json"), &original).unwrap();
    session::write_json(&s.dir.join("transcript.json"), &[output("1"), call("2")]).unwrap();
    let info = s.info.clone();
    drop(s);
    let mut s = Session::open(tmp.path(), info).unwrap();
    assert!(s.items.is_empty());
    assert!(session::read_items(&s.dir).unwrap().is_empty());
    s.save().unwrap();
    assert_eq!(session::read_replay_items(&s.dir).unwrap(), original);
}

#[test]
fn genuinely_interrupted_calls_still_get_the_interruption_result() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = create(
        tmp.path(),
        Provider::OpenaiResponses,
        &[call("1"), output("1"), call("pending")],
    );
    edit(&mut s, &[output("1"), call("pending")], &[call("pending")]);
    frabhand::provider::repair(s.config.provider, &mut s.items);
    assert_eq!(s.items[1]["call_id"], "pending");
    assert!(
        s.items[1]["output"]
            .as_str()
            .unwrap()
            .contains("interrupted")
    );
}

#[test]
fn nested_chat_calls_preserve_text_and_parallel_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    for provider in [Provider::OpenaiChat, Provider::Copilot] {
        let message = |ids: &[&str]| {
            json!({"role":"assistant","content":"keep",
            "tool_calls":ids.iter().map(|id|json!({"id":id})).collect::<Vec<_>>()})
        };
        let result = |id: &str| json!({"role":"tool","tool_call_id":id,"content":"output"});
        let mut s = create(
            tmp.path(),
            provider,
            &[
                message(&["a", "b", "c"]),
                result("a"),
                result("b"),
                result("c"),
            ],
        );
        edit(
            &mut s,
            &[message(&["b", "c"]), result("a"), result("c")],
            &[message(&["c"]), result("c")],
        );
    }
}

#[test]
fn anthropic_mixed_blocks_retain_non_tool_content() {
    let tmp = tempfile::tempdir().unwrap();
    let text = json!({"type":"text","text":"keep"});
    let a = json!({"type":"tool_use","id":"a"});
    let b = json!({"type":"tool_use","id":"b"});
    let ra = json!({"type":"tool_result","tool_use_id":"a"});
    let rb = json!({"type":"tool_result","tool_use_id":"b"});
    let c = json!({"type":"tool_use","id":"c"});
    let rc = json!({"type":"tool_result","tool_use_id":"c"});
    let msg = |role: &str, parts: Value| json!({"role":role,"content":parts});
    let mut s = create(
        tmp.path(),
        Provider::Anthropic,
        &[
            msg("assistant", json!([text, a, b, c])),
            msg("user", json!([ra, rb, rc, text])),
        ],
    );
    edit(
        &mut s,
        &[
            msg("assistant", json!([text, b, c])),
            msg("user", json!([ra, rc, text])),
        ],
        &[
            msg("assistant", json!([text, c])),
            msg("user", json!([rc, text])),
        ],
    );
    frabhand::provider::repair(s.config.provider, &mut s.items);
    assert_eq!(s.items.len(), 2);
}

#[test]
fn duplicate_or_early_results_cannot_claim_a_later_call() {
    let tmp = tempfile::tempdir().unwrap();
    let original = [call("a"), output("a")];
    let mut s = create(tmp.path(), Provider::OpenaiResponses, &original);
    let extra = json!({"type":"function_call_output","call_id":"a","output":"extra"});
    edit(
        &mut s,
        &[extra.clone(), call("a"), output("a"), extra],
        &original,
    );
}

#[test]
fn removing_the_only_nested_call_drops_an_empty_envelope_but_retains_text() {
    let tmp = tempfile::tempdir().unwrap();
    for provider in [Provider::OpenaiChat, Provider::Copilot, Provider::Anthropic] {
        let (empty, mixed, expected) = if provider == Provider::Anthropic {
            let text = json!({"type":"text","text":"keep"});
            (
                json!({"role":"assistant","content":[{"type":"tool_use","id":"a"}]}),
                json!({"role":"assistant","content":[text,{"type":"tool_use","id":"b"}]}),
                json!({"role":"assistant","content":[text]}),
            )
        } else {
            (
                json!({"role":"assistant","content":null,"tool_calls":[{"id":"a"}]}),
                json!({"role":"assistant","content":"keep","tool_calls":[{"id":"b"}]}),
                json!({"role":"assistant","content":"keep"}),
            )
        };
        let mut s = create(
            tmp.path(),
            provider,
            &[
                empty.clone(),
                frabhand::provider::tool_result(provider, "a", "done"),
                mixed.clone(),
                frabhand::provider::tool_result(provider, "b", "done"),
            ],
        );
        edit(&mut s, &[empty, mixed], &[expected]);
    }
}
