//! Unix proxy for persistent stdio MCP servers. Give separate CLI invocations access to the
//! same child without changing the one-shot HTTP or stdio clients.

use anyhow::{Context, Result, bail, ensure};
use frabhand::{
    mcp::{Connection, RequestError, Spec},
    session, wire,
};
use reqwest::Client;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::{Instant, sleep, timeout},
};

const IDLE: Duration = Duration::from_secs(300);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

fn server_folder(spec: &Spec) -> Result<PathBuf> {
    if let Some(cwd) = &spec.cwd {
        return Ok(cwd.canonicalize()?);
    }
    let here = env::current_dir()?;
    Ok(frabhand::commands::git_root(&here)
        .unwrap_or(here)
        .canonicalize()?)
}

fn socket_dir(home: &Path) -> Result<PathBuf> {
    let root = home.join("mcp");
    session::private_dir(&root)?;
    let meta = fs::symlink_metadata(&root)?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "the Rust MCP socket directory must be private and owned by the current user"
    );
    Ok(root.canonicalize()?)
}

// Keep the same group across working directories and environment expansions so removing
// a configured server can also retire its siblings. Keep Unix socket paths short.
fn group(name: &str, spec: &Spec) -> Result<String> {
    let digest = Sha256::digest(serde_json::to_vec(&(name, spec))?);
    Ok(data_encoding::BASE64URL_NOPAD.encode(&digest[..6]))
}

fn socket(home: &Path, name: &str, spec: &Spec) -> Result<PathBuf> {
    let root = socket_dir(home)?;
    let group = group(name, spec)?;
    // Don't reuse a still-running daemon that doesn't enforce expiration in its queue.
    let fields = json!([
        "deadline-v2",
        name,
        spec,
        server_folder(spec)?,
        frabhand::mcp::expanded_env(spec)
    ]);
    let hash = Sha256::digest(serde_json::to_vec(&fields)?);
    let short = data_encoding::BASE64URL_NOPAD.encode(&hash[..8]);
    Ok(root.join(format!("{group}-{short}.sock")))
}

pub struct Proxy {
    socket: PathBuf,
    deadline: Duration,
}

impl Proxy {
    pub async fn start(home: &Path, name: &str, spec: &Spec, deadline: Duration) -> Result<Self> {
        let socket = socket(home, name, spec)?;
        let this = Self { socket, deadline };
        match this.ping().await {
            Ok(()) => return Ok(this),
            Err(e)
                if this.socket.exists()
                    && !matches!(
                        e.downcast_ref::<std::io::Error>().map(|e| e.kind()),
                        Some(std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
                    ) =>
            {
                return Err(e);
            }
            Err(_) => (),
        }
        let mut child = Command::new(env::current_exe()?)
            .args(["mcp", "_daemon", name])
            .env("FRABHAND_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_detached()?;
        let start = Instant::now();
        let limit = deadline.min(Duration::from_secs(15));
        while start.elapsed() < limit {
            if this.ping().await.is_ok() {
                return Ok(this);
            }
            if child.try_wait()?.is_some_and(|status| !status.success()) {
                break;
            }
            sleep(Duration::from_millis(40)).await;
        }
        bail!("the persistent MCP server did not start; check its command and socket directory")
    }

    async fn ping(&self) -> Result<()> {
        // A timed-out probe sits behind another call. Let the real request wait in that
        // server's queue with its own deadline; only a refused connection indicates a stale socket.
        if let Ok(reply) = timeout(
            self.deadline.min(Duration::from_secs(2)),
            request(&self.socket, &json!({"op":"ping"})),
        )
        .await
        {
            reply?;
        }
        Ok(())
    }

    async fn send(&self, mut value: Value) -> Result<Value> {
        value["timeout"] = json!(self.deadline.as_secs_f64());
        value["expires_at"] = json!(session::now() + self.deadline.as_secs_f64());
        let extra = Duration::from_secs(1);
        timeout(
            self.deadline.saturating_add(extra),
            request(&self.socket, &value),
        )
        .await
        .context("persistent MCP server did not answer in time")?
    }

    pub async fn tools(&self) -> Result<Vec<Value>> {
        serde_json::from_value(self.send(json!({"op":"tools"})).await?)
            .context("invalid MCP tools reply")
    }

    pub async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<Value> {
        self.send(json!({"op":"call", "tool":tool, "arguments":arguments}))
            .await
    }
}

trait Detach {
    fn spawn_detached(&mut self) -> std::io::Result<std::process::Child>;
}

impl Detach for Command {
    fn spawn_detached(&mut self) -> std::io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        // SAFETY: the callback only calls the async-signal-safe setsid and reads errno on failure.
        unsafe {
            self.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        self.spawn()
    }
}

pub(crate) async fn exchange(stream: &mut UnixStream, value: &Value) -> Result<()> {
    let mut data = serde_json::to_vec(value)?;
    ensure!(
        data.len() <= wire::MAX_MESSAGE,
        "persistent MCP message exceeds 16 MiB"
    );
    data.push(b'\n');
    stream.write_all(&data).await?;
    Ok(())
}

pub(crate) async fn receive(stream: &mut UnixStream) -> Result<Value> {
    let mut data = Vec::new();
    ensure!(
        wire::line(&mut BufReader::new(stream), &mut data).await?,
        "persistent MCP server closed without an answer"
    );
    Ok(serde_json::from_slice(&data)?)
}

pub(crate) async fn request(path: &Path, value: &Value) -> Result<Value> {
    let mut stream = UnixStream::connect(path).await?;
    exchange(&mut stream, value).await?;
    let reply = receive(&mut stream).await?;
    if let Some(error) = reply["error"].as_str() {
        bail!("{error}");
    }
    reply
        .get("result")
        .cloned()
        .context("invalid persistent MCP reply")
}

pub async fn stop(home: &Path, name: &str, spec: &Spec) {
    use std::os::unix::fs::FileTypeExt;
    let (Ok(root), Ok(group)) = (socket_dir(home), group(name, spec)) else {
        return;
    };
    let Ok(files) = fs::read_dir(root) else {
        return;
    };
    let prefix = format!("{group}-");
    let mut requests = tokio::task::JoinSet::new();
    for file in files.flatten() {
        let path = file.path();
        if file
            .file_name()
            .to_str()
            .is_some_and(|s| s.starts_with(&prefix) && s.ends_with(".sock"))
            && file.file_type().is_ok_and(|t| t.is_socket())
        {
            requests.spawn(async move {
                let _ = request(&path, &json!({"op":"stop"})).await;
            });
        }
    }
    let _ = timeout(Duration::from_secs(2), requests.join_all()).await;
}

struct Unlink {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Unlink {
    fn new(path: PathBuf) -> std::io::Result<Self> {
        let meta = fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

impl Drop for Unlink {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| meta.dev() == self.dev && meta.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn remaining(request: &Value, now: f64) -> Option<Duration> {
    let seconds = request["timeout"]
        .as_f64()?
        .min(request["expires_at"].as_f64()? - now);
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|d| !d.is_zero())
}

pub async fn serve(home: &Path, name: &str, mut spec: Spec, http: Client) -> Result<()> {
    ensure!(
        spec.persistent && spec.url.is_none(),
        "MCP daemon requires a persistent stdio server"
    );
    let socket = socket(home, name, &spec)?;
    let lock = session::private_file(&socket.with_extension("lock"), false)?;
    match fs2::FileExt::try_lock_exclusive(&lock) {
        Ok(()) => (),
        Err(err) if err.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            return Ok(());
        }
        Err(err) => return Err(err).context("lock the persistent MCP socket"),
    }
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let _unlink = Unlink::new(socket.clone())?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    spec.cwd = Some(server_folder(&spec)?);
    spec.persistent = false;
    let mut conn = Connection::open(http, spec, DEFAULT_TIMEOUT).await?;
    loop {
        let (mut stream, _) = tokio::select! {
            biased;
            exited = conn.wait_for_stdio_exit() => {
                exited?;
                break;
            }
            connection = timeout(IDLE, listener.accept()) => match connection {
                Ok(stream) => stream?,
                Err(_) => break,
            }
        };
        let Ok(Ok(request)) = timeout(Duration::from_secs(2), receive(&mut stream)).await else {
            continue;
        };
        let operation = request["op"].as_str();
        if matches!(operation, Some("call" | "tools")) {
            // Only one request is allowed per socket. EOF means the caller abandoned
            // this entry while another client was using the shared stdio process.
            if !matches!(stream.try_read(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            {
                continue;
            }
            let Some(deadline) = remaining(&request, session::now()) else {
                let error = json!({"error":"persistent MCP request timed out in queue"});
                let _ = timeout(Duration::from_secs(2), exchange(&mut stream, &error)).await;
                continue;
            };
            conn.set_timeout(deadline);
        }
        let result = match operation {
            Some("ping" | "stop") => Ok(json!(true)),
            Some("tools") => conn.tools().await.map(|tools| json!(tools)),
            Some("call") => match (request["tool"].as_str(), request["arguments"].as_object()) {
                (Some(tool), Some(args)) => conn.call(tool, args.clone()).await,
                _ => Err(anyhow::anyhow!("invalid persistent MCP call")),
            },
            _ => Err(anyhow::anyhow!("unknown persistent MCP operation")),
        };
        let broken = result.as_ref().is_err_and(|err| !err.is::<RequestError>());
        let reply = match result {
            Ok(result) => json!({"result":result}),
            Err(error) => json!({"error":error.to_string()}),
        };
        let _ = timeout(Duration::from_secs(2), exchange(&mut stream, &reply)).await;
        if broken || operation == Some("stop") {
            break;
        }
    }
    // Unpublish the endpoint before releasing the lock, not after child shutdown.
    drop(listener);
    drop(_unlink);
    drop(lock);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_wait_consumes_the_original_timeout() {
        let request = json!({"timeout":2.0,"expires_at":12.0});
        assert_eq!(remaining(&request, 9.), Some(Duration::from_secs(2)));
        assert_eq!(remaining(&request, 11.5), Some(Duration::from_millis(500)));
        assert_eq!(remaining(&request, 12.), None);
        assert_eq!(remaining(&request, 13.), None);
        assert_eq!(remaining(&json!({"timeout":2.0}), 11.), None);
    }

    #[tokio::test]
    async fn busy_probe_keeps_the_socket_and_queues_the_real_call() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("busy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let proxy = Proxy {
            socket,
            deadline: Duration::from_millis(50),
        };
        // Deliberately leave the first probe unanswered. It is not a failed tool call.
        proxy.ping().await.unwrap();
        let (mut ping, _) = listener.accept().await.unwrap();
        assert_eq!(receive(&mut ping).await.unwrap()["op"], "ping");
        let (tools, _) = tokio::join!(proxy.tools(), async {
            let (mut request, _) = listener.accept().await.unwrap();
            let message = receive(&mut request).await.unwrap();
            assert_eq!(message["op"], "tools");
            assert!(message["expires_at"].is_number());
            exchange(&mut request, &json!({"result":[{"name":"ready"}]}))
                .await
                .unwrap();
        });
        assert_eq!(tools.unwrap()[0]["name"], "ready");
    }

    #[test]
    fn cleanup_leaves_a_file_that_replaced_the_socket() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("server.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let cleanup = Unlink::new(path.clone()).unwrap();
        let replacement = folder.path().join("replacement");
        fs::write(&replacement, "keep me").unwrap();
        fs::rename(&replacement, &path).unwrap();

        drop(cleanup);
        drop(listener);
        assert_eq!(fs::read_to_string(path).unwrap(), "keep me");
    }
}
