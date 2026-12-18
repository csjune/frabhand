//! Persist user images once. Only explicit user content can import files; readers of saved history
//! and request traces must never interpret arbitrary paths as permission to read a file.
use crate::{
    attachments::{INPUT_MAX, complete_mime},
    config::Provider,
    provider::image_mime,
    session,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) const PREFIX: &str = "freehand-image:";
const DIRECTORY: &str = "image-blobs";

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let metadata = path.symlink_metadata()?;
    ensure!(metadata.is_file(), "not a regular image file");
    ensure!(metadata.len() <= limit as u64, "image exceeds size limit");
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= limit, "image exceeds size limit");
    ensure!(
        complete_mime(&data).is_some(),
        "unsupported image format or incomplete image"
    );
    Ok(data)
}

fn local(cwd: &Path, dir: &Path, raw: &str, limit: usize) -> Result<Vec<u8>> {
    let path = if raw
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        ensure!(raw[5..].starts_with('/'), "expected an absolute file URL");
        let url = reqwest::Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid file URL"))?;
        ensure!(
            url.host_str().is_none() && !url.path().starts_with("//"),
            "not a local file URL"
        );
        url.to_file_path().ok().context("invalid file URL")?
    } else {
        PathBuf::from(raw)
    };
    #[cfg(windows)]
    ensure!(
        !path
            .to_string_lossy()
            .replace('/', "\\")
            .starts_with("\\\\"),
        "not a local path"
    );
    let path = cwd.join(path).canonicalize()?;
    let images = dir.join("images");
    let mut roots = vec![cwd.to_owned(), std::env::temp_dir()];
    #[cfg(unix)]
    roots.push(PathBuf::from("/tmp"));
    if !images.is_symlink() {
        roots.push(images);
    }
    ensure!(
        roots
            .iter()
            .any(|root| root.canonicalize().is_ok_and(|base| path.starts_with(base))),
        "image outside the working, attachment and temporary directories"
    );
    read(&path, limit.min(INPUT_MAX))
}

fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn blob_path(dir: &Path, key: &str) -> Result<PathBuf> {
    let folder = dir.join(DIRECTORY);
    ensure!(
        valid_key(key) && !folder.is_symlink(),
        "invalid image snapshot"
    );
    Ok(folder.join(key))
}

pub fn load(dir: &Path, key: &str) -> Result<Vec<u8>> {
    let data = read(&blob_path(dir, key)?, INPUT_MAX)?;
    ensure!(
        data_encoding::HEXLOWER.encode(&Sha256::digest(&data)) == key,
        "image snapshot changed"
    );
    Ok(data)
}

fn store(dir: &Path, data: &[u8]) -> Result<String> {
    ensure!(
        data.len() <= INPUT_MAX && image_mime(data).is_some(),
        "invalid inline image"
    );
    let key = data_encoding::HEXLOWER.encode(&Sha256::digest(data));
    let target = blob_path(dir, &key)?;
    session::private_dir(&dir.join(DIRECTORY))?;
    ensure!(!target.is_symlink(), "invalid image snapshot");
    if !target.exists() || read(&target, INPUT_MAX).as_deref().ok() != Some(data) {
        session::write_atomic(&target, data)?;
    }
    Ok(format!("{PREFIX}{key}"))
}

fn visit(items: &mut [Value], mut f: impl FnMut(&mut Value)) {
    fn blocks(item: &mut Value, f: &mut impl FnMut(&mut Value)) {
        let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
            return;
        };
        for block in parts {
            match block["type"].as_str() {
                Some("tool_result") => blocks(block, f),
                Some("image" | "image_url" | "input_image") => f(block),
                _ => (),
            }
        }
    }
    for item in items.iter_mut().filter(|m| m["role"] == "user") {
        blocks(item, &mut f);
    }
}

fn url(block: &Value) -> Option<&str> {
    let mut raw = &block["image_url"];
    while raw.is_object() {
        raw = raw.get("url").unwrap_or(&raw["image_url"]);
    }
    raw.as_str()
        .or_else(|| block["source"]["url"].as_str())
        .or_else(|| block["path"].as_str())
}

fn image(provider: Provider, original: &Value, value: String) -> Value {
    let detail = original["image_url"]
        .get("detail")
        .unwrap_or(&original["detail"]);
    let mut part = match provider {
        Provider::Anthropic => {
            let source = match value
                .strip_prefix("data:")
                .and_then(|s| s.split_once(";base64,"))
            {
                Some((kind, data)) => json!({"type":"base64","media_type":kind,"data":data}),
                None => json!({"type":"url","url":value}),
            };
            json!({"type":"image","source":source})
        }
        Provider::OpenaiResponses => json!({"type":"input_image","image_url":value}),
        _ => json!({"type":"image_url","image_url":{"url":value}}),
    };
    if matches!(detail.as_str(), Some("low" | "high" | "auto")) {
        match provider {
            Provider::Anthropic => (),
            Provider::OpenaiResponses => part["detail"] = detail.clone(),
            _ => part["image_url"]["detail"] = detail.clone(),
        }
    }
    if let Some(cache) = original.get("cache_control") {
        part["cache_control"] = cache.clone();
    }
    part
}

fn missing(provider: Provider, error: anyhow::Error) -> Value {
    let kind = if provider == Provider::OpenaiResponses {
        "input_text"
    } else {
        "text"
    };
    json!({"type":kind,"text":format!("[harness] image not sent: {error}")})
}

// A saved transcript is never authority to read a local path or to fetch a URL on export.
fn embedded(source: &Path, block: &Value) -> Result<Vec<u8>> {
    let raw = url(block).unwrap_or_default();
    if let Some(key) = raw.strip_prefix(PREFIX) {
        load(source, key).context("invalid or missing FreeHand image")
    } else {
        let encoded = block["source"]["data"]
            .as_str()
            .or_else(|| {
                raw.strip_prefix("data:image/")?
                    .split_once(";base64,")
                    .map(|(_, data)| data)
            })
            .context("expected an embedded image or a FreeHand image snapshot")?;
        ensure!(
            encoded.len() <= INPUT_MAX.div_ceil(3) * 4,
            "image too large"
        );
        let bytes = STANDARD.decode(encoded).context("invalid inline image")?;
        ensure!(
            bytes.len() <= INPUT_MAX && complete_mime(&bytes).is_some(),
            "invalid image"
        );
        Ok(bytes)
    }
}

pub fn export_url(dir: &Path, block: &Value) -> Option<String> {
    let data = embedded(dir, block).ok()?;
    let mime = image_mime(&data)?;
    Some(format!("data:{mime};base64,{}", STANDARD.encode(data)))
}

/// Imported transcripts are data, not a request to read arbitrary local paths. Validate even on dry runs.
pub(crate) fn import(
    source: &Path,
    destination: Option<&Path>,
    items: &mut [Value],
    provider: Provider,
) -> Result<usize> {
    let mut count = 0;
    let mut result = Ok(());
    visit(items, |block| {
        if result.is_err() {
            return;
        }
        result = (|| -> Result<()> {
            let data = embedded(source, block)?;
            if let Some(dir) = destination {
                let reference = store(dir, &data)?;
                *block = image(provider.transcript(), block, reference);
            }
            count += 1;
            Ok(())
        })();
    });
    result.map(|()| count)
}

pub(crate) fn capture(session: &mut session::Session) -> Result<bool> {
    let dir = &session.dir;
    let provider = session.config.provider;
    let cfg = &session.config;
    let limit = cfg
        .model_options
        .get(&cfg.model)
        .and_then(|opt| opt.image_max_bytes)
        .or(cfg.runtime.image_max_bytes)
        .filter(|n| *n > 0)
        .unwrap_or(INPUT_MAX);
    let mut failure = None;
    let mut changed = false;
    visit(&mut session.items, |block| {
        let raw = url(block).unwrap_or_default();
        let inline = block["source"]["data"].as_str().or_else(|| {
            raw.strip_prefix("data:image/")?
                .split_once(";base64,")
                .map(|(_, data)| data)
        });
        let data = if let Some(encoded) = inline {
            changed = true;
            if encoded.len() > INPUT_MAX.div_ceil(3) * 4 {
                *block = missing(provider, anyhow::anyhow!("inline image too large"));
                return;
            }
            STANDARD.decode(encoded).context("invalid inline image")
        } else if raw.is_empty()
            || raw.starts_with(PREFIX)
            || (!Path::new(raw).is_absolute()
                && !raw
                    .get(..5)
                    .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
                && reqwest::Url::parse(raw).is_ok())
        {
            return;
        } else {
            changed = true;
            local(&session.info.cwd, dir, raw, limit)
        };
        match data {
            Ok(bytes) if complete_mime(&bytes).is_some() => match store(dir, &bytes) {
                Ok(reference) => *block = image(provider, block, reference),
                Err(error) => failure = Some(error),
            },
            Ok(_) => *block = missing(provider, anyhow::anyhow!("unsupported image format")),
            Err(error) => *block = missing(provider, error),
        }
    });
    failure.map_or(Ok(changed), Err)
}

/// Only resolve content-addressed snapshots, never filesystem URLs from an edited history or trace.
pub fn expand(dir: &Path, items: &mut [Value]) {
    visit(items, |block| {
        let Some(key) = url(block).and_then(|url| url.strip_prefix(PREFIX)) else {
            return;
        };
        let provider = match block["type"].as_str() {
            Some("input_image") => Provider::OpenaiResponses,
            Some("image") => Provider::Anthropic,
            _ => Provider::OpenaiChat,
        };
        *block = match load(dir, key) {
            Ok(bytes) => {
                let mime = image_mime(&bytes).expect("checked by read");
                image(
                    provider,
                    block,
                    format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
                )
            }
            Err(error) => missing(provider, error),
        };
    });
}

// Preserve the compact form for the trace, but compute its digest from the actual wire body.
pub(crate) fn prepare_request(dir: &Path, body: &mut Value) -> Option<Value> {
    let mut references = false;
    for key in ["input", "messages", "items"] {
        if let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) {
            visit(items, |block| {
                references |= url(block).is_some_and(|s| s.starts_with(PREFIX))
            });
        }
    }
    if !references {
        return None;
    }
    let compact = body.clone();
    expand_request(dir, body);
    Some(compact)
}

pub fn expand_request(dir: &Path, body: &mut Value) {
    for key in ["input", "messages", "items"] {
        if let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) {
            expand(dir, items);
        }
    }
}

pub(crate) fn copy(source: &Path, fork: &session::Session) -> Result<()> {
    if !source.join(DIRECTORY).exists() {
        return Ok(());
    }
    // A branch at an earlier turn must not acquire images from later, unrelated messages.
    let mut keys = std::collections::BTreeSet::new();
    let mut collect = |block: &mut Value| {
        if let Some(key) = url(block).and_then(|url| url.strip_prefix(PREFIX)) {
            keys.insert(key.to_owned());
        }
    };
    visit(&mut fork.history_items()?, &mut collect);
    if let std::borrow::Cow::Owned(mut replay) = fork.replay_items()? {
        visit(&mut replay, collect);
    }
    for key in keys {
        // Already unavailable images get the same per-attachment fallback in the branch.
        if let Ok(data) = load(source, &key) {
            store(&fork.dir, &data)?;
        }
    }
    Ok(())
}
