//! Vertex AI credential and request adapter. Use native ADC flows where supported and delegate
//! federated credentials to the optional Google SDK bridge.

use crate::config::{self, Provider};
use anyhow::{Context, Result, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use reqwest::{Client, Url};
use ring::{rand::SystemRandom, signature};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CLOUD_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const METADATA_URL: &str =
    "http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/token";

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Credentials {
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
    ServiceAccount {
        client_email: String,
        private_key: String,
        private_key_id: Option<String>,
    },
    #[serde(other)]
    Other,
}

fn adc_file() -> Option<PathBuf> {
    if let Some(explicit) =
        env::var_os("GOOGLE_APPLICATION_CREDENTIALS").filter(|path| !path.is_empty())
    {
        return Some(explicit.into());
    }
    let config = env::var_os("CLOUDSDK_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                env::var_os("APPDATA").map(|base| PathBuf::from(base).join("gcloud"))
            } else {
                env::var_os("HOME").map(|base| PathBuf::from(base).join(".config/gcloud"))
            }
        });
    config
        .map(|dir| dir.join("application_default_credentials.json"))
        .filter(|path| path.is_file())
}

fn read_credentials(path: &Path) -> Result<Credentials> {
    let mut open = fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NONBLOCK);
    }
    let file = open
        .open(path)
        .map_err(|_| anyhow::anyhow!("could not open Google application credentials"))?;
    ensure!(
        file.metadata()?.is_file(),
        "Google application credentials must be a regular file"
    );
    let mut raw = Vec::new();
    file.take(256 * 1024 + 1).read_to_end(&mut raw)?;
    ensure!(
        raw.len() <= 256 * 1024,
        "Google application credentials file is too large"
    );
    serde_json::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("invalid Google application credentials document"))
}

fn assertion(email: &str, private_key: &str, key_id: Option<&str>) -> Result<String> {
    let encoded = private_key
        .lines()
        .filter(|line| !line.starts_with('-'))
        .map(str::trim)
        .collect::<String>();
    let key = STANDARD
        .decode(encoded)
        .map_err(|_| anyhow::anyhow!("invalid Google service account key"))?;
    let key = signature::RsaKeyPair::from_pkcs8(&key)
        .map_err(|_| anyhow::anyhow!("invalid Google service account key"))?;
    let mut header = json!({"alg":"RS256","typ":"JWT"});
    if let Some(key_id) = key_id {
        header["kid"] = json!(key_id);
    }
    let time = crate::session::now() as u64;
    let claims =
        json!({"iss":email,"scope":CLOUD_SCOPE,"aud":TOKEN_URL,"iat":time,"exp":time + 3600});
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?)
    );
    let mut out = vec![0; key.public().modulus_len()];
    key.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message.as_bytes(),
        &mut out,
    )
    .map_err(|_| anyhow::anyhow!("could not sign with the Google service account key"))?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(out)))
}

async fn token(response: reqwest::Response) -> Result<String> {
    ensure!(
        response.status().is_success(),
        "Google credentials were rejected (HTTP {})",
        response.status().as_u16()
    );
    let mut stream = response.bytes_stream();
    let mut output = Vec::new();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read Google credential response")?;
        ensure!(
            output.len() + chunk.len() <= 32 * 1024,
            "Google credential response is too large"
        );
        output.extend_from_slice(&chunk);
    }
    let response: Value = serde_json::from_slice(&output)
        .map_err(|_| anyhow::anyhow!("invalid Google credential response"))?;
    let access_token = response["access_token"]
        .as_str()
        .context("Google returned no access token")?;
    valid_token(access_token)
}

fn valid_token(token: &str) -> Result<String> {
    ensure!(
        !token.is_empty() && token.len() <= 8192 && token.bytes().all(|b| b.is_ascii_graphic()),
        "Google returned an invalid access token"
    );
    Ok(token.into())
}

fn client(metadata: bool) -> Result<Client> {
    let mut builder = crate::auth::client_builder().redirect(reqwest::redirect::Policy::none());
    if metadata {
        builder = builder.no_proxy().timeout(Duration::from_secs(2));
    } else {
        builder = builder.timeout(Duration::from_secs(30));
    }
    Ok(builder.build()?)
}

async fn native_token(credentials: Credentials, endpoint: &str) -> Result<Option<String>> {
    let fields = match credentials {
        Credentials::AuthorizedUser {
            client_id,
            client_secret,
            refresh_token,
        } => vec![
            ("grant_type", "refresh_token".into()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("refresh_token", refresh_token),
        ],
        Credentials::ServiceAccount {
            client_email,
            private_key,
            private_key_id,
        } => vec![
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:jwt-bearer".into(),
            ),
            (
                "assertion",
                assertion(&client_email, &private_key, private_key_id.as_deref())?,
            ),
        ],
        Credentials::Other => return Ok(None),
    };
    let response = client(false)?
        .post(endpoint)
        .form(&fields)
        .send()
        .await
        .context("contact Google OAuth")?;
    token(response).await.map(Some)
}

async fn metadata_token(endpoint: &str) -> Result<String> {
    let response = client(true)?
        .get(endpoint)
        .header("Metadata-Flavor", "Google")
        .send()
        .await?;
    ensure!(
        response
            .headers()
            .get("Metadata-Flavor")
            .is_some_and(|header| header == "Google"),
        "invalid Google metadata response"
    );
    token(response).await
}

fn part(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !matches!(value, "." | "..")
}

pub fn validate(url: &Url, provider: Provider, model: &str) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    let google = host == "aiplatform.googleapis.com"
        || host
            .strip_suffix("-aiplatform.googleapis.com")
            .is_some_and(|region| {
                !region.is_empty()
                    && region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
    let loopback = matches!(host, "127.0.0.1" | "[::1]" | "localhost");
    ensure!(
        (google && url.scheme() == "https" && url.port().is_none()) || loopback,
        "Google Cloud credentials may only be sent to Vertex AI HTTPS endpoints or loopback"
    );
    let path = url.path().trim_end_matches('/').trim_start_matches('/');
    let pieces: Vec<_> = path.split('/').collect();
    let base = matches!(&pieces[..pieces.len().min(5)], ["v1", "projects", project, "locations", location]
        if part(project) && part(location));
    match provider {
        Provider::OpenaiChat => ensure!(
            base && pieces.get(5..) == Some(&["endpoints", "openapi"]),
            "Vertex Gemini needs a /v1/projects/PROJECT/locations/LOCATION/endpoints/openapi API base"
        ),
        Provider::Anthropic => {
            ensure!(
                base && pieces.len() == 5,
                "Vertex Claude needs a /v1/projects/PROJECT/locations/LOCATION API base"
            );
            ensure!(
                part(model)
                    || model
                        .split_once('@')
                        .is_some_and(|(name, version)| part(name) && part(version)),
                "invalid Vertex Claude model ID"
            );
        }
        _ => anyhow::bail!("Google Cloud sign-in requires the openai-chat or anthropic provider"),
    }
    Ok(())
}

pub fn configure(home: &Path, claude: bool, project: &str, location: &str) -> Result<()> {
    let project = project.as_bytes();
    ensure!(
        (6..=30).contains(&project.len())
            && project.first().is_some_and(u8::is_ascii_lowercase)
            && project.last().is_some_and(u8::is_ascii_alphanumeric)
            && project
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        "use a Google Cloud project ID such as my-project"
    );
    ensure!(
        !location.is_empty()
            && location.len() <= 40
            && location
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && location
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            && location
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric),
        "invalid Vertex location"
    );
    let project = std::str::from_utf8(project)?;
    let (provider, model, tail) = if claude {
        (Provider::Anthropic, "claude-opus-5-5", "")
    } else {
        (
            Provider::OpenaiChat,
            "google/gemini-4-neon",
            "/endpoints/openapi",
        )
    };
    let origin = if location == "global" {
        "aiplatform.googleapis.com".into()
    } else {
        format!("{location}-aiplatform.googleapis.com")
    };
    let base = format!("https://{origin}/v1/projects/{project}/locations/{location}{tail}");
    config::edit_document(home, |data| {
        data.insert("provider".into(), json!(provider));
        data.insert("auth".into(), json!("google"));
        data.insert("model".into(), json!(model));
        data.insert("api_base".into(), json!(base));
        data.remove("api_key_env");
        data.remove("reasoning_effort");
        data.remove("gateway");
        data.remove("active_connection");
        Ok(())
    })
}

pub async fn access_token() -> Result<String> {
    if let Some(path) = adc_file() {
        if let Some(token) = native_token(read_credentials(&path)?, TOKEN_URL).await? {
            return Ok(token);
        }
        return sdk_token(&path).await;
    }
    metadata_token(METADATA_URL).await.context(
        "Google credentials are not available. Set GOOGLE_APPLICATION_CREDENTIALS or set up ADC",
    )
}

async fn sdk_token(path: &Path) -> Result<String> {
    // Federated credentials have several subject-token sources. Use the same SDK as the Python backend.
    let python = env::var_os("FREEHAND_GOOGLE_PYTHON")
        .unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into());
    let mut command = Command::new(python);
    command
        .args(["-I", "-c", include_str!("vertex_adc.py")])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let install =
        "install the Python vertex extra and set FREEHAND_GOOGLE_PYTHON to its Python executable";
    let output = timeout(Duration::from_secs(30), command.output())
        .await
        .context("Google credential refresh timed out")?
        .context(install)?;
    if output.status.code() == Some(2) {
        anyhow::bail!("{install}");
    }
    ensure!(
        output.status.success(),
        "Google application credentials could not be refreshed"
    );
    let token =
        std::str::from_utf8(&output.stdout).context("Google returned an invalid access token")?;
    valid_token(token.trim())
}

pub fn wire_body(mut body: Value) -> Value {
    if let Some(map) = body.as_object_mut() {
        map.remove("model");
        map.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Form, Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };

    #[tokio::test]
    async fn native_refresh_and_metadata_read_only_the_expected_endpoints() {
        let app = Router::new()
            .route(
                "/token",
                post(
                    |Form(fields): Form<std::collections::HashMap<String, String>>| async move {
                        assert_eq!(
                            fields.get("grant_type").map(String::as_str),
                            Some("refresh_token")
                        );
                        assert_eq!(
                            fields.get("client_id").map(String::as_str),
                            Some("offline-example")
                        );
                        assert_eq!(fields.len(), 4);
                        Json(json!({"access_token":"offline-refresh-result"}))
                    },
                ),
            )
            .route(
                "/metadata",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["Metadata-Flavor"], "Google");
                    assert!(!headers.contains_key("Authorization"));
                    (
                        [("Metadata-Flavor", "Google")],
                        Json(json!({"access_token":"offline-metadata-result"})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let credentials = Credentials::AuthorizedUser {
            client_id: "offline-example".into(),
            client_secret: "placeholder".into(),
            refresh_token: "placeholder".into(),
        };
        assert_eq!(
            native_token(credentials, &format!("{base}/token"))
                .await
                .unwrap()
                .as_deref(),
            Some("offline-refresh-result")
        );
        assert_eq!(
            metadata_token(&format!("{base}/metadata")).await.unwrap(),
            "offline-metadata-result"
        );
        assert!(metadata_token(&format!("{base}/token")).await.is_err());
        server.abort();
    }

    #[test]
    fn service_account_assertion_is_signed_for_google_oauth() {
        let key = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .stderr(Stdio::null())
            .output();
        let Ok(key) = key else { return };
        assert!(
            key.status.success(),
            "OpenSSL could not generate an ephemeral test key"
        );
        let key = std::str::from_utf8(&key.stdout).unwrap();
        let jwt = assertion("service@example.test", key, Some("offline-key-id")).unwrap();
        let (message, sig) = jwt.rsplit_once('.').unwrap();
        let (header, claims) = message.split_once('.').unwrap();
        let decode = |segment| {
            serde_json::from_slice::<Value>(&URL_SAFE_NO_PAD.decode(segment).unwrap()).unwrap()
        };
        assert_eq!(decode(header)["kid"], "offline-key-id");
        assert_eq!(decode(claims)["aud"], TOKEN_URL);
        assert_eq!(decode(claims)["scope"], CLOUD_SCOPE);
        let encoded: String = key.lines().filter(|line| !line.starts_with('-')).collect();
        let pair = signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(encoded).unwrap()).unwrap();
        let public = signature::UnparsedPublicKey::new(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            pair.public().as_ref(),
        );
        public
            .verify(message.as_bytes(), &URL_SAFE_NO_PAD.decode(sig).unwrap())
            .unwrap();
    }
}
