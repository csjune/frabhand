//! Discovery for skills and slash commands. Personal and trusted project files are searched
//! separately so entering a directory does not make all of its instructions available by default.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub model_invocation: bool,
}

const BUILTINS: &[(&str, &str, &str)] = &[
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: \
         how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and \
         the conventions and rules that matter here. Keep it short and specific to this repository. If there \
         is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful \
         reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most \
         important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    let path = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    if path.is_empty() {
        return None;
    }
    let root = PathBuf::from(path);
    Some(crate::platform::canonicalize(&root).unwrap_or(root))
}

fn bases(cwd: &Path, project: bool) -> Vec<PathBuf> {
    if !project {
        return Vec::new();
    }
    let cwd = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    let mut dirs = Vec::new();
    if let Some(root) = git_root(&cwd).filter(|root| root != &cwd) {
        dirs.push(root);
    }
    dirs.push(cwd);
    dirs
}

pub fn skill_dirs(home: &Path, cwd: &Path, project: bool) -> Vec<PathBuf> {
    let personal = crate::platform::home_dir();
    let mut dirs = Vec::new();
    if let Some(user) = &personal
        && crate::config::default_home().ok().as_deref() == Some(home)
    {
        dirs.push(user.join(".agents/skills"));
    }
    dirs.push(home.join("skills"));
    let personal = personal.and_then(|p| crate::platform::canonicalize(&p).ok());
    for base in bases(cwd, project) {
        if Some(&base) == personal.as_ref() {
            continue;
        }
        dirs.extend([base.join(".agents/skills"), base.join(".freehand/skills")]);
    }
    dirs
}

fn entries(root: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort_unstable();
    entries
}

fn prefix(path: &Path, limit: u64) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn split_front_matter(text: &str) -> (&str, &str) {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    if first.trim() == "---" {
        let mut offset = first.len();
        for line in lines {
            if line.trim() == "---" {
                return (&text[first.len()..offset], &text[offset + line.len()..]);
            }
            offset += line.len();
        }
    }
    ("", text)
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Metadata {
    name: String,
    description: String,
    disable_model_invocation: String,
}

fn front_matter(text: &str) -> Metadata {
    let (meta, _) = split_front_matter(text);
    if meta.is_empty() {
        return Metadata::default();
    }
    if let Ok(fields) = serde_yaml_ng::from_str(meta) {
        return fields;
    }
    // Legacy files allow `name:value` and unquoted colons in descriptions.
    // Recover each scalar independently so a bad label cannot enable a disabled skill.
    let mut legacy = Metadata::default();
    let mut lines = meta.lines().peekable();
    while let Some(line) = lines.next() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let field = match key.trim_end() {
            "name" => &mut legacy.name,
            "description" => &mut legacy.description,
            "disable-model-invocation" => &mut legacy.disable_model_invocation,
            _ => continue,
        };
        let mut scalar = value.trim().to_owned();
        while let Some(line) =
            lines.next_if(|line| line.is_empty() || line.starts_with([' ', '\t']))
        {
            scalar.push('\n');
            scalar.push_str(line);
        }
        *field = serde_yaml_ng::from_str(&scalar)
            .unwrap_or_else(|_| scalar.trim().trim_matches(['\'', '"']).to_owned());
    }
    legacy
}

fn description(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

pub fn skills(home: &Path, cwd: &Path, project: bool) -> Vec<Skill> {
    let mut found = BTreeMap::new();
    for root in skill_dirs(home, cwd, project) {
        for dir in entries(&root) {
            let path = dir.join("SKILL.md");
            let Some(text) = prefix(&path, 64 * 1024) else {
                continue;
            };
            let incomplete = text.lines().next().is_some_and(|line| line.trim() == "---")
                && split_front_matter(&text).1.len() == text.len();
            let meta = front_matter(&text);
            let name = if meta.name.is_empty() {
                dir.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            } else {
                meta.name
            };
            let disabled = matches!(
                meta.disable_model_invocation
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "true" | "yes" | "1"
            );
            found.insert(
                name.clone(),
                Skill {
                    name,
                    description: description(&meta.description, 500),
                    path,
                    model_invocation: !disabled && !incomplete,
                },
            );
        }
    }
    found.into_values().collect()
}

pub struct Slash {
    pub description: String,
    body: Body,
}

enum Body {
    Builtin(&'static str),
    Skill(PathBuf),
    File(PathBuf),
}

fn valid(name: &str) -> bool {
    name.len() <= 40
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub fn available(home: &Path, cwd: &Path, project: bool) -> BTreeMap<String, Slash> {
    let mut found = BTreeMap::new();
    for &(name, about, body) in BUILTINS {
        found.insert(
            name.to_owned(),
            Slash {
                description: about.into(),
                body: Body::Builtin(body),
            },
        );
    }
    for skill in skills(home, cwd, project) {
        let name = skill.name.to_ascii_lowercase();
        if valid(&name) {
            let about = if skill.description.is_empty() {
                "a skill"
            } else {
                &skill.description
            };
            found.insert(
                name,
                Slash {
                    description: format!("{} (skill)", description(about, 200)),
                    body: Body::Skill(skill.path),
                },
            );
        }
    }
    let mut dirs = vec![home.join("commands")];
    dirs.extend(
        bases(cwd, project)
            .into_iter()
            .map(|base| base.join(".freehand/commands")),
    );
    for dir in dirs {
        for path in entries(&dir) {
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if !valid(&name) {
                continue;
            }
            let Some(text) = prefix(&path, 80_000) else {
                continue;
            };
            let text: String = text.chars().take(20_000).collect();
            let meta = front_matter(&text);
            let about = if meta.description.is_empty() {
                split_front_matter(&text)
                    .1
                    .lines()
                    .map(str::trim)
                    .find(|s| !s.is_empty())
                    .unwrap_or_default()
                    .trim_start_matches('#')
            } else {
                &meta.description
            };
            found.insert(
                name,
                Slash {
                    description: description(about, 200),
                    body: Body::File(path),
                },
            );
        }
    }
    for name in [
        "help",
        "add-dir",
        "remove-dir",
        "fast",
        "prevent-sleep",
        "trash",
        "language",
        "clear",
        "branch",
        "exit",
        "quit",
        "retry",
        "skills",
        "diff",
        "undo",
        "auto-reset",
        "questions",
        "next",
        "copy",
        "fork",
        "context",
        "context-animation",
        "thinking",
        "export",
        "rewind",
        "new",
        "resume",
        "project-name",
        "rename",
        "status",
        "model",
        "effort",
        "usage",
        "connection",
        "login",
        "logout",
        "mcp",
        "theme",
        "vim",
        "mouse",
    ] {
        found.remove(name);
    }
    found
}

impl Slash {
    pub fn is_skill(&self) -> bool {
        matches!(self.body, Body::Skill(_))
    }
}

// While typing, an unfinished code example is still code. Keep backtick runs
// so hiding code cannot join two parts of a command name or a file path.
fn prose(text: &str) -> Cow<'_, str> {
    if !text.contains('`') && !text.contains("~~~") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut fence = "";
    let mut ticks = 0;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let marker = line.trim();
        if !fence.is_empty() {
            if marker.starts_with(fence) && marker.bytes().all(|b| b == fence.as_bytes()[0]) {
                fence = "";
            }
            continue;
        }
        if marker.starts_with("```") || marker.starts_with("~~~") {
            let c = marker.as_bytes()[0];
            fence = &marker[..marker.bytes().take_while(|&b| b == c).count()];
            ticks = 0;
            continue;
        }
        let mut rest = line;
        while let Some((plain, after)) = rest.split_once('`') {
            if ticks == 0 {
                out.push_str(plain);
            }
            rest = after.trim_start_matches('`');
            let count = 1 + after.len() - rest.len();
            out.extend(std::iter::repeat_n('`', count));
            if ticks == count {
                ticks = 0;
            } else if ticks == 0 {
                ticks = count;
            }
        }
        if ticks == 0 {
            out.push_str(rest);
        }
    }
    Cow::Owned(out)
}

fn names(visible: &str) -> impl Iterator<Item = String> + '_ {
    visible.split_whitespace().filter_map(|word| {
        let token = word.strip_prefix('/')?;
        let end = token
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || b"_-".contains(b))
            .count();
        let (name, rest) = token.split_at(end);
        if !valid(name)
            || rest.starts_with(['/', '.', '\\'])
            || rest.starts_with(char::is_alphanumeric)
        {
            return None;
        }
        Some(name.to_ascii_lowercase())
    })
}

/// Names to omit when completing the last word; None inside shell commands or code.
pub fn preceding_skills(before: &str, word: &str) -> Option<HashSet<String>> {
    if before.starts_with('!') {
        return None;
    }
    let visible = prose(before);
    Some(names(visible.strip_suffix(word)?).collect())
}

fn skill_note(name: &str, path: &Path) -> String {
    format!(
        "Use the `{name}` skill: read {} first and follow it.",
        path.display()
    )
}

fn inline_skills(
    text: &str,
    mentions: impl Iterator<Item = String>,
    mut commands: BTreeMap<String, Slash>,
) -> Option<String> {
    let mut expanded = None;
    for name in mentions {
        // Consuming the entry skips repeated names, including the leading skill.
        let Some(Body::Skill(path)) = commands.remove(&name).map(|c| c.body) else {
            continue;
        };
        let message = expanded.get_or_insert_with(|| format!("{}\n", text.trim_end()));
        message.push('\n');
        message.push_str(&skill_note(&name, &path));
    }
    expanded
}

pub fn expand(home: &Path, cwd: &Path, project: bool, text: &str) -> Option<String> {
    let Some(command) = text.trim().strip_prefix('/') else {
        if !text.contains('/') || text.starts_with('!') {
            return None;
        }
        let visible = prose(text);
        let mut mentions = names(&visible).peekable();
        // Do not scan command directories for ordinary messages or examples.
        mentions.peek()?;
        return inline_skills(text, mentions, available(home, cwd, project));
    };
    let (head, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let name = head.to_ascii_lowercase();
    if !valid(&name) {
        return None;
    }
    let args = args.trim();
    let mut commands = available(home, cwd, project);
    let body = match commands.remove(&name)?.body {
        Body::Builtin(body) => body.to_owned(),
        Body::Skill(path) => {
            let mut message = skill_note(&name, &path);
            if !args.is_empty() {
                message.push_str("\n\n");
                message.push_str(args);
            }
            return Some(inline_skills(&message, names(&prose(text)), commands).unwrap_or(message));
        }
        Body::File(path) if path.is_file() => {
            split_front_matter(&String::from_utf8_lossy(&fs::read(path).ok()?))
                .1
                .to_owned()
        }
        Body::File(_) => return None,
    };
    let expanded = if body.contains("$ARGUMENTS") {
        body.replace("$ARGUMENTS", args)
    } else if !args.is_empty() {
        format!("{}\n\n{args}", body.trim_end())
    } else {
        body
    };
    (!expanded.trim().is_empty()).then(|| expanded.trim().to_owned())
}
