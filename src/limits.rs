//! Codex app-server client for ChatGPT-plan usage. Delegate authentication to the installed
//! CLI rather than reading the Codex credential store ourselves.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

fn find(program: &str) -> Option<PathBuf> {
    let mut dirs: Vec<_> = env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .collect();
    if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/bin"));
    }
    dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    dirs.into_iter()
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            if cfg!(windows) {
                vec![
                    dir.join(format!("{program}.exe")),
                    dir.join(format!("{program}.cmd")),
                ]
            } else {
                vec![dir.join(program)]
            }
        })
        .find(|path| executable(path))
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

// Only use the active marketplace extension from the user's registry, not arbitrary
// matching directories or executable paths supplied by a workspace.
fn bundled_codex(dir: &Path) -> Option<PathBuf> {
    let registry: Vec<Value> =
        serde_json::from_slice(&fs::read(dir.join("extensions.json")).ok()?).ok()?;
    let entry = registry.iter().find(|item| {
        item["identifier"]["id"] == "openai.chatgpt"
            && item["identifier"]["uuid"] == "90b52117-6fd1-4f1c-9e14-256bd6e21d79"
    })?;
    let name = entry["relativeLocation"].as_str()?;
    if !name.starts_with("openai.chatgpt-")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    {
        return None;
    }
    let platform = format!("{}-{}", env::consts::OS, env::consts::ARCH);
    let path = dir
        .join(name)
        .join("bin")
        .join(platform)
        .join(format!("codex{}", env::consts::EXE_SUFFIX));
    (executable(&path)
        && path
            .canonicalize()
            .ok()?
            .starts_with(dir.canonicalize().ok()?))
    .then_some(path)
}

fn codex_path() -> Option<PathBuf> {
    find("codex").or_else(|| {
        let home = PathBuf::from(env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"))?);
        if !home.is_absolute() {
            return None;
        }
        [".vscode-server", ".vscode"]
            .into_iter()
            .find_map(|root| bundled_codex(&home.join(root).join("extensions")))
    })
}

pub(crate) struct Codex {
    _child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::io::Take<ChildStdout>>>,
    next: u64,
}

impl Codex {
    pub(crate) async fn connect() -> Result<Self> {
        let path = codex_path().context("Install Codex CLI first.")?;
        Self::start(path).await
    }

    async fn start(path: PathBuf) -> Result<Self> {
        // Inherit CODEX_HOME and the selected CLI's environment instead of opening its authentication files.
        let mut command = Command::new(path);
        command.arg("app-server");
        Self::open_command(command).await
    }

    pub(crate) async fn open_command(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().context("Codex stdin unavailable")?;
        let stdout = child.stdout.take().context("Codex stdout unavailable")?;
        let mut client = Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout.take(2 * 1024 * 1024)).lines(),
            next: 0,
        };
        client
            .result(
                "initialize",
                Some(json!({"clientInfo":{
                    "name":"freehand","title":"Freehand","version":env!("CARGO_PKG_VERSION")
                }})),
            )
            .await?;
        client.send(&json!({"method":"initialized"})).await?;
        Ok(client)
    }

    async fn send(&mut self, request: &Value) -> Result<()> {
        self.stdin
            .write_all(
                format!(
                    "{request}
"
                )
                .as_bytes(),
            )
            .await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let mut request = json!({"method":method,"id":id});
        if let Some(params) = params {
            request["params"] = params;
        }
        // The app server can interleave notifications with replies; wait only for the matching request ID.
        self.send(&request).await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await?
                .context("Codex closed before replying")?;
            if let Ok(response) = serde_json::from_str::<Value>(&line)
                && response["id"].as_u64() == Some(id)
            {
                return Ok(response);
            }
        }
    }

    pub(crate) async fn result(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let mut response = self.request(method, params).await?;
        ensure!(
            response["error"].is_null() && response["result"].is_object(),
            "Codex did not complete {method}."
        );
        Ok(response["result"].take())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bundled_codex_requires_registered_extension_and_confined_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = "openai.chatgpt-1.0.0";
        let binary = dir
            .join(name)
            .join("bin")
            .join(format!("{}-{}", env::consts::OS, env::consts::ARCH))
            .join("codex");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(bundled_codex(dir).is_none());
        let register = |location: &str| {
            let entry = json!([{"relativeLocation":location, "identifier":{
                "id":"openai.chatgpt", "uuid":"90b52117-6fd1-4f1c-9e14-256bd6e21d79"}}]);
            fs::write(dir.join("extensions.json"), entry.to_string()).unwrap();
        };
        register("openai.chatgpt-1.0.0/../openai.chatgpt-1.0.0");
        assert!(bundled_codex(dir).is_none());
        register(name);
        assert_eq!(bundled_codex(dir).as_ref(), Some(&binary));
        fs::remove_file(&binary).unwrap();
        std::os::unix::fs::symlink("/bin/sh", &binary).unwrap();
        assert!(bundled_codex(dir).is_none());
    }

    #[tokio::test]
    async fn reads_codex_limits_after_refreshing_the_account() {
        let tmp = tempfile::tempdir().unwrap();
        let codex = tmp.path().join("codex");
        fs::write(
            &codex,
            r#"#!/bin/sh
test "$1" = app-server || exit 1
read -r line
case "$line" in *'"method":"initialize"'*) ;; *) exit 2;; esac
echo '{"id":0,"result":{}}'
read -r line
case "$line" in *'"method":"initialized"'*) ;; *) exit 3;; esac
read -r line
case "$line" in *'"method":"account/read"'*'"refreshToken":true'*) ;; *) exit 4;; esac
echo '{"id":1,"result":{"account":null}}'
read -r line
case "$line" in *'"method":"account/rateLimits/read"'*) ;; *) exit 5;; esac
echo '{"method":"account/updated"}'
echo '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"planType":"plus",
"primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1796487151}}}}}' | tr -d '\n'
echo
"#,
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
        let limits = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut client = Codex::start(codex).await.unwrap();
            client
                .result("account/read", Some(json!({"refreshToken":true})))
                .await
                .unwrap();
            client
                .result("account/rateLimits/read", None)
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(limits["rateLimitsByLimitId"]["codex"]["planType"], "plus");
    }
}
