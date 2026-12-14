//! Replays tests/golden/record.py against the Rust port. python.json was
//! recorded by running the original client modules (see record.py).
#![allow(clippy::unwrap_used)] // tests fail loudly by design
mod common;

use common::{Cloud, Stream, form, tree};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use momcozy_setup::{Hooks, HttpRequest, app_cache, cloud, dumps, handle_json_with};
use rsa::{BigUint, Pkcs1v15Encrypt, RsaPrivateKey};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const SIGNING: &str = r#"{"appKey": "fixtureappkey", "signingKey": "com.lute.momcozy_AA:BB_embedded_secret", "deviceId": "old", "appVersion": "3.4.0", "appVersionCode": "30402"}"#;

fn golden() -> Value {
    serde_json::from_str(include_str!("golden/python.json")).unwrap()
}

fn big(value: &Value) -> BigUint {
    BigUint::parse_bytes(value.as_str().unwrap().as_bytes(), 10).unwrap()
}

fn private_key(g: &Value) -> RsaPrivateKey {
    let r = &g["rsa"];
    RsaPrivateKey::from_components(
        big(&r["n"]),
        big(&r["e"]),
        big(&r["d"]),
        vec![big(&r["p"]), big(&r["q"])],
    )
    .unwrap()
}

/// tuya_mobile.call's sign, written out independently for the one request
/// whose RSA ciphertext (and therefore sign) is random.
fn expected_sign(params: &BTreeMap<String, String>, signing_key: &str) -> String {
    let signed: Vec<String> = params
        .iter()
        .filter(|(k, _)| *k != "sign")
        .map(|(k, v)| {
            if k == "postData" {
                let d = hex::encode(Md5::digest(v.as_bytes()));
                format!("{k}={}{}{}{}", &d[8..16], &d[..8], &d[24..32], &d[16..24])
            } else {
                format!("{k}={v}")
            }
        })
        .collect();
    let mut mac = Hmac::<Sha256>::new_from_slice(signing_key.as_bytes()).unwrap();
    mac.update(signed.join("||").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn compare_requests(rust: &[HttpRequest], python: &Value, key: &RsaPrivateKey) {
    let python = python.as_array().unwrap();
    assert_eq!(rust.len(), python.len());
    for (r, p) in rust.iter().zip(python) {
        assert_eq!(r.method, p["method"]);
        assert_eq!(r.url, p["url"]);
        let ours: BTreeMap<String, String> = r
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent"))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let theirs: BTreeMap<String, String> = p["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                (
                    h[0].as_str().unwrap().to_ascii_lowercase(),
                    h[1].as_str().unwrap().to_string(),
                )
            })
            .filter(|(k, _)| !["host", "content-length", "user-agent"].contains(&k.as_str()))
            .collect();
        assert_eq!(ours, theirs, "{}", r.url);
        assert!(
            r.headers
                .contains(&("User-Agent".into(), "Python-urllib/3.12".into()))
        );
        let body = r
            .body
            .as_ref()
            .map(|b| String::from_utf8(b.clone()).unwrap());
        if r.url.contains("tuyaeu")
            && form(body.as_deref().unwrap())["a"] == "thing.m.user.uid.password.login.reg"
        {
            let mut ours = form(body.as_deref().unwrap());
            let mut theirs = form(p["body"].as_str().unwrap());
            let mut post: Value = serde_json::from_str(&ours["postData"]).unwrap();
            let cipher = hex::decode(post["passwd"].as_str().unwrap()).unwrap();
            let plain = key.decrypt(Pkcs1v15Encrypt, &cipher).unwrap();
            assert_eq!(
                plain,
                hex::encode(Md5::digest(b"tuya-pass-token")).as_bytes()
            );
            assert_eq!(
                ours["sign"],
                expected_sign(&ours, "com.lute.momcozy_AA:BB_embedded_secret")
            );
            let mut their_post: Value = serde_json::from_str(&theirs["postData"]).unwrap();
            assert_eq!(
                post["passwd"].as_str().unwrap().len(),
                their_post["passwd"].as_str().unwrap().len()
            );
            post["passwd"] = json!("x");
            their_post["passwd"] = json!("x");
            assert_eq!(post, their_post);
            for params in [&mut ours, &mut theirs] {
                params.remove("sign");
                params.remove("postData");
            }
            assert_eq!(ours, theirs);
        } else {
            assert_eq!(body.as_deref(), p["body"].as_str());
        }
    }
}

fn files(value: &Value) -> BTreeMap<String, String> {
    serde_json::from_value(value.clone()).unwrap()
}

/// Metadata lists files in directory order; compare it parsed, the rest byte for byte.
fn assert_tree(ours: BTreeMap<String, String>, theirs: BTreeMap<String, String>) {
    assert_eq!(
        ours.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>()
    );
    for (name, text) in &ours {
        if name.ends_with("metadata.private.json") {
            let a: Value = serde_json::from_str(text).unwrap();
            let b: Value = serde_json::from_str(&theirs[name]).unwrap();
            assert_eq!(a, b, "{name}");
        } else {
            assert_eq!(text, &theirs[name], "{name}");
        }
    }
}

fn without_data_dir(mut response: Value) -> Value {
    response.as_object_mut().unwrap().shift_remove("dataDir");
    response
}

#[test]
fn replays_recorded_python_scenarios() {
    let g = golden();
    let key = private_key(&g);
    let stream = Stream::default();
    let cloud = Cloud::new(
        g["rsa"]["n"].as_str().unwrap(),
        g["rsa"]["e"].as_str().unwrap(),
    );
    let random = |b: &mut [u8]| stream.fill(b);
    let http = |r: &HttpRequest| cloud.respond(r);
    let now = || 1_700_000_000u64;
    let hooks = Hooks {
        random: &random,
        http: &http,
        now: &now,
        ..Hooks::real()
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let run = |request: Value| handle_json_with(request, &hooks);

    // configure, happy path.
    stream.0.set(0);
    let data = root.join("configure");
    fs::create_dir(&data).unwrap();
    fs::write(data.join(".setup-signing.private.json"), SIGNING).unwrap();
    let response = run(
        json!({"command": "configure", "dataDir": data, "username": "user@example.org",
                              "password": "p\u{e4}ssword \"x\"", "basePort": "21000"}),
    );
    let expected = &g["configure"];
    assert_eq!(
        without_data_dir(response),
        without_data_dir(expected["response"].clone())
    );
    compare_requests(&cloud.requests.take(), &expected["requests"], &key);
    assert_tree(tree(&data), files(&expected["files"]));

    // SDK failure: fallback to the promoted cache entry.
    stream.0.set(0);
    let cache = root.join("cache");
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("base.apk"), "base 3.4.0").unwrap();
    fs::write(src.join("arm64.apk"), "arm 3.4.0").unwrap();
    fs::write(src.join("signing.private.json"), SIGNING).unwrap();
    app_cache::remember_candidate(
        &random,
        &cache,
        &src.join("base.apk"),
        &src.join("arm64.apk"),
        &src.join("signing.private.json"),
    )
    .unwrap();
    app_cache::promote(&cache, &src.join("signing.private.json")).unwrap();
    assert_tree(tree(&cache), files(&g["cacheAfterPromote"]));
    let data = root.join("fallback");
    fs::create_dir(&data).unwrap();
    let bad = SIGNING
        .replace("fixtureappkey", "badkey")
        .replace("\"3.4.0\"", "\"9.9.9\"");
    fs::write(data.join(".setup-signing.private.json"), bad).unwrap();
    let response = run(
        json!({"command": "configure", "dataDir": data, "appCacheDir": cache,
                              "username": "user@example.org", "password": "pw", "audioFormat": "copy"}),
    );
    let expected = &g["fallback"];
    assert_eq!(
        without_data_dir(response),
        without_data_dir(expected["response"].clone())
    );
    compare_requests(&cloud.requests.take(), &expected["requests"], &key);
    assert_tree(tree(&data), files(&expected["files"]));
    assert_tree(tree(&cache), files(&expected["cache"]));

    // importConfig.
    stream.0.set(0);
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("cameras.private.json"),
        "\u{feff}[\"bridge-1.private.json\", \"bridge-2.private.json\"]",
    )
    .unwrap();
    for i in 1..=2 {
        let config = json!({"signing-key": "k", "sid": "s", "ecode": "e", "partner": "p", "app-key": "a",
                            "device-id": format!("dev{i}"), "ch-key": "c", "camera-id": format!("cam\u{e9}{i}"),
                            "camera-name": format!("bm04_{i}"), "port": 18553 + i, "listen-host": "0.0.0.0",
                            "rtsp-user": "u", "rtsp-password": "secret", "ffmpeg-path": "/x", "talkback": true});
        fs::write(
            source.join(format!("bridge-{i}.private.json")),
            dumps(&config),
        )
        .unwrap();
    }
    let target = root.join("import");
    let response = run(
        json!({"command": "importConfig", "configDir": source, "dataDir": target, "basePort": 30000}),
    );
    let expected = &g["importConfig"];
    assert_eq!(
        without_data_dir(response),
        without_data_dir(expected["response"].clone())
    );
    assert_tree(tree(&target), files(&expected["files"]));

    // Error responses.
    let p = |name: &str| root.join(name);
    let errors = [
        ("unknown", json!({"command": "private-password-value"})),
        ("noDataDir", json!({"command": "configure"})),
        (
            "haMode",
            json!({"command": "importConfig", "configDir": source, "dataDir": p("ha"), "targetMode": "ha"}),
        ),
        (
            "badAudio",
            json!({"command": "importConfig", "configDir": source, "dataDir": p("audio"), "audioFormat": "mp3"}),
        ),
        (
            "portHigh",
            json!({"command": "importConfig", "configDir": source, "dataDir": p("porthigh"), "basePort": 65535}),
        ),
        (
            "portLow",
            json!({"command": "importConfig", "configDir": source, "dataDir": p("portlow"), "basePort": 1023}),
        ),
        (
            "signingMissing",
            json!({"command": "configure", "dataDir": p("empty")}),
        ),
        (
            "country",
            json!({"command": "configure", "dataDir": p("configure"), "replaceExisting": true,
                           "username": "u", "password": "p", "country": "US"}),
        ),
        (
            "credentials",
            json!({"command": "configure", "dataDir": p("configure"), "replaceExisting": true,
                               "username": "", "password": "p"}),
        ),
        (
            "cacheMissing",
            json!({"command": "prepareCached", "dataDir": p("cachemissing")}),
        ),
        (
            "invalidSigning",
            json!({"command": "importSigning", "dataDir": p("sig"),
                                  "signingPath": source.join("cameras.private.json")}),
        ),
    ];
    for (label, request) in errors {
        let response = run(request);
        if label == "haMode" {
            // Scope cut: the Home Assistant target is gone, "ha" is just an invalid mode.
            assert_eq!(
                response,
                json!({"ok": false, "error": "invalid_options",
                                        "message": "Choose a valid mode, audio format and port range."})
            );
        } else {
            assert_eq!(response, g["errors"][label], "{label}");
        }
    }
    assert!(
        !run(json!({"command": "private-password-value"}))
            .to_string()
            .contains("private-password-value")
    );
}

#[test]
fn password_hash_matches_argon2_cffi() {
    let g = golden();
    for (password, expected) in g["passwordHash"].as_object().unwrap() {
        assert_eq!(
            cloud::password_hash(password).unwrap(),
            expected.as_str().unwrap()
        );
    }
}

#[test]
fn tuya_call_signs_like_tuya_mobile() {
    let g = golden();
    let stream = Stream::default();
    let cloud_fake = Cloud::new("0", "0");
    let random = |b: &mut [u8]| stream.fill(b);
    let http = |r: &HttpRequest| cloud_fake.respond(r);
    let now = || 1_700_000_000u64;
    let hooks = Hooks {
        random: &random,
        http: &http,
        now: &now,
        ..Hooks::real()
    };
    let stage = tempfile::tempdir().unwrap();
    fs::write(stage.path().join("signing.private.json"), SIGNING).unwrap();
    let s: &Path = stage.path();
    cloud::tuya_call(&hooks, s, "smartlife.p.time.get", None, None, "1.0").unwrap();
    let body = json!({"devId": "bf\u{e4} 1&2=3+4", "n": [1, true, null]});
    cloud::tuya_call(
        &hooks,
        s,
        "tuya.m.device.get",
        Some(&body),
        Some("sid x"),
        "1.0",
    )
    .unwrap();
    let body = json!({"countryCode": "EU", "isUid": true});
    cloud::tuya_call(
        &hooks,
        s,
        "thing.m.user.username.token.get",
        Some(&body),
        None,
        "2.0",
    )
    .unwrap();
    let requests = cloud_fake.requests.take();
    let python = g["tuyaCalls"].as_array().unwrap();
    assert_eq!(requests.len(), python.len());
    for (r, p) in requests.iter().zip(python) {
        assert_eq!(
            String::from_utf8(r.body.clone().unwrap()).unwrap(),
            p["body"].as_str().unwrap()
        );
        assert_eq!(r.url, p["url"]);
    }
}
