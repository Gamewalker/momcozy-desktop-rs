//! Port of tests/client/test_app_cache.py.
#![allow(clippy::unwrap_used)] // tests fail loudly by design
use momcozy_common::SetupError;
use momcozy_play::PlayRequest;
use momcozy_setup::{Error, Hooks, app_cache, handle_json_with};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

fn random(buf: &mut [u8]) -> Result<(), Error> {
    (Hooks::real().random)(buf)
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn fixture(root: &Path, version: &str) -> (PathBuf, PathBuf) {
    let source = root.join(format!("source-{version}"));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("base.apk"), format!("base {version}")).unwrap();
    fs::write(source.join("arm64.apk"), format!("arm {version}")).unwrap();
    let signing = source.join("signing.private.json");
    let config = json!({"appKey": "fixture", "signingKey": version, "deviceId": "old-device", "appVersion": version});
    fs::write(&signing, config.to_string()).unwrap();
    let archive = root.join("archive");
    app_cache::remember_candidate(
        &random,
        &archive,
        &source.join("base.apk"),
        &source.join("arm64.apk"),
        &signing,
    )
    .unwrap();
    (archive, signing)
}

#[test]
fn unverified_candidate_cannot_be_restored() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, _) = fixture(temp.path(), "3.4.0");
    assert_eq!(
        app_cache::restore(&archive, temp.path(), None).unwrap(),
        None
    );
}

#[test]
fn new_candidate_does_not_replace_working_version() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, signing) = fixture(temp.path(), "3.4.0");
    app_cache::promote(&archive, &signing).unwrap();
    fixture(temp.path(), "9.9.9");
    let result = app_cache::restore(&archive, temp.path(), None)
        .unwrap()
        .unwrap();
    assert_eq!(result["appVersion"], "3.4.0");
    assert_eq!(result["fallbackUsed"], true);
}

#[test]
fn promote_accepts_fresh_device_identity_but_not_different_signing() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, signing) = fixture(temp.path(), "3.4.0");
    let mut config = read(&signing);
    config["deviceId"] = json!("fresh-device");
    fs::write(&signing, config.to_string()).unwrap();
    app_cache::promote(&archive, &signing).unwrap();
    let original = fs::read(archive.join("known-good.private.json")).unwrap();
    fixture(temp.path(), "9.9.9");
    app_cache::promote(&archive, &signing).unwrap();
    assert_eq!(
        fs::read(archive.join("known-good.private.json")).unwrap(),
        original
    );
}

#[test]
fn corrupted_fallback_is_not_restored() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, signing) = fixture(temp.path(), "3.4.0");
    app_cache::promote(&archive, &signing).unwrap();
    let key = read(&archive.join("known-good.private.json"))["entry"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(archive.join(key).join("base.apk"), "corrupt").unwrap();
    let error = app_cache::restore(&archive, temp.path(), None).unwrap_err();
    assert_eq!(
        error,
        Error::Setup(SetupError::new(
            "cache_invalid",
            "A saved app file failed its checksum."
        ))
    );
    assert!(!temp.path().join("signing.private.json").exists());
}

#[test]
fn cache_path_traversal_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("known-good.private.json"),
        r#"{"entry":"../outside"}"#,
    )
    .unwrap();
    let error = app_cache::restore(temp.path(), temp.path(), None).unwrap_err();
    assert_eq!(
        error,
        Error::Setup(SetupError::new(
            "cache_invalid",
            "The saved app cache is invalid."
        ))
    );
}

#[test]
fn failed_download_uses_shared_cache_in_new_configuration_folder() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, signing) = fixture(temp.path(), "3.4.0");
    app_cache::promote(&archive, &signing).unwrap();
    let acquire = |_: &PlayRequest, _: &Path| Err(SetupError::new("play_download", "Unavailable"));
    let hooks = Hooks {
        acquire: &acquire,
        ..Hooks::real()
    };
    let mut request = json!({"command": "preparePlay", "dataDir": temp.path().join("new"), "appCacheDir": archive});
    let result = handle_json_with(request.clone(), &hooks);
    assert_eq!(
        result,
        json!({"ok": true, "prepared": true, "appVersion": "3.4.0", "fallbackUsed": true})
    );
    request["allowFallback"] = json!(false);
    let result = handle_json_with(request, &hooks);
    assert_eq!(
        result,
        json!({"ok": false, "error": "play_download", "message": "Unavailable"})
    );
}

#[test]
fn sdk_failure_retries_only_sdk_with_working_version_and_fresh_device() {
    let temp = tempfile::tempdir().unwrap();
    let (archive, signing) = fixture(temp.path(), "3.4.0");
    app_cache::promote(&archive, &signing).unwrap();
    let data = temp.path().join("target");
    fs::create_dir(&data).unwrap();
    fs::write(
        data.join(".setup-signing.private.json"),
        r#"{"signingKey":"bad","appVersion":"9.9.9"}"#,
    )
    .unwrap();
    let calls = RefCell::new(Vec::new());
    let identities = RefCell::new(Vec::new());
    let script = |name: &str, stage: &Path, _: &[OsString]| -> Result<(), Error> {
        calls.borrow_mut().push(name.to_string());
        if name == "tuya_login" {
            let sign = read(&stage.join("signing.private.json"));
            identities
                .borrow_mut()
                .push(sign["deviceId"].as_str().unwrap().to_string());
            if sign["signingKey"] == "bad" {
                return Err(Error::Setup(SetupError::new(
                    "setup_failed",
                    "SDK rejected",
                )));
            }
            assert_eq!(sign["appVersion"], "3.4.0");
        }
        if name == "make_bridge_config" {
            fs::write(
                stage.join("cameras.private.json"),
                r#"["bridge-1.private.json"]"#,
            )
            .unwrap();
            fs::write(
                stage.join("bridge-1.private.json"),
                r#"{"camera-name":"bm04_1","device-id":"fixture"}"#,
            )
            .unwrap();
        }
        Ok(())
    };
    let hooks = Hooks {
        script: Some(&script),
        ..Hooks::real()
    };
    let result = handle_json_with(
        json!({"command": "configure", "dataDir": data, "appCacheDir": archive, "username": "fixture", "password": "fixture"}),
        &hooks,
    );
    let calls = calls.borrow();
    assert_eq!(calls.iter().filter(|c| *c == "momcozy_login").count(), 1);
    assert_eq!(calls.iter().filter(|c| *c == "tuya_login").count(), 2);
    assert_eq!(result["fallbackUsed"], true);
    assert_eq!(result["appVersion"], "3.4.0");
    let identities = identities.borrow();
    assert_eq!(identities.len(), 2);
    assert_ne!(identities[0], identities[1]);
    assert!(!identities.contains(&"old-device".to_string()));
}
