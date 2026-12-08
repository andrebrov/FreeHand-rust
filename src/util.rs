use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub fn read_json(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub fn write_json(path: &Path, value: &Value) -> Result<Vec<u8>> {
    let mut raw = serde_json::to_vec_pretty(value)?;
    raw.push(b'\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or("")
    ));
    fs::write(&tmp, &raw)?;
    fs::rename(tmp, path)?;
    Ok(raw)
}

pub fn write_private(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or(""),
        std::process::id()
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
    }
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let head = limit / 2;
    let tail = limit - head;
    let omitted = text.len() - limit;
    let note = format!("\n…[{omitted} chars truncated; full output: {}]…\n", full_path.unwrap_or(""));
    format!("{}{}{}", &text[..head], note, &text[text.len() - tail..])
}

pub fn estimate_tokens(before: &[Value], after: &[Value], t0: Option<u64>) -> Option<u64> {
    let t0 = t0?;
    if t0 == 0 {
        return None;
    }
    let (b, bi) = text_size(&Value::Array(before.to_vec()));
    let (a, ai) = text_size(&Value::Array(after.to_vec()));
    if b == 0 {
        return None;
    }
    let text = t0.saturating_sub(bi.saturating_mul(1500));
    Some(((text as f64) * (a as f64) / (b as f64)).round() as u64 + ai * 1500)
}

fn text_size(value: &Value) -> (u64, u64) {
    let mut images = 0u64;
    let stripped = strip_images(value, &mut images);
    (serde_json::to_string(&stripped).map(|s| s.chars().count() as u64).unwrap_or(0), images)
}

fn strip_images(value: &Value, images: &mut u64) -> Value {
    match value {
        Value::Object(map) => {
            if matches!(map.get("type").and_then(Value::as_str), Some("input_image" | "image" | "image_url")) {
                *images += 1;
                return serde_json::json!({"type": map.get("type").cloned().unwrap_or(Value::Null)});
            }
            Value::Object(map.iter().map(|(k, v)| (k.clone(), strip_images(v, images))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| strip_images(v, images)).collect()),
        other => other.clone(),
    }
}

pub fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn session_dir() -> PathBuf {
    std::env::var_os("FREEHAND_SESSION")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/freehand"))
}

pub fn atomic_copy(src: &Path, dst: &Path) -> Result<()> {
    let tmp = dst.with_extension("tmp");
    fs::copy(src, &tmp)?;
    fs::rename(tmp, dst)?;
    Ok(())
}
