//! Exercise the same provider-native messages used by CLI, ACP and edited transcripts.
use frabhand::{
    config::{Config, Provider},
    image_blobs, provider,
    session::Session,
};
use serde_json::{Value, json};
use std::fs;

const PNG: &[u8] = include_bytes!("fixtures/pixel.png");
const URL: &str = concat!("data:image/png;base64,", include_str!("fixtures/pixel.b64"));

fn session(root: &std::path::Path) -> Session {
    Session::create(
        root,
        root.to_owned(),
        Config::new(Default::default(), Default::default(), false).unwrap(),
    )
    .unwrap()
}

#[test]
fn snapshots_survive_reopen_fork_and_provider_changes_without_duplicating_inline_data() {
    let root = tempfile::tempdir().unwrap();
    let mut s = session(root.path());
    let path = root.path().join("a picture.png");
    fs::write(&path, PNG).unwrap();
    let file = reqwest::Url::from_file_path(&path).unwrap();
    s.items = vec![json!({"type":"message","role":"user","content":[
        {"type":"input_text","text":"compare"},
        {"type":"input_image","image_url":"a picture.png","detail":"low"},
        {"type":"input_image","image_url":file.as_str()},
        {"type":"input_image","image_url":URL}
    ]})];
    s.save().unwrap();
    let blobs = s.dir.join("image-blobs");
    assert_eq!(fs::read_dir(&blobs).unwrap().count(), 1);
    let transcript = fs::read_to_string(s.dir.join("transcript.json")).unwrap();
    assert_eq!(transcript.matches("freehand-image:").count(), 3);
    assert!(!transcript.contains("iVBOR") && !transcript.contains("picture.png"));
    fs::write(
        &path,
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;",
    )
    .unwrap();
    s.items
        .push(json!({"type":"message","role":"user","content":[
            {"type":"input_image","image_url":"a picture.png"}
        ]}));
    s.save().unwrap();
    assert_eq!(fs::read_dir(&blobs).unwrap().count(), 2);
    fs::remove_file(path).unwrap();
    let info = s.info.clone();
    drop(s);
    let s = Session::open(root.path(), info).unwrap();
    let mut copy = s.fork_at(1).unwrap();
    assert_eq!(
        fs::read_dir(copy.dir.join("image-blobs")).unwrap().count(),
        1
    );
    fs::remove_dir_all(blobs).unwrap();
    assert_eq!(copy.turn_item(0).unwrap()["content"][1]["detail"], "low");
    for provider in [
        Provider::OpenaiResponses,
        Provider::Anthropic,
        Provider::OpenaiChat,
        Provider::Copilot,
    ] {
        let mut cfg = copy.config.clone();
        cfg.provider = provider;
        if provider == Provider::Copilot {
            cfg.api_base = frabhand::copilot::BASE.into();
            cfg.api_key_env = "COPILOT_GITHUB_TOKEN".into();
        }
        copy.switch_config(cfg).unwrap();
        let mut body = provider::request(&copy.config, &copy.items, "", "test", false);
        image_blobs::expand_request(&copy.dir, &mut body);
        assert_eq!(
            body.to_string()
                .matches(include_str!("fixtures/pixel.b64"))
                .count(),
            3,
            "{provider:?}"
        );
        assert!(!body.to_string().contains("freehand-image:"));
        assert!(!copy.items[0].to_string().contains("iVBOR"));
    }
}

#[test]
fn bad_images_do_not_replace_text_other_attachments_or_tool_arguments() {
    let root = tempfile::tempdir().unwrap();
    let mut s = session(root.path());
    fs::write(root.path().join("sample"), PNG).unwrap();
    let assistant = json!({"role":"assistant","content":[{"type":"input_image","path":"sample"}]});
    let tool = json!({"type":"function_call","arguments":{"type":"input_image","path":"sample"}});
    s.items = vec![
        assistant.clone(),
        tool.clone(),
        json!({"role":"user","content":[
            {"type":"input_text","text":"sample"},
            {"type":"input_image","image_url":"file://other-host/dir/sample"},
            {"type":"input_image","image_url":"freehand-image:../other"},
            {"type":"input_image","path":"sample"},
            {"type":"input_image","image_url":"https://example.test/p.png"},
            {"type":"input_image","path":"missing"}
        ]}),
    ];
    s.save().unwrap();
    let mut outgoing = s.items.clone();
    image_blobs::expand(&s.dir, &mut outgoing);
    assert_eq!(outgoing[0], assistant);
    assert_eq!(outgoing[1], tool);
    let parts = &outgoing[2]["content"];
    assert_eq!(parts[0]["text"], "sample");
    for i in [1, 2, 5] {
        assert!(
            parts[i]["text"]
                .as_str()
                .unwrap()
                .contains("image not sent")
        );
    }
    assert_eq!(parts[3]["image_url"], URL);
    assert_eq!(parts[4]["image_url"], "https://example.test/p.png");
    let blob = fs::read_dir(s.dir.join("image-blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(
        &blob,
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;",
    )
    .unwrap();
    let mut changed = s.items.clone();
    image_blobs::expand(&s.dir, &mut changed);
    assert!(
        changed[2]["content"][3]["text"]
            .as_str()
            .unwrap()
            .contains("changed")
    );
    fs::remove_file(&blob).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.path().join("sample"), &blob).unwrap();
    let mut missing = s.items.clone();
    image_blobs::expand(&s.dir, &mut missing);
    assert_eq!(missing[2]["content"][3]["type"], "input_text");
}

#[test]
fn nested_anthropic_images_respect_local_file_budget_and_cache_controls() {
    let root = tempfile::tempdir().unwrap();
    let mut s = session(root.path());
    s.config.provider = Provider::Anthropic;
    s.config.runtime.image_max_bytes = Some(1024);
    fs::write(root.path().join("big"), PNG.repeat(129)).unwrap();
    fs::write(root.path().join("small"), PNG).unwrap();
    s.items = vec![
        json!({"role":"user","content":[{"type":"tool_result","content":[
            {"type":"image","source":{"type":"url","url":"big"}},
            {"type":"image","path":"small","cache_control":{"type":"ephemeral"}}
        ]}]}),
    ];
    s.save().unwrap();
    let mut items: Vec<Value> = s.items.clone();
    image_blobs::expand(&s.dir, &mut items);
    let parts = &items[0]["content"][0]["content"];
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(
        parts[1]["source"]["data"],
        include_str!("fixtures/pixel.b64")
    );
    assert_eq!(parts[1]["cache_control"]["type"], "ephemeral");
}
