//! Use synthetic Codex and Claude Code logs so usage aggregation can distinguish cumulative
//! snapshots, duplicate messages, and damaged rows without reading personal history.

use serde_json::{Value, json};
use std::{fs, io::Write, path::Path, process::Command, time::SystemTime};

fn fixture(home: &Path, name: &str, rows: &[Value]) {
    let path = home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

fn stats(root: &Path, options: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_frabhand"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("FRABHAND_HOME", root.join("freehand"))
        .arg("stats")
        .args(options)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn group<'a>(report: &'a Value, tool: &str, model: &str) -> &'a Value {
    report["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["tool"] == tool && row["model"] == model)
        .unwrap_or_else(|| panic!("missing {tool}/{model} in {report}"))
}

fn event(info: Value) -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":info}})
}

#[test]
fn codex_rollouts_use_last_nonempty_total_and_base_pricing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cwd = ".codex/sessions/2026/12/11";
    let model = "gateway/gw-gpt-6.2-sol";
    let rows = [
        json!({"type":"turn_context","payload":{"model":model}}),
        event(json!(null)),
        event(json!({})),
        event(json!({"total_token_usage":{"input_tokens":10,"output_tokens":5}})),
        event(
            json!({"total_token_usage":{"input_tokens":400000,"cached_input_tokens":100000,
            "cache_write_input_tokens":20000,"output_tokens":1000}}),
        ),
        event(json!({"last_token_usage":{"output_tokens":1}})),
        event(json!({"total_token_usage":{}})),
    ];
    fixture(
        root,
        &format!("{cwd}/more/deep/levels/rollout-one.jsonl"),
        &rows,
    );
    fixture(root, &format!("{cwd}/other-one.jsonl"), &rows);
    let old = format!("{cwd}/rollout-old.jsonl");
    fixture(root, &old, &rows);
    fs::OpenOptions::new()
        .write(true)
        .open(root.join(old))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();

    let data = stats(root, &["--by-model", "--days", "1"]);
    let row = group(&data, "Codex", model);
    assert_eq!(row["sessions"], 1);
    let u = &row["usage"];
    assert_eq!(u["calls"], 4);
    assert_eq!(u["input_tokens"], 400000);
    assert_eq!(u["cached_tokens"], 100000);
    assert_eq!(u["cache_write_tokens"], 20000);
    assert_eq!(u["output_tokens"], 1000);
    // Rollout totals can span many small calls. Do not price them as one long-context call.
    let expected = 280000.0 * 2e-6 + 100000.0 * 1e-7 + 20000.0 * 2.5e-6 + 1000.0 * 1e-5;
    assert!((u["cost_usd"].as_f64().unwrap() - expected).abs() < 1e-10);
    assert_eq!(u["unpriced_calls"], 0);
    assert_eq!(data["input_tokens"], 0); // backwards compatible: top-level counts are frabhand-only
}

#[test]
fn claude_costs_deduplication_and_grouping_follow_the_session_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("freehand")).unwrap();
    fs::write(
        root.join("freehand/models.json"),
        json!({"models":{"custom":{"pricing":{"input":0.01,"cached_input":0.002,"output":0.03}}}})
            .to_string(),
    )
    .unwrap();
    let model = "vendor/custom";
    let message = json!({"type":"assistant","requestId":"r","message":{"id":"m","model":model,
        "usage":{"input_tokens":10,"cache_read_input_tokens":3,"cache_creation_input_tokens":2,"output_tokens":4}}});
    let unknown =
        json!({"type":"assistant","message":{"model":"new-model","usage":{"input_tokens":100}}});
    let rows = [
        message.clone(),
        message.clone(),
        unknown.clone(),
        unknown.clone(),
    ];
    fixture(root, ".claude/projects/demo/a.jsonl", &rows);
    fixture(
        root,
        ".claude/projects/demo/b.jsonl",
        &[message.clone(), message.clone()],
    );
    fixture(
        root,
        ".claude/projects/unrelated.jsonl",
        std::slice::from_ref(&message),
    );
    fixture(
        root,
        ".claude/projects/demo/cache/extra.jsonl",
        std::slice::from_ref(&message),
    );
    let data = stats(root, &["--by-model"]);
    let priced = group(&data, "Claude Code", model);
    assert_eq!(priced["sessions"], 2);
    let u = &priced["usage"];
    assert_eq!(u["calls"], 2);
    assert_eq!(u["input_tokens"], 30);
    assert_eq!(u["cached_tokens"], 6);
    assert_eq!(u["cache_write_tokens"], 4);
    assert_eq!(u["output_tokens"], 8);
    assert!((u["cost_usd"].as_f64().unwrap() - 0.492).abs() < 1e-10);
    assert_eq!(u["unpriced_calls"], 0);
    let unknown = group(&data, "Claude Code", "new-model");
    assert_eq!(unknown["usage"]["calls"], 1);
    assert_eq!(unknown["usage"]["unpriced_calls"], 1);
    assert_eq!(unknown["usage"]["cost_usd"], 0.0);
    let combined = stats(root, &[]);
    let combined = group(&combined, "Claude Code", "");
    assert_eq!(combined["sessions"], 2);
    assert_eq!(combined["usage"]["calls"], 3);
    assert_eq!(combined["usage"]["input_tokens"], 130);
}

#[test]
fn corrupt_text_in_a_jsonl_file_does_not_hide_later_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(".codex/sessions/rollout-corruption.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(b"not-json\xff\n").unwrap();
    // The malformed bytes in a display-only field should not drop the valid model metadata either.
    f.write_all(
        b"{\"type\":\"turn_context\",\"note\":\"\xff\",\"payload\":{\"model\":\"gpt-6.2-sol\"}}\n",
    )
    .unwrap();
    writeln!(
        f,
        "{}",
        event(json!({"total_token_usage":{"input_tokens":42}}))
    )
    .unwrap();
    drop(f);

    let data = stats(root, &["--by-model"]);
    let model = group(&data, "Codex", "gpt-6.2-sol");
    assert_eq!(model["usage"]["input_tokens"], 42);
    assert_eq!(model["usage"]["unpriced_calls"], 0);
}

#[test]
fn native_stats_ignore_large_bodies_and_preserve_legacy_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("freehand");
    let s = frabhand::session::Session::create(
        &home,
        dir.path().canonicalize().unwrap(),
        frabhand::config::Config::new(Default::default(), Default::default(), false).unwrap(),
    )
    .unwrap();
    let file = s.dir.join("trace.jsonl");
    let model = s.config.model.clone();
    drop(s);
    let ignored =
        json!({"type":"response", "usage":{"input_tokens":99},"text":"한글\n".repeat(30000)});
    let mut f = fs::File::create(file).unwrap();
    for row in [
        json!({"type":"request","body":ignored}),
        json!({"type":"response","output":ignored,"accounting":{"calls":1,"input_tokens":10},
            "usage":{"input_tokens":800}}),
        json!({"type":"response","time":1,"usage":{"input_tokens":900}}),
        json!(["response", null, null, null, {"input_tokens":444}]),
    ] {
        writeln!(f, "{row}").unwrap();
    }
    writeln!(f, "not JSON").unwrap();
    writeln!(
        f,
        "{}",
        json!({"type":"response","accounting":false,"usage":{"prompt_tokens":7}})
    )
    .unwrap();
    drop(f);
    let report = stats(dir.path(), &["--by-model", "--days", "1", "--all"]);
    assert_eq!(report["input_tokens"], 17);
    assert_eq!(group(&report, "Freehand", &model)["usage"]["calls"], 2);
}

#[test]
fn external_windows_use_event_dates_and_the_model_at_each_increment() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = jiff::Timestamp::now();
    let old = jiff::Timestamp::from_second(now.as_second() - 7 * 86400).unwrap();
    let mut codex = vec![];
    let mut claude = vec![];
    for (time, model, total, n) in [(old, "first", 1000, 1000), (now, "second", 1025, 25)] {
        codex.push(json!({"type":"turn_context","payload":{"model":model}}));
        let mut row = event(
            json!({"total_token_usage":{"input_tokens":total,"cached_input_tokens":total/5,
            "output_tokens":total/5,"reasoning_output_tokens":total/5}}),
        );
        row["timestamp"] = json!(time.to_string());
        codex.push(row);
        claude.push(
            json!({"timestamp":time.to_string(),"type":"assistant","message":{"model":model,
            "usage":{"input_tokens":n}}}),
        );
    }
    fixture(root, ".codex/sessions/rollout-two.jsonl", &codex);
    fixture(root, ".claude/projects/demo/a.jsonl", &claude);
    let recent = stats(root, &["--by-model", "--days", "1"]);
    let all = stats(root, &["--by-model", "--days", "10"]);
    assert_eq!(recent["groups"].as_array().unwrap().len(), 2);
    for tool in ["Codex", "Claude Code"] {
        assert_eq!(group(&all, tool, "first")["usage"]["input_tokens"], 1000);
        for report in [&all, &recent] {
            let usage = &group(report, tool, "second")["usage"];
            assert_eq!(usage["input_tokens"], 25);
            assert_eq!(usage["calls"], 1);
        }
    }
    let usage = &group(&recent, "Codex", "second")["usage"];
    assert_eq!(usage["cached_tokens"], 5);
    assert_eq!(usage["output_tokens"], 5);
    assert_eq!(usage["reasoning_tokens"], 5);
}
