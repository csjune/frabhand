//! OAuth for named HTTP MCP servers only. Never reuse a model login, an editor's credentials,
//! or an authorization header at a discovered endpoint.
mod discovery;
use super::{Spec, expand};
use crate::{
    auth,
    session::{now, private_dir, private_file, write_json},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use fs2::FileExt;
use reqwest::{Client, Url, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    client_id: String,
    client_secret: String,
    scope: String,
}

#[derive(Serialize, Deserialize)]
struct Login {
    resource: String,
    endpoint: String,
    client_id: String,
    // Only dynamically registered credentials belong here. Configured secrets stay in the environment.
    registration_secret: Option<String>,
    access: String,
    refresh: Option<String>,
    expires: Option<f64>,
}

impl Login {
    fn valid(&self, margin: f64) -> bool {
        !self.access.is_empty() && self.expires.is_none_or(|t| t > now() + margin)
    }

    fn update(&mut self, answer: &Value) -> Result<()> {
        ensure!(
            answer
                .get("token_type")
                .is_none_or(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("bearer"))),
            "unsupported MCP token type"
        );
        let access = answer["access_token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_graphic()))
            .context("missing or invalid MCP access token")?;
        let expires = answer
            .get("expires_in")
            .map(|v| {
                v.as_f64()
                    .filter(|s| *s > 0.)
                    .context("invalid MCP token lifetime")
            })
            .transpose()?;
        self.access = access.to_owned();
        if let Some(refresh) = answer["refresh_token"].as_str().filter(|s| !s.is_empty()) {
            self.refresh = Some(refresh.to_owned());
        }
        self.expires = expires.map(|s| now() + s);
        Ok(())
    }
}

fn file(home: &Path, name: &str) -> PathBuf {
    home.join("mcp-oauth").join(format!(
        "{}.json",
        data_encoding::HEXLOWER.encode(&Sha256::digest(name.as_bytes()))
    ))
}

async fn lock(path: &Path) -> Result<fs::File> {
    private_dir(path.parent().context("missing MCP credential directory")?)?;
    let handle = private_file(&path.with_extension("lock"), false)?;
    timeout(Duration::from_secs(30), async {
        loop {
            match FileExt::try_lock_exclusive(&handle) {
                Ok(()) => return Ok(handle),
                Err(e) if crate::platform::is_lock_contended(&e) => {
                    sleep(Duration::from_millis(80)).await
                }
                Err(e) => return Err(e.into()),
            }
        }
    })
    .await
    .context("MCP sign-in busy")?
}

pub async fn forget(home: &Path, name: &str) -> Result<bool> {
    let path = file(home, name);
    if !path.try_exists()? && !path.with_extension("lock").try_exists()? {
        return Ok(false);
    }
    let _guard = lock(&path).await?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub struct Account {
    path: PathBuf,
    resource: Url,
    conf: Config,
    name: String,
}

impl Account {
    pub fn configured(home: &Path, name: &str, spec: &Spec) -> Option<Self> {
        if spec.literal
            || spec
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"))
        {
            return None;
        }
        let resource = spec.url().ok()??;
        Some(Self {
            path: file(home, name),
            resource,
            conf: spec.oauth.clone().unwrap_or_default(),
            name: name.into(),
        })
    }

    fn read(&self) -> Result<Option<Login>> {
        let bytes = match fs::read(&self.path) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let login: Login = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid MCP login; sign in again"))?;
        if login.resource != self.resource.as_str()
            || (!self.conf.client_id.is_empty() && self.conf.client_id != login.client_id)
        {
            return Ok(None);
        }
        discovery::validate_resource(&self.resource)?;
        Ok(Some(login))
    }

    pub fn signed_in(&self) -> bool {
        self.read()
            .ok()
            .flatten()
            .is_some_and(|v| v.valid(0.) || v.refresh.is_some())
    }

    async fn exchange(
        &self,
        http: &Client,
        login: &mut Login,
        mut form: Vec<(&str, String)>,
    ) -> Result<()> {
        let endpoint = discovery::endpoint(&login.endpoint, &self.resource)?;
        form.push(("client_id", login.client_id.clone()));
        form.push(("resource", login.resource.clone()));
        if let Some(secret) = &login.registration_secret {
            form.push(("client_secret", secret.clone()));
        } else if !self.conf.client_id.is_empty() && !self.conf.client_secret.is_empty() {
            form.push(("client_secret", expand(&self.conf.client_secret)));
        }
        let reply = discovery::json_response(http.post(endpoint).form(&form))
            .await?
            .context("MCP token exchange failed")?;
        login.update(&reply)?;
        write_json(&self.path, login)
    }

    pub async fn login(&self, port: u16, no_browser: bool, deadline: Duration) -> Result<()> {
        let http = auth::client()?;
        timeout(deadline, async {
            discovery::validate_resource(&self.resource)?;
            let headers = discovery::probe(&http, &self.resource).await?;
            let _guard = lock(&self.path).await?;
            self.authorize(&http, port, no_browser, &headers)
                .await
                .map(|_| ())
        })
        .await
        .context("MCP browser sign-in timed out")?
    }

    async fn authorize(
        &self,
        http: &Client,
        port: u16,
        no_browser: bool,
        headers: &HeaderMap,
    ) -> Result<String> {
        let mut server = discovery::discover(http, &self.resource, headers).await?;
        if !self.conf.scope.is_empty() {
            server.scope.clone_from(&self.conf.scope);
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        let redirect = format!(
            "http://127.0.0.1:{}/callback",
            listener.local_addr()?.port()
        );
        let (client_id, registration_secret) = if !self.conf.client_id.is_empty() {
            (self.conf.client_id.clone(), None)
        } else {
            let endpoint = server
                .registration
                .context("MCP server requires oauth.client_id in config.json")?;
            let mut request = json!({"client_name":"frabhand","redirect_uris":[redirect],
                "grant_types":["authorization_code","refresh_token"],"response_types":["code"],
                "token_endpoint_auth_method":"none"});
            if !server.scope.is_empty() {
                request["scope"] = json!(server.scope);
            }
            let reply = discovery::json_response(http.post(endpoint).json(&request))
                .await?
                .context("MCP client registration failed")?;
            let id = reply["client_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing MCP client ID")?;
            (
                id.to_owned(),
                reply["client_secret"].as_str().map(str::to_owned),
            )
        };
        let verifier = auth::secret();
        let state = auth::secret();
        let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = server.authorization;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", &redirect),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", self.resource.as_str()),
        ]);
        if !server.scope.is_empty() {
            url.query_pairs_mut().append_pair("scope", &server.scope);
        }
        eprintln!("Sign in to the MCP server in your browser:\n{url}");
        if !no_browser {
            auth::open_browser(url.as_str());
        }
        let (code, _) = auth::callback(listener, &state, "/callback").await?;
        let mut login = Login {
            resource: self.resource.to_string(),
            endpoint: server.token.to_string(),
            client_id,
            registration_secret,
            access: String::new(),
            refresh: None,
            expires: None,
        };
        self.exchange(
            http,
            &mut login,
            vec![
                ("grant_type", "authorization_code".into()),
                ("code", code),
                ("redirect_uri", redirect),
                ("code_verifier", verifier),
            ],
        )
        .await?;
        Ok(login.access)
    }

    // Recheck under a per-server lock: another CLI may already have rotated the refresh token.
    async fn renew(
        &self,
        http: &Client,
        refused: Option<(Option<&str>, &HeaderMap)>,
        interactive: bool,
    ) -> Result<Option<String>> {
        let _guard = lock(&self.path).await?;
        if let Some(mut login) = self.read()? {
            let usable = match refused {
                Some((stale, _)) => Some(login.access.as_str()) != stale && login.valid(0.),
                None => login.valid(60.),
            };
            if usable {
                return Ok(Some(login.access));
            }
            if let Some(refresh) = login.refresh.clone() {
                let form = vec![
                    ("grant_type", "refresh_token".into()),
                    ("refresh_token", refresh),
                ];
                if self.exchange(http, &mut login, form).await.is_ok() {
                    return Ok(Some(login.access));
                }
            }
            if refused.is_none() && login.valid(0.) {
                return Ok(Some(login.access));
            }
        }
        if let Some((_, headers)) = refused {
            if interactive && discovery::bearer(headers).is_some() {
                return self.authorize(http, 0, false, headers).await.map(Some);
            }
            bail!(
                "MCP server answered HTTP 401; run `frabhand mcp login {}`",
                self.name
            );
        }
        Ok(None)
    }

    pub(super) async fn access(&self, http: &Client) -> Result<Option<String>> {
        let Some(login) = self.read()? else {
            return Ok(None);
        };
        if login.valid(60.) {
            return Ok(Some(login.access));
        }
        self.renew(http, None, false).await
    }

    pub(super) async fn rejected(
        &self,
        http: &Client,
        stale: Option<&str>,
        headers: &HeaderMap,
        interactive: bool,
    ) -> Result<Option<String>> {
        self.renew(http, Some((stale, headers)), interactive).await
    }
}
