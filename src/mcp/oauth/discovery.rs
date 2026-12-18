//! OAuth protected-resource and issuer discovery. Metadata may select endpoints, but it never
//! receives user headers or authorizes sending a bearer token anywhere except the configured URL.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, Url, header::HeaderMap};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) struct Server {
    pub authorization: Url,
    pub token: Url,
    pub registration: Option<Url>,
    pub scope: String,
}

fn local(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

pub(super) fn endpoint(raw: &str, resource: &Url) -> Result<Url> {
    let url = Url::parse(raw).context("invalid MCP OAuth endpoint")?;
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0)
            && (!local(&url) || local(resource))
            && (url.scheme() == "https" || (url.scheme() == "http" && local(&url))),
        "MCP OAuth requires HTTPS (HTTP is allowed only for loopback servers)"
    );
    Ok(url)
}

pub(super) fn validate_resource(resource: &Url) -> Result<()> {
    endpoint(resource.as_str(), resource)?;
    ensure!(
        resource.query().is_none(),
        "use an MCP URL without a query for browser sign-in"
    );
    Ok(())
}

async fn send(request: RequestBuilder) -> Result<reqwest::Response> {
    let response = request
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| e.without_url())
        .context("MCP OAuth request failed")?;
    ensure!(
        !response.status().is_redirection(),
        "MCP OAuth redirects are not followed"
    );
    Ok(response)
}

pub(super) async fn json_response(request: RequestBuilder) -> Result<Option<Value>> {
    let mut response = send(request.header("Accept", "application/json")).await?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
        ensure!(
            bytes.len() + chunk.len() <= 512 * 1024,
            "MCP OAuth response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

pub(super) async fn probe(http: &Client, url: &Url) -> Result<HeaderMap> {
    let request = http
        .post(url.clone())
        .header("Accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":super::super::hello()}),
        );
    let response = send(request).await?;
    ensure!(
        response.status() == 401,
        "MCP server did not request sign-in (HTTP {})",
        response.status()
    );
    Ok(response.headers().clone())
}

// Commas in a quoted scope/realm are not challenge separators.
fn parts(header: &str) -> impl Iterator<Item = &str> {
    let (mut quoted, mut escaped) = (false, false);
    header
        .split(move |c| {
            if escaped {
                escaped = false;
                return false;
            }
            match c {
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ',' if !quoted => return true,
                _ => (),
            }
            false
        })
        .map(str::trim)
}

pub(super) fn bearer(headers: &HeaderMap) -> Option<Vec<(&str, &str)>> {
    for value in headers.get_all("www-authenticate") {
        let Ok(value) = value.to_str() else { continue };
        let mut params = None;
        for mut field in parts(value) {
            let (scheme, rest) = field.split_once(char::is_whitespace).unwrap_or((field, ""));
            if !scheme.contains('=') && !rest.trim_start().starts_with('=') {
                if params.is_some() {
                    return params;
                }
                if !scheme.eq_ignore_ascii_case("bearer") {
                    continue;
                }
                params = Some(Vec::new());
                field = rest;
            }
            if let Some(params) = params.as_mut()
                && let Some((name, v)) = field.split_once('=')
            {
                params.push((name.trim(), v.trim().trim_matches('"')));
            }
        }
        if params.is_some() {
            return params;
        }
    }
    None
}

fn metadata(url: &Url, kind: &str, path: &str) -> Url {
    let mut candidate = url.clone();
    candidate.set_path(&format!("/.well-known/{kind}{path}"));
    candidate
}

pub(super) async fn discover(http: &Client, resource: &Url, headers: &HeaderMap) -> Result<Server> {
    validate_resource(resource)?;
    let params = bearer(headers).unwrap_or_default();
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| *v)
    };
    let mut candidates = Vec::new();
    if let Some(url) = param("resource_metadata") {
        let url = endpoint(url, resource)?;
        ensure!(
            url.origin() == resource.origin(),
            "MCP resource metadata origin mismatch"
        );
        candidates.push(url);
    }
    let path = resource.path().trim_end_matches('/');
    candidates.push(metadata(resource, "oauth-protected-resource", path));
    candidates.push(metadata(resource, "oauth-protected-resource", ""));
    candidates.dedup();
    let mut issuer = resource.origin().ascii_serialization();
    let mut scope = String::new();
    for url in candidates {
        let Some(doc) = json_response(http.get(url)).await? else {
            continue;
        };
        if let Some(id) = doc.get("resource") {
            let id = endpoint(
                id.as_str().context("invalid MCP resource identifier")?,
                resource,
            )?;
            let prefix = id.path().trim_end_matches('/');
            ensure!(
                id.origin() == resource.origin()
                    && id.query().is_none()
                    && (path == prefix
                        || path
                            .strip_prefix(prefix)
                            .is_some_and(|s| s.starts_with('/'))),
                "MCP resource identifier mismatch"
            );
        }
        let Some(server) = doc["authorization_servers"][0].as_str() else {
            continue;
        };
        issuer = server.to_owned();
        if let Some(list) = doc["scopes_supported"].as_array() {
            scope = list
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
        }
        break;
    }
    let base = endpoint(&issuer, resource)?;
    ensure!(
        base.query().is_none(),
        "MCP OAuth issuer cannot have a query"
    );
    let path = base.path().trim_end_matches('/');
    let mut oidc = base.clone();
    oidc.set_path(&format!("{path}/.well-known/openid-configuration"));
    let mut seen = std::collections::HashSet::new();
    for url in [
        metadata(&base, "oauth-authorization-server", path),
        metadata(&base, "openid-configuration", path),
        oidc,
        metadata(&base, "oauth-authorization-server", ""),
    ] {
        if !seen.insert(url.clone()) {
            continue;
        }
        let Some(doc) = json_response(http.get(url)).await? else {
            continue;
        };
        let (Some(auth), Some(token)) = (
            doc["authorization_endpoint"].as_str(),
            doc["token_endpoint"].as_str(),
        ) else {
            continue;
        };
        ensure!(doc["issuer"] == issuer, "MCP OAuth issuer mismatch");
        if let Some(methods) = doc.get("code_challenge_methods_supported") {
            ensure!(
                methods
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s == "S256")),
                "MCP OAuth requires PKCE S256"
            );
        }
        return Ok(Server {
            authorization: endpoint(auth, resource)?,
            token: endpoint(token, resource)?,
            registration: doc["registration_endpoint"]
                .as_str()
                .map(|s| endpoint(s, resource))
                .transpose()?,
            scope: param("scope").map(str::to_owned).unwrap_or(scope),
        });
    }
    bail!("MCP server did not provide OAuth authorization metadata")
}

#[test]
fn oauth_endpoints_reject_unsafe_schemes_authority_and_cross_origin_loopback() {
    let resource = Url::parse("https://example.org/mcp").unwrap();
    for url in [
        "http://example.org/",
        "https://user@example.org/",
        "https://example.org/#fragment",
        "http://127.0.0.1:1234/",
        "https://[::1]/",
        "file:///tmp/file",
    ] {
        assert!(endpoint(url, &resource).is_err());
    }
    assert!(endpoint("https://auth.example.org/token", &resource).is_ok());
    assert!(
        validate_resource(&Url::parse("https://example.org/mcp?private=value").unwrap()).is_err()
    );
    assert!(validate_resource(&Url::parse("http://127.0.0.1:4321/mcp").unwrap()).is_ok());
}
