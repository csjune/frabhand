//! Provider credential selection and ChatGPT sign-in. Token rotation and on-disk updates are
//! serialized so concurrent sessions can share the credential store without overwriting a refresh.

use crate::config::{Auth, Config, OPENAI_BASE, Provider};
use crate::session::{now, private_dir, private_file, write_atomic, write_json};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use fs2::FileExt;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time,
};
use uuid::Uuid;

const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const CALLBACK: &str = "/auth/callback";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Chatgpt,
    ApiKey,
    Google,
    None,
}

pub struct Credential {
    pub kind: Kind,
    pub token: Option<String>,
    pub(crate) subject: Option<String>,
}

// Keep HTTP and WebSocket trust roots aligned. Reqwest 0.13 otherwise uses
// the platform verifier instead of the bundled WebPKI roots.
pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .expect("AWS-LC supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Client::builder().tls_backend_preconfigured(tls)
}

pub fn client() -> Result<Client> {
    client_builder()
        .user_agent(format!("frabhand/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("create HTTP client")
}

fn sign_in_hint<'a>(client: &str, email: Option<&'a str>) -> Option<(&'static str, &'a str)> {
    // The display name is a hint for first registration, not a rename of an issued client.
    if client == DYNAMIC_CLIENT {
        Some(("agent_name_hint", "frabhand"))
    } else {
        email.map(|address| ("login_hint", address))
    }
}

fn auth_base() -> Result<Url> {
    let value = env::var("FREEHAND_AUTH_BASE").unwrap_or_else(|_| "https://auth.openai.com".into());
    let url = Url::parse(&value).context("invalid OAuth base")?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        bail!("OAuth base must be an HTTPS origin (or HTTP loopback)");
    }
    Ok(url)
}

type GoogleCache = Arc<tokio::sync::Mutex<Option<(Instant, String)>>>;

#[derive(Clone)]
pub struct Store {
    home: PathBuf,
    http: Client,
    google: GoogleCache,
    #[cfg(test)]
    pub(crate) fake_chatgpt: bool,
    #[cfg(test)]
    oauth_origin: Option<Url>,
}

impl Store {
    pub fn new(home: &Path, http: Client) -> Self {
        Self {
            home: home.into(),
            http,
            google: Default::default(),
            #[cfg(test)]
            fake_chatgpt: false,
            #[cfg(test)]
            oauth_origin: None,
        }
    }

    fn read(&self) -> Result<Value> {
        Self::read_at(&self.home)
    }

    fn read_at(home: &Path) -> Result<Value> {
        let path = home.join("auth.json");
        match fs::read(&path) {
            Ok(bytes) => {
                let data: Value = serde_json::from_slice(&bytes).context("invalid auth.json")?;
                if !data.is_object() {
                    bail!("auth.json must be a JSON object");
                }
                Ok(data)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(e).context("read auth.json"),
        }
    }

    fn save(&self, data: &Value) -> Result<()> {
        write_json(&self.home.join("auth.json"), data)
    }

    async fn lock(&self) -> Result<fs::File> {
        private_dir(&self.home)?;
        let file = private_file(&self.home.join("auth.lock"), false)?;
        time::timeout(Duration::from_secs(90), async {
            loop {
                match FileExt::try_lock_exclusive(&file) {
                    Ok(()) => return Ok(file),
                    Err(e) if crate::platform::is_lock_contended(&e) => {
                        time::sleep(Duration::from_millis(100)).await
                    }
                    Err(e) => return Err(e),
                }
            }
        })
        .await
        .context("timed out waiting on auth.lock")?
        .context("lock auth.json")
    }

    fn active(data: &Value) -> Option<(&str, &Value)> {
        let id = data.get("active")?.as_str()?;
        Some((id, data.get("accounts")?.get(id)?))
    }

    fn active_plan(data: &Value) -> bool {
        Self::active(data)
            .is_some_and(|(_, a)| a["plan_usage"] == true && a["refresh_token"].is_string())
    }

    pub fn status(&self) -> Result<Value> {
        let data = self.read()?;
        let api_keys: Vec<_> = data["api_keys"]
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
            .collect();
        Ok(json!({"chatgpt": Self::active_plan(&data), "api_keys_saved": api_keys}))
    }

    pub async fn save_key(&self, name: &str, value: Option<&str>) -> Result<()> {
        crate::services::validate_key_name(name)?;
        let _lock = self.lock().await?;
        let mut data = self.read()?;
        let keys = map_field(&mut data, "api_keys")?;
        if let Some(value) = value {
            keys.insert(name.into(), json!(value));
        } else {
            keys.remove(name);
        }
        self.save(&data)
    }

    /// Identify a stored plan for the banner without fetching credentials or starting a login.
    pub fn signs_with_plan(&self, cfg: &Config) -> bool {
        Self::signs_with_plan_at(&self.home, cfg)
    }

    pub(crate) fn signs_with_plan_at(home: &Path, cfg: &Config) -> bool {
        cfg.allows_plan_auth()
            && Self::read_at(home).is_ok_and(|data| {
                Self::active_plan(&data)
                    && Self::uses_plan(cfg, &data, Self::api_key(cfg, &data).is_some())
            })
    }

    /// Check local credentials without refreshing a token or contacting a provider.
    pub fn has_api_credentials(&self, cfg: &Config) -> Result<bool> {
        if matches!(cfg.auth, Auth::None | Auth::Google) || cfg.provider == Provider::Copilot {
            return Ok(true);
        }
        let data = self.read()?;
        let key = Self::api_key(cfg, &data);
        Ok(if Self::uses_plan(cfg, &data, key.is_some()) {
            Self::active_plan(&data)
        } else {
            key.is_some() || !Self::requires_key(cfg)
        })
    }

    pub(crate) fn uses_key_at(home: &Path, cfg: &Config) -> bool {
        matches!(cfg.auth, Auth::Auto | Auth::ApiKey)
            && Self::read_at(home).is_ok_and(|data| {
                Self::api_key(cfg, &data).is_some() && !Self::uses_plan(cfg, &data, true)
            })
    }

    fn api_key(cfg: &Config, data: &Value) -> Option<String> {
        if cfg.api_key_env.is_empty() {
            return None;
        }
        env::var(&cfg.api_key_env)
            .ok()
            .filter(|key| !key.is_empty())
            .or_else(|| {
                data["api_keys"][&cfg.api_key_env]
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned)
            })
    }

    fn uses_plan(cfg: &Config, data: &Value, has_key: bool) -> bool {
        cfg.allows_plan_auth()
            && (cfg.auth == Auth::Chatgpt
                || (cfg.auth == Auth::Auto
                    && Self::active_plan(data)
                    && (cfg.api_key_env == cfg.provider.defaults().2 || !has_key)))
    }

    fn requires_key(cfg: &Config) -> bool {
        cfg.auth == Auth::ApiKey
            || cfg.provider == Provider::Anthropic
            || cfg.api_base.trim_end_matches('/') == OPENAI_BASE
    }

    pub async fn credential(&self, cfg: &Config, refresh: bool) -> Result<Credential> {
        #[cfg(test)]
        if self.fake_chatgpt {
            assert!(cfg.api_base.starts_with("http://127.0.0.1:"));
            return Ok(Credential {
                kind: Kind::Chatgpt,
                token: Some("test-placeholder".into()),
                subject: Some("test".into()),
            });
        }
        if cfg.auth == Auth::None || cfg.provider == Provider::Copilot {
            return Ok(Credential {
                kind: Kind::None,
                token: None,
                subject: None,
            });
        }
        if cfg.auth == Auth::Google {
            cfg.validate()?;
            let mut cache = self.google.lock().await;
            if refresh
                || cache
                    .as_ref()
                    .is_none_or(|(when, _)| when.elapsed() >= Duration::from_secs(60))
            {
                *cache = None;
                let token = crate::vertex::access_token().await?;
                *cache = Some((Instant::now(), token));
            }
            return Ok(Credential {
                kind: Kind::Google,
                token: cache.as_ref().map(|(_, token)| token.clone()),
                subject: None,
            });
        }
        let data = self.read()?;
        let key = Self::api_key(cfg, &data);
        if Self::uses_plan(cfg, &data, key.is_some()) {
            return Ok(Credential {
                kind: Kind::Chatgpt,
                token: Some(self.plan_token(&data, refresh).await?),
                subject: Self::active(&data).map(|(subject, _)| subject.into()),
            });
        }
        if let Some(token) = key {
            return Ok(Credential {
                kind: Kind::ApiKey,
                token: Some(token),
                subject: None,
            });
        }
        if Self::requires_key(cfg) {
            if cfg.api_key_env.is_empty() {
                bail!("Name the key variable for this address with --api-key-env");
            }
            bail!(
                "no API credential; set {} or sign in with `frabhand login`",
                cfg.api_key_env
            );
        }
        Ok(Credential {
            kind: Kind::None,
            token: None,
            subject: None,
        })
    }

    async fn plan_token(&self, first: &Value, force: bool) -> Result<String> {
        let (subject, account) =
            Self::active(first).context("sign in with `frabhand login` first")?;
        if !Self::active_plan(first) {
            bail!("this sign-in does not have ChatGPT plan access; sign in again");
        }
        let fresh = |a: &Value| a["expires_at"].as_f64().unwrap_or(0.0) > now() + 300.0;
        if !force && fresh(account) {
            return Ok(field(account, "access_token")?.into());
        }
        let _lock = self.lock().await?;
        let mut data = self.read()?;
        // Check the reloaded account under the lock: a concurrent CLI may already have rotated the credential.
        let (current, acct) = Self::active(&data).context("sign in with `frabhand login` first")?;
        if current != subject || !Self::active_plan(&data) {
            bail!("ChatGPT sign-in changed; retry the task manually");
        }
        if fresh(acct) && (!force || acct["access_token"] != account["access_token"]) {
            return Ok(field(acct, "access_token")?.into());
        }
        let token = self
            .token(&[
                ("grant_type", "refresh_token"),
                ("client_id", field(acct, "client_id")?),
                ("refresh_token", field(acct, "refresh_token")?),
                ("resource", OPENAI_BASE),
            ])
            .await?;
        let acct = &mut data["accounts"][subject];
        apply_token(acct, &token)?;
        let access = field(acct, "access_token")?.into();
        self.save(&data)?;
        Ok(access)
    }

    async fn token(&self, fields: &[(&str, &str)]) -> Result<Value> {
        #[cfg(test)]
        let base = self.oauth_origin.clone().map_or_else(auth_base, Ok)?;
        #[cfg(not(test))]
        let base = auth_base()?;
        let url = base.join("/api/accounts/oauth/token")?;
        let response = self
            .http
            .post(url)
            .form(fields)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .context("OAuth token request failed")?;
        if !response.status().is_success() {
            bail!(
                "OAuth token exchange failed (HTTP {}); sign in again",
                response.status()
            );
        }
        response
            .json()
            .await
            .context("invalid OAuth token response")
    }

    pub async fn login(&self, port: u16, new_account: bool, no_browser: bool) -> Result<()> {
        let data = self.read()?;
        let existing = if new_account {
            None
        } else {
            Self::active(&data)
        };
        let client_id = existing
            .and_then(|(_, a)| a["client_id"].as_str())
            .unwrap_or(DYNAMIC_CLIENT);
        let listener = match TcpListener::bind(("127.0.0.1", port)).await {
            Err(e) if port != 0 && e.kind() == std::io::ErrorKind::AddrInUse => {
                TcpListener::bind(("127.0.0.1", 0)).await?
            }
            result => result?,
        };
        let redirect = format!(
            "http://127.0.0.1:{}{CALLBACK}",
            listener.local_addr()?.port()
        );
        let verifier = secret();
        let state = secret();
        let nonce = secret();
        let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
        let host_id = self.host_id().await?;
        let mut url = auth_base()?.join("/api/accounts/authorize")?;
        {
            let mut q = url.query_pairs_mut();
            q.extend_pairs([
                ("client_id", client_id),
                ("response_type", "code"),
                ("redirect_uri", &redirect),
                (
                    "scope",
                    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                ),
                ("resource", OPENAI_BASE),
                ("state", &state),
                ("nonce", &nonce),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("ext_agent_host_id", &host_id),
            ]);
            let email = existing.and_then(|(_, a)| a["email"].as_str());
            if let Some((key, value)) = sign_in_hint(client_id, email) {
                q.append_pair(key, value);
            }
        }
        eprintln!("Continue with ChatGPT in your browser:\n{url}");
        if !no_browser {
            open_browser(url.as_str());
        }
        let (code, issued) = time::timeout(
            Duration::from_secs(600),
            callback(listener, &state, CALLBACK),
        )
        .await
        .context("timed out waiting for sign-in")??;
        let issued = match (client_id, issued.as_deref()) {
            (DYNAMIC_CLIENT, Some(value)) if !value.is_empty() && value != DYNAMIC_CLIENT => value,
            (DYNAMIC_CLIENT, _) => bail!("callback did not contain an issued client ID"),
            (expected, value) if value.is_none() || value == Some(expected) => expected,
            _ => bail!("callback client ID did not match this sign-in"),
        };
        let token = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", issued),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect),
                ("resource", OPENAI_BASE),
            ])
            .await?;
        let claims = check_claims(field(&token, "id_token")?, issued, &nonce)?;
        let subject = field(&claims, "sub")?;
        if existing.is_some_and(|(id, _)| client_id != DYNAMIC_CLIENT && id != subject) {
            bail!("account does not match; use login --new-account for a different account");
        }
        let _lock = self.lock().await?;
        let mut data = self.read()?;
        let acct = map_field(&mut data, "accounts")?
            .entry(subject)
            .or_insert_with(|| json!({}));
        acct["subject"] = json!(subject);
        acct["client_id"] = json!(issued);
        acct["email"] = claims["email"].clone();
        acct["issuer"] = claims["iss"].clone();
        acct["ext_agent_host_id"] = json!(host_id);
        apply_token(acct, &token)?;
        data["active"] = json!(subject);
        self.save(&data)?;
        println!("Signed in with ChatGPT.");
        Ok(())
    }

    async fn host_id(&self) -> Result<String> {
        let _lock = self.lock().await?;
        let path = self.home.join("host_id");
        if let Ok(text) = fs::read_to_string(&path)
            && text.trim().starts_with("urn:uuid:")
        {
            return Ok(text.trim().into());
        }
        let value = Uuid::new_v4().urn().to_string();
        write_atomic(&path, format!("{value}\n").as_bytes())?;
        Ok(value)
    }

    pub async fn logout(&self) -> Result<()> {
        let _lock = self.lock().await?;
        let mut data = self.read()?;
        let Some((id, acct)) = Self::active(&data) else {
            return Ok(());
        };
        let id = id.to_owned();
        if let (Some(token), Some(client_id)) =
            (acct["refresh_token"].as_str(), acct["client_id"].as_str())
        {
            let result = async {
                let base = auth_base()?;
                let discovery: Value = self
                    .http
                    .get(base.join("/.well-known/openid-configuration")?)
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let endpoint = Url::parse(field(&discovery, "revocation_endpoint")?)?;
                if endpoint.origin() != base.origin() {
                    bail!("unexpected revocation origin");
                }
                self.http
                    .post(endpoint)
                    .form(&[
                        ("token", token),
                        ("token_type_hint", "refresh_token"),
                        ("client_id", client_id),
                    ])
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await?
                    .error_for_status()?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if result.is_err() {
                eprintln!("Remote revocation could not be confirmed; clearing local sign-in.");
            }
        }
        if let Some(acct) = data["accounts"][&id].as_object_mut() {
            for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
                acct.remove(key);
            }
        }
        self.save(&data)
    }
}

fn map_field<'a>(
    value: &'a mut Value,
    name: &str,
) -> Result<&'a mut serde_json::Map<String, Value>> {
    let field = value
        .as_object_mut()
        .context("invalid auth record")?
        .entry(name)
        .or_insert_with(|| json!({}));
    field
        .as_object_mut()
        .with_context(|| format!("invalid auth field {name}"))
}

fn field<'a>(data: &'a Value, name: &str) -> Result<&'a str> {
    data[name]
        .as_str()
        .filter(|v| !v.is_empty())
        .with_context(|| format!("missing auth field {name}"))
}

fn apply_token(account: &mut Value, token: &Value) -> Result<()> {
    if !account.is_object() {
        bail!("invalid account record");
    }
    let access = field(token, "access_token")?;
    let refresh = field(token, "refresh_token")?;
    let expires = token["expires_in"]
        .as_f64()
        .filter(|v| *v > 0.0)
        .context("missing auth expiry")?;
    if let Some(scopes) = token["scope"].as_str().filter(|s| !s.is_empty()) {
        let scopes: Vec<_> = scopes.split_whitespace().collect();
        account["plan_usage"] = json!(scopes.contains(&PLAN_SCOPE));
        account["scopes"] = json!(scopes);
    }
    account["access_token"] = json!(access);
    account["refresh_token"] = json!(refresh);
    account["expires_at"] = json!(now() + expires);
    Ok(())
}

fn check_claims(token: &str, client_id: &str, nonce: &str) -> Result<Value> {
    // This token comes directly from the token endpoint over TLS (OIDC Core §3.1.3.7).
    let payload = token.split('.').nth(1).context("malformed ID token")?;
    let claims: Value = serde_json::from_slice(&B64.decode(payload).context("malformed ID token")?)
        .map_err(|_| anyhow::anyhow!("malformed ID token"))?;
    let issuer = auth_base()?;
    let aud = &claims["aud"];
    let correct_aud = aud == client_id
        || aud
            .as_array()
            .is_some_and(|values| values.iter().any(|v| v == client_id));
    if claims["iss"] != issuer.as_str().trim_end_matches('/')
        || !correct_aud
        || claims["nonce"] != nonce
        || claims["exp"].as_f64().unwrap_or(0.0) < now() - 60.0
    {
        bail!("ID token claims did not match this sign-in");
    }
    field(&claims, "sub")?;
    Ok(claims)
}

pub(crate) fn secret() -> String {
    [
        Uuid::new_v4().simple().to_string(),
        Uuid::new_v4().simple().to_string(),
    ]
    .concat()
}

pub(crate) async fn callback(
    listener: TcpListener,
    state: &str,
    path: &str,
) -> Result<(String, Option<String>)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let request = time::timeout(Duration::from_secs(3), async {
            let mut buf = Vec::new();
            let mut block = [0u8; 1024];
            while !buf.ends_with(b"\r\n\r\n") && buf.len() < 8192 {
                let n = stream.read(&mut block).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&block[..n]);
                if buf.windows(4).any(|x| x == b"\r\n\r\n") {
                    break;
                }
            }
            Ok::<_, std::io::Error>(buf)
        })
        .await;
        let Ok(Ok(buf)) = request else {
            continue;
        };
        let request = String::from_utf8_lossy(&buf);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|line| line.split_whitespace().next())
            .filter(|path| path.starts_with('/'));
        let url = target.and_then(|target| Url::parse(&format!("http://127.0.0.1{target}")).ok());
        let result = url.filter(|url| url.path() == path).and_then(|url| {
            let fields: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            if fields.get("state").map(String::as_str) != Some(state) {
                return None;
            }
            Some(
                fields
                    .get("code")
                    .filter(|_| !fields.contains_key("error"))
                    .cloned()
                    .map(|code| (code, fields.get("client_id").cloned()))
                    .context("browser sign-in did not complete"),
            )
        });
        let success = matches!(result, Some(Ok(_)));
        let (status, body) = if success {
            (
                "200 OK",
                "Sign-in response received. Return to the terminal.",
            )
        } else {
            ("400 Bad Request", "This response did not complete sign-in.")
        };
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
            Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
        if let Some(result) = result {
            return result;
        }
    }
}

#[cfg(windows)]
fn open_browser_windows(url: &str) {
    use std::ffi::c_void;
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.bytes().any(|b| b == 0 || b < 0x20)
    {
        return;
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    const SW_SHOWNORMAL: i32 = 1;
    // SAFETY: verb and target are NUL-terminated UTF-16 strings; ShellExecuteW handles URLs
    // directly without invoking cmd.exe, avoiding '&' query-parameter parsing issues.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_browser(url: &str) {
    #[cfg(windows)]
    open_browser_windows(url);
    #[cfg(not(windows))]
    {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(program)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use axum::{Form, Json, Router, extract::State, http::StatusCode, routing::post};
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn only_new_registrations_suggest_frabhand_as_the_app_name() {
        assert_eq!(
            sign_in_hint(DYNAMIC_CLIENT, None),
            Some(("agent_name_hint", "frabhand"))
        );
        let address = "example@example.invalid";
        assert_eq!(
            sign_in_hint("issued", Some(address)),
            Some(("login_hint", address))
        );
        assert_eq!(sign_in_hint("issued", None), None);
    }

    #[tokio::test]
    async fn expired_chatgpt_credentials_rotate_once_for_concurrent_readers() {
        async fn refresh(
            State(calls): State<Arc<AtomicUsize>>,
            Form(form): Form<HashMap<String, String>>,
        ) -> (StatusCode, Json<Value>) {
            let count = calls.fetch_add(1, Ordering::Relaxed);
            let expected = match count {
                0 => "local-old-refresh-marker",
                1 => "local-new-refresh-marker",
                _ => return (StatusCode::BAD_REQUEST, Json(json!({}))),
            };
            let valid = [
                ("grant_type", "refresh_token"),
                ("client_id", "local-test-client"),
                ("resource", OPENAI_BASE),
                ("refresh_token", expected),
            ];
            if valid
                .iter()
                .any(|(key, value)| form.get(*key).is_none_or(|got| got != value))
            {
                return (StatusCode::BAD_REQUEST, Json(json!({})));
            }
            time::sleep(Duration::from_millis(50)).await;
            (
                StatusCode::OK,
                Json(json!({
                    "access_token": format!("local-access-marker-{count}"),
                    "refresh_token": "local-new-refresh-marker",
                    "expires_in": 3600,
                })),
            )
        }
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/api/accounts/oauth/token", post(refresh))
            .with_state(calls.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = client_builder().no_proxy().build().unwrap();
        let mut store = Store::new(home.path(), http);
        store.oauth_origin = Some(Url::parse(&origin).unwrap());
        store
            .save(&json!({
                "active": "local-test-account",
                "accounts": { "local-test-account": {
                    "client_id": "local-test-client",
                    "plan_usage": true,
                    "access_token": "local-old-access-marker",
                    "refresh_token": "local-old-refresh-marker",
                    "expires_at": 1,
                } },
            }))
            .unwrap();
        let cfg = Config::new(
            Settings::default(),
            Settings {
                auth: Some(Auth::Chatgpt),
                ..Settings::default()
            },
            false,
        )
        .unwrap();
        let second_reader = store.clone();
        time::timeout(Duration::from_secs(10), async {
            let (a, b) = tokio::try_join!(
                store.credential(&cfg, false),
                second_reader.credential(&cfg, false)
            )
            .unwrap();
            for credential in [a, b] {
                assert_eq!(credential.kind, Kind::Chatgpt);
                assert!(credential.token.as_deref() == Some("local-access-marker-0"));
                assert_eq!(credential.subject.as_deref(), Some("local-test-account"));
            }
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let fresh_reader = store.clone();
            let cached = fresh_reader.credential(&cfg, false).await.unwrap();
            assert!(cached.token.as_deref() == Some("local-access-marker-0"));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let forced = store.credential(&cfg, true).await.unwrap();
            assert!(forced.token.as_deref() == Some("local-access-marker-1"));
            assert_eq!(calls.load(Ordering::Relaxed), 2);
        })
        .await
        .expect("local OAuth refresh test timed out");
        server.abort();
    }
}
