//! Display-only estimates. Neither base64 length nor the size of an image reference is its token cost.
use serde_json::{Value, json};

const IMAGE_TOKENS: u64 = 1500;

fn image(item: &Value) -> Option<&str> {
    item.get("type")?
        .as_str()
        .filter(|kind| matches!(*kind, "input_image" | "image_url" | "image"))
}

// FreeHand measures json.dumps(..., ensure_ascii=False), including the space after each separator.
fn quoted(s: &str) -> usize {
    2 + s
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\x00'..='\x1f' => 6,
            _ => 1,
        })
        .sum::<usize>()
}

fn size(items: &[Value]) -> (usize, u64) {
    fn list(items: &[Value], images: &mut u64) -> usize {
        2 + 2 * items.len().saturating_sub(1)
            + items.iter().map(|v| measure(v, images)).sum::<usize>()
    }
    fn measure(value: &Value, images: &mut u64) -> usize {
        match value {
            Value::String(s) => quoted(s),
            Value::Array(items) => list(items, images),
            Value::Object(fields) => {
                if let Some(kind) = image(value) {
                    *images += 1;
                    return r#"{"type": }"#.len() + quoted(kind);
                }
                2 + 2 * fields.len().saturating_sub(1)
                    + fields
                        .iter()
                        .map(|(k, v)| quoted(k) + 2 + measure(v, images))
                        .sum::<usize>()
            }
            _ => value.to_string().len(),
        }
    }
    let mut images = 0;
    (list(items, &mut images), images)
}

#[derive(PartialEq)]
enum Part<'a> {
    Text(&'a str),
    Fields(bool, Vec<(&'a String, &'a Value)>),
    Other(&'a Value),
}

#[derive(Default)]
struct Parts<'a> {
    content: Vec<Part<'a>>,
    images: Vec<&'a Value>,
}

impl<'a> Parts<'a> {
    fn collect(&mut self, items: &'a [Value]) {
        for item in items {
            match item {
                Value::Null => (),
                Value::String(text) => self.content.push(Part::Text(text)),
                Value::Array(items) => self.collect(items),
                Value::Object(fields) => {
                    if image(item).is_some() {
                        self.images.push(item);
                    } else if let Some(text) = item["text"].as_str()
                        && !fields.contains_key("content")
                        && matches!(
                            item["type"].as_str(),
                            None | Some("input_text" | "text" | "output_text")
                        )
                    {
                        self.content.push(Part::Text(text));
                    } else {
                        let user = item["role"] == "user"
                            && matches!(item["type"].as_str(), None | Some("message"));
                        let own = fields.iter().filter(|(k, _)| *k != "content").collect();
                        self.content.push(Part::Fields(user, own));
                        if let Some(body) = fields.get("content") {
                            self.collect(std::slice::from_ref(body));
                        }
                    }
                }
                _ => self.content.push(Part::Other(item)),
            }
        }
    }
}

// Unlike the display label, ordering must not depend on caption length or image deduplication.
pub(crate) fn appended_images(before: &[Value], after: &[Value]) -> usize {
    if after.len() <= before.len() || !after.starts_with(before) {
        return 0;
    }
    let extra = &after[before.len()..];
    if extra.iter().all(|item| {
        if item["role"] != "user" || !matches!(item["type"].as_str(), None | Some("message")) {
            return false;
        }
        let mut parts = Parts::default();
        parts.collect(std::slice::from_ref(&item["content"]));
        !parts.images.is_empty()
            && parts
                .content
                .iter()
                .all(|part| matches!(part, Part::Text(_)))
    }) {
        extra.len()
    } else {
        0
    }
}

// Adding a screenshot, possibly replacing one and inserting a short caption, is viewing, not trimming.
fn viewed(before: &[Value], after: &[Value]) -> usize {
    let (mut old, mut new) = (Parts::default(), Parts::default());
    old.collect(before);
    new.collect(after);
    let mut previous = old.content.iter().peekable();
    let mut caption = 0;
    for part in &new.content {
        if previous.next_if_eq(&part).is_none() {
            match part {
                Part::Text(text) => caption += text.chars().count(),
                Part::Fields(true, _) => (),
                _ => return 0,
            }
        }
    }
    if previous.next().is_some() || caption > 400 {
        return 0;
    }
    new.images
        .iter()
        .filter(|image| !old.images.contains(image))
        .count()
}

pub(crate) fn event(when: &str, tokens: Option<u64>, before: &[Value], after: &[Value]) -> Value {
    let ((b, bi), (a, ai)) = (size(before), size(after));
    let mut change = json!({"type":"context_edit", "when":when, "before":before.len(), "after":after.len(),
        "images_before":bi, "images_after":ai});
    if let Some(t0) = tokens.filter(|n| *n > 0) {
        let text = t0.saturating_sub(bi * IMAGE_TOKENS);
        let t1 = (text as f64 * a as f64 / b as f64 + (ai * IMAGE_TOKENS) as f64).round_ties_even()
            as u64;
        change["tokens_before"] = json!(t0);
        change["estimated_tokens_after"] = json!(t1);
    }
    if ai > 0 && when != "between turns" {
        change["viewed"] = json!(viewed(before, after));
    }
    change
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_json_characters_not_bytes_or_image_payloads() {
        let image = json!({"type":"input_image", "image_url":"abc".repeat(10_000)});
        let old = [json!({"text":"한글\n\u{1}\""}), image.clone()];
        let text = r#"[{"text": "한글\n\u0001\""}, {"type": "input_image"}]"#;
        assert_eq!(size(&old), (text.chars().count(), 1));
        let t0 = 1500 + text.chars().count() as u64 * 12;
        let edit = event("between turns", Some(t0), &old, &old[..1]);
        assert_eq!(edit["estimated_tokens_after"], size(&old[..1]).0 * 12);
        assert!(event("mid-turn", None, &old, &[])["tokens_before"].is_null());
        assert_eq!(
            event("mid-turn", Some(100), &old, &[image])["estimated_tokens_after"],
            1500
        );
    }

    #[test]
    fn screenshot_and_optional_caption_do_not_hide_an_actual_edit() {
        let a = [json!({"role":"user", "content":"hi"})];
        let mut b = [
            json!({"role":"user", "content":[{"type":"text", "text":"hi"},
            {"type":"text", "text":"caption"}, {"type":"image_url","image_url":{"url":"shot.png"}}]}),
        ];
        assert_eq!(event("mid-turn", Some(200), &a, &b)["viewed"], 1);
        assert!(event("between turns", Some(200), &a, &b)["viewed"].is_null());
        b[0]["content"][0]["text"] = json!("new");
        assert_eq!(viewed(&a, &b), 0);
    }
}

#[test]
fn only_pure_image_appends_move_behind_a_pending_turn() {
    let picture = json!({"role":"user","content":[{"type":"input_image","image_url":"file:///x"},
        {"type":"input_text","text":"a".repeat(800)}]});
    let before = vec![picture.clone()];
    let mut after = vec![picture.clone(), picture.clone(), picture];
    assert_eq!(appended_images(&before, &after), 2);
    after[2]["content"][1] = json!({"type":"tool_result"});
    assert_eq!(appended_images(&before, &after), 0);
    after.pop();
    after[0]["role"] = json!("assistant");
    assert_eq!(appended_images(&before, &after), 0);
}
