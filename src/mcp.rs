//! MCP client transports and configuration. Keep stdio and HTTP framing behind one connection
//! interface so the CLI and editor broker can share request handling.

use crate::{config, wire};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Client as HttpClient, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const PROTOCOL: &str = "2025-06-18";

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Spec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub persistent: bool,
    #[serde(skip)]
    pub literal: bool,
}

impl Spec {
    pub fn url(&self) -> Result<Option<Url>> {
        self.url
            .as_deref()
            .map(|raw| {
                let url = Url::parse(raw).context("invalid MCP URL")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none(),
                    "MCP URL must be HTTP(S), without user info or a fragment"
                );
                Ok(url)
            })
            .transpose()
    }
}

pub fn servers(home: &Path) -> Result<BTreeMap<String, Spec>> {
    Ok(config::document(home)?
        .get("mcp_servers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| {
            let spec: Spec = serde_json::from_value(value.clone()).ok()?;
            (spec.url.is_some() || spec.command.is_some()).then(|| (name.clone(), spec))
        })
        .collect())
}

pub fn edit(home: &Path, name: &str, spec: Option<&Spec>) -> Result<()> {
    config::edit_document(home, |config| {
        let servers = config
            .entry("mcp_servers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("mcp_servers must be an object")?;
        if let Some(spec) = spec {
            ensure!(
                name.as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
                "a server name must start with a letter or digit and use only letters, digits, _, . or -"
            );
            servers.insert(name.into(), serde_json::to_value(spec)?);
        } else {
            ensure!(
                servers.remove(name).is_some(),
                "no MCP server named {name:?}"
            );
        }
        Ok(())
    })
}

fn expand(mut text: &str) -> String {
    let mut result = String::new();
    while let Some(open) = text.find("${") {
        result.push_str(&text[..open]);
        let tail = &text[open + 2..];
        if let Some((name, rest)) = tail.split_once('}') {
            let valid = name
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if valid {
                result.push_str(&env::var(name).unwrap_or_default());
                text = rest;
                continue;
            }
        }
        result.push_str("${");
        text = tail;
    }
    result.push_str(text);
    result
}

pub fn expanded_env(spec: &Spec) -> BTreeMap<&str, String> {
    spec.env
        .iter()
        .map(|(key, value)| {
            (
                key.as_str(),
                if spec.literal {
                    value.clone()
                } else {
                    expand(value)
                },
            )
        })
        .collect()
}

struct Process {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    group: Option<u32>,
    _child: Child,
}

impl Process {
    fn new(spec: Spec) -> Result<Self> {
        let env = expanded_env(&spec);
        let mut command = Command::new(
            spec.command
                .as_ref()
                .context("MCP stdio server has no command")?,
        );
        command
            .args(&spec.args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(cwd) = spec.cwd {
            command.current_dir(cwd);
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context("could not start MCP server")?;
        Ok(Self {
            input: child.stdin.take().context("missing MCP stdin")?,
            output: BufReader::new(child.stdout.take().context("missing MCP stdout")?),
            group: child.id(),
            _child: child,
        })
    }

    async fn send(&mut self, value: &Value) -> Result<()> {
        let mut data = serde_json::to_vec(value)?;
        data.push(b'\n');
        self.input
            .write_all(&data)
            .await
            .context("the MCP server closed its input")
    }

    async fn receive(&mut self) -> Result<Value> {
        let mut data = Vec::new();
        loop {
            ensure!(
                wire::line(&mut self.output, &mut data).await?,
                "the MCP server closed its output"
            );
            if let Ok(value @ Value::Object(_)) = serde_json::from_slice(&data) {
                return Ok(value);
            }
            data.clear();
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.group {
            #[cfg(unix)]
            // SAFETY: the child is still owned and was started in its own process group.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

struct Http {
    client: HttpClient,
    url: Url,
    headers: HeaderMap,
    session: Option<HeaderValue>,
    version: Option<HeaderValue>,
    inbox: VecDeque<Value>,
}

impl Http {
    fn new(client: HttpClient, url: Url, spec: Spec) -> Result<Self> {
        let literal = spec.literal;
        let headers = spec
            .headers
            .into_iter()
            .map(|(key, value)| {
                let key = HeaderName::try_from(key).context("invalid MCP header name")?;
                let mut value = HeaderValue::try_from(if literal { value } else { expand(&value) })
                    .context("invalid MCP header value")?;
                value.set_sensitive(true);
                Ok((key, value))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            client,
            url,
            headers,
            session: None,
            version: None,
            inbox: VecDeque::new(),
        })
    }

    fn ingest(&mut self, bytes: &[u8], id: Option<&Value>) -> bool {
        match serde_json::from_slice(bytes) {
            Ok(Value::Array(items)) => self
                .inbox
                .extend(items.into_iter().filter(Value::is_object)),
            Ok(value @ Value::Object(_)) => self.inbox.push_back(value),
            _ => (),
        }
        id.is_some_and(|id| {
            self.inbox
                .iter()
                .any(|msg| msg.get("id") == Some(id) && msg.get("method").is_none())
        })
    }

    async fn send(&mut self, value: &Value) -> Result<()> {
        let mut headers = self.headers.clone();
        headers.insert(
            "accept",
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        if let Some(session) = &self.session {
            headers.insert("mcp-session-id", session.clone());
        }
        if let Some(version) = &self.version {
            headers.insert("mcp-protocol-version", version.clone());
        }
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .json(value)
            .send()
            .await
            .map_err(|e| e.without_url())
            .context("could not reach the MCP server")?;
        ensure!(
            !response.status().is_redirection(),
            "MCP server redirected (HTTP {}); redirects are not followed because headers belong to the \
             configured address only. Check the complete endpoint with the service provider.",
            response.status()
        );
        ensure!(
            response.status().is_success(),
            "MCP server answered HTTP {}",
            response.status()
        );
        if let Some(id) = response.headers().get("mcp-session-id") {
            self.session = Some(id.clone());
        }
        let wanted = value.get("id").filter(|_| value.get("method").is_some());
        if wanted.is_none() {
            return Ok(());
        }
        let sse = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|h| h.split(';').next() == Some("text/event-stream"));
        let mut data = Vec::new();
        let mut frame = Vec::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
            size += chunk.len();
            ensure!(size <= wire::MAX_MESSAGE, "MCP response exceeds 16 MiB");
            data.extend_from_slice(&chunk);
            if sse {
                let mut start = 0;
                while let Some(offset) = data[start..].iter().position(|&b| b == b'\n') {
                    let end = start + offset;
                    let line = &data[start..end];
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    start = end + 1;
                    if line.is_empty() {
                        if self.ingest(&frame, wanted) {
                            return Ok(());
                        }
                        frame.clear();
                    } else if let Some(field) = line.strip_prefix(b"data:") {
                        frame.extend_from_slice(field.strip_prefix(b" ").unwrap_or(field));
                        frame.push(b'\n');
                    }
                }
                data.drain(..start);
            }
        }
        if sse {
            if let Some(field) = data.strip_prefix(b"data:") {
                frame.extend_from_slice(field);
            }
            self.ingest(&frame, wanted);
        } else {
            self.ingest(&data, wanted);
        }
        Ok(())
    }
}

enum Transport {
    Stdio(Box<Process>),
    Http(Box<Http>),
}

impl Transport {
    async fn send(&mut self, message: Value) -> Result<()> {
        match self {
            Self::Stdio(process) => process.send(&message).await,
            Self::Http(http) => http.send(&message).await,
        }
    }

    async fn receive(&mut self) -> Result<Value> {
        match self {
            Self::Stdio(process) => process.receive().await,
            Self::Http(http) => http
                .inbox
                .pop_front()
                .context("MCP response did not include a reply"),
        }
    }
}

pub struct Connection {
    transport: Transport,
    next: u64,
    deadline: Duration,
}

#[derive(Debug)]
pub struct RequestError {
    method: String,
    code: i64,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP request {} failed (code {})", self.method, self.code)
    }
}

impl std::error::Error for RequestError {}

impl Connection {
    pub async fn open(http: HttpClient, spec: Spec, deadline: Duration) -> Result<Self> {
        let transport = if let Some(url) = spec.url()? {
            Transport::Http(Box::new(Http::new(http, url, spec)?))
        } else {
            ensure!(
                !spec.persistent,
                "persistent MCP stdio servers are not yet supported in Rust"
            );
            Transport::Stdio(Box::new(Process::new(spec)?))
        };
        let mut this = Self {
            transport,
            next: 0,
            deadline,
        };
        let hello = this
            .request(
                "initialize",
                Some(json!({"protocolVersion":PROTOCOL, "capabilities":{},
            "clientInfo":{"name":"frabhand", "version": env!("CARGO_PKG_VERSION")}})),
            )
            .await?;
        if let Transport::Http(http) = &mut this.transport {
            http.version = Some(HeaderValue::try_from(
                hello["protocolVersion"].as_str().unwrap_or(PROTOCOL),
            )?);
        }
        timeout(
            deadline,
            this.transport
                .send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"})),
        )
        .await
        .context("MCP initialize notification timed out")??;
        Ok(this)
    }

    pub fn set_timeout(&mut self, deadline: Duration) {
        self.deadline = deadline;
    }

    #[cfg(unix)]
    pub async fn wait_for_stdio_exit(&mut self) -> Result<()> {
        let Transport::Stdio(process) = &mut self.transport else {
            bail!("only a stdio MCP server has a child process");
        };
        process
            ._child
            .wait()
            .await
            .context("wait for the MCP server")?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.next += 1;
        let id = json!(self.next);
        let mut request = json!({"jsonrpc":"2.0", "id":id, "method":method});
        if let Some(params) = params {
            request["params"] = params;
        }
        timeout(self.deadline, async {
            self.transport.send(request).await?;
            loop {
                let msg = self.transport.receive().await?;
                if let Some(method) = msg.get("method") {
                    if let Some(id) = msg.get("id") {
                        let reply = if method == "ping" {
                            json!({"jsonrpc":"2.0", "id": id, "result":{}})
                        } else {
                            json!({"jsonrpc":"2.0", "id": id, "error":{"code":-32601,"message":"not supported"}})
                        };
                        self.transport.send(reply).await?;
                    }
                } else if msg.get("id") == Some(&id) {
                    if !msg["error"].is_null() {
                        return Err(RequestError {
                            method: method.into(),
                            code: msg["error"]["code"].as_i64().unwrap_or(-32603),
                        }.into());
                    }
                    return msg.get("result").filter(|r| r.is_object()).cloned().context("invalid MCP result");
                }
            }
        }).await.with_context(|| format!("MCP request {method} timed out"))?
    }

    pub async fn tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        let mut params = None;
        for _ in 0..50 {
            let page = self.request("tools/list", params).await?;
            tools.extend(
                page["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| t["name"].as_str().is_some_and(|n| !n.is_empty()))
                    .cloned(),
            );
            let cursor = &page["nextCursor"];
            if cursor.is_null() || cursor == "" {
                return Ok(tools);
            }
            let cursor = cursor.as_str().context("invalid MCP tools cursor")?;
            ensure!(seen.insert(cursor.to_owned()), "repeated MCP tools cursor");
            params = Some(json!({"cursor":cursor}));
        }
        bail!("MCP tool list exceeded 50 pages")
    }

    pub async fn call(&mut self, tool: &str, arguments: Map<String, Value>) -> Result<Value> {
        self.request(
            "tools/call",
            Some(json!({"name":tool, "arguments":arguments})),
        )
        .await
    }
}
