//! Golden tests against androguard 4.1.4 / the Python scripts. Expected data
//! was recorded with the originals; see `fixtures/make_fixtures.py`.
use momcozy_apk::{Apk, PrepareError, emulator_self_test, has_entry, prepare};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn view(apk: &Apk) -> Value {
    json!({
        "package": apk.package(),
        "versionName": apk.version_name(),
        "versionCode": apk.version_code(),
        "metaData": apk.meta_data().iter().map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
        "certificates": apk.certificates().iter().map(|c| hex(&Sha256::digest(c))).collect::<Vec<_>>(),
    })
}

fn expected(name: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(fixture(name)).unwrap_or_default()).unwrap_or_default()
}

#[test]
fn synthetic_apks_match_androguard() {
    let all = expected("expected.json");
    let all = all.as_object().cloned().unwrap_or_default();
    assert_eq!(all.len(), 6);
    for (name, want) in all {
        let apk =
            Apk::open(&fixture(&format!("{name}.bin"))).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(view(&apk), want, "{name}");
    }
}

/// Real F-Droid APKs (v1+v2+v3 signed). Set `MOMCOZY_APK_GOLDEN_DIR` to a
/// folder holding the files named in `fdroid-expected.json` to run it.
#[test]
fn real_apks_match_androguard() {
    let Some(dir) = std::env::var_os("MOMCOZY_APK_GOLDEN_DIR") else {
        eprintln!("MOMCOZY_APK_GOLDEN_DIR not set; skipping real APK golden test");
        return;
    };
    let mut checked = 0;
    for (name, want) in expected("fdroid-expected.json")
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        let path = Path::new(&dir).join(&name);
        if !path.exists() {
            eprintln!("{name} missing; skipped");
            continue;
        }
        let apk = Apk::open(&path).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(view(&apk), want, "{name}");
        checked += 1;
    }
    assert!(checked > 0, "no golden APK found in the directory");
}

#[test]
fn invalid_files_are_rejected() {
    let dir = scratch();
    let path = dir.join("garbage.apk");
    fs::write(&path, b"not a zip").unwrap_or_default();
    assert!(Apk::open(&path).is_err());
    assert!(Apk::open(&dir.join("missing.apk")).is_err());
    assert!(has_entry(&path, "AndroidManifest.xml").is_err());
}

#[test]
fn has_entry_checks_exact_names() {
    let arm = fixture("momcozy-arm64.apk.bin");
    assert!(matches!(
        has_entry(&arm, "lib/arm64-v8a/libthing_security_algorithm.so"),
        Ok(true)
    ));
    assert!(matches!(has_entry(&arm, "lib/arm64-v8a/"), Ok(false)));
    assert!(matches!(
        has_entry(
            &fixture("momcozy-base.apk.bin"),
            "lib/arm64-v8a/libthing_security_algorithm.so"
        ),
        Ok(false)
    ));
}

#[test]
fn self_test_passes() {
    assert!(emulator_self_test());
}

/// `setup_wizard.PREPARE_APK_ERRORS` matches these strings inside stderr.
#[test]
fn error_messages_match_the_original() {
    let cases = [
        (
            PrepareError::NotMomcozy,
            "Expected a versioned com.lute.momcozy package.",
        ),
        (
            PrepareError::BuildMismatch,
            "Base and ARM64 APKs must belong to the same app build.",
        ),
        (
            PrepareError::CertificateMismatch,
            "Base and ARM64 APKs must carry matching signing certificates.",
        ),
        (
            PrepareError::ManifestValues,
            "SDK manifest values are missing or require resource resolution.",
        ),
        (
            PrepareError::NativeLibraryMissing,
            "The ARM64 APK does not contain the required Momcozy native library.",
        ),
        (
            PrepareError::InvalidApk,
            "One of the selected files is not a valid APK.",
        ),
        (
            PrepareError::KeyDecode,
            "The Tuya key could not be decoded from this app version.",
        ),
        (
            PrepareError::SigningData,
            "SDK signing data could not be derived from this app version.",
        ),
        (
            PrepareError::SigningExists,
            "Signing configuration already exists. Use a fresh MOMCOZY_DATA_DIR for another APK.",
        ),
        (PrepareError::Other("detail".into()), "detail"),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "momcozy-apk-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_default();
    dir
}

fn run(base: &str, arm: &str) -> (PathBuf, Result<(), PrepareError>) {
    let data = scratch().join("data");
    let result = prepare(
        &data,
        &fixture(&format!("{base}.apk.bin")),
        &fixture(&format!("{arm}.apk.bin")),
    );
    (data, result)
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn without_device_id(text: &str) -> String {
    let start = text
        .find("\"deviceId\": \"")
        .map(|i| i + 13)
        .unwrap_or_default();
    format!("{}{}", &text[..start], &text[start + 32..])
}

/// Byte-for-byte the files `prepare_apk.py` wrote for the same inputs.
#[test]
fn prepare_matches_python_output() {
    let (data, result) = run("momcozy-base", "momcozy-arm64");
    assert_eq!(result, Ok(()));
    let python = |f: &str| read(&fixture(&format!("python-prepare/base.{f}.json")));
    assert_eq!(
        read(&data.join("apk-parameters.private.json")),
        python("apk-parameters")
    );
    assert_eq!(
        read(&data.join("embedded-keys.private.json")),
        python("embedded-keys")
    );
    let signing = read(&data.join("signing.private.json"));
    assert_eq!(
        without_device_id(&signing),
        without_device_id(&python("signing"))
    );
    let device = &signing[signing.find("\"deviceId\": \"").unwrap_or_default() + 13..][..32];
    assert!(
        device
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "{device}"
    );
    assert_eq!(
        fs::read(data.join("apk/base.apk")).ok(),
        fs::read(fixture("momcozy-base.apk.bin")).ok()
    );
    assert_eq!(
        fs::read(data.join("native/libthing_security_algorithm.so")).ok(),
        fs::read(fixture("decoder.so.bin")).ok()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| {
            fs::metadata(p)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or_default()
        };
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join("signing.private.json")), 0o600);
    }
}

/// With several certificates Python picks an arbitrary set member
/// (hash-seed dependent); the port must pick one of them.
#[test]
fn prepare_universal_apk_with_several_certificates() {
    let (data, result) = run("momcozy-universal", "momcozy-universal");
    assert_eq!(result, Ok(()));
    let params = read(&data.join("apk-parameters.private.json"));
    let python = read(&fixture("python-prepare/universal.apk-parameters.json"));
    let hash =
        |t: &str| t[t.find("\"certificateHash\": \"").unwrap_or_default() + 20..][..95].to_string();
    let apk = Apk::open(&fixture("momcozy-universal.apk.bin")).unwrap_or_else(|e| panic!("{e:?}"));
    let members: Vec<String> = apk
        .certificates()
        .iter()
        .map(|c| {
            Sha256::digest(c)
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(":")
        })
        .collect();
    assert_eq!(members.len(), 2);
    assert!(members.contains(&hash(&params)) && members.contains(&hash(&python)));
    assert_eq!(
        params.replace(&hash(&params), "H"),
        python.replace(&hash(&python), "H")
    );
    assert_eq!(
        read(&data.join("embedded-keys.private.json")),
        read(&fixture("python-prepare/universal.embedded-keys.json"))
    );
}

/// The outcome `prepare_apk.py` produced for each pair (recorded with the original).
#[test]
fn prepare_errors_match_python() {
    let cases = [
        ("other-package", "momcozy-arm64", PrepareError::NotMomcozy),
        (
            "momcozy-base",
            "momcozy-arm64-other-build",
            PrepareError::BuildMismatch,
        ),
        (
            "momcozy-base",
            "momcozy-badsig",
            PrepareError::CertificateMismatch,
        ),
        (
            "momcozy-badsig",
            "momcozy-arm64",
            PrepareError::CertificateMismatch,
        ),
        (
            "momcozy-base",
            "momcozy-base",
            PrepareError::NativeLibraryMissing,
        ),
        (
            "momcozy-arm64",
            "momcozy-arm64",
            PrepareError::ManifestValues,
        ),
    ];
    for (base, arm, want) in cases {
        assert_eq!(run(base, arm).1, Err(want), "{base} + {arm}");
    }
    let dir = scratch();
    let garbage = dir.join("garbage.apk");
    fs::write(&garbage, b"not a zip").unwrap_or_default();
    let base = fixture("momcozy-base.apk.bin");
    assert_eq!(
        prepare(&dir.join("a"), &garbage, &base),
        Err(PrepareError::InvalidApk)
    );
    assert_eq!(
        prepare(&dir.join("b"), &base, &garbage),
        Err(PrepareError::InvalidApk)
    );
}

#[test]
fn prepare_refuses_existing_signing_configuration() {
    let data = scratch().join("data");
    fs::create_dir_all(&data).unwrap_or_default();
    fs::write(
        data.join("signing.private.json"),
        "{\"test\": \"original\"}",
    )
    .unwrap_or_default();
    let result = prepare(
        &data,
        &fixture("momcozy-base.apk.bin"),
        &fixture("momcozy-arm64.apk.bin"),
    );
    assert_eq!(result, Err(PrepareError::SigningExists));
    assert_eq!(
        read(&data.join("signing.private.json")),
        "{\"test\": \"original\"}"
    );
    assert!(data.join("embedded-keys.private.json").exists());
}

#[test]
fn undecodable_library_is_a_key_decode_error() {
    let dir = scratch();
    // Same APK, but the native library is replaced with garbage.
    let src = fs::read(fixture("momcozy-universal.apk.bin")).unwrap_or_default();
    let so = fs::read(fixture("decoder.so.bin")).unwrap_or_default();
    let at = src
        .windows(so.len())
        .position(|w| w == so.as_slice())
        .unwrap_or_default();
    let mut patched = src.clone();
    patched[at..at + 4].copy_from_slice(b"XELF");
    // Stored entries carry a CRC, which zip readers check: recompute it.
    let crc = crc32(&patched[at..at + so.len()]);
    let old = crc32(&so).to_le_bytes();
    for i in 0..patched.len() - 4 {
        if patched[i..i + 4] == old {
            patched[i..i + 4].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let apk = dir.join("patched.apk");
    fs::write(&apk, &patched).unwrap_or_default();
    assert_eq!(
        prepare(&dir.join("data"), &apk, &apk),
        Err(PrepareError::KeyDecode)
    );
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
