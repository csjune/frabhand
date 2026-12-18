//! Rewind the conversation and return the selected user message to the draft.

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use frabhand::session::Session;
use std::io::Write;
use tempfile::NamedTempFile;

pub struct Rewind {
    pub message: String,
    pub draft: Option<(String, Vec<NamedTempFile>)>,
}

pub fn rewind(session: &mut Session, turn: usize) -> Result<Rewind> {
    let (plan, text, files) = prepare_conversation(session, turn)?;
    session.rewind_conversation(plan)?;
    Ok(Rewind {
        message: "Rewound to before the selected message.".into(),
        draft: Some((text, files)),
    })
}

fn image_parts(item: &serde_json::Value) -> impl Iterator<Item = (&str, &str)> {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let url = block["image_url"]
                .as_str()
                .or_else(|| block["image_url"]["url"].as_str());
            let (mime, data) = url
                .and_then(|url| url.strip_prefix("data:")?.split_once(";base64,"))
                .or_else(|| {
                    Some((
                        block["source"]["media_type"].as_str()?,
                        block["source"]["data"].as_str()?,
                    ))
                })?;
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
            .then_some((mime, data))
        })
}

fn prepare_conversation(
    session: &Session,
    turn: usize,
) -> Result<(
    frabhand::session::ConversationRewind,
    String,
    Vec<NamedTempFile>,
)> {
    let plan = session.plan_rewind(turn)?;
    let item = session.turn_item(turn)?;
    let mut files = Vec::new();
    for (mime, data) in image_parts(&item) {
        let extension = match mime {
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            _ => continue,
        };
        let mut file = tempfile::Builder::new().suffix(extension).tempfile()?;
        file.write_all(&STANDARD.decode(data)?)?;
        files.push(file);
    }
    Ok((plan, Session::turn_text(&item), files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use frabhand::{config::Config, context};
    use serde_json::json;

    #[test]
    fn archived_rewind_preserves_the_selected_text_and_attachment() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = Session::create(
            tmp.path(),
            tmp.path().to_owned(),
            Config::new(Default::default(), Default::default(), false).unwrap(),
        )
        .unwrap();
        session.items = vec![
            json!({"role":"user","content":[{"type":"input_text","text":"archived question"},
                {"type":"input_image","image_url":concat!("data:image/png;base64,", include_str!("../tests/fixtures/pixel.b64"))}]}),
            json!({"role":"assistant","content":"first reply"}),
            json!({"role":"user","content":"latest"}),
            json!({"role":"assistant","content":"latest reply"}),
        ];
        session.save().unwrap();
        context::trim(&mut session, 1).unwrap();
        assert_eq!(session.rewind_points().unwrap()[0]["archived"], true);
        let (plan, text, attachments) = prepare_conversation(&session, 0).unwrap();
        session.rewind_conversation(plan).unwrap();
        assert_eq!(text, "archived question");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            std::fs::read(attachments[0].path()).unwrap(),
            include_bytes!("../tests/fixtures/pixel.png")
        );
        assert!(session.items.is_empty());
    }
}
