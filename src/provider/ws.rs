//! Responses WebSocket transport for mid-turn steering. Track which queued items reached the
//! server so items the connection did not accept can still be handled by the agent.

use super::{
    ApiError, Delta, MAX_RESPONSE, Reply, decode_with_steering, responses_delta, retry_header,
};
use crate::{
    agent::Steering,
    auth::Credential,
    config::{Config, Provider},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config, connect_async_with_config,
    tungstenite::{
        Error as WsError, Message,
        client::IntoClientRequest,
        handshake::client::{Request, Response},
        protocol::WebSocketConfig,
    },
};

#[derive(Default)]
struct Chain {
    id: Option<String>,
    pending: VecDeque<usize>,
    accepted: Vec<usize>,
    consumed: Vec<usize>,
    sent: usize,
    items: BTreeMap<u64, Value>,
    output: Vec<Value>,
    last: Option<Value>,
    usage: Value,
    active: bool,
}

impl Chain {
    fn event(&mut self, event: Value, inbox: &Steering) -> Result<bool> {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "response.steer.accepted" => {
                if let Some(index) = self.pending.pop_front() {
                    self.accepted.push(index);
                }
            }
            "response.steer.failed" => {
                self.pending.pop_front();
            }
            "response.created" => {
                ensure!(
                    !self.active || self.id.is_none(),
                    "unexpected concurrent WebSocket response"
                );
                if self.id.is_some() {
                    for index in self.accepted.drain(..) {
                        self.output.push(super::user_body(
                            Provider::OpenaiResponses,
                            &inbox.queued[index],
                            &[],
                        ));
                        self.consumed.push(index);
                    }
                }
                self.id = Some(
                    event["response"]["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("WebSocket response has no ID")?
                        .into(),
                );
                self.items.clear();
                self.active = true;
            }
            "response.output_item.done" => {
                let index = event["output_index"]
                    .as_u64()
                    .unwrap_or(self.items.len() as u64);
                self.items.insert(index, event["item"].clone());
            }
            "response.completed" | "response.incomplete" => {
                let mut response = event["response"].clone();
                ensure!(response.is_object(), "invalid WebSocket response");
                if !self.items.is_empty() {
                    response["output"] = json!(
                        std::mem::take(&mut self.items)
                            .into_values()
                            .collect::<Vec<_>>()
                    );
                }
                let items = super::array(&response["output"]);
                self.output.extend_from_slice(items);
                let tool_calls = items.iter().any(|item| item["type"] == "function_call");
                add_usage(&mut self.usage, &response["usage"]);
                self.last = Some(response);
                self.active = false;
                if tool_calls {
                    return Ok(true);
                }
            }
            "error" | "response.failed" => {
                let status = event["status"]
                    .as_u64()
                    .and_then(|code| u16::try_from(code).ok());
                let body = if kind == "response.failed" {
                    event["response"].clone()
                } else {
                    event
                };
                let mut error = ApiError {
                    status: status.unwrap_or(200),
                    body,
                    retry_after: None,
                };
                if error.plan_limit() {
                    error.status = 429;
                }
                return Err(error.into());
            }
            _ => (),
        }
        Ok(!self.active
            && self.last.is_some()
            && self.pending.is_empty()
            && self.accepted.is_empty())
    }
}

fn add_usage(total: &mut Value, usage: &Value) {
    if let Some(n) = usage.as_u64() {
        *total = json!(total.as_u64().unwrap_or(0).saturating_add(n));
    } else if let Some(data) = usage.as_object() {
        for (key, value) in data {
            if value.is_number() || value.is_object() {
                add_usage(&mut total[key], value);
            }
        }
    }
}

fn bypass(host: &str, port: u16, exclusions: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return true;
    }
    exclusions
        .split(',')
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .any(|domain| {
            if domain == "*" {
                return true;
            }
            let (domain, match_port) = if let Some((domain, port_str)) = domain.rsplit_once(':') {
                if !domain.contains(':') || domain.ends_with(']') {
                    (domain, port_str.parse::<u16>().is_ok_and(|n| n == port))
                } else {
                    (domain, true)
                }
            } else {
                (domain, true)
            };
            let domain = domain
                .trim_start_matches('.')
                .trim_matches(['[', ']'])
                .to_ascii_lowercase();
            match_port
                && (host == domain
                    || host
                        .strip_suffix(&domain)
                        .is_some_and(|prefix| prefix.ends_with('.')))
        })
}

async fn tunnel(proxy: &reqwest::Url, target: &reqwest::Url) -> Result<TcpStream> {
    ensure!(
        proxy.scheme() == "http",
        "WebSocket needs an HTTP CONNECT proxy"
    );
    let host = proxy
        .host_str()
        .context("proxy lacks a host")?
        .trim_matches(['[', ']']);
    let port = proxy
        .port_or_known_default()
        .context("proxy lacks a port")?;
    let mut socket = TcpStream::connect((host, port))
        .await
        .context("connect to WebSocket proxy")?;
    let host = target.host_str().context("WebSocket lacks a host")?;
    let port = target
        .port_or_known_default()
        .context("WebSocket lacks a port")?;
    let authority = format!("{host}:{port}");
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let mut login: Vec<_> = percent_encoding::percent_decode_str(proxy.username()).collect();
        login.push(b':');
        login.extend(percent_encoding::percent_decode_str(
            proxy.password().unwrap_or_default(),
        ));
        let secret = STANDARD.encode(login);
        request.push_str(&format!("Proxy-Authorization: Basic {secret}\r\n"));
    }
    request.push_str("\r\n");
    socket
        .write_all(request.as_bytes())
        .await
        .context("request WebSocket tunnel")?;
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        ensure!(
            header.len() < 16_384,
            "WebSocket proxy response was too large"
        );
        header.push(
            socket
                .read_u8()
                .await
                .context("read WebSocket proxy response")?,
        );
    }
    let reply = std::str::from_utf8(&header).context("invalid WebSocket proxy response")?;
    let status = reply.split_ascii_whitespace().nth(1);
    ensure!(
        status == Some("200"),
        "WebSocket proxy did not open a tunnel"
    );
    Ok(socket)
}

async fn connect(
    target: &reqwest::Url,
    request: Request,
    socket: WebSocketConfig,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), anyhow::Error> {
    let exclusions = std::env::var("no_proxy")
        .or_else(|_| std::env::var("NO_PROXY"))
        .unwrap_or_default();
    let host = target.host_str().unwrap_or_default();
    let port = target.port_or_known_default().unwrap_or_default();
    if !bypass(host, port, &exclusions) {
        let names: &[&str] = if target.scheme() == "wss" {
            &[
                "https_proxy",
                "HTTPS_PROXY",
                "http_proxy",
                "HTTP_PROXY",
                "all_proxy",
                "ALL_PROXY",
            ]
        } else {
            &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
        };
        if let Some(proxy) = names.iter().find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }) {
            let proxy = reqwest::Url::parse(&proxy)
                .map_err(|_| anyhow::anyhow!("invalid WebSocket proxy URL"))?;
            let tcp = tunnel(&proxy, target).await?;
            return client_async_tls_with_config(request, tcp, Some(socket), None)
                .await
                .map_err(Into::into);
        }
    }
    connect_async_with_config(request, Some(socket), false)
        .await
        .map_err(Into::into)
}

pub async fn send(
    cfg: &Config,
    credential: &Credential,
    body: &Value,
    inbox: &mut Steering,
    mut on_delta: impl FnMut(Delta<'_>),
) -> Result<Reply> {
    let endpoint = format!("{}/responses", cfg.api_base.trim_end_matches('/'));
    let mut url = reqwest::Url::parse(&endpoint)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|_| anyhow::anyhow!("invalid WebSocket URL"))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .context("build WebSocket request")?;
    if let Some(token) = &credential.token {
        let mut value = format!("Bearer {token}").parse::<reqwest::header::HeaderValue>()?;
        value.set_sensitive(true);
        request.headers_mut().insert("authorization", value);
    }
    if let Some(id) = body["prompt_cache_key"]
        .as_str()
        .and_then(|id| id.rsplit('-').next())
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    {
        request
            .headers_mut()
            .insert("session_id", id.to_string().parse()?);
    }
    let start = Instant::now();
    let socket_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_RESPONSE))
        .max_frame_size(Some(MAX_RESPONSE));
    let connected = timeout_at(
        start + Duration::from_secs(15),
        connect(&url, request, socket_config),
    )
    .await
    .context("WebSocket handshake timed out")?;
    let (mut ws, _) = connected.map_err(|error| match error.downcast::<WsError>() {
        Ok(WsError::Http(response))
            if matches!(response.status().as_u16(), 401 | 408 | 429 | 500..=599) =>
        {
            let body = response
                .body()
                .as_ref()
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or_default();
            ApiError {
                status: response.status().as_u16(),
                body,
                retry_after: retry_header(response.headers()),
            }
            .into()
        }
        _ => anyhow::anyhow!("WebSocket upgrade was not available"),
    })?;
    let mut body = body
        .as_object()
        .cloned()
        .context("invalid Responses request")?;
    body.remove("stream");
    body.insert("type".into(), json!("response.create"));
    ws.send(Message::Text(Value::Object(body).to_string().into()))
        .await
        .context("send WebSocket request")?;
    let mut chain = Chain::default();
    let mut size = 0_usize;
    let mut clock = super::StreamClock::new(cfg.stream_idle_timeout());
    let mut final_wait = None;
    loop {
        let deadline = final_wait.unwrap_or_else(|| clock.deadline());
        if Instant::now() >= deadline {
            if final_wait.is_none() {
                return Err(anyhow::Error::new(super::StreamInterrupted)
                    .context("WebSocket stalled without reply data"));
            }
            break;
        }
        if chain.active
            && let Some(id) = &chain.id
        {
            while chain.sent < inbox.queued.len() {
                let index = chain.sent;
                let command = json!({"type":"response.steer","previous_response_id":id,"input":inbox.queued[index]});
                timeout_at(deadline, ws.send(Message::Text(command.to_string().into()))).await??;
                chain.pending.push_back(index);
                chain.sent += 1;
            }
        }
        let frame = tokio::select! {
            frame = ws.next() => frame,
            _ = inbox.receive(), if inbox.queued.len() < 32 => continue,
            _ = tokio::time::sleep_until(deadline) => continue,
        };
        let Some(frame) = frame else {
            break;
        };
        let frame = frame.context("WebSocket model connection was interrupted")?;
        clock.received(false);
        match frame {
            Message::Text(data) => {
                size += data.len();
                ensure!(
                    size <= MAX_RESPONSE,
                    "WebSocket model response exceeded 32 MB"
                );
                let data: Value =
                    serde_json::from_str(&data).context("invalid WebSocket model event")?;
                if matches!(
                    data["type"].as_str(),
                    Some("ping" | "keepalive" | "heartbeat")
                ) {
                    continue;
                }
                clock.received(true);
                if let Some(delta) = responses_delta(&data) {
                    on_delta(delta);
                }
                if chain.event(data, inbox)? {
                    break;
                }
                final_wait = (chain.last.is_some() && !chain.active)
                    .then(|| Instant::now() + Duration::from_secs(3));
            }
            Message::Ping(_) => timeout_at(deadline, ws.flush()).await??,
            Message::Close(_) => break,
            _ => (),
        }
    }
    if chain.active {
        bail!("the WebSocket closed before the model finished");
    }
    let mut response = chain
        .last
        .context("the WebSocket did not return a model response")?;
    response["output"] = json!(chain.output);
    response["usage"] = chain.usage;
    let reply = decode_with_steering(Provider::OpenaiResponses, response, &chain.consumed)?;
    inbox.consumed(&chain.consumed);
    Ok(reply)
}

#[cfg(test)]
mod proxy_tests {
    use super::*;

    #[tokio::test]
    async fn connects_through_http_proxy_without_consuming_tunnel_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = reqwest::Url::parse(&format!(
            "http://name:p%40ss@{}",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(stream.read_u8().await.unwrap());
            }
            let request = String::from_utf8(header).unwrap();
            assert!(request.starts_with("CONNECT model.invalid:443 HTTP/1.1\r\n"));
            assert!(request.contains(&format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("name:p@ss")
            )));
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nfirst bytes")
                .await
                .unwrap();
        });
        let target = reqwest::Url::parse("wss://model.invalid/v1/responses").unwrap();
        let mut stream = tunnel(&proxy, &target).await.unwrap();
        let mut bytes = [0u8; 11];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"first bytes");
        server.await.unwrap();
        assert!(bypass("localhost", 8080, ""));
        assert!(bypass("api.example.test", 443, ".example.test:443"));
        assert!(!bypass("api.example.test", 80, ".example.test:443"));
    }
}
