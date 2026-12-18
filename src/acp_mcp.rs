//! Broker for MCP servers supplied by an ACP client. The broker limits editor-owned server
//! access to active turns so transient editor configuration does not leak into personal MCP settings.

use anyhow::{Context, Result, bail, ensure};
use frabhand::{
    mcp::{self, Connection, Spec},
    session,
};
use reqwest::{
    Client,
    header::{HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{Mutex, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;

pub type Specs = BTreeMap<String, Spec>;

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| !s.contains('\0'))
        .context("invalid MCP string")
}

fn pairs(value: &Value) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for item in value.as_array().context("invalid MCP name/value pairs")? {
        let name = text(&item["name"])?;
        ensure!(!name.is_empty(), "empty MCP name");
        ensure!(
            out.insert(name.to_owned(), text(&item["value"])?.to_owned())
                .is_none(),
            "duplicate MCP name"
        );
    }
    Ok(out)
}

pub fn validate(value: Option<&Value>, cwd: &Path, home: &Path) -> Result<Specs> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let items = value.as_array().context("MCP servers must be an array")?;
    ensure!(items.len() <= 64, "too many ACP MCP servers");
    if items.is_empty() {
        return Ok(BTreeMap::new());
    }
    let global = mcp::servers(home)?;
    let mut specs = BTreeMap::new();
    for item in items {
        let name = text(&item["name"])?;
        ensure!(
            name.len() <= 128
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
            "invalid MCP server name"
        );
        ensure!(
            !global.contains_key(name) && !specs.contains_key(name),
            "duplicate MCP server name"
        );
        let mut spec = Spec {
            literal: true,
            ..Spec::default()
        };
        match item.get("type").map(text).transpose()?.unwrap_or("stdio") {
            "stdio" => {
                let command = text(&item["command"])?;
                ensure!(!command.is_empty(), "empty MCP command");
                let args = item["args"]
                    .as_array()
                    .context("MCP args must be an array")?;
                spec.command = Some(command.into());
                spec.args = args
                    .iter()
                    .map(|arg| text(arg).map(str::to_owned))
                    .collect::<Result<_>>()?;
                spec.env = pairs(&item["env"])?;
                ensure!(
                    spec.env.keys().all(|key| !key.contains('=')),
                    "invalid MCP environment name"
                );
                spec.cwd = Some(cwd.to_owned());
            }
            "http" => {
                spec.url = Some(text(&item["url"])?.into());
                let url = spec.url()?.context("missing MCP URL")?;
                ensure!(url.port() != Some(0), "invalid MCP port");
                spec.headers = pairs(&item["headers"])?;
                for (name, value) in &spec.headers {
                    HeaderName::try_from(name.as_str())
                        .map_err(|_| anyhow::anyhow!("invalid MCP header name"))?;
                    HeaderValue::try_from(value)
                        .map_err(|_| anyhow::anyhow!("invalid MCP header value"))?;
                }
            }
            _ => bail!("only stdio and streamable HTTP are supported"),
        }
        specs.insert(name.to_owned(), spec);
    }
    Ok(specs)
}

pub struct Broker {
    root: PathBuf,
    pub path: PathBuf,
    task: JoinHandle<()>,
    active: watch::Sender<bool>,
    names: Vec<String>,
    _lease: fs::File,
}

impl Broker {
    pub fn start(http: Client, specs: Specs, directory: &Path) -> Result<Option<Self>> {
        if specs.is_empty() {
            return Ok(None);
        }
        let lease = session::private_file(&directory.join("acp.lock"), false)?;
        fs2::FileExt::try_lock_exclusive(&lease)
            .context("this session is connected to another editor")?;
        let names = specs.keys().cloned().collect();
        let root = Path::new("/tmp").join(format!("freehand-rs-acp-{}", Uuid::new_v4().simple()));
        let mut create = fs::DirBuilder::new();
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700).create(&root)?;
        let path = root.join("mcp.sock");
        let listener = match UnixListener::bind(&path).and_then(|listener| {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(listener)
        }) {
            Ok(listener) => listener,
            Err(err) => {
                let _ = fs::remove_dir_all(&root);
                return Err(err.into());
            }
        };
        let slots: Slots = specs
            .into_iter()
            .map(|(name, spec)| (name, (spec, Mutex::new(None))))
            .collect();
        let slots = Arc::new(slots);
        let (active, state) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    _ = requests.join_next(), if !requests.is_empty() => {},
                    connection = listener.accept() => {
                        let Ok((stream, _)) = connection else { break; };
                        if requests.len() >= 16 || !*state.borrow() { continue; }
                        requests.spawn(handle(stream, slots.clone(), http.clone(), state.clone()));
                    }
                }
            }
        });
        Ok(Some(Self {
            root,
            path,
            task,
            active,
            names,
            _lease: lease,
        }))
    }

    pub fn active(&self, value: bool) {
        self.active.send_replace(value);
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.root);
    }
}

type Slots = BTreeMap<String, (Spec, Mutex<Option<Connection>>)>;

async fn handle(
    mut stream: UnixStream,
    slots: Arc<Slots>,
    http: Client,
    mut active: watch::Receiver<bool>,
) {
    if !*active.borrow_and_update() {
        return;
    }
    let Ok(Ok(message)) = timeout(
        Duration::from_secs(5),
        crate::mcp_persistent::receive(&mut stream),
    )
    .await
    else {
        return;
    };
    let mut leftover = [0; 1];
    let answer = tokio::select! {
        _ = active.changed() => return,
        _ = stream.read(&mut leftover) => return,
        reply = dispatch(&message, &slots, http) => match reply {
            Ok(result) => json!({"result":result}),
            Err(_) => json!({"error":"Session MCP request failed or disconnected"}),
        },
    };
    let _ = timeout(
        Duration::from_secs(2),
        crate::mcp_persistent::exchange(&mut stream, &answer),
    )
    .await;
}

async fn dispatch(message: &Value, slots: &Slots, http: Client) -> Result<Value> {
    let method = message["op"].as_str().context("missing MCP operation")?;
    if method == "list" {
        return Ok(json!(slots.keys().collect::<Vec<_>>()));
    }
    let name = message["name"].as_str().context("missing MCP name")?;
    let Some((spec, slot)) = slots.get(name) else {
        bail!("invalid MCP name");
    };
    let mut slot = slot.try_lock().context("server is busy")?;
    let seconds = message["timeout"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(120.0)
        .min(120.0);
    let duration = Duration::from_secs_f64(seconds.max(0.001));
    // A dropped request must not leave an in-flight exchange in the reusable connection.
    let mut conn = match slot.take() {
        Some(conn) => conn,
        None => timeout(duration, Connection::open(http, spec.clone(), duration)).await??,
    };
    conn.set_timeout(duration);
    let result = match method {
        "tools" => timeout(duration, conn.tools()).await??.into(),
        "call" => {
            let tool = text(&message["tool"])?;
            let args = message["arguments"]
                .as_object()
                .context("invalid tool arguments")?;
            timeout(duration, conn.call(tool, args.clone())).await??
        }
        _ => bail!("invalid MCP operation"),
    };
    *slot = Some(conn);
    Ok(result)
}

pub async fn ask(socket: &Path, message: &Value, deadline: Duration) -> Result<Value> {
    timeout(deadline, crate::mcp_persistent::request(socket, message))
        .await
        .context("session MCP request timed out")?
}

pub fn socket() -> Option<PathBuf> {
    env::var_os(session::ACP_MCP_ENV).map(PathBuf::from)
}
