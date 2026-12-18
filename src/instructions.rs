//! First-turn context assembly. Trusted instructions and the environment description are
//! added at a single boundary so interactive, headless, and editor front ends agree.

use crate::{commands, mcp};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

fn read_section(parts: &mut Vec<String>, tag: &str, file: &Path) -> Result<bool> {
    let input = match fs::File::open(file) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("read {}", file.display())),
    };
    let mut bytes = Vec::new();
    input.take(160_004).read_to_end(&mut bytes)?;
    let source = String::from_utf8_lossy(&bytes);
    let prefix: String = source.chars().take(40_000).collect();
    let path = file.display();
    let truncated = if prefix.len() < source.len() {
        format!("\n…[truncated; full file: {path}]")
    } else {
        String::new()
    };
    parts.push(format!(
        "<{tag} path=\"{path}\">\n{}{truncated}\n</{tag}>",
        prefix.trim()
    ));
    Ok(true)
}

fn environment(cwd: &Path, root: Option<&Path>) -> String {
    let shell = env::var_os("SHELL").unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let date = Command::new("date")
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok());
    let mut info = format!(
        "cwd: {}\nos: {} ({})\nshell: {shell} (commands run in bash -lc)",
        cwd.display(),
        env::consts::OS,
        env::consts::ARCH,
    );
    if let Some(date) = date {
        info.push_str(&format!("\ndate: {}", date.trim()));
    }
    if let Some(root) = root {
        info.push_str(&format!("\ngit repository: {}", root.display()));
    }
    info
}

pub(crate) fn context_block(
    home: &Path,
    cwd: &Path,
    trusted: bool,
    editor_servers: &[String],
) -> Result<String> {
    let git_root = commands::git_root(cwd);
    let mut parts = vec![format!(
        "<environment>\n{}\n</environment>",
        environment(cwd, git_root.as_deref())
    )];
    read_section(&mut parts, "user_instructions", &home.join("AGENTS.md"))?;
    if trusted {
        let root = git_root.as_deref().unwrap_or(cwd);
        let dirs: Vec<_> = cwd
            .ancestors()
            .take_while(|p| p.starts_with(root))
            .collect();
        for dir in dirs.into_iter().rev() {
            for name in ["AGENTS.md", "CLAUDE.md"] {
                if read_section(&mut parts, "project_instructions", &dir.join(name))? {
                    break;
                }
            }
        }
    }
    let skills: Vec<_> = commands::skills(home, cwd, trusted)
        .into_iter()
        .filter(|skill| skill.model_invocation)
        .map(|skill| {
            format!(
                "- {}: {} ({})",
                skill.name,
                skill.description,
                skill.path.display()
            )
        })
        .collect();
    if !skills.is_empty() {
        parts.push(format!("<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a \
            file when your task matches its description.\n{}\n</skills>", skills.join("\n")));
    }
    let mut servers: Vec<_> = mcp::servers(home)?.into_keys().collect();
    servers.extend_from_slice(editor_servers);
    servers.sort();
    servers.dedup();
    if !servers.is_empty() {
        let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(env!("CARGO_PKG_NAME")));
        let exe = exe.to_string_lossy().replace('\'', "'\"'\"'");
        parts.push(format!("<mcp>\nAvailable MCP servers: {}. Through bash, list tools with '{exe}' mcp tools SERVER \
            and call a tool with '{exe}' mcp call SERVER TOOL JSON.\n</mcp>", servers.join(", ")));
    }
    Ok(format!("<context>\n{}\n</context>\n\n", parts.join("\n")))
}

pub(crate) fn prepend(user: &mut Value, prefix: &str) {
    let content = &mut user["content"];
    if let Some(text) = content.as_str() {
        *content = json!(format!("{prefix}{text}"));
    } else if let Some(text) = content[0]["text"].as_str() {
        content[0]["text"] = json!(format!("{prefix}{text}"));
    }
}

pub fn user_text(text: &str) -> &str {
    if text.starts_with("<context>\n<environment>\n")
        && let Some((_, message)) = text.split_once("\n</context>\n\n")
    {
        return message;
    }
    text
}
