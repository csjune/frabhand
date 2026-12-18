//! First-turn context assembly. Trusted instructions and the environment description are
//! added at a single boundary so interactive, headless, and editor front ends agree.

use crate::{commands, mcp};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

fn read_section(parts: &mut Vec<String>, tag: &str, file: &Path) -> Result<()> {
    let input = match fs::File::open(file) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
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
    Ok(())
}

fn shell_line() -> String {
    if cfg!(windows) {
        return "shell: PowerShell 7 (pwsh.exe)".into();
    }
    let shell = env::var_os("SHELL").unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    format!("shell: {shell} (commands run in bash -lc)")
}

fn environment(cwd: &Path, root: Option<&Path>) -> String {
    let shell = shell_line();
    let mut info = format!(
        "cwd: {}\nos: {} ({})\n{shell}",
        cwd.display(),
        env::consts::OS,
        env::consts::ARCH,
    );
    info.push_str(&format!("\ndate: {}", jiff::ZonedDateTime::now().date()));
    if let Some(root) = root {
        info.push_str(&format!("\ngit repository: {}", root.display()));
    }
    info
}

// The trust prompt and the first turn must agree on which files would be read.
pub fn project_files(home: &Path, cwd: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    // A broken setting may have disabled every fallback; never enable one implicitly on error.
    let settings = crate::config::document(home);
    let mut names = vec!["AGENTS.md"];
    if let Ok(settings) = &settings
        && let Some(fallbacks) = settings
            .get("instruction_fallbacks")
            .and_then(Value::as_array)
    {
        for name in fallbacks.iter().filter_map(Value::as_str) {
            if !name.is_empty()
                && !name.starts_with('.')
                && !name.contains(['/', '\\', ':'])
                && !name.contains(char::is_control)
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    } else if settings.is_ok() {
        names.push("CLAUDE.md");
    }
    let cwd = crate::platform::strip_verbatim(cwd.to_owned());
    let root = crate::platform::strip_verbatim(root.to_owned());
    let mut files: Vec<_> = cwd
        .ancestors()
        .take_while(|dir| dir.starts_with(&root))
        .filter_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())
        })
        .collect();
    files.reverse();
    Ok(files)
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
        for path in project_files(home, cwd, root)? {
            read_section(&mut parts, "project_instructions", &path)?;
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
        parts.push(mcp_block(&servers.join(", ")));
    }
    Ok(format!("<context>\n{}\n</context>\n\n", parts.join("\n")))
}

fn mcp_block(servers: &str) -> String {
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(env!("CARGO_PKG_NAME")));
    let exe = exe.to_string_lossy();
    let call = if cfg!(windows) {
        format!("& '{}'", exe.replace('\'', "''"))
    } else {
        format!("'{}'", exe.replace('\'', "'\"'\"'"))
    };
    format!(
        "<mcp>\nAvailable MCP servers: {servers}. Through {}, list tools with {call} mcp tools SERVER \
        and call a tool with {call} mcp call SERVER TOOL JSON.\n</mcp>",
        crate::shell::TOOL
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn shell_contract_context_and_mcp_examples_use_the_native_invocation() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        crate::session::write_json(
            &root.join("config.json"),
            &json!({
                "mcp_servers": {"local": {"url":"http://127.0.0.1:1/mcp"}}
            }),
        )
        .unwrap();
        let context = context_block(root, root, false, &[]).unwrap();
        if cfg!(windows) {
            assert!(context.contains("shell: PowerShell 7 (pwsh.exe)"));
            assert!(context.contains("Through powershell, list tools with & '"));
            assert!(!context.contains("bash -lc"));
        } else {
            assert!(context.contains("commands run in bash -lc"));
            assert!(context.contains("Through bash, list tools with '"));
        }
    }

    #[test]
    fn project_files_finds_agents_md_inside_git_repo_and_subdirs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::platform::canonicalize(tmp.path()).unwrap();
        let home = repo.join("home");
        let sub = repo.join("nested").join("dir");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let init = Command::new("git").arg("init").current_dir(&repo).output();
        let Ok(init) = init else { return };
        if !init.status.success() {
            return;
        }
        fs::write(repo.join("AGENTS.md"), "repo rules").unwrap();
        fs::write(sub.join("AGENTS.md"), "sub rules").unwrap();
        let root = commands::git_root(&sub).expect("git root inside initialized repo");
        assert_eq!(root, repo);
        let found = project_files(&home, &sub, &root).unwrap();
        assert_eq!(found, vec![repo.join("AGENTS.md"), sub.join("AGENTS.md")]);
    }
}
