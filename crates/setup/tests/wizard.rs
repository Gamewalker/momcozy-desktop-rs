//! Port of tests/client/test_setup_wizard.py (desktop target).
#![allow(clippy::unwrap_used)] // tests fail loudly by design
use momcozy_apk::PrepareError;
use momcozy_common::SetupError;
use momcozy_play::PlayRequest;
use momcozy_setup::{Error, Hooks, Request, handle_json_with, prepare_error};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

fn run(hooks: &Hooks, request: Value) -> Value {
    handle_json_with(request, hooks)
}

fn error(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": code, "message": message})
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn google_play_download_returns_stage_files_and_forwards_the_request() {
    let temp = tempfile::tempdir().unwrap();
    let seen = RefCell::new(None);
    let acquire = |request: &PlayRequest, stage: &Path| {
        *seen.borrow_mut() = Some((request.play_auth.clone(), request.play_version_code));
        fs::write(stage.join("play-base.apk"), "base").unwrap();
        fs::write(stage.join("play-arm64.apk"), "arm").unwrap();
        Ok((stage.join("play-base.apk"), PathBuf::from("play-arm64.apk")))
    };
    let prepared = RefCell::new(Vec::new());
    let prepare = |stage: &Path, base: &Path, arm: &Path| {
        prepared.borrow_mut().extend([
            base.file_name().unwrap().to_owned(),
            arm.file_name().unwrap().to_owned(),
        ]);
        fs::write(
            stage.join("signing.private.json"),
            r#"{"appKey": "k", "appVersion": "3.4.0"}"#,
        )
        .unwrap();
        Ok(())
    };
    let hooks = Hooks {
        acquire: &acquire,
        prepare: &prepare,
        ..Hooks::real()
    };
    let data = temp.path().join("data");
    let result = run(
        &hooks,
        json!({"command": "preparePlay", "dataDir": data, "playAuth": "browser", "playVersionCode": 0}),
    );
    assert_eq!(
        result,
        json!({"ok": true, "prepared": true, "appVersion": "3.4.0"})
    );
    assert_eq!(*seen.borrow(), Some(("browser".to_string(), 0)));
    assert_eq!(
        *prepared.borrow(),
        [
            OsString::from("play-base.apk"),
            OsString::from("play-arm64.apk")
        ]
    );
    assert!(data.join(".setup-signing.private.json").is_file());
    assert!(data.join("app-cache/candidate.private.json").is_file());
}

#[test]
fn google_play_paths_outside_the_stage_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside.apk");
    fs::write(&outside, "x").unwrap();
    let acquire = |_: &PlayRequest, _: &Path| Ok((outside.clone(), outside.clone()));
    let hooks = Hooks {
        acquire: &acquire,
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "preparePlay", "dataDir": temp.path().join("data")}),
    );
    assert_eq!(
        result,
        error(
            "play_helper_failed",
            "Google Play setup did not return both downloaded APKs."
        )
    );
    let acquire = |_: &PlayRequest, _: &Path| Ok((PathBuf::from("/"), PathBuf::from("/")));
    let hooks = Hooks {
        acquire: &acquire,
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "preparePlay", "dataDir": temp.path().join("data")}),
    );
    assert_eq!(
        result,
        error(
            "play_helper_failed",
            "Google Play setup returned an invalid APK location."
        )
    );
}

fn prepare_apks(failure: PrepareError) -> Value {
    let temp = tempfile::tempdir().unwrap();
    let prepare = move |_: &Path, _: &Path, _: &Path| Err(failure.clone());
    let hooks = Hooks {
        prepare: &prepare,
        ..Hooks::real()
    };
    run(
        &hooks,
        json!({"command": "prepareApks", "dataDir": temp.path(), "baseApk": "base.apk", "arm64Apk": "arm64.apk"}),
    )
}

#[test]
fn prepare_apk_failure_reports_the_actual_validation_problem() {
    assert_eq!(
        prepare_apks(PrepareError::BuildMismatch),
        error(
            "apk_prepare",
            "Basis- und ARM64-APK stammen nicht aus demselben App-Build."
        )
    );
    let table = [
        (
            PrepareError::NotMomcozy,
            "Die Basis-APK ist keine versionierte Momcozy-App.",
        ),
        (
            PrepareError::CertificateMismatch,
            "Basis- und ARM64-APK besitzen unterschiedliche Signaturen.",
        ),
        (
            PrepareError::ManifestValues,
            "In dieser App-Version fehlen direkt auslesbare Tuya-SDK-Werte.",
        ),
        (
            PrepareError::NativeLibraryMissing,
            "Die ARM64-APK enthält nicht die benötigte Momcozy-Bibliothek.",
        ),
        (
            PrepareError::InvalidApk,
            "Mindestens eine ausgewählte Datei ist keine gültige APK.",
        ),
        (
            PrepareError::KeyDecode,
            "Der Tuya-Schlüssel konnte aus dieser App-Version nicht dekodiert werden.",
        ),
        (
            PrepareError::SigningData,
            "Die SDK-Signaturdaten konnten aus dieser App-Version nicht ermittelt werden.",
        ),
        (
            PrepareError::Other("KeyError: lib/arm64-v8a/libthing_security_algorithm.so".into()),
            "Die ARM64-APK enthält nicht die benötigte Momcozy-Bibliothek.",
        ),
    ];
    for (failure, message) in table {
        assert_eq!(
            prepare_error(&failure),
            SetupError::new("apk_prepare", message)
        );
    }
}

#[test]
fn prepare_apk_failure_never_echoes_unknown_output() {
    let result = prepare_apks(PrepareError::Other(
        "private-token fixture-secret /private/path".into(),
    ));
    assert_eq!(result["error"], "apk_prepare");
    assert!(!result.to_string().contains("fixture-secret"));
    assert!(!result.to_string().contains("/private/path"));
    assert_eq!(
        result["message"],
        "Die APKs konnten nicht verarbeitet werden. Sie sind möglicherweise beschädigt oder mit dieser App-Version nicht kompatibel."
    );
}

#[test]
fn self_test_reports_the_native_runtime() {
    let pass = || true;
    let hooks = Hooks {
        self_test: &pass,
        ..Hooks::real()
    };
    assert_eq!(
        run(&hooks, json!({"command": "selfTest"})),
        json!({"ok": true, "nativeRuntime": true, "googlePlayRuntime": true})
    );
    let fail = || false;
    let hooks = Hooks {
        self_test: &fail,
        ..Hooks::real()
    };
    assert_eq!(
        run(&hooks, json!({"command": "selfTest"})),
        error(
            "self_test_failed",
            "The native setup runtime did not pass its test."
        )
    );
}

type Calls = RefCell<Vec<Vec<String>>>;

fn adb_with<'a>(
    devices: &'a str,
    calls: &'a Calls,
) -> impl Fn(&Request, &[&OsStr]) -> Result<String, Error> + 'a {
    move |_, args| {
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        calls.borrow_mut().push(args.clone());
        Ok(if args == ["devices"] {
            devices.to_string()
        } else {
            String::new()
        })
    }
}

#[test]
fn device_selection_requires_explicit_choice() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Calls::default();
    let adb = adb_with("List of devices attached\na\tdevice\nb\tdevice\n\n", &calls);
    let hooks = Hooks {
        adb: &adb,
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "prepareAndroid", "dataDir": temp.path()}),
    );
    assert_eq!(
        result,
        error("multiple_devices", "Select one Android phone.")
    );
    // With an explicit serial the pipeline continues to the package query on that phone.
    let result = run(
        &hooks,
        json!({"command": "prepareAndroid", "dataDir": temp.path(), "serial": "b"}),
    );
    assert_eq!(result["error"], "app_missing");
    assert_eq!(calls.borrow().last().unwrap()[..2], ["-s", "b"]);
    let result = run(&hooks, json!({"command": "discover"}));
    assert_eq!(
        result,
        json!({"ok": true, "devices": [{"serial": "a", "state": "device"}, {"serial": "b", "state": "device"}]})
    );
}

#[test]
fn unauthorized_phone_is_not_used() {
    let temp = tempfile::tempdir().unwrap();
    let calls = Calls::default();
    let adb = adb_with("a\tunauthorized\n", &calls);
    let hooks = Hooks {
        adb: &adb,
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "prepareAndroid", "dataDir": temp.path()}),
    );
    assert_eq!(
        result,
        error(
            "device_not_authorized",
            "Unlock the phone and approve USB debugging."
        )
    );
}

#[test]
fn pull_selects_arm64_library_not_split_filename() {
    let temp = tempfile::tempdir().unwrap();
    let adb = |_: &Request, args: &[&OsStr]| -> Result<String, Error> {
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        Ok(match args.get(2).map(String::as_str) {
            None => "phone\tdevice\n".into(),
            Some("shell") => {
                "package:/data/app/base.apk\npackage:/data/app/split_config.arm64_v8a.apk\n".into()
            }
            Some("pull") => {
                let content = if args[3].contains("arm64") {
                    "arm"
                } else {
                    "base"
                };
                fs::write(&args[4], content).unwrap();
                String::new()
            }
            Some(other) => panic!("unexpected adb invocation {other}"),
        })
    };
    let has_entry = |path: &Path, name: &str| {
        assert_eq!(name, "lib/arm64-v8a/libthing_security_algorithm.so");
        Ok(fs::read_to_string(path).unwrap() == "arm")
    };
    let picked = RefCell::new(Vec::new());
    let prepare = |_: &Path, base: &Path, arm: &Path| {
        picked.borrow_mut().extend([
            base.file_name().unwrap().to_owned(),
            arm.file_name().unwrap().to_owned(),
        ]);
        Err(PrepareError::InvalidApk)
    };
    let hooks = Hooks {
        adb: &adb,
        has_entry: &has_entry,
        prepare: &prepare,
        ..Hooks::real()
    };
    run(
        &hooks,
        json!({"command": "prepareAndroid", "dataDir": temp.path()}),
    );
    assert_eq!(
        *picked.borrow(),
        [OsString::from("input-0.apk"), OsString::from("input-1.apk")]
    );
}

type Script<'a> = dyn Fn(&str, &Path, &[OsString]) -> Result<(), Error> + 'a;

fn failing_step(_: &str, _: &Path, _: &[OsString]) -> Result<(), Error> {
    Err(Error::Setup(SetupError::new(
        "setup_failed",
        "Login failed",
    )))
}

#[test]
fn login_failure_preserves_existing_files_and_removes_password() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    fs::write(data.join("signing.private.json"), r#"{"test":"original"}"#).unwrap();
    let script: &Script = &failing_step;
    let hooks = Hooks {
        script: Some(script),
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "configure", "dataDir": data, "username": "test", "password": "secret"}),
    );
    assert_eq!(result, error("setup_failed", "Login failed"));
    assert_eq!(
        fs::read_to_string(data.join("signing.private.json")).unwrap(),
        r#"{"test":"original"}"#
    );
    assert_eq!(names(data), ["signing.private.json"]);
}

#[test]
fn existing_cameras_are_not_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let manifest = temp.path().join("cameras.private.json");
    fs::write(&manifest, r#"["existing"]"#).unwrap();
    let result = run(
        &Hooks::real(),
        json!({"command": "configure", "dataDir": temp.path()}),
    );
    assert_eq!(result["error"], "existing_configuration");
    assert_eq!(fs::read_to_string(manifest).unwrap(), r#"["existing"]"#);
}

fn bridge_pipeline(camera: &'static str) -> impl Fn(&str, &Path, &[OsString]) -> Result<(), Error> {
    move |name, stage, _| {
        if name == "make_bridge_config" {
            fs::write(
                stage.join("cameras.private.json"),
                r#"["bridge-new.private.json"]"#,
            )
            .unwrap();
            fs::write(stage.join("bridge-new.private.json"), camera).unwrap();
        }
        Ok(())
    }
}

#[test]
fn explicit_reconfiguration_replaces_existing_setup_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    fs::write(
        data.join("cameras.private.json"),
        r#"["bridge-old.private.json"]"#,
    )
    .unwrap();
    fs::write(
        data.join("bridge-old.private.json"),
        r#"{"camera-name":"old"}"#,
    )
    .unwrap();
    fs::write(data.join(".setup-signing.private.json"), "{}").unwrap();
    let pipeline = bridge_pipeline(r#"{"camera-name":"new","device-id":"new-device"}"#);
    let hooks = Hooks {
        script: Some(&pipeline),
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "configure", "dataDir": data, "replaceExisting": true,
                                    "username": "user", "password": "secret"}),
    );
    assert_eq!(result["cameras"][0]["name"], "new");
    assert_eq!(
        read(&data.join("cameras.private.json")),
        json!(["bridge-new.private.json"])
    );
    assert!(!data.join("bridge-old.private.json").exists());
    assert!(!data.join(".setup-signing.private.json").exists());
}

#[test]
fn import_rejects_traversal_before_publishing() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("cameras.private.json"),
        r#"["../bridge-1.private.json"]"#,
    )
    .unwrap();
    let target = temp.path().join("target");
    let result = run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source, "dataDir": target}),
    );
    assert_eq!(
        result,
        error(
            "invalid_config",
            "The camera manifest contains an invalid filename."
        )
    );
    assert!(!target.join("cameras.private.json").exists());
}

#[test]
fn legacy_bridge_without_manifest_is_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let bridge = temp.path().join("bridge-1.private.json");
    fs::write(&bridge, r#"{"legacy":"keep"}"#).unwrap();
    for command in ["configure", "importConfig"] {
        let result = run(
            &Hooks::real(),
            json!({"command": command, "dataDir": temp.path()}),
        );
        assert_eq!(result["error"], "existing_configuration");
        assert_eq!(fs::read_to_string(&bridge).unwrap(), r#"{"legacy":"keep"}"#);
    }
}

fn import_source(root: &Path) -> PathBuf {
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("cameras.private.json"),
        r#"["bridge-1.private.json"]"#,
    )
    .unwrap();
    let mut config = serde_json::Map::new();
    for key in [
        "signing-key",
        "sid",
        "ecode",
        "partner",
        "app-key",
        "device-id",
        "ch-key",
        "camera-id",
        "camera-name",
    ] {
        config.insert(key.into(), json!("value"));
    }
    config.insert("port".into(), json!("18554"));
    config.insert("listen-host".into(), json!("0.0.0.0"));
    config.insert("rtsp-password".into(), json!("secret"));
    fs::write(
        source.join("bridge-1.private.json"),
        Value::Object(config).to_string(),
    )
    .unwrap();
    source
}

#[test]
fn import_makes_desktop_config_loopback_and_strips_rtsp_password() {
    let temp = tempfile::tempdir().unwrap();
    let source = import_source(temp.path());
    let target = temp.path().join("target");
    let result = run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source, "dataDir": target}),
    );
    assert_eq!(result["cameraCount"], 1);
    let saved = read(&target.join("bridge-1.private.json"));
    assert_eq!(saved["listen-host"], "127.0.0.1");
    assert!(
        saved["device-id"]
            .as_str()
            .unwrap()
            .starts_with("value-import-")
    );
    assert_eq!(
        read(&source.join("bridge-1.private.json"))["device-id"],
        "value"
    );
    assert!(saved.get("rtsp-password").is_none());
    assert!(!result.to_string().contains("secret"));
}

#[test]
fn aac_records_the_resolved_ffmpeg_and_requires_it() {
    let temp = tempfile::tempdir().unwrap();
    let source = import_source(temp.path());
    let ffmpeg = std::env::current_exe().unwrap();
    let target = temp.path().join("target");
    let result = run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source, "dataDir": target,
                                            "audioFormat": "aac", "ffmpegPath": ffmpeg}),
    );
    assert_eq!(result["ok"], true);
    let saved = read(&target.join("bridge-1.private.json"));
    assert_eq!(saved["audio-format"], "aac");
    assert_eq!(
        std::path::Path::new(saved["ffmpeg-path"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        ffmpeg.canonicalize().unwrap()
    );
    let result = run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source,
        "dataDir": temp.path().join("other"), "audioFormat": "aac", "ffmpegPath": temp.path().join("missing")}),
    );
    assert_eq!(
        result,
        error(
            "ffmpeg_missing",
            "AAC requires FFmpeg. Select its executable or install it first."
        )
    );
}

#[test]
fn home_assistant_target_is_not_available() {
    let temp = tempfile::tempdir().unwrap();
    let source = import_source(temp.path());
    let result = run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source,
        "dataDir": temp.path().join("t"), "targetMode": "ha", "bridgeHost": "192.168.1.2"}),
    );
    assert_eq!(
        result,
        error(
            "invalid_options",
            "Choose a valid mode, audio format and port range."
        )
    );
    assert!(!temp.path().join("t/cameras.private.json").exists());
}

#[test]
fn protocol_error_does_not_echo_input() {
    for request in [
        json!({"command": "private-password-value"}),
        json!(["private-password-value"]),
    ] {
        let result = run(&Hooks::real(), request);
        assert_eq!(result["ok"], false);
        assert!(!result.to_string().contains("private-password-value"));
    }
}

#[test]
fn success_publishes_only_after_all_pipeline_steps() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().to_path_buf();
    fs::write(data.join(".setup-signing.private.json"), "{}").unwrap();
    let calls = RefCell::new(Vec::new());
    let pipeline = |name: &str, stage: &Path, args: &[OsString]| {
        calls.borrow_mut().push(name.to_string());
        assert!(!data.join("cameras.private.json").exists());
        if name == "momcozy_login" {
            let credentials = read(Path::new(&args[0]));
            assert_eq!(credentials["password"], "test-secret");
            assert_eq!(credentials["countryCode"], "DE");
        }
        if name == "make_bridge_config" {
            fs::write(
                stage.join("cameras.private.json"),
                r#"["bridge-1.private.json"]"#,
            )
            .unwrap();
            fs::write(
                stage.join("bridge-1.private.json"),
                r#"{"camera-name":"bm04_1","device-id":"test"}"#,
            )
            .unwrap();
        }
        Ok(())
    };
    let hooks = Hooks {
        script: Some(&pipeline),
        ..Hooks::real()
    };
    let result = run(
        &hooks,
        json!({"command": "configure", "dataDir": data, "username": "user",
                                    "password": "test-secret", "basePort": 21000}),
    );
    assert_eq!(calls.borrow().len(), 5);
    assert_eq!(result["cameraCount"], 1);
    assert_eq!(result["cameras"][0]["port"], 21000);
    assert!(!result.to_string().contains("test-secret"));
    assert!(!names(&data).iter().any(|n| n.starts_with(".setup-")));
    assert!(!data.join("credentials.private.json").exists());
}

#[cfg(unix)]
#[test]
fn setup_files_and_folders_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let source = import_source(temp.path());
    let target = temp.path().join("target");
    run(
        &Hooks::real(),
        json!({"command": "importConfig", "configDir": source, "dataDir": target}),
    );
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&target), 0o700);
    assert_eq!(mode(&target.join("bridge-1.private.json")), 0o600);
    assert_eq!(mode(&target.join("cameras.private.json")), 0o600);
}
