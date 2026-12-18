//! syntect determines the grammar. Store only semantic colours so switching the
//! terminal palette never requires a reparse and escapes never enter copied text.
use super::markdown::{Ink, Span, Style};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, LazyLock, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};
use syntect::{
    easy::ScopeRangeIterator,
    parsing::{ParseState, Scope, ScopeStack, SyntaxSet},
};

const MAX_BYTES: usize = 128 * 1024;
const MAX_LINE: usize = 4096;
const MAX_SPANS: usize = 16_384;
// Bounds queueing plus parsing, including cold grammar compilation.
const BUDGET: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(10)
} else {
    Duration::from_millis(750)
};

fn language(info: &str) -> Option<String> {
    let tag = info.split_whitespace().next()?;
    if tag.len() > 64 {
        return None;
    }
    let tag = tag.to_ascii_lowercase();
    Some(match tag.as_str() {
        "text" | "plaintext" | "txt" | "default" => return None,
        "python3" | "py3" => "py".into(),
        "shell" | "bash" | "zsh" => "sh".into(),
        "powershell" | "pwsh" => "ps1".into(),
        "csharp" | "c#" => "cs".into(),
        "patch" => "diff".into(),
        "jsx" => "tsx".into(),
        "mjs" | "cjs" => "js".into(),
        "mts" | "cts" => "ts".into(),
        _ => tag,
    })
}

// Map scopes, not keywords. Innermost scopes take priority, e.g. a number inside
// a template expression is not part of the surrounding string.
static ROLES: LazyLock<Vec<(Scope, Ink)>> = LazyLock::new(|| {
    use Ink::*;
    [
        ("comment", Comment),
        ("string", String),
        ("constant.character", String),
        ("constant.numeric", Number),
        ("constant.language", Number),
        ("keyword.operator.word", Key),
        ("keyword.operator.logical.word", Key),
        ("keyword.operator", Text),
        ("keyword", Key),
        ("storage", Key),
        ("entity.name.tag", Key),
        ("entity.name.function.go", Text),
        ("entity.name", Code),
        ("entity.other.attribute-name", Code),
        ("support.function.builtin.python", Text),
        ("support.macro.rust", Code),
        ("support.function", Code),
        ("support.type.primitive", Key),
        ("support.type", Code),
        ("variable.function.go", Text),
        ("variable.function.python", Text),
        ("variable.function.shell", Text),
        ("variable.function", Code),
        ("meta.function-call.identifier", Code),
        ("meta.annotation", Code),
        ("meta.interpolation", Text),
        ("meta.group.expansion.parameter.shell", Text),
        ("source", Text),
        ("markup.inserted", Added),
        ("markup.deleted", Removed),
        ("meta.diff.header.from-file", Removed),
        ("meta.diff.header.to-file", Added),
        ("meta.diff.range", Key),
        ("invalid.illegal", Error),
    ]
    .into_iter()
    .map(|(scope, ink)| (Scope::new(scope).unwrap(), ink))
    .collect()
});

fn ink(stack: &ScopeStack, token: &str) -> Ink {
    static JSON_KEY: LazyLock<Scope> =
        LazyLock::new(|| Scope::new("meta.mapping.key.json").unwrap());
    static RUST_PARAM: LazyLock<Scope> =
        LazyLock::new(|| Scope::new("meta.function.parameters.rust").unwrap());
    static RUST_OPERATOR: LazyLock<Scope> =
        LazyLock::new(|| Scope::new("keyword.operator.rust").unwrap());
    static SHELL: LazyLock<Scope> = LazyLock::new(|| Scope::new("source.shell").unwrap());
    let stack = stack.as_slice();
    // syntect nests the quoted string *inside* the mapping key, and uses the same
    // operator scope for parameter references and bitwise arithmetic in the body.
    if stack.contains(&JSON_KEY)
        || (token == "&" && stack.last() == Some(&RUST_OPERATOR) && stack.contains(&RUST_PARAM))
    {
        return Ink::Key;
    }
    let role = stack
        .iter()
        .rev()
        .find_map(|&scope| {
            ROLES
                .iter()
                .find(|(prefix, _)| prefix.is_prefix_of(scope))
                .map(|&(_, ink)| ink)
        })
        .unwrap_or_default();
    if role == Ink::Code
        && stack
            .first()
            .is_some_and(|scope| SHELL.is_prefix_of(*scope))
    {
        Ink::Text
    } else {
        role
    }
}

#[derive(Clone)]
struct Parser {
    state: ParseState,
    stack: ScopeStack,
}

impl Parser {
    fn line(
        &mut self,
        set: &SyntaxSet,
        line: &str,
        start: usize,
        spans: &mut Vec<Span>,
    ) -> Option<()> {
        let ops = self.state.parse_line(line, set).ok()?;
        let len = line.trim_end_matches('\n').len();
        for (range, op) in ScopeRangeIterator::new(&ops, line) {
            self.stack.apply(op).ok()?;
            if self.stack.as_slice().len() > 128 {
                return None;
            }
            let end = range.end.min(len);
            if range.start >= end {
                continue;
            }
            let ink = ink(&self.stack, &line[range.start..end]);
            if ink == Ink::Text {
                continue;
            }
            let range = start + range.start..start + end;
            if let Some(last) = spans.last_mut()
                && last.range.end == range.start
                && last.style.ink == ink
            {
                last.range.end = range.end;
            } else {
                if spans.len() >= MAX_SPANS {
                    return None;
                }
                spans.push(Span {
                    range,
                    style: Style {
                        ink,
                        italic: ink == Ink::Comment,
                        ..Style::default()
                    },
                });
            }
        }
        Some(())
    }
}

// A checkpoint always ends at a newline. A partial last line is speculative:
// even the next character can turn an identifier into a keyword or open a comment.
struct Checkpoint {
    tag: String,
    prefix: String,
    parser: Parser,
    spans: Vec<Span>,
}

// The worker alone accesses this state. Dropping a stream or switching sessions
// releases its checkpoints, including source text, once outstanding jobs finish.
type Slot = Arc<Mutex<Option<Checkpoint>>>;

struct Request {
    tag: String,
    code: String,
    slot: Slot,
    deadline: Instant,
    reply: SyncSender<Vec<Span>>,
}

impl Request {
    fn run(self, set: &SyntaxSet) -> Option<()> {
        let mut slot = self.slot.lock().ok()?;
        let mut state = match slot.take() {
            Some(old) if self.tag == old.tag && self.code.starts_with(&old.prefix) => old,
            _ => Checkpoint {
                parser: Parser {
                    state: ParseState::new(set.find_syntax_by_token(&self.tag)?),
                    stack: ScopeStack::new(),
                },
                tag: self.tag,
                prefix: String::new(),
                spans: Vec::new(),
            },
        };
        let mut partial = Vec::new();
        for line in self.code[state.prefix.len()..].split_inclusive('\n') {
            if line.len() > MAX_LINE || Instant::now() >= self.deadline {
                return None;
            }
            let start = state.prefix.len();
            if line.ends_with('\n') {
                state.parser.line(set, line, start, &mut state.spans)?;
                state.prefix.push_str(line);
            } else {
                state.parser.clone().line(set, line, start, &mut partial)?;
            }
        }
        if Instant::now() >= self.deadline {
            return None;
        }
        let mut result = state.spans.clone();
        result.extend(partial);
        *slot = Some(state);
        self.reply.send(result).ok()
    }
}

// A single regex can run past a deadline. Never wait for it on the input thread
// and never spawn more workers to compensate. Plain code is always usable.
pub(super) static READY: tokio::sync::Notify = tokio::sync::Notify::const_new();
static WORKER: LazyLock<Option<SyncSender<Request>>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::sync_channel::<Request>(32);
    std::thread::Builder::new()
        .name("syntax".into())
        .spawn(move || {
            let set = two_face::syntax::extra_newlines();
            for job in rx {
                if Instant::now() < job.deadline {
                    job.run(&set);
                } else {
                    drop(job);
                }
                READY.notify_one();
            }
        })
        .ok()?;
    Some(tx)
});

#[derive(Default)]
pub(super) struct Cache {
    // Source offsets survive the streaming renderer freezing earlier Markdown blocks.
    blocks: BTreeMap<usize, (usize, Slot)>,
    bytes: usize,
}

impl Cache {
    pub fn submit(&mut self, offset: usize, info: &str, code: &str) -> Option<Receiver<Vec<Span>>> {
        if code.is_empty() || code.len() > MAX_BYTES {
            return None;
        }
        let tag = language(info)?;
        if self.blocks.len() >= 64 && !self.blocks.contains_key(&offset) {
            return None;
        }
        let (size, slot) = self.blocks.entry(offset).or_default();
        let bytes = self.bytes - *size + code.len();
        if bytes > MAX_BYTES {
            return None;
        }
        let (reply, rx) = mpsc::sync_channel(1);
        WORKER
            .as_ref()?
            .try_send(Request {
                tag,
                code: code.into(),
                slot: slot.clone(),
                deadline: Instant::now() + BUDGET,
                reply,
            })
            .ok()?;
        *size = code.len();
        self.bytes = bytes;
        Some(rx)
    }
}

// Each receiver belongs to exactly one immutable Markdown snapshot. A late result
// cannot repaint a retried response, revised last line or a different session.
#[derive(Default)]
pub(super) struct Pending(Vec<(usize, Receiver<Vec<Span>>)>);

impl Pending {
    pub fn push(&mut self, start: usize, rx: Receiver<Vec<Span>>) {
        self.0.push((start, rx));
    }

    pub fn apply(&mut self, spans: &mut Vec<Span>) -> bool {
        let mut changed = false;
        self.0.retain(|&(start, ref rx)| {
            let colors = match rx.try_recv() {
                Ok(colors) => colors,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            };
            let i = spans.partition_point(|span| span.range.start < start);
            debug_assert_eq!(spans[i].range.start, start);
            spans.splice(
                i..=i,
                colors.into_iter().map(|mut span| {
                    span.range = start + span.range.start..start + span.range.end;
                    span
                }),
            );
            changed = true;
            false
        });
        changed
    }

    #[cfg(test)]
    pub fn wait(&mut self, spans: &mut Vec<Span>) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !self.0.is_empty() {
            self.apply(spans);
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_fences_use_the_ps1_grammar() {
        for tag in ["PowerShell", "pwsh", "ps1"] {
            assert_eq!(language(tag).as_deref(), Some("ps1"));
        }
    }

    #[test]
    fn aliases_select_rust_python_javascript_and_typescript() {
        for (lang, line, piece, ink) in [
            ("rs", "fn hello() {}", "hello", Ink::Code),
            ("rust", "fn hello() {}", "hello", Ink::Code),
            ("py", "def hello(): pass", "hello", Ink::Code),
            ("Python3 linenums", "@decorator", "decorator", Ink::Code),
            ("js", "const s = `hi ${42}`", "42", Ink::Number),
            ("javascript", "const re = /^[a-z]+$/", "a-z", Ink::String),
            (
                "TS",
                "interface Person { age: number; }",
                "Person",
                Ink::Code,
            ),
            (
                "typescript",
                "interface Person { age: number; }",
                "interface",
                Ink::Key,
            ),
            ("ts", "const retries: number = 42;", "number", Ink::Key),
            ("jsx", "const el = <b>hello</b>", "const", Ink::Key),
            ("toml", "name = \"test\"", "test", Ink::String),
            ("shell", "if true; then echo $HOME; fi", "then", Ink::Key),
            ("diff", "--- old.rs", "old.rs", Ink::Removed),
            ("diff", "+++ new.rs", "new.rs", Ink::Added),
            ("rust", "fn greet(s: &str) {}", "&", Ink::Key),
            ("rs", "format!(\"x\")", "format!", Ink::Code),
            ("json", r#"{"key": "value"}"#, "key", Ink::Key),
            ("json", r#"{"key": "value"}"#, "value", Ink::String),
        ] {
            let at = line.find(piece).unwrap();
            let spans = Cache::default()
                .submit(0, lang, line)
                .expect(lang)
                .recv()
                .expect(lang);
            let span = spans.iter().find(|s| s.range.contains(&at)).expect(lang);
            assert_eq!(span.style.ink, ink, "{lang}: {piece}");
        }
    }

    #[test]
    fn non_keywords_stay_unstyled_even_inside_a_shell_string_or_rust_function() {
        for (lang, line, token) in [
            ("shell", "echo $HOME", "echo"),
            ("bash", r#"printf "%s" "$HOME""#, "$HOME"),
            ("rust", "fn f() { let n = 4 & 3; }", "&"),
            ("go", "func main() {}", "main"),
            ("python", "obj.start()", "start"),
        ] {
            let spans = Cache::default()
                .submit(0, lang, line)
                .unwrap()
                .recv()
                .unwrap();
            let at = line.find(token).unwrap();
            assert!(
                !spans.iter().any(|s| s.range.contains(&at)),
                "{lang}: {token}"
            );
        }
    }

    #[test]
    fn reuse_complete_lines_only_and_invalidate_changed_content() {
        let mut cache = Cache::default();
        let spans = cache
            .submit(7, "rs", "/* abc\nfoo")
            .unwrap()
            .recv()
            .unwrap();
        assert_eq!(
            cache.blocks[&7].1.lock().unwrap().as_ref().unwrap().prefix,
            "/* abc\n"
        );
        assert!(spans.last().unwrap().style.italic);
        let complete = "/* abc\nfoo */ let n = 2;\n";
        let spans = cache.submit(7, "rs", complete).unwrap().recv().unwrap();
        assert_eq!(spans.last().unwrap().style.ink, Ink::Number);
        assert_eq!(spans[0].range, 0..6);
        let spans = cache
            .submit(7, "rs", "// changed\n")
            .unwrap()
            .recv()
            .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(cache.bytes, "// changed\n".len());
    }

    #[test]
    fn fallback_preserves_text_without_attempting_to_guess_a_grammar() {
        use crate::terminal::markdown::markdown;
        for (lang, code) in [
            ("unknown-lang", "let x = 3;".into()),
            ("text", "let x = 3;".into()),
            ("rust", "a".repeat(MAX_LINE + 1)),
            ("rust", "가나\n".repeat(MAX_BYTES / 6)),
        ] {
            let md = markdown(&format!("```{lang}\n{code}\n```"));
            assert_eq!(md.plain(), code.trim_end_matches('\n'));
            assert!(
                Cache::default()
                    .submit(0, lang, &code)
                    .and_then(|rx| rx.recv().ok())
                    .is_none()
            );
        }
    }
}
