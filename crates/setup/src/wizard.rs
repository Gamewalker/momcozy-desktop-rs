//! Request handling of `client/setup_wizard.py` (desktop target only).
use crate::util::{
    copy_private, expanduser, hashable_str, path_value, private_dir, py_int, read_json, resolve,
    setup, token_hex, truthy, which, write_json,
};
use crate::{Error, Hooks, Request, app_cache, cloud};
use momcozy_apk::PrepareError;
use momcozy_common::SetupError;
use momcozy_play::PlayRequest;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

const COMMANDS: [&str; 7] = [
    "prepareAndroid",
    "prepareApks",
    "preparePlay",
    "prepareCached",
    "importSigning",
    "importConfig",
    "configure",
];
const NATIVE_LIBRARY: &str = "lib/arm64-v8a/libthing_security_algorithm.so";
const SIGNING: &str = "signing.private.json";
const MANIFEST: &str = "cameras.private.json";

/// `PREPARE_APK_ERRORS`: the public German message for a `prepare_apk` failure.
pub fn prepare_error(error: &PrepareError) -> SetupError {
    let message = match error {
        PrepareError::NotMomcozy => "Die Basis-APK ist keine versionierte Momcozy-App.",
        PrepareError::BuildMismatch => {
            "Basis- und ARM64-APK stammen nicht aus demselben App-Build."
        }
        PrepareError::CertificateMismatch => {
            "Basis- und ARM64-APK besitzen unterschiedliche Signaturen."
        }
        PrepareError::ManifestValues => {
            "In dieser App-Version fehlen direkt auslesbare Tuya-SDK-Werte."
        }
        PrepareError::NativeLibraryMissing => {
            "Die ARM64-APK enthält nicht die benötigte Momcozy-Bibliothek."
        }
        PrepareError::InvalidApk => "Mindestens eine ausgewählte Datei ist keine gültige APK.",
        PrepareError::KeyDecode => {
            "Der Tuya-Schlüssel konnte aus dieser App-Version nicht dekodiert werden."
        }
        PrepareError::SigningData => {
            "Die SDK-Signaturdaten konnten aus dieser App-Version nicht ermittelt werden."
        }
        PrepareError::Other(detail) if detail.contains(NATIVE_LIBRARY) => {
            "Die ARM64-APK enthält nicht die benötigte Momcozy-Bibliothek."
        }
        PrepareError::SigningExists | PrepareError::Other(_) => {
            "Die APKs konnten nicht verarbeitet werden. Sie sind möglicherweise beschädigt oder mit dieser App-Version nicht kompatibel."
        }
    };
    SetupError::new("apk_prepare", message)
}

/// `run_script`: run one former helper script against the stage.
fn run_script(hooks: &Hooks, name: &str, stage: &Path, args: &[OsString]) -> Result<(), Error> {
    if let Some(script) = hooks.script {
        return script(name, stage, args);
    }
    if name == "prepare_apk" {
        let [base, arm] = args else {
            return Err(Error::Internal);
        };
        return (hooks.prepare)(stage, Path::new(base), Path::new(arm))
            .map_err(|e| prepare_error(&e).into());
    }
    let result = match name {
        "momcozy_login" => cloud::momcozy_login(
            hooks,
            stage,
            Path::new(args.first().ok_or(Error::Internal)?),
        ),
        "list_momcozy_devices" => cloud::list_devices(hooks, stage),
        "tuya_login" => cloud::tuya_login(hooks, stage),
        "tuya_camera_info" => cloud::camera_info(hooks, stage),
        "make_bridge_config" => cloud::make_bridge_config(stage),
        _ => return Err(Error::Internal),
    };
    result.map_err(|_| {
        setup(
            "setup_failed",
            &format!("Setup step failed: {name}. Check the corresponding login or app data."),
        )
    })
}

/// `acquire_play`: download in-process, then accept only files directly in the stage.
fn acquire_play(
    hooks: &Hooks,
    request: &Request,
    stage: &Path,
) -> Result<(PathBuf, PathBuf), Error> {
    let play = PlayRequest {
        play_auth: match request.get("playAuth") {
            None => "browser".into(),
            Some(Value::String(mode)) => mode.clone(),
            // Never "browser": the downloader rejects it as an unknown method.
            Some(other) => other.to_string(),
        },
        play_version_code: match request.get("playVersionCode") {
            v if truthy(v) => py_int(v.ok_or(Error::Internal)?)?,
            _ => 0,
        },
    };
    let (base, arm) = (hooks.acquire)(&play, stage)?;
    let root = resolve(stage)?;
    let mut paths = Vec::new();
    for path in [base, arm] {
        if path.file_name().is_none() {
            return Err(setup(
                "play_helper_failed",
                "Google Play setup returned an invalid APK location.",
            ));
        }
        let path = resolve(&stage.join(path))?;
        if path.parent() != Some(root.as_path()) || !path.is_file() {
            return Err(setup(
                "play_helper_failed",
                "Google Play setup did not return both downloaded APKs.",
            ));
        }
        paths.push(path);
    }
    let arm = paths.pop().ok_or(Error::Internal)?;
    Ok((paths.pop().ok_or(Error::Internal)?, arm))
}

/// `adb(request, *args)`: run adb (120 s timeout) and return stdout.
pub fn run_adb(request: &Request, args: &[&OsStr]) -> Result<String, Error> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let missing = || {
        setup(
            "adb_missing",
            "Android platform tools (adb) are not available.",
        )
    };
    let executable = if truthy(request.get("adbPath")) {
        path_value(request.get("adbPath"))?
    } else {
        which("adb").ok_or_else(missing)?
    };
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = match command.spawn() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        other => other?,
    };
    let mut stdout = child.stdout.take().ok_or(Error::Internal)?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).map(|_| output)
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Internal); // TimeoutExpired was not a SetupError.
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let output = reader.join().map_err(|_| Error::Internal)??;
    if !status.success() {
        return Err(setup(
            "adb_failed",
            "Android communication failed. Check the USB connection.",
        ));
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    // str.splitlines(); empty pieces never match below.
    text.split([
        '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ])
}

fn devices(hooks: &Hooks, request: &Request) -> Result<Vec<(String, String)>, Error> {
    let output = (hooks.adb)(request, &["devices".as_ref()])?;
    Ok(lines(&output)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields[..] {
                [serial, state, ..] if ["device", "unauthorized", "offline"].contains(&state) => {
                    Some((serial.to_string(), state.to_string()))
                }
                _ => None,
            }
        })
        .collect())
}

fn select_device(hooks: &Hooks, request: &Request) -> Result<String, Error> {
    let mut found = devices(hooks, request)?;
    if truthy(request.get("serial")) {
        found.retain(|(serial, _)| request.get("serial").and_then(Value::as_str) == Some(serial));
    }
    match &found[..] {
        [] => Err(setup(
            "no_device",
            "No Android phone found. Connect it and enable USB debugging.",
        )),
        [(serial, state)] if state == "device" => Ok(serial.clone()),
        [_] => Err(setup(
            "device_not_authorized",
            "Unlock the phone and approve USB debugging.",
        )),
        _ => Err(setup("multiple_devices", "Select one Android phone.")),
    }
}

fn pull_apks(hooks: &Hooks, request: &Request, stage: &Path) -> Result<(PathBuf, PathBuf), Error> {
    let serial = select_device(hooks, request)?;
    let serial: &OsStr = serial.as_ref();
    let output = (hooks.adb)(
        request,
        &[
            "-s".as_ref(),
            serial,
            "shell".as_ref(),
            "pm".as_ref(),
            "path".as_ref(),
            "com.lute.momcozy".as_ref(),
        ],
    )?;
    let remotes: Vec<String> = lines(&output)
        .filter_map(|l| l.strip_prefix("package:"))
        .map(|p| p.trim().to_string())
        .collect();
    if remotes.is_empty() {
        return Err(setup(
            "app_missing",
            "Install and configure the Momcozy app on this phone first.",
        ));
    }
    let mut pulled = Vec::new();
    for (number, remote) in remotes.iter().enumerate() {
        let local = stage.join(format!("input-{number}.apk"));
        (hooks.adb)(
            request,
            &[
                "-s".as_ref(),
                serial,
                "pull".as_ref(),
                remote.as_ref(),
                local.as_os_str(),
            ],
        )?;
        pulled.push((remote, local));
    }
    let base = pulled
        .iter()
        .find(|(remote, _)| remote.ends_with("/base.apk"))
        .map(|(_, local)| local.clone());
    let mut arm = None;
    for (_, local) in &pulled {
        if (hooks.has_entry)(local, NATIVE_LIBRARY).map_err(|_| Error::Internal)? {
            arm = Some(local.clone());
            break;
        }
    }
    match (base, arm) {
        (Some(base), Some(arm)) => Ok((base, arm)),
        _ => Err(setup(
            "apk_unsupported",
            "The installed app must include its base and ARM64 APKs.",
        )),
    }
}

/// `apply_options` for the desktop target: local listener, ports and audio.
fn apply_options(
    request: &Request,
    stage: &Path,
    manifest: &[String],
) -> Result<Vec<Value>, Error> {
    let mode = request
        .get("targetMode")
        .map_or(Ok(Some("desktop")), hashable_str)?;
    let audio = request
        .get("audioFormat")
        .map_or(Ok(Some("copy")), hashable_str)?;
    let base = match request.get("basePort") {
        v if truthy(v) => py_int(v.ok_or(Error::Internal)?)?,
        _ => 18554,
    };
    let count = i64::try_from(manifest.len()).map_err(|_| Error::Internal)?;
    if mode != Some("desktop")
        || !matches!(audio, Some("copy" | "aac"))
        || !(1024 <= base && base <= 65536 - count)
    {
        return Err(setup(
            "invalid_options",
            "Choose a valid mode, audio format and port range.",
        ));
    }
    let audio = if audio == Some("aac") { "aac" } else { "copy" };
    let host = "127.0.0.1";
    let ffmpeg = if audio == "aac" {
        let ffmpeg = match request.get("ffmpegPath") {
            v if truthy(v) => Some(path_value(v)?),
            _ => which("ffmpeg"),
        };
        match ffmpeg {
            Some(path) if path.is_file() => Some(resolve(&path)?.to_string_lossy().into_owned()),
            _ => {
                return Err(setup(
                    "ffmpeg_missing",
                    "AAC requires FFmpeg. Select its executable or install it first.",
                ));
            }
        }
    } else {
        None
    };
    let mut cameras = Vec::new();
    for (port, name) in (base..).zip(manifest) {
        let file = stage.join(name);
        let mut config = read_json(&file, true)?;
        let object = config.as_object_mut().ok_or(Error::Internal)?;
        object.insert("listen-host".into(), json!(host));
        object.insert("port".into(), json!(port.to_string()));
        object.insert("audio-format".into(), json!(audio));
        for key in ["rtsp-user", "rtsp-password", "ffmpeg-path"] {
            object.shift_remove(key);
        }
        let camera_name = object.get("camera-name").cloned().ok_or(Error::Internal)?;
        if let Some(ffmpeg) = &ffmpeg {
            object.insert("ffmpeg-path".into(), json!(ffmpeg));
        }
        write_json(&file, &config)?;
        cameras.push(
            json!({"name": camera_name, "host": host, "port": port, "path": camera_name,
                            "configFile": name}),
        );
    }
    Ok(cameras)
}

fn bridge_files(data: &Path) -> Result<Vec<(String, bool)>, Error> {
    let mut found = Vec::new();
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() >= 20 && name.starts_with("bridge-") && name.ends_with(".private.json") {
            found.push((name, entry.path().is_file()));
        }
    }
    Ok(found)
}

fn refuse_existing_cameras(data: &Path) -> Result<(), Error> {
    if data.join(MANIFEST).exists() || !bridge_files(data)?.is_empty() {
        return Err(setup(
            "existing_configuration",
            "This folder already contains cameras. Choose a new setup folder.",
        ));
    }
    Ok(())
}

/// Give a staged signing configuration a fresh device identity.
fn fresh_device(hooks: &Hooks, staged: &Path) -> Result<(), Error> {
    let mut config = read_json(staged, false)?;
    config
        .as_object_mut()
        .ok_or(Error::Internal)?
        .insert("deviceId".into(), json!(token_hex(hooks.random, 16)?));
    Ok(write_json(staged, &config)?)
}

fn import_config(
    hooks: &Hooks,
    request: &Request,
    data: &Path,
    stage: &Path,
) -> Result<Value, Error> {
    refuse_existing_cameras(data)?;
    let source = resolve(&expanduser(&path_value(request.get("configDir"))?))?;
    let manifest = read_json(&source.join(MANIFEST), true)?;
    let invalid = |message| setup("invalid_config", message);
    let Some(entries) = manifest.as_array().filter(|m| !m.is_empty()) else {
        return Err(invalid("The camera manifest is invalid."));
    };
    for (i, entry) in entries.iter().enumerate() {
        hashable_str(entry)?; // set(manifest) raised TypeError for lists/dicts
        if entries[..i].contains(entry) {
            return Err(invalid("The camera manifest is invalid."));
        }
    }
    let mut names = Vec::new();
    for entry in entries {
        let name = match entry {
            Value::String(name)
                if !name.contains(['/', '\\', ':'])
                    && name.starts_with("bridge-")
                    && name.ends_with(".private.json") =>
            {
                name
            }
            _ => return Err(invalid("The camera manifest contains an invalid filename.")),
        };
        let mut config = read_json(&source.join(name), true)?;
        let object = config.as_object_mut().ok_or(Error::Internal)?;
        let required = [
            "signing-key",
            "sid",
            "ecode",
            "partner",
            "app-key",
            "device-id",
            "ch-key",
            "camera-id",
            "camera-name",
        ];
        if !required.iter().all(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|v| !v.is_empty())
        }) {
            return Err(invalid("A camera configuration is incomplete."));
        }
        let port = py_int(object.get("port").unwrap_or(&json!(0)))?;
        if !(1..=65535).contains(&port) {
            return Err(invalid("A camera port is invalid."));
        }
        // Keep desktop imports local and never reuse the source bridge's MQTT identity.
        object.insert("listen-host".into(), json!("127.0.0.1"));
        object.shift_remove("rtsp-user");
        object.shift_remove("rtsp-password");
        let device = object
            .get("device-id")
            .and_then(Value::as_str)
            .ok_or(Error::Internal)?;
        let device = format!("{device}-import-{}", token_hex(hooks.random, 4)?);
        object.insert("device-id".into(), json!(device));
        write_json(&stage.join(name), &config)?;
        names.push(name.clone());
    }
    let cameras = apply_options(request, stage, &names)?;
    for name in &names {
        fs::rename(stage.join(name), data.join(name))?;
    }
    write_json(&stage.join(MANIFEST), &manifest)?;
    fs::rename(stage.join(MANIFEST), data.join(MANIFEST))?;
    Ok(
        json!({"ok": true, "cameraCount": names.len(), "dataDir": data.to_string_lossy(), "cameras": cameras}),
    )
}

fn allow_fallback(request: &Request) -> bool {
    request.get("allowFallback").is_none() || truthy(request.get("allowFallback"))
}

#[allow(clippy::too_many_arguments)]
fn configure(
    hooks: &Hooks,
    request: &Request,
    data: &Path,
    stage: &Path,
    cache: &Path,
    replace_existing: bool,
    replaced: &BTreeSet<String>,
) -> Result<Value, Error> {
    if !replace_existing {
        refuse_existing_cameras(data)?;
    }
    let pending = data.join(".setup-signing.private.json");
    let source = if pending.exists() {
        pending.clone()
    } else {
        data.join(SIGNING)
    };
    if !source.exists() {
        return Err(setup(
            "signing_missing",
            "Prepare the app or import your private signing configuration first.",
        ));
    }
    let staged = stage.join(SIGNING);
    copy_private(&source, &staged)?;
    fresh_device(hooks, &staged)?;
    let (Some(username), Some(password)) = (request.get("username"), request.get("password"))
    else {
        return Err(setup(
            "credentials_missing",
            "Enter your Momcozy email and password.",
        ));
    };
    if !truthy(Some(username)) || !truthy(Some(password)) {
        return Err(setup(
            "credentials_missing",
            "Enter your Momcozy email and password.",
        ));
    }
    if request.get("country").is_some_and(|c| *c != "DE") {
        return Err(setup(
            "country_unsupported",
            "Only DE/EU accounts have been verified.",
        ));
    }
    let credentials = stage.join("credentials.private.json");
    write_json(
        &credentials,
        &json!({"email": username, "password": password, "countryCode": "DE"}),
    )?;
    run_script(
        hooks,
        "momcozy_login",
        stage,
        &[credentials.clone().into(), "--country".into(), "DE".into()],
    )?;
    fs::remove_file(&credentials)?;
    run_script(hooks, "list_momcozy_devices", stage, &[])?;
    let sdk = || -> Result<(), Error> {
        for script in ["tuya_login", "tuya_camera_info"] {
            run_script(hooks, script, stage, &[])?;
        }
        Ok(())
    };
    let mut app_result = Map::new();
    match sdk() {
        Ok(()) => {}
        Err(Error::Setup(error)) => {
            let restored = if allow_fallback(request) {
                app_cache::restore(cache, stage, Some(&staged))?
            } else {
                None
            };
            app_result = restored.ok_or(Error::Setup(error))?;
            fresh_device(hooks, &staged)?;
            // Reuse the successful Momcozy login; retry only the SDK steps.
            sdk()?;
        }
        Err(other) => return Err(other),
    }
    run_script(hooks, "make_bridge_config", stage, &[])?;
    let manifest = read_json(&stage.join(MANIFEST), false)?;
    if !truthy(Some(&manifest)) {
        return Err(setup(
            "no_cameras",
            "The account did not return any supported cameras.",
        ));
    }
    let names = manifest
        .as_array()
        .ok_or(Error::Internal)?
        .iter()
        .map(|v| v.as_str().map(str::to_owned).ok_or(Error::Internal))
        .collect::<Result<Vec<_>, _>>()?;
    let cameras = apply_options(request, stage, &names)?;
    app_cache::promote(cache, &staged)?;
    let signing = read_json(&staged, false)?;
    let version = signing
        .as_object()
        .ok_or(Error::Internal)?
        .get("appVersion")
        .cloned();
    app_result.insert(
        "appVersion".into(),
        version.unwrap_or_else(|| json!("3.3.0")),
    );
    // Publish manifest last: the desktop launcher cannot observe partial setup.
    for entry in fs::read_dir(stage)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.ends_with(".private.json") && name != MANIFEST {
            fs::rename(stage.join(&name), data.join(&name))?;
        }
    }
    fs::rename(stage.join(MANIFEST), data.join(MANIFEST))?;
    for stale in replaced.iter().filter(|name| !names.contains(name)) {
        remove_if_present(&data.join(stale))?;
    }
    remove_if_present(&pending)?;
    let mut result = json!({"ok": true, "cameraCount": names.len(), "dataDir": data.to_string_lossy(),
                            "cameras": cameras});
    if let Value::Object(map) = &mut result {
        map.extend(app_result);
    }
    Ok(result)
}

fn remove_if_present(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// `setup_wizard.handle`: one request, `Ok` with the success response.
pub fn handle(request: &Request, hooks: &Hooks) -> Result<Value, Error> {
    let command = request.get("command").map_or(Ok(None), hashable_str)?;
    if command == Some("selfTest") {
        if !(hooks.self_test)() {
            return Err(setup(
                "self_test_failed",
                "The native setup runtime did not pass its test.",
            ));
        }
        return Ok(json!({"ok": true, "nativeRuntime": true, "googlePlayRuntime": true}));
    }
    if command == Some("discover") {
        let found: Vec<Value> = devices(hooks, request)?
            .into_iter()
            .map(|(serial, state)| json!({"serial": serial, "state": state}))
            .collect();
        return Ok(json!({"ok": true, "devices": found}));
    }
    let Some(command) = command.filter(|c| COMMANDS.contains(c)) else {
        return Err(setup("invalid_request", "Unknown setup command."));
    };
    let data = resolve(&expanduser(&path_value(request.get("dataDir"))?))?;
    private_dir(&data)?;
    let replace_existing = request.get("replaceExisting") == Some(&Value::Bool(true));
    let replaced: BTreeSet<String> = if replace_existing {
        bridge_files(&data)?
            .into_iter()
            .filter(|(_, file)| *file)
            .map(|(name, _)| name)
            .collect()
    } else {
        BTreeSet::new()
    };
    let cache = match request.get("appCacheDir") {
        v if truthy(v) => path_value(v)?,
        _ => data.join("app-cache"),
    };
    let cache = resolve(&expanduser(&cache))?;
    let temp = tempfile::Builder::new()
        .prefix(".setup-")
        .tempdir_in(&data)?;
    let stage = temp.path();
    private_dir(stage)?;
    if matches!(command, "preparePlay" | "prepareCached") && !replace_existing {
        refuse_existing_cameras(&data)?;
    }
    let mut app_result = Map::new();
    match command {
        "importConfig" => return import_config(hooks, request, &data, stage),
        "configure" => {
            return configure(
                hooks,
                request,
                &data,
                stage,
                &cache,
                replace_existing,
                &replaced,
            );
        }
        "prepareCached" => {
            app_result = app_cache::restore(&cache, stage, None)?.ok_or_else(|| {
                setup(
                    "cache_missing",
                    "No successfully configured app version is saved in this folder.",
                )
            })?;
        }
        "importSigning" => {
            let config = read_json(&path_value(request.get("signingPath"))?, true)?;
            let object = config.as_object().ok_or(Error::Internal)?;
            if !["appKey", "signingKey", "deviceId"].iter().all(|key| {
                object
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.is_empty())
            }) {
                return Err(setup(
                    "invalid_signing",
                    "This is not a valid private signing configuration.",
                ));
            }
            write_json(&stage.join(SIGNING), &config)?;
        }
        _ => {
            let attempt = || -> Result<(PathBuf, PathBuf), Error> {
                let (base, arm) = match command {
                    "preparePlay" => acquire_play(hooks, request, stage)?,
                    "prepareAndroid" => pull_apks(hooks, request, stage)?,
                    _ => (
                        resolve(&path_value(request.get("baseApk"))?)?,
                        resolve(&path_value(request.get("arm64Apk"))?)?,
                    ),
                };
                run_script(
                    hooks,
                    "prepare_apk",
                    stage,
                    &[base.clone().into(), arm.clone().into()],
                )?;
                Ok((base, arm))
            };
            match attempt() {
                Ok((base, arm)) => {
                    let version = app_cache::remember_candidate(
                        hooks.random,
                        &cache,
                        &base,
                        &arm,
                        &stage.join(SIGNING),
                    )?;
                    app_result.insert("appVersion".into(), version);
                }
                Err(Error::Setup(error)) => {
                    if command != "preparePlay" || !allow_fallback(request) {
                        return Err(error.into());
                    }
                    app_result =
                        app_cache::restore(&cache, stage, None)?.ok_or(Error::Setup(error))?;
                }
                Err(other) => return Err(other),
            }
        }
    }
    fs::rename(
        stage.join(SIGNING),
        data.join(".setup-signing.private.json"),
    )?;
    let mut result = json!({"ok": true, "prepared": true});
    if let Value::Object(map) = &mut result {
        map.extend(app_result);
    }
    Ok(result)
}
