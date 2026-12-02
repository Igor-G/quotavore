//! tokenhog's own config.json, plus the safe JSON file helpers every settings
//! edit goes through: refuse files that aren't a JSON object, back up first,
//! write atomically.

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

use crate::paths;

/// Owner-only permissions: config.json holds this machine's hub key.
#[cfg(unix)]
pub fn private(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
pub fn private(_: &Path, _: u32) {}

pub fn load() -> Value {
    fs::read(paths::config_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Object(Default::default()))
}

pub fn save(cfg: &Value) -> Result<()> {
    let home = paths::tokenhog_home();
    fs::create_dir_all(&home)?;
    private(&home, 0o700);
    let p = paths::config_path();
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(cfg)? + "\n")?;
    private(&tmp, 0o600);
    fs::rename(&tmp, &p)?;
    Ok(())
}

pub fn read_json(p: &Path) -> Result<Map<String, Value>> {
    match fs::read(p) {
        Ok(b) if !b.is_empty() => match serde_json::from_slice::<Value>(&b)
            .with_context(|| format!("{} is not valid JSON; not touching it", p.display()))?
        {
            Value::Object(m) => Ok(m),
            _ => anyhow::bail!("{} is not a JSON object; not touching it", p.display()),
        },
        _ => Ok(Map::new()),
    }
}

pub fn write_json_atomic(p: &Path, v: &Value) -> Result<()> {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tokenhog-tmp");
    fs::write(&tmp, serde_json::to_string_pretty(v)? + "\n")?;
    fs::rename(&tmp, p)?;
    Ok(())
}

pub fn backup(p: &Path) -> Result<Option<String>> {
    if !p.exists() {
        return Ok(None);
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let b = p.with_extension(format!("json.tokenhog-backup-{stamp}"));
    fs::copy(p, &b)?;
    Ok(Some(b.display().to_string()))
}

/// This machine's name in reports: `machine` from config.json, else the hostname.
pub fn machine_name() -> String {
    if let Some(m) = load().get("machine").and_then(Value::as_str) {
        return m.to_owned();
    }
    let h = gethostname::gethostname().to_string_lossy().into_owned();
    h.strip_suffix(".local").unwrap_or(&h).to_owned()
}
