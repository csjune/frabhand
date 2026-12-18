//! The shell-facing MCP command. Model calls still use the shell; the command invokes an MCP server
//! without adding its tool descriptions to the model's tool list.

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use frabhand::{
    mcp::{self, Connection, Spec},
    session,
};
use reqwest::Client;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Read},
    path::Path,
    time::Duration,
};

#[derive(Subcommand)]
pub enum Action {
    /// List configured MCP servers.
    List,
    /// Add a server: `add NAME -- COMMAND [ARGS...]` or `add NAME --url URL`.
    Add {
        server: String,
        #[arg(long, conflicts_with_all = ["argv", "env"])]
        url: Option<String>,
        #[arg(long, value_name = "NAME=VALUE", requires = "url")]
        header: Vec<String>,
        #[arg(long, value_name = "NAME=VALUE", requires = "argv")]
        env: Vec<String>,
        /// Keep a stdio server alive across invocations (Unix only).
        #[arg(long, conflicts_with = "url", requires = "argv")]
        persistent: bool,
        #[arg(last = true, value_name = "COMMAND", required_unless_present = "url", num_args = 1..)]
        argv: Vec<String>,
    },
    #[cfg(unix)]
    #[command(name = "_daemon", hide = true)]
    Daemon { server: String },
    /// Sign in to an HTTP MCP server using OAuth in a browser.
    Login {
        server: String,
        #[arg(long)]
        no_browser: bool,
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long, default_value_t = 300)]
        timeout: u32,
    },
    /// Forget this profile's MCP sign-in without removing the server.
    Logout { server: String },
    /// Remove a configured server.
    Remove { server: String },
    /// List tools, or show a single tool's input schema.
    Tools {
        server: String,
        tool: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
    },
    /// Call a tool with a JSON object; `-` reads arguments from stdin.
    Call {
        server: String,
        tool: String,
        #[arg(default_value = "{}")]
        arguments: String,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
    },
}

fn pairs(values: Vec<String>) -> Result<BTreeMap<String, String>> {
    values
        .iter()
        .map(|pair| {
            let (key, value) = pair
                .split_once('=')
                .filter(|(key, _)| !key.is_empty())
                .context("expected NAME=VALUE")?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect()
}

enum ClientConnection {
    Direct(Connection),
    #[cfg(unix)]
    Proxy(crate::mcp_persistent::Proxy),
    #[cfg(unix)]
    Editor(Editor),
}

impl ClientConnection {
    async fn tools(&mut self) -> Result<Vec<Value>> {
        match self {
            Self::Direct(connection) => connection.tools().await,
            #[cfg(unix)]
            Self::Proxy(proxy) => proxy.tools().await,
            #[cfg(unix)]
            Self::Editor(editor) => Ok(serde_json::from_value(
                editor.send(serde_json::json!({"op":"tools"})).await?,
            )?),
        }
    }
    async fn call(&mut self, tool: &str, args: serde_json::Map<String, Value>) -> Result<Value> {
        match self {
            Self::Direct(connection) => connection.call(tool, args).await,
            #[cfg(unix)]
            Self::Proxy(proxy) => proxy.call(tool, args).await,
            #[cfg(unix)]
            Self::Editor(editor) => {
                editor
                    .send(serde_json::json!({"op":"call", "tool":tool, "arguments":args}))
                    .await
            }
        }
    }
}

#[cfg(unix)]
struct Editor {
    socket: std::path::PathBuf,
    name: String,
    deadline: Duration,
}

#[cfg(unix)]
impl Editor {
    async fn send(&self, mut message: Value) -> Result<Value> {
        message["name"] = serde_json::json!(self.name);
        message["timeout"] = serde_json::json!(self.deadline.as_secs_f64());
        crate::acp_mcp::ask(
            &self.socket,
            &message,
            self.deadline.saturating_add(Duration::from_secs(1)),
        )
        .await
    }
}

#[cfg(unix)]
async fn editor_names(path: &Path) -> Result<Vec<String>> {
    let names = crate::acp_mcp::ask(
        path,
        &serde_json::json!({"op":"list"}),
        Duration::from_secs(2),
    )
    .await?;
    Ok(serde_json::from_value(names)?)
}

fn spec(home: &Path, server: &str) -> Result<Spec> {
    mcp::servers(home)?
        .remove(server)
        .with_context(|| format!("no MCP server named {server:?}"))
}

pub(crate) async fn server_tools(home: &Path, http: Client, name: &str) -> Result<Vec<Value>> {
    connect(home, http, name, 30.0, false).await?.tools().await
}

async fn connect(
    home: &Path,
    http: Client,
    server: &str,
    timeout: f64,
    interactive: bool,
) -> Result<ClientConnection> {
    let deadline = Duration::try_from_secs_f64(timeout)
        .ok()
        .filter(|d| !d.is_zero())
        .context("timeout must be a positive finite number of seconds")?;
    #[cfg(unix)]
    if let Some(socket) = crate::acp_mcp::socket()
        && editor_names(&socket)
            .await?
            .iter()
            .any(|name| name == server)
    {
        return Ok(ClientConnection::Editor(Editor {
            socket,
            name: server.to_owned(),
            deadline,
        }));
    }
    let spec = spec(home, server)?;
    if spec.persistent && spec.url.is_none() {
        #[cfg(unix)]
        return Ok(ClientConnection::Proxy(
            crate::mcp_persistent::Proxy::start(home, server, &spec, deadline).await?,
        ));
        #[cfg(not(unix))]
        bail!("persistent MCP stdio servers are only supported on Unix");
    }
    Ok(ClientConnection::Direct(
        Connection::configured(home, server, http, spec, deadline, interactive)
            .await
            .with_context(|| format!("connect to MCP server {server:?}"))?,
    ))
}

fn text(result: &Value, home: &Path) -> Result<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut out = Vec::new();
    let mut directory = None;
    for part in result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
    {
        let kind = part["type"].as_str().unwrap_or_default();
        let s = match kind {
            "text" => part["text"].as_str().unwrap_or_default().to_owned(),
            "resource" | "resource_link" => {
                let resource = if kind == "resource" {
                    &part["resource"]
                } else {
                    part
                };
                resource["text"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "[resource {}]",
                            resource["uri"].as_str().unwrap_or_default()
                        )
                    })
            }
            "image" | "audio" if part["data"].is_string() => {
                let data = STANDARD
                    .decode(part["data"].as_str().unwrap())
                    .context("invalid MCP attachment data")?;
                let mime = part["mimeType"]
                    .as_str()
                    .unwrap_or("application/octet-stream");
                let ext = mime
                    .split_once('/')
                    .map_or(mime, |(_, subtype)| subtype)
                    .split(['+', ';'])
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let ext = if (1..=10).contains(&ext.len())
                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    ext.as_str()
                } else {
                    "bin"
                };
                let folder = directory.get_or_insert_with(|| {
                    home.join("mcp-results")
                        .join(uuid::Uuid::new_v4().simple().to_string())
                });
                session::private_dir(folder)?;
                let file = folder.join(format!("{kind}-{}.{ext}", out.len() + 1));
                session::write_atomic(&file, &data)?;
                format!("[{kind} ({mime}) saved to {}]", file.display())
            }
            _ => part.to_string(),
        };
        out.push(s);
    }
    if out.is_empty() && !result["structuredContent"].is_null() {
        out.push(serde_json::to_string_pretty(&result["structuredContent"])?);
    }
    Ok(out.join("\n"))
}

pub async fn run(home: &Path, http: Client, action: Option<Action>) -> Result<bool> {
    let interactive = io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var_os("FRABHAND_MCP_AUTOLOGIN").is_none_or(|v| v != "0");
    match action.unwrap_or(Action::List) {
        Action::Login {
            server,
            no_browser,
            port,
            timeout,
        } => {
            ensure!(timeout > 0, "timeout must be positive");
            let spec = spec(home, &server)?;
            let account = mcp::oauth::Account::configured(home, &server, &spec)
                .context("MCP login requires an HTTP server without an Authorization header")?;
            account
                .login(port, no_browser, Duration::from_secs(timeout.into()))
                .await?;
            println!("Signed in to {server}.");
        }
        Action::Logout { server } => {
            if mcp::oauth::forget(home, &server).await? {
                println!("Signed out of {server}.");
            } else {
                println!("Not signed in to {server}.");
            }
        }
        Action::List => {
            let servers = mcp::servers(home)?;
            #[cfg(unix)]
            let editor = match crate::acp_mcp::socket() {
                Some(socket) => editor_names(&socket).await?,
                None => Vec::new(),
            };
            #[cfg(not(unix))]
            let editor: Vec<String> = Vec::new();
            if servers.is_empty() && editor.is_empty() {
                println!("No MCP servers. Use `frabhand mcp add` to add one.");
            }
            for name in editor {
                println!("{name}  ACP session server");
            }
            for (name, spec) in servers {
                // URL queries and command arguments may carry credentials.
                let transport = if spec.url.is_some() { "HTTP" } else { "stdio" };
                let signed_in = mcp::oauth::Account::configured(home, &name, &spec)
                    .is_some_and(|a| a.signed_in());
                let tag = if signed_in {
                    " (signed in)"
                } else if spec.persistent {
                    " (persistent)"
                } else {
                    ""
                };
                println!("{name}  {transport}{tag}");
            }
        }
        Action::Add {
            server,
            url,
            header,
            env,
            argv,
            persistent,
        } => {
            ensure!(
                !persistent || cfg!(unix),
                "persistent MCP stdio servers are only supported on Unix"
            );
            let mut argv = argv.into_iter();
            let spec = Spec {
                url,
                command: argv.next(),
                args: argv.collect(),
                env: pairs(env)?,
                headers: pairs(header)?,
                persistent,
                ..Spec::default()
            };
            spec.url()?;
            mcp::edit(home, &server, Some(&spec))?;
            println!("Added {server}.");
        }
        #[cfg(unix)]
        Action::Daemon { server } => {
            crate::mcp_persistent::serve(home, &server, spec(home, &server)?, http).await?
        }
        Action::Remove { server } => {
            #[cfg(unix)]
            let previous = spec(home, &server)
                .ok()
                .filter(|spec| spec.persistent && spec.url.is_none());
            mcp::edit(home, &server, None)?;
            mcp::oauth::forget(home, &server).await?;
            #[cfg(unix)]
            if let Some(previous) = previous {
                crate::mcp_persistent::stop(home, &server, &previous).await;
            }
            println!("Removed {server}.");
        }
        Action::Tools {
            server,
            tool,
            json,
            timeout,
        } => {
            let tools = connect(home, http, &server, timeout, interactive)
                .await?
                .tools()
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tools)?);
            } else if let Some(tool) = tool {
                let item = tools
                    .iter()
                    .find(|item| item["name"] == tool)
                    .with_context(|| format!("{server:?} has no tool {tool:?}"))?;
                let schema = item.get("inputSchema").filter(|v| v.is_object());
                let empty = serde_json::json!({});
                println!(
                    "{tool}\n{}\n\nInput schema:\n{}",
                    item["description"].as_str().unwrap_or_default().trim(),
                    serde_json::to_string_pretty(schema.unwrap_or(&empty))?
                );
            } else {
                for item in tools {
                    let description: String = item["description"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(160)
                        .collect();
                    println!(
                        "{}  {description}",
                        item["name"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        Action::Call {
            server,
            tool,
            mut arguments,
            json,
            timeout,
        } => {
            if arguments == "-" {
                arguments.clear();
                io::stdin()
                    .take((frabhand::wire::MAX_MESSAGE + 1) as u64)
                    .read_to_string(&mut arguments)?;
                ensure!(
                    arguments.len() <= frabhand::wire::MAX_MESSAGE,
                    "MCP arguments exceed 16 MiB"
                );
            }
            let arguments = arguments.trim();
            let Value::Object(arguments) = serde_json::from_str(if arguments.is_empty() {
                "{}"
            } else {
                arguments
            })
            .context("invalid MCP argument JSON")?
            else {
                bail!("MCP arguments must be a JSON object");
            };
            let result = connect(home, http, &server, timeout, interactive)
                .await?
                .call(&tool, arguments)
                .await?;
            println!(
                "{}",
                if json {
                    serde_json::to_string_pretty(&result)?
                } else {
                    text(&result, home)?
                }
            );
            return Ok(result["isError"] != true);
        }
    }
    Ok(true)
}
