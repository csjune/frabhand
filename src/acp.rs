//! Agent Client Protocol adapter. It maps editor requests and updates onto the same agent and
//! session types as the CLI so an editor session can be reopened without a separate transcript format.

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use frabhand::{
    agent::Agent,
    attachments,
    auth::Store,
    commands,
    config::{self, Config, Settings},
    provider,
    session::{self, Session},
};
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};

#[derive(Clone)]
struct Wire {
    queue: mpsc::Sender<Value>,
    closed: Arc<Notify>,
}

impl Wire {
    fn send(&self, value: Value) {
        if self.queue.try_send(value).is_err() {
            self.closed.notify_one();
        }
    }

    async fn replay(&self, sid: &str, items: &[Value]) -> Result<()> {
        let mut tools = HashMap::new();
        for item in items {
            let tool_event = match (item["type"].as_str(), item["role"].as_str()) {
                (Some("function_call"), _) => {
                    Some(saved_call(item, &item["call_id"], item, &mut tools))
                }
                (Some("function_call_output"), _) => {
                    saved_result(&item["call_id"], &item["output"], &mut tools)
                }
                (_, Some("tool")) => {
                    saved_result(&item["tool_call_id"], &item["content"], &mut tools)
                }
                _ => None,
            };
            if let Some(event) = tool_event {
                self.queue.send(update(sid, event)).await?;
            }
            for call in item["tool_calls"].as_array().into_iter().flatten() {
                let event = saved_call(call, &call["id"], &call["function"], &mut tools);
                self.queue.send(update(sid, event)).await?;
            }
            for thought in item["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["text"].as_str())
            {
                if item["type"] == "reasoning" {
                    self.queue
                        .send(update(sid, text_chunk("agent_thought_chunk", thought)))
                        .await?;
                }
            }
            let kind = match item["role"].as_str() {
                Some("user" | "developer") => "user_message_chunk",
                Some("assistant") => "agent_message_chunk",
                _ => continue,
            };
            let visible = |text: &'_ str| {
                let body = if kind == "agent_message_chunk" {
                    text
                } else if let Some(output) = text.strip_prefix(Agent::SHARED_SHELL) {
                    output
                } else if item["role"] == "developer" || text.starts_with("[harness]") {
                    return None;
                } else {
                    frabhand::instructions::user_text(text)
                };
                Some(text_chunk(kind, body))
            };
            if let Some(content) = item["content"].as_str().and_then(visible) {
                self.queue.send(update(sid, content)).await?;
            }
            for block in item["content"].as_array().into_iter().flatten() {
                let content = match block["type"].as_str() {
                    Some("tool_use") => saved_call(block, &block["id"], block, &mut tools),
                    Some("tool_result") => {
                        let Some(result) =
                            saved_result(&block["tool_use_id"], &block["content"], &mut tools)
                        else {
                            continue;
                        };
                        result
                    }
                    Some("thinking") => {
                        let Some(thought) = block["thinking"].as_str() else {
                            continue;
                        };
                        text_chunk("agent_thought_chunk", thought)
                    }
                    Some("text" | "input_text" | "output_text") => {
                        let Some(chunk) = block["text"].as_str().and_then(visible) else {
                            continue;
                        };
                        chunk
                    }
                    Some("input_image" | "image_url" | "image") if kind == "user_message_chunk" => {
                        let url = block["image_url"]
                            .as_str()
                            .or_else(|| block["image_url"]["url"].as_str());
                        let pair = url
                            .and_then(|url| url.strip_prefix("data:")?.split_once(";base64,"))
                            .or_else(|| {
                                Some((
                                    block["source"]["media_type"].as_str()?,
                                    block["source"]["data"].as_str()?,
                                ))
                            });
                        let Some((mime, data)) = pair else {
                            continue;
                        };
                        json!({"sessionUpdate":kind,"content":{"type":"image","mimeType":mime,"data":data}})
                    }
                    _ => continue,
                };
                self.queue.send(update(sid, content)).await?;
            }
        }
        for tid in tools.into_values() {
            let value =
                json!({"sessionUpdate":"tool_call_update","toolCallId":tid,"status":"failed"});
            self.queue.send(update(sid, value)).await?;
        }
        Ok(())
    }
}

fn saved_call(
    item: &Value,
    id: &Value,
    function: &Value,
    calls: &mut HashMap<String, String>,
) -> Value {
    let tid = uuid::Uuid::new_v4().to_string();
    if let Some(id) = id.as_str() {
        calls.insert(id.into(), tid.clone());
    }
    let input = function["arguments"]
        .as_str()
        .and_then(|args| serde_json::from_str::<Value>(args).ok())
        .unwrap_or_else(|| item["input"].clone());
    let title = input["description"]
        .as_str()
        .or_else(|| function["name"].as_str())
        .unwrap_or("Tool");
    json!({"sessionUpdate":"tool_call","toolCallId":tid,"title":title,"kind":"execute",
        "status":"in_progress","rawInput":input})
}

fn saved_result(id: &Value, value: &Value, calls: &mut HashMap<String, String>) -> Option<Value> {
    let tid = calls.remove(id.as_str()?)?;
    let result = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    Some(tool_result(&tid, &result))
}

fn reply(id: Value, result: RpcResult<Value>) -> Value {
    match result {
        Ok(body) => json!({"jsonrpc":"2.0","id":id,"result":body}),
        Err(RpcError(code, message)) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
        }
    }
}

fn update(sid: &str, value: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":value}})
}

fn text_chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate":kind,"content":{"type":"text","text":text}})
}

struct RpcError(i32, &'static str);
type RpcResult<T> = std::result::Result<T, RpcError>;

fn field<'a>(params: &'a Value, key: &str) -> RpcResult<&'a str> {
    params[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or(RpcError(
            -32602,
            "A required string parameter is missing or invalid",
        ))
}

const INTERNAL: RpcError = RpcError(-32603, "Freehand could not complete the request");
const BUSY: RpcError = RpcError(-32000, "Session is busy or unavailable");

struct Prompt {
    text: String,
    images: Vec<(&'static str, Vec<u8>)>,
}

fn prompt(params: &Value) -> RpcResult<Prompt> {
    let blocks = params["prompt"]
        .as_array()
        .ok_or(RpcError(-32602, "prompt must be an array"))?;
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        let kind = block["type"].as_str();
        match kind {
            Some("text") => texts.push(
                block["text"]
                    .as_str()
                    .ok_or(RpcError(-32602, "Text content must be a string"))?
                    .to_owned(),
            ),
            Some("resource_link") => texts.push(format!(
                "{}: {}",
                field(block, "name")?,
                field(block, "uri")?
            )),
            Some("image" | "resource") => {
                let image = kind == Some("image");
                let resource = if image { block } else { &block["resource"] };
                let label = if image {
                    "image"
                } else {
                    field(resource, "uri")?
                };
                if !image && let Some(text) = resource["text"].as_str() {
                    texts.push(format!("{label}:\n{text}"));
                    continue;
                }
                let encoded = field(resource, if image { "data" } else { "blob" })?;
                let data = STANDARD
                    .decode(encoded)
                    .map_err(|_| RpcError(-32602, "Invalid base64 content"))?;
                let mime = resource["mimeType"].as_str().unwrap_or_default();
                if image || mime.starts_with("image/") {
                    let actual = provider::image_mime(&data)
                        .filter(|kind| *kind == mime && data.len() <= attachments::INPUT_MAX)
                        .ok_or(RpcError(
                            -32602,
                            "Image format, MIME type or size is unsupported",
                        ))?;
                    images.push((actual, data));
                } else {
                    let text = String::from_utf8(data)
                        .map_err(|_| RpcError(-32602, "Unsupported binary resource"))?;
                    texts.push(format!("{label}:\n{text}"));
                }
            }
            _ => return Err(RpcError(-32602, "Unsupported prompt content type")),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > 8 || (text.trim().is_empty() && images.is_empty()) {
        return Err(RpcError(
            -32602,
            "Prompt is empty or contains more than eight images",
        ));
    }
    Ok(Prompt { text, images })
}

fn turn_update(event: &Value, tool: &mut Option<String>, streamed: &mut String) -> Option<Value> {
    let value = match event["type"].as_str()? {
        "model_call" => {
            streamed.clear();
            return None;
        }
        "text_delta" => {
            let text = event["text"].as_str()?;
            streamed.push_str(text);
            text_chunk("agent_message_chunk", text)
        }
        "reasoning_delta" => text_chunk("agent_thought_chunk", event["text"].as_str()?),
        "text" => {
            let text = event["text"].as_str()?;
            let rest = text.strip_prefix(streamed.as_str()).unwrap_or(text);
            if rest.is_empty() {
                return None;
            }
            text_chunk("agent_message_chunk", rest)
        }
        "retry" | "transport_fallback" => text_chunk(
            "agent_message_chunk",
            "\n\n[Retrying the model request; partial output may repeat.]\n\n",
        ),
        "tool_start" => {
            let tid = uuid::Uuid::new_v4().to_string();
            *tool = Some(tid.clone());
            let title = event["args"]["description"]
                .as_str()
                .or_else(|| event["name"].as_str())
                .unwrap_or("Tool");
            json!({"sessionUpdate":"tool_call","toolCallId":tid,"title":title,
                "kind":"execute","status":"in_progress","rawInput":event["args"]})
        }
        "tool_end" => {
            let tid = tool.take()?;
            let result = event["result"].as_str().unwrap_or_default();
            tool_result(&tid, result)
        }
        "tool_output" => json!({"sessionUpdate":"tool_call_update","toolCallId":tool.as_ref()?,
        "status":"in_progress","content":[{"type":"content","content":{
            "type":"text","text":event["text"]
        }}]}),
        _ => return None,
    };
    Some(value)
}

fn tool_result(tid: &str, result: &str) -> Value {
    let status = if result.lines().last().is_some_and(|line| {
        line == "[exit 0]" || (line.starts_with("[exit 0 · ") && line.ends_with("s]"))
    }) {
        "completed"
    } else {
        "failed"
    };
    json!({"sessionUpdate":"tool_call_update","toolCallId":tid,"status":status,
        "content":[{"type":"content","content":{"type":"text","text":result}}]})
}

struct Active {
    id: Value,
    cancel: Option<oneshot::Sender<()>>,
}

struct Conversation {
    cwd: PathBuf,
    #[cfg(unix)]
    broker: Option<std::sync::Arc<crate::acp_mcp::Broker>>,
}

struct Server {
    home: PathBuf,
    overrides: Settings,
    trusted: bool,
    wire: Wire,
    store: Store,
    http: Client,
    initialized: bool,
    sessions: HashMap<String, Conversation>,
    active: HashMap<String, Active>,
    turns: JoinSet<(String, RpcResult<Value>)>,
}

impl Server {
    async fn dispatch(
        &mut self,
        method: &str,
        params: &Value,
        id: &Value,
    ) -> RpcResult<Option<Value>> {
        let result = match method {
            "initialize" => {
                if self.initialized {
                    return Err(RpcError(-32600, "Already initialized"));
                }
                if params["protocolVersion"].as_u64().is_none_or(|v| v == 0)
                    || params
                        .get("clientCapabilities")
                        .is_some_and(|v| !v.is_object())
                {
                    return Err(RpcError(
                        -32602,
                        "Invalid protocol version or client capabilities",
                    ));
                }
                self.initialized = true;
                json!({"protocolVersion":1,"agentInfo":{"name":"frabhand","version":env!("CARGO_PKG_VERSION")},
                    "agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"embeddedContext":true},
                    "mcpCapabilities":{"http":cfg!(unix),"sse":false}},"authMethods":[]})
            }
            _ if !self.initialized => {
                return Err(RpcError(-32600, "Initialize the connection first"));
            }
            "session/new" | "session/load" => self.open(params, method == "session/load").await?,
            "session/prompt" | "session/cancel" => {
                let sid = field(params, "sessionId")?;
                let conversation = self
                    .sessions
                    .get(sid)
                    .ok_or(RpcError(-32602, "Unknown sessionId"))?;
                if method == "session/prompt" {
                    if self.active.contains_key(sid) {
                        return Err(BUSY);
                    }
                    let prompt = prompt(params)?;
                    let cwd = &conversation.cwd;
                    let selected = session::find(&self.home, cwd, Some(sid)).map_err(|_| BUSY)?;
                    if selected.id != sid || !frabhand::platform::paths_match(&selected.cwd, cwd) {
                        return Err(BUSY);
                    }
                    let session = Session::open(&self.home, selected).map_err(|_| BUSY)?;
                    if !self
                        .store
                        .has_api_credentials(&session.config)
                        .map_err(|_| INTERNAL)?
                    {
                        return Err(RpcError(
                            -32000,
                            "Authentication required. Run `frabhand login` first.",
                        ));
                    }
                    #[cfg(unix)]
                    let broker = conversation.broker.clone();
                    self.start(
                        id.clone(),
                        session,
                        prompt,
                        #[cfg(unix)]
                        broker,
                    );
                    return Ok(None);
                }
                if let Some(cancel) = self
                    .active
                    .get_mut(sid)
                    .and_then(|active| active.cancel.take())
                {
                    let _ = cancel.send(());
                }
                json!({})
            }
            _ => return Err(RpcError(-32601, "Method not found")),
        };
        Ok(Some(result))
    }

    async fn open(&mut self, params: &Value, load: bool) -> RpcResult<Value> {
        #[cfg(not(unix))]
        if params
            .get("mcpServers")
            .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
        {
            return Err(RpcError(
                -32602,
                "Client-provided MCP servers are not yet supported",
            ));
        }
        let cwd = Path::new(field(params, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(RpcError(
                -32602,
                "cwd must be an existing absolute directory",
            ));
        }
        let cwd = frabhand::platform::canonicalize(cwd).map_err(|_| INTERNAL)?;
        #[cfg(unix)]
        let mcp = crate::acp_mcp::validate(params.get("mcpServers"), &cwd, &self.home)
            .map_err(|_| RpcError(-32602, "Invalid or duplicate client-provided MCP server"))?;
        let session = if load {
            let sid = field(params, "sessionId")?;
            if self.active.contains_key(sid) {
                return Err(BUSY);
            }
            if self.sessions.len() >= 64 && !self.sessions.contains_key(sid) {
                return Err(RpcError(-32001, "Too many open sessions"));
            }
            let selected = session::find(&self.home, &cwd, Some(sid))
                .map_err(|_| RpcError(-32602, "Session not found"))?;
            if selected.id != sid || !frabhand::platform::paths_match(&selected.cwd, &cwd) {
                return Err(RpcError(-32602, "Session or cwd does not match"));
            }
            Session::open(&self.home, selected).map_err(|_| BUSY)?
        } else {
            if self.sessions.len() >= 64 {
                return Err(RpcError(-32001, "Too many open sessions"));
            }
            let mut config = Config::new(
                config::settings(&self.home).map_err(|_| INTERNAL)?,
                self.overrides.clone(),
                self.trusted || config::project_trusted(&self.home, &cwd).map_err(|_| INTERNAL)?,
            )
            .map_err(|_| INTERNAL)?
            .interactive(true);
            frabhand::models::fit_effort(&self.home, &mut config);
            Session::create(&self.home, cwd.clone(), config).map_err(|_| INTERNAL)?
        };
        let sid = session.info.id.clone();
        #[cfg(unix)]
        let broker = {
            self.sessions.remove(&sid);
            crate::acp_mcp::Broker::start(self.http.clone(), mcp, &session.dir)
                .map_err(|_| RpcError(-32000, "Could not start session MCP broker"))?
                .map(std::sync::Arc::new)
        };
        if load {
            let mut history = session.replay_items().map_err(|_| INTERNAL)?.into_owned();
            frabhand::image_blobs::expand(&session.dir, &mut history);
            timeout(Duration::from_secs(5), self.wire.replay(&sid, &history))
                .await
                .map_err(|_| INTERNAL)?
                .map_err(|_| INTERNAL)?;
        }
        self.sessions.insert(
            sid.clone(),
            Conversation {
                cwd,
                #[cfg(unix)]
                broker,
            },
        );
        Ok(if load {
            json!({})
        } else {
            json!({"sessionId":sid})
        })
    }

    fn start(
        &mut self,
        id: Value,
        session: Session,
        prompt: Prompt,
        #[cfg(unix)] broker: Option<std::sync::Arc<crate::acp_mcp::Broker>>,
    ) {
        let sid = session.info.id.clone();
        let (cancel, stop) = oneshot::channel();
        self.active.insert(
            sid.clone(),
            Active {
                id,
                cancel: Some(cancel),
            },
        );
        let mut agent = Agent {
            session,
            store: self.store.clone(),
            http: self.http.clone(),
        };
        let wire = self.wire.clone();
        let home = self.home.clone();
        self.turns.spawn(async move {
            let Ok(images) =
                attachments::fit(prompt.images, agent.session.config.image_budget()).await
            else {
                return (
                    sid,
                    Err(RpcError(-32602, "Could not resize image for this model")),
                );
            };
            #[cfg(unix)]
            if let Some(broker) = &broker {
                broker.active(true);
                agent.session.acp_mcp = Some(broker.path.clone());
                agent
                    .session
                    .acp_mcp_names
                    .extend_from_slice(broker.names());
            }
            let mut tool = None;
            let mut streamed = String::new();
            let text = commands::expand(
                &home,
                &agent.session.info.cwd,
                agent.session.config.trusted,
                &prompt.text,
            )
            .unwrap_or(prompt.text);
            let user = provider::user_body(agent.session.config.provider, &text, &images);
            let mut cancelled = false;
            let result = agent
                .run_item(
                    Some((&text, user)),
                    |event| {
                        if let Some(value) = turn_update(&event, &mut tool, &mut streamed) {
                            wire.send(update(&sid, value));
                        }
                    },
                    async {
                        stop.await?;
                        cancelled = true;
                        Ok(())
                    },
                )
                .await;
            #[cfg(unix)]
            if let Some(broker) = &broker {
                broker.active(false);
            }
            if let Some(tid) = tool {
                wire.send(update(
                    &sid,
                    json!({"sessionUpdate":"tool_call_update","toolCallId":tid,"status":"failed"}),
                ));
            }
            let stop_reason = if cancelled {
                Ok("cancelled")
            } else if agent.session.info.status == "context_full" {
                Ok("max_tokens")
            } else {
                match result {
                    Ok(_) => Ok("end_turn"),
                    Err(e) if e.to_string().starts_with("max_turns=") => Ok("max_turn_requests"),
                    Err(_) => Err(RpcError(
                        -32603,
                        "The Freehand turn failed or reached a usage limit",
                    )),
                }
            };
            #[cfg(unix)]
            drop(broker);
            (sid, stop_reason.map(|reason| json!({"stopReason":reason})))
        });
    }

    async fn receive(&mut self, line: &[u8]) {
        let Ok(msg) = serde_json::from_slice::<Value>(line) else {
            self.wire
                .send(reply(Value::Null, Err(RpcError(-32700, "Parse error"))));
            return;
        };
        let Some(method) = msg["method"].as_str().filter(|_| {
            msg["jsonrpc"] == "2.0"
                && msg
                    .get("id")
                    .is_none_or(|id| id.is_null() || id.is_string() || id.is_i64() || id.is_u64())
        }) else {
            self.wire
                .send(reply(Value::Null, Err(RpcError(-32600, "Invalid request"))));
            return;
        };
        let id = msg.get("id");
        if id.is_none() && method != "session/cancel" {
            return;
        }
        if id.is_some_and(|id| self.active.values().any(|a| &a.id == id)) {
            self.wire.send(reply(
                Value::Null,
                Err(RpcError(-32600, "Duplicate outstanding request id")),
            ));
            return;
        }
        let empty = json!({});
        let params = msg.get("params").unwrap_or(&empty);
        let result = if params.is_object() {
            self.dispatch(method, params, id.unwrap_or(&Value::Null))
                .await
        } else {
            Err(RpcError(-32602, "params must be an object"))
        };
        if let Some(id) = id {
            match result {
                Ok(None) => (),
                result => self
                    .wire
                    .send(reply(id.clone(), result.map(|v| v.unwrap_or_default()))),
            }
        }
    }

    fn finished(&mut self, result: (String, RpcResult<Value>)) {
        if let Some(active) = self.active.remove(&result.0) {
            self.wire.send(reply(active.id, result.1));
        }
    }
}

fn input() -> mpsc::Receiver<io::Result<Vec<u8>>> {
    // One 20 MB original needs about 27 MB in base64. Keep the queued input byte bound unchanged.
    const MAX_MESSAGE: usize = 32 * 1024 * 1024;
    let (tx, rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let mut data = Vec::new();
            let result = (&mut stdin)
                .take((MAX_MESSAGE + 1) as u64)
                .read_until(b'\n', &mut data);
            let data = match result {
                Ok(0) => break,
                Ok(_) => {
                    if data.last() == Some(&b'\n') {
                        data.pop();
                    }
                    if data.len() > MAX_MESSAGE {
                        let _ = tx.blocking_send(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "ACP message exceeds 32 MiB",
                        )));
                        break;
                    }
                    data
                }
                Err(err) => {
                    let _ = tx.blocking_send(Err(err));
                    break;
                }
            };
            if tx.blocking_send(Ok(data)).is_err() {
                break;
            }
        }
    });
    rx
}

use std::io::Read;

pub async fn serve(
    home: PathBuf,
    overrides: Settings,
    trusted: bool,
    store: Store,
    http: Client,
) -> Result<()> {
    let mut input = input();
    let (queue, mut output) = mpsc::channel::<Value>(128);
    let (done, written) = oneshot::channel();
    let closed = Arc::new(Notify::new());
    let broken = closed.clone();
    std::thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        while let Some(value) = output.blocking_recv() {
            let result = (|| -> Result<()> {
                serde_json::to_writer(&mut stdout, &value)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
                Ok(())
            })();
            if result.is_err() {
                broken.notify_one();
                break;
            }
        }
        let _ = done.send(());
    });
    let wire = Wire {
        queue,
        closed: closed.clone(),
    };
    let mut server = Server {
        home,
        overrides,
        trusted,
        wire,
        store,
        http,
        initialized: false,
        sessions: HashMap::new(),
        active: HashMap::new(),
        turns: JoinSet::new(),
    };
    loop {
        tokio::select! {
            _ = closed.notified() => break,
            _ = tokio::signal::ctrl_c() => break,
            result = server.turns.join_next(), if !server.turns.is_empty() => {
                let Some(Ok(result)) = result else { break; };
                server.finished(result);
            }
            line = input.recv() => match line {
                Some(Ok(line)) => server.receive(&line).await,
                Some(Err(_)) => {
                    server.wire.send(reply(Value::Null, Err(RpcError(-32600, "Could not read ACP message"))));
                    break;
                }
                None => break,
            }
        }
    }
    for active in server.active.values_mut() {
        if let Some(cancel) = active.cancel.take() {
            let _ = cancel.send(());
        }
    }
    let _ = timeout(Duration::from_secs(5), async {
        while let Some(result) = server.turns.join_next().await {
            if let Ok(result) = result {
                server.finished(result);
            }
        }
    })
    .await;
    drop(server);
    // A disconnected client is a normal shutdown, even if the stdout thread is
    // still waiting for its pipe to become writable.
    let _ = timeout(Duration::from_secs(5), written).await;
    Ok(())
}
