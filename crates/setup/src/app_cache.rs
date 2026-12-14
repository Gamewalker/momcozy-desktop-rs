//! Private, immutable app snapshots; only successful camera setup promotes one.
//! Port of `client/app_cache.py`.
use crate::Error;
use crate::util::{copy_private, private_dir, read_json, resolve, setup, uuid4, write_json};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

const KNOWN_GOOD: &str = "known-good.private.json";

fn digest(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn signing_identity(path: &Path) -> Result<Value, Error> {
    let mut config = read_json(path, false)?;
    config
        .as_object_mut()
        .ok_or(Error::Internal)?
        .shift_remove("deviceId");
    Ok(config)
}

/// `write_json`: through `<name>.tmp` (Path.with_suffix) and a replace.
fn write_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    write_json(&temporary, value)?;
    fs::rename(temporary, path)
}

fn entry_path(data: &Path, key: &Value) -> Result<PathBuf, Error> {
    let key = match key {
        Value::String(k)
            if k.len() == 32 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            k
        }
        _ => return Err(setup("cache_invalid", "The saved app cache is invalid.")),
    };
    let root = resolve(data)?;
    let entry = root.join(key);
    if resolve(&entry)?.parent() != Some(root.as_path()) {
        return Err(setup(
            "cache_invalid",
            "The saved app cache points outside its directory.",
        ));
    }
    Ok(entry)
}

/// Snapshot freshly prepared APKs and signing data as the untested candidate.
/// Returns the app version (any JSON value, like the original).
pub fn remember_candidate(
    random: &dyn Fn(&mut [u8]) -> Result<(), Error>,
    data: &Path,
    base: &Path,
    arm: &Path,
    signing: &Path,
) -> Result<Value, Error> {
    private_dir(data)?;
    let key = hex::encode(uuid4(random)?);
    let folder = entry_path(data, &Value::String(key.clone()))?;
    private_dir(&folder)?;
    copy_private(base, &folder.join("base.apk"))?;
    if resolve(base)? != resolve(arm)? {
        copy_private(arm, &folder.join("arm64.apk"))?;
    }
    copy_private(signing, &folder.join("signing.private.json"))?;
    let config = read_json(signing, false)?;
    let config = config.as_object().ok_or(Error::Internal)?;
    let mut files = Map::new();
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        if entry.path().is_file() {
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                Value::String(digest(&entry.path())?),
            );
        }
    }
    let version = config
        .get("appVersion")
        .cloned()
        .unwrap_or_else(|| json!("unknown"));
    let metadata = json!({"appVersion": version,
                          "appVersionCode": config.get("appVersionCode").cloned().unwrap_or_else(|| json!("")),
                          "files": files});
    write_atomic(&folder.join("metadata.private.json"), &metadata)?;
    write_atomic(&data.join("candidate.private.json"), &json!({"entry": key}))?;
    Ok(version)
}

fn read_entry(data: &Path, key: &Value) -> Result<(PathBuf, Value), Error> {
    let folder = entry_path(data, key)?;
    let metadata = read_json(&folder.join("metadata.private.json"), false)?;
    let files = metadata
        .get("files")
        .and_then(Value::as_object)
        .ok_or(Error::Internal)?;
    let allowed = ["base.apk", "arm64.apk", "signing.private.json"];
    if !files.contains_key("base.apk")
        || !files.contains_key("signing.private.json")
        || !files.keys().all(|k| allowed.contains(&k.as_str()))
    {
        return Err(setup("cache_invalid", "The saved app cache is incomplete."));
    }
    let root = resolve(&folder)?;
    for (name, expected) in files {
        let file = folder.join(name);
        if resolve(&file)?.parent() != Some(root.as_path())
            || expected.as_str() != Some(digest(&file)?.as_str())
        {
            return Err(setup(
                "cache_invalid",
                "A saved app file failed its checksum.",
            ));
        }
    }
    Ok((folder, metadata))
}

/// Use only a promoted entry, never an untested candidate. Copies its signing
/// data into `stage` and returns `{"appVersion", "fallbackUsed": true}`.
pub fn restore(
    data: &Path,
    stage: &Path,
    current: Option<&Path>,
) -> Result<Option<Map<String, Value>>, Error> {
    let index = data.join(KNOWN_GOOD);
    if !index.exists() {
        return Ok(None);
    }
    let attempt = || -> Result<Option<Map<String, Value>>, Error> {
        let key = read_json(&index, false)?
            .get("entry")
            .cloned()
            .ok_or(Error::Internal)?;
        let (folder, metadata) = read_entry(data, &key)?;
        let saved = folder.join("signing.private.json");
        if let Some(current) = current.filter(|c| c.exists())
            && signing_identity(current)? == signing_identity(&saved)?
        {
            return Ok(None);
        }
        copy_private(&saved, &stage.join("signing.private.json"))?;
        let mut result = Map::new();
        result.insert(
            "appVersion".into(),
            metadata.get("appVersion").cloned().ok_or(Error::Internal)?,
        );
        result.insert("fallbackUsed".into(), Value::Bool(true));
        Ok(Some(result))
    };
    match attempt() {
        Err(Error::Internal) => Err(setup(
            "cache_invalid",
            "Could not read the saved working app version.",
        )),
        other => other,
    }
}

/// Mark the candidate as known good when `signing` is the candidate's signing
/// data (apart from the device id).
pub fn promote(data: &Path, signing: &Path) -> Result<(), Error> {
    let candidate = data.join("candidate.private.json");
    if !candidate.exists() {
        return Ok(());
    }
    let key = read_json(&candidate, false)?
        .get("entry")
        .cloned()
        .ok_or(Error::Internal)?;
    let (folder, metadata) = read_entry(data, &key)?;
    if signing_identity(signing)? != signing_identity(&folder.join("signing.private.json"))? {
        return Ok(()); // A fallback or a signing-file import was used instead.
    }
    let metadata = json!({"entry": key, "appVersion": metadata.get("appVersion").cloned().ok_or(Error::Internal)?,
                          "validation": "tuya-session-and-camera-metadata"});
    let known = data.join(KNOWN_GOOD);
    if known.exists() {
        copy_private(&known, &data.join("previous-good.private.json"))?;
    }
    write_atomic(&known, &metadata)?;
    Ok(())
}
