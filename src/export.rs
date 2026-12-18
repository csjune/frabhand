//! Human-readable exports are a view of shared conversation, not a dump of model instructions.
use anyhow::Result;
use frabhand::{agent::Agent, image_blobs, instructions, session::Session};
use serde_json::Value;
use std::{fmt::Write, path::Path};

const HEADER: &str = r#"<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>frabhand session</title>
<style>
:root{color-scheme:light dark}body{margin:2rem auto;max-width:76ch;padding:0 1rem;font:16px/1.5 system-ui}
section,details{margin:1rem 0}h2,summary{font-size:.85rem;font-weight:600;opacity:.75}summary{cursor:pointer}
pre{white-space:pre-wrap;overflow-wrap:anywhere}section pre{font:inherit;margin:.35rem 0}img{max-width:100%}
.user{width:fit-content;max-width:85%;margin-left:auto;padding:.4rem 1rem;border-radius:1rem;background:#edf3fc}
.user h2{margin:.2rem 0}a{color:#0456ab;text-underline-offset:.15em}figure{margin:1rem 0;text-align:right}
figcaption{font-size:.85rem}details{border:1px solid #8886;padding:.6rem;border-radius:.6rem}
@media(prefers-color-scheme:dark){.user{background:#1e3150}a{color:#91caff}}
</style></head><body><main>
"#;

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// Only link explicit web addresses. A transcript is not permission to fetch a preview or open a file.
fn linked(text: &str) -> String {
    let mut result = String::new();
    for part in text.split_inclusive(char::is_whitespace) {
        let url = part.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | ',' | ';' | '!' | ')')
        });
        if (url.starts_with("https://") || url.starts_with("http://"))
            && !url.contains(['<', '>', '"', '\'', '\\'])
            && reqwest::Url::parse(url)
                .is_ok_and(|u| u.has_host() && u.username().is_empty() && u.password().is_none())
        {
            let label = escaped(url);
            let _ = write!(
                result,
                r#"<a href="{label}" rel="noreferrer noopener">{label}</a>"#
            );
            result.push_str(&escaped(&part[url.len()..]));
        } else {
            result.push_str(&escaped(part));
        }
    }
    result
}

struct Document<'a> {
    dir: &'a Path,
    html: bool,
    image_number: usize,
    output: String,
}

impl Document<'_> {
    fn text(&mut self, label: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.html {
            let _ = writeln!(self.output, "## {label}\n\n{text}\n");
            return;
        }
        let (tag, heading, body) = if matches!(label, "user" | "assistant") {
            ("section", "h2", linked(text))
        } else {
            ("details", "summary", escaped(text))
        };
        let class = if label == "user" {
            " class=\"user\""
        } else {
            ""
        };
        let _ = writeln!(
            self.output,
            "<{tag}{class}><{heading}>{label}</{heading}><pre>{body}</pre></{tag}>"
        );
    }

    fn image(&mut self, block: &Value) {
        if !self.html {
            self.output.push_str("[Image]\n\n");
            return;
        }
        self.image_number += 1;
        let _ = write!(
            self.output,
            "<figure><figcaption>Image {}</figcaption>",
            self.image_number
        );
        if let Some(url) = image_blobs::export_url(self.dir, block) {
            let _ = writeln!(self.output, r#"<img alt="Attached image" src="{url}">"#);
        } else {
            self.output.push_str("<p>[Image unavailable]</p>\n");
        }
        self.output.push_str("</figure>\n");
    }

    fn call(&mut self, call: &Value) {
        let name = call["name"].as_str().unwrap_or("tool");
        let args = call.get("arguments").unwrap_or(&call["input"]);
        let args = args
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| args.to_string());
        self.text("tool call", &format!("{name} {args}"));
    }

    fn message(&mut self, role: &str, text: &str) {
        if matches!(role, "developer" | "user")
            && let Some(shell) = text.strip_prefix(Agent::SHARED_SHELL)
        {
            self.text("shared output", shell);
        } else if role == "user" && !text.starts_with("[harness]") {
            self.text("user", instructions::user_text(text));
        } else if role == "assistant" {
            self.text("assistant", text);
        } else if role == "tool" {
            self.text("tool result", text);
        }
    }

    fn item(&mut self, item: &Value) {
        match item["type"].as_str() {
            Some("reasoning") => return,
            Some("function_call") => return self.call(item),
            Some("function_call_output") => {
                return self.text("tool result", item["output"].as_str().unwrap_or_default());
            }
            _ => (),
        }
        let Some(role @ ("user" | "assistant" | "developer" | "tool")) = item["role"].as_str()
        else {
            return;
        };
        if let Some(text) = item["content"].as_str() {
            self.message(role, text);
        }
        for block in item["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("image" | "image_url" | "input_image") if role == "user" => self.image(block),
                Some("tool_use") if role == "assistant" => self.call(block),
                Some("tool_result") if role == "user" => {
                    if let Some(text) = block["content"].as_str() {
                        self.text("tool result", text);
                    }
                }
                Some("text" | "input_text" | "output_text") | None => {
                    if let Some(text) = block["text"].as_str() {
                        self.message(role, text);
                    }
                }
                _ => (),
            }
        }
        if role == "assistant" {
            for call in item["tool_calls"].as_array().into_iter().flatten() {
                self.call(&call["function"]);
            }
        }
    }
}

pub fn render(session: &Session, html: bool) -> Result<String> {
    let mut doc = Document {
        dir: &session.dir,
        html,
        image_number: 0,
        output: if html {
            HEADER.to_owned()
        } else {
            String::new()
        },
    };
    for item in session.replay_items()?.iter() {
        doc.item(item);
    }
    if html {
        doc.output.push_str("</main></body></html>\n");
    }
    Ok(doc.output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use frabhand::{
        config::{Config, Provider},
        provider,
    };
    use serde_json::json;

    #[test]
    fn render_only_shared_content_and_stored_data() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::new(Default::default(), Default::default(), false).unwrap();
        let mut session = Session::create(dir.path(), dir.path().to_owned(), cfg).unwrap();
        let file = dir.path().join("unshared.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\nnot an attachment").unwrap();
        let shared = Agent::shell_note("echo shared", "shell output");
        session.items = vec![
            json!({"role":"developer", "content":[{"type":"input_text", "text":shared},
                {"type":"input_text","text":"not shared: developer"}]}),
            json!({"role":"system", "content":"not shared: system"}),
            json!({"role":"user", "content":"[harness] not shared: status"}),
            json!({"role":"user", "content":"<context>\n<environment>\nnot shared\n</context>\n\nmy question"}),
            json!({"role":"assistant", "content":[{"type":"thinking", "text":"not shared: thought"},
                {"type":"text", "text":"</pre><script>plain text</script>"}]}),
            json!({"role":"user","content":[{"type":"input_image","image_url":"https://not-shared.invalid/img"},
                {"type":"image_url","image_url":{"url":file}}]}),
        ];
        for provider in [
            Provider::OpenaiChat,
            Provider::OpenaiResponses,
            Provider::Anthropic,
        ] {
            session
                .items
                .push(provider::tool_result(provider, "call", "tool output"));
        }
        for html in [false, true] {
            let text = render(&session, html).unwrap();
            assert!(text.contains("my question") && text.contains("shell output"));
            assert_eq!(text.matches("tool output").count(), 3);
            assert!(!text.contains("not shared") && !text.contains("not-shared"));
            assert!(!text.contains("unshared.png") && !text.contains("<img"));
            if html {
                assert!(text.contains("<section class=\"user\">"));
                assert!(text.contains("Image 2</figcaption>"));
                assert!(text.contains("&lt;script&gt;plain text"));
                assert!(!text.contains("<script>"));
            }
        }
    }
}

#[test]
fn html_links_are_escaped_and_never_turn_local_or_script_urls_into_actions() {
    let html = linked(
        "see https://example.org/x?a=1&b=2. file:///tmp/a javascript:alert(1) https://a/\"<script>",
    );
    assert_eq!(html.matches("<a href=").count(), 1);
    assert!(html.contains("href=\"https://example.org/x?a=1&amp;b=2\""));
    assert!(html.contains("</a>. file:"));
    assert!(!html.contains("<script>"));
}
