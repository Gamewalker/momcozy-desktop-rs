//! Golden tests recorded from goopdl 1.2.1 and play_download.py by
//! tests/golden/record.py (`venv/bin/python -I record.py <client-dir>
//! tests/golden`), plus ports of tests/client/test_play_download.py.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::download::{download_with, google_url};
use crate::http::{Req, Resp, Transport};
use serde_json::Value;
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;

fn golden(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Python exception class name -> the `Fail` the port must produce.
fn class(name: &str) -> Fail {
    match name {
        "AuthExpiredError" => Fail::AuthExpired,
        "RateLimitedError" => Fail::RateLimited,
        "AppNotAvailableError" => Fail::AppNotAvailable,
        "VersionUnavailableError" | "AppNotSupportedError" => Fail::VersionUnavailable,
        "DirectAuthError" => Fail::DirectAuth,
        "AASTokenError" => Fail::AasToken,
        _ => Fail::Other,
    }
}

// ------------------------------------------------------------------ fake transport

struct Fake {
    responses: RefCell<Vec<Resp>>,
    requests: RefCell<Vec<Req>>,
    sleeps: RefCell<Vec<f64>>,
}

impl Fake {
    fn new(recorded: &Value) -> Self {
        let responses = recorded["responses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| Resp {
                status: r[0].as_u64().unwrap() as u16,
                body: hex(r[1].as_str().unwrap()),
                retry_after: r[2]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|h| h[0] == "retry-after")
                    .map(|h| h[1].as_str().unwrap().to_owned()),
            })
            .rev()
            .collect();
        Self {
            responses: RefCell::new(responses),
            requests: RefCell::default(),
            sleeps: RefCell::default(),
        }
    }

    /// Compare every request with the one httpx built in goopdl.
    fn assert_requests(&self, recorded: &Value, case: &str) {
        let expected = recorded["requests"].as_array().unwrap();
        let actual = self.requests.borrow();
        assert_eq!(actual.len(), expected.len(), "{case}: request count");
        for (req, want) in actual.iter().zip(expected) {
            assert_eq!(req.method, want["method"], "{case}");
            assert_eq!(req.url, want["url"], "{case}");
            let mut headers: Vec<Value> = req
                .headers
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("host"))
                .map(|(k, v)| serde_json::json!([k.to_lowercase(), v]))
                .collect();
            headers.sort_by_key(|h| h.to_string());
            assert_eq!(Value::Array(headers), want["headers"], "{case}: headers");
            assert_eq!(to_hex(&req.body), want["body"], "{case}: body");
        }
    }
}

impl Transport for Fake {
    fn send(&self, req: &Req) -> Result<Resp, Fail> {
        self.requests.borrow_mut().push(req.clone());
        Ok(self.responses.borrow_mut().pop().unwrap())
    }
    fn sleep(&self, seconds: f64) {
        self.sleeps.borrow_mut().push(seconds);
    }
}

fn check_outcome<T>(
    case: &str,
    recorded: &Value,
    result: Result<T, Fail>,
    ok: impl FnOnce(T) -> Value,
) {
    match (result, recorded.get("error")) {
        (Ok(value), None) => assert_eq!(ok(value), recorded["ok"], "{case}"),
        (Err(fail), Some(name)) => assert_eq!(fail, class(name.as_str().unwrap()), "{case}"),
        (Ok(value), Some(name)) => panic!("{case}: expected {name}, got {}", ok(value)),
        (Err(fail), None) => panic!("{case}: unexpected {fail:?}"),
    }
}

// ------------------------------------------------------------------ protobuf

#[test]
fn proto_decoder_matches_goopdl() {
    for case in golden("proto_decode.json").as_array().unwrap() {
        let input = hex(case["input"].as_str().unwrap());
        match proto::decode(&input) {
            Ok(fields) => {
                let got: Vec<Value> = fields
                    .iter()
                    .map(|f| {
                        let value = match f.value {
                            proto::Value::Int(v) => v.to_string(),
                            proto::Value::Bytes(b) => to_hex(b),
                        };
                        serde_json::json!([f.number.to_string(), f.wire, value])
                    })
                    .collect();
                assert_eq!(Value::Array(got), case["fields"], "{}", case["input"]);
            }
            Err(_) => assert!(
                case.get("error").is_some(),
                "{} decoded but goopdl raised",
                case["input"]
            ),
        }
    }
}

#[test]
fn extract_strings_matches_goopdl() {
    for case in golden("extract_strings.json").as_array().unwrap() {
        let got = proto::extract_strings(&hex(case["input"].as_str().unwrap()));
        assert_eq!(serde_json::json!(got), case["strings"]);
    }
}

// ------------------------------------------------------------------ profile

#[test]
fn device_profile_matches_goopdl() {
    let recorded = golden("profile.json");
    assert_eq!(recorded["name"], "Pv");
    assert!(device_profiles_available());
    let profile = google::patched_profile().unwrap();
    assert_eq!(serde_json::to_value(&profile).unwrap(), recorded["patched"]);
    let config = google::device_configuration(&profile).unwrap();
    assert_eq!(to_hex(&config), recorded["device_configuration"]);
    let checkin = google::checkin_request(&profile, &config, "de_DE", 1_765_700_000).unwrap();
    assert_eq!(to_hex(&checkin), recorded["checkin_request"]);
    assert_eq!(
        google::google_auth_user_agent(&profile),
        recorded["google_auth_user_agent"]
    );
    assert_eq!(
        google::finsky_user_agent(&profile),
        recorded["finsky_user_agent"]
    );
}

// ------------------------------------------------------------------ aastoken

const EMAIL: &str = "test.user+x@example.org";

#[test]
fn aas_token_requests_and_responses_match_goopdl() {
    let recorded = golden("aastoken.json");
    for (case, value) in recorded.as_object().unwrap() {
        if matches!(case.as_str(), "password" | "encrypted") {
            continue;
        }
        let fake = Fake::new(value);
        let result = google::fetch_aas_token(&fake, EMAIL, "oauth2_4/0AVG7fiQ-ab_c.d~e*f g/h==");
        fake.assert_requests(value, case);
        check_outcome(case, value, result, Value::String);
    }
}

#[test]
fn encrypted_password_matches_goopdl_with_fixed_seed() {
    let recorded = golden("aastoken.json");
    let key = base64::engine::general_purpose::STANDARD
        .decode("AAAAgMom/1a/v0lblO2Ubrt60J2gcuXSljGFQXgcyZWveWLEwo6prwgi3iJIZdodyhKZQrNWp5nKJ3srRXcUW+F1BD3baEVGcmEgqaLZUNBjm057pKRI16kB0YppeGx5qIQ5QjKzsR8ETQbKLNWgRY0QRNVz34kMJR3P/LgHax/6rmf5AAAAAwEAAQ==")
        .unwrap();
    let seed: [u8; 20] = std::array::from_fn(|i| i as u8 + 1);
    let encrypted = google::encrypt_password_with(&key, EMAIL, "pässword*~ ", seed).unwrap();
    assert_eq!(encrypted, recorded["encrypted"]);

    // The rest of the password request: every field except the random cipher.
    let request = google::aas_request(EMAIL, "pässword*~ ").unwrap();
    let want = &recorded["password"]["requests"][0];
    let strip = |body: &str| {
        body.split('&')
            .filter(|p| !p.starts_with("EncryptedPasswd="))
            .collect::<Vec<_>>()
            .join("&")
    };
    assert_eq!(
        strip(&String::from_utf8(request.body).unwrap()),
        strip(&String::from_utf8(hex(want["body"].as_str().unwrap())).unwrap())
    );
}

use base64::Engine;

#[test]
fn encrypted_password_decrypts_with_a_test_key() {
    use num_bigint::BigUint;
    use sha1::{Digest, Sha1};
    let key = golden("rsa_test_key.json");
    let binary = hex(key["binary"].as_str().unwrap());
    let d = BigUint::parse_bytes(key["d"].as_str().unwrap().as_bytes(), 16).unwrap();
    let n = BigUint::parse_bytes(key["n"].as_str().unwrap().as_bytes(), 16).unwrap();
    let encrypted = google::encrypt_password_with(&binary, EMAIL, "secret pw", [7; 20]).unwrap();
    let raw = base64::engine::general_purpose::URL_SAFE
        .decode(encrypted)
        .unwrap();
    assert_eq!(raw[0], 0);
    assert_eq!(&raw[1..5], &Sha1::digest(&binary)[..4]);
    assert_eq!(raw.len(), 5 + 128);
    let plain = BigUint::from_bytes_be(&raw[5..])
        .modpow(&d, &n)
        .to_bytes_be();
    let mut em = vec![0u8; 128 - plain.len()];
    em.extend(plain);
    // OAEP (SHA-1, empty label) decode.
    let mgf = |seed: &[u8], len: usize| {
        let mut out = Vec::new();
        for counter in 0u32.. {
            if out.len() >= len {
                break;
            }
            out.extend(
                Sha1::new()
                    .chain_update(seed)
                    .chain_update(counter.to_be_bytes())
                    .finalize(),
            );
        }
        out.truncate(len);
        out
    };
    let (masked_seed, masked_db) = (&em[1..21], &em[21..]);
    let seed: Vec<u8> = masked_seed
        .iter()
        .zip(mgf(masked_db, 20))
        .map(|(a, b)| a ^ b)
        .collect();
    assert_eq!(seed, [7; 20]);
    let db: Vec<u8> = masked_db
        .iter()
        .zip(mgf(&seed, 107))
        .map(|(a, b)| a ^ b)
        .collect();
    assert_eq!(&db[..20], &Sha1::digest(b"")[..]);
    let one = 20 + db[20..].iter().position(|&b| b != 0).unwrap();
    assert_eq!(db[one], 1);
    assert_eq!(&db[one + 1..], b"test.user+x@example.org\0secret pw");
}

// ------------------------------------------------------------------ direct auth and FDFE API

fn auth_json(auth: &Auth) -> Value {
    serde_json::json!({
        "authToken": auth.auth_token,
        "deviceCheckInConsistencyToken": auth.checkin_token,
        "deviceConfigToken": auth.config_token,
        "deviceInfoProvider": {"mccMnc": auth.mcc_mnc, "userAgentString": auth.user_agent},
        "dfeCookie": auth.dfe_cookie,
        "gsfId": auth.gsf_id,
    })
}

#[test]
fn direct_auth_matches_goopdl() {
    for (case, value) in golden("direct_auth.json").as_object().unwrap() {
        let fake = Fake::new(value);
        let result = google::direct_auth(&fake, EMAIL, "aas_et/AKppINa-x_y.z~*", 1_765_700_000);
        fake.assert_requests(value, case);
        check_outcome(case, value, result, |a| auth_json(&a));
    }
}

fn recorded_auth() -> Auth {
    let ok = &golden("direct_auth.json")["ok"]["ok"];
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    Auth {
        auth_token: text(&ok["authToken"]),
        gsf_id: text(&ok["gsfId"]),
        checkin_token: text(&ok["deviceCheckInConsistencyToken"]),
        config_token: text(&ok["deviceConfigToken"]),
        dfe_cookie: text(&ok["dfeCookie"]),
        user_agent: text(&ok["deviceInfoProvider"]["userAgentString"]),
        mcc_mnc: text(&ok["deviceInfoProvider"]["mccMnc"]),
    }
}

fn spec_json(spec: &FileSpec) -> Value {
    serde_json::json!({"url": spec.url, "size": spec.size, "gzipped_url": spec.gzipped_url, "sha1": spec.sha1, "sha256": spec.sha256})
}

/// Project goopdl's `DeliveryResult` dict onto the fields the port keeps.
fn delivery_projection(python: &Value) -> Value {
    let spec = |v: &Value, url: &str, size: &str| serde_json::json!({"url": v[url], "size": v[size], "gzipped_url": v["gzipped_url"], "sha1": v["sha1"], "sha256": v["sha256"]});
    serde_json::json!({
        "base": spec(python, "download_url", "download_size"),
        "cookies": python["cookies"],
        "splits": python["splits"].as_array().unwrap().iter().map(|s| serde_json::json!([s["name"], spec(s, "url", "size")])).collect::<Vec<_>>(),
    })
}

#[test]
fn play_api_matches_goopdl() {
    let recorded = golden("api.json");
    let auth = recorded_auth();
    let mut sleeps = Vec::new();
    for (case, value) in recorded.as_object().unwrap() {
        if case == "sleeps" {
            continue;
        }
        let fake = Fake::new(value);
        if case.starts_with("details") {
            let result = google::get_details(&fake, PACKAGE, &auth);
            check_outcome(
                case,
                value,
                result,
                |d| serde_json::json!({"package": d.package, "version_code": d.version_code as u64}),
            );
        } else if case.starts_with("purchase") {
            check_outcome(
                case,
                value,
                google::purchase(&fake, PACKAGE, 30402, &auth),
                Value::String,
            );
        } else {
            let token = if case == "delivery_no_token" {
                ""
            } else {
                "dtok-123_x"
            };
            let result = google::get_delivery(&fake, PACKAGE, 30402, &auth, token);
            let expected = value.get("ok").map(delivery_projection);
            match (result, expected) {
                (Ok(d), Some(want)) => {
                    let got = serde_json::json!({
                        "base": spec_json(&d.base),
                        "cookies": d.cookies.iter().map(|c| serde_json::json!({"name": c.name, "value": c.value})).collect::<Vec<_>>(),
                        "splits": d.splits.iter().map(|(n, s)| serde_json::json!([n, spec_json(s)])).collect::<Vec<_>>(),
                    });
                    assert_eq!(got, want, "{case}");
                }
                (Err(fail), None) => {
                    assert_eq!(fail, class(value["error"].as_str().unwrap()), "{case}")
                }
                (other, _) => panic!("{case}: {:?}", other.err()),
            }
            sleeps.extend(fake.sleeps.borrow().iter().copied());
        }
        fake.assert_requests(value, case);
    }
    // Object keys iterate sorted: delivery_429_then_ok before delivery_429x3.
    assert_eq!(serde_json::json!(sleeps), recorded["sleeps"]);
}

// ------------------------------------------------------------------ google_url and download_file

#[test]
fn google_url_matches_play_download() {
    for case in golden("google_url.json").as_array().unwrap() {
        let (url, want) = (case[0].as_str().unwrap(), case[1].as_str().unwrap());
        match (google_url(url), want) {
            (Ok(()), "ok") => {}
            (Err(Fail::Setup(e)), "play_download") => {
                assert_eq!(
                    e.message,
                    "Google Play returned an unsupported download address."
                )
            }
            (Err(Fail::Other), "ValueError") => {}
            (got, _) => panic!("{url}: expected {want}, got {got:?}"),
        }
    }
}

#[test]
fn rejects_non_google_and_credential_urls() {
    for url in [
        "http://play.googleapis.com/a",
        "https://googleapis.com.evil.test/a",
        "https://evilgoogle.com/a",
        "https://u:p@play.googleapis.com/a",
        "https://127.0.0.1/a",
        "https://play.googleapis.com:8443/a",
        // Python sees host google.com, WHATWG parsing would connect to evil.com.
        "https://evil.com\\@google.com/",
    ] {
        assert!(google_url(url).is_err(), "{url}");
    }
}

fn item(data: &[u8]) -> FileSpec {
    use sha2::Digest;
    FileSpec {
        size: data.len() as u64,
        url: "https://play.googleapis.com/file".into(),
        gzipped_url: String::new(),
        sha1: String::new(),
        sha256: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(data)),
    }
}

type Opener = Result<Box<dyn Read>, Fail>;

fn serve(body: Vec<u8>) -> impl FnOnce(&str, &[(&str, String)]) -> Opener {
    move |_, _| Ok(Box::new(Cursor::new(body)))
}

fn owned(headers: &[(&str, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn digest_metadata_matches_play_download() {
    for case in golden("digest.json").as_array().unwrap() {
        let temp = tempfile::tempdir().unwrap();
        let spec = FileSpec {
            size: 1,
            url: "https://play.googleapis.com/f".into(),
            gzipped_url: String::new(),
            sha1: case["sha1"].as_str().unwrap().into(),
            sha256: case["sha256"].as_str().unwrap().into(),
        };
        let result = download_with(
            &spec,
            &temp.path().join("f.apk"),
            &[],
            google_url,
            serve(b"x".to_vec()),
        );
        match result {
            Ok(()) => assert_eq!(case["outcome"], "ok", "{case}"),
            Err(Fail::Setup(e)) => assert_eq!(case["outcome"], e.message, "{case}"),
            Err(other) => panic!("{case}: {other:?}"),
        }
    }
}

#[test]
fn corrupt_truncated_and_oversize_downloads_are_removed() {
    let original = b"valid apk fixture";
    for raw in [
        vec![b'x'; original.len()],
        original[..original.len() - 1].to_vec(),
        [&original[..], b"extra"].concat(),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let result = download_with(
            &item(original),
            &temp.path().join("base.apk"),
            &[],
            google_url,
            serve(raw),
        );
        assert!(
            matches!(result, Err(Fail::Setup(ref e)) if e.code == "play_integrity"),
            "{:?}",
            result.err()
        );
        assert!(entries(temp.path()).is_empty());
    }
}

#[test]
fn plain_and_gzip_payloads_verified_before_publish() {
    let original = b"apk fixture".repeat(20);
    for compressed in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("base.apk");
        let mut spec = item(&original);
        let mut raw = original.clone();
        if compressed {
            spec.gzipped_url = std::mem::take(&mut spec.url);
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&original).unwrap();
            raw = encoder.finish().unwrap();
        }
        let mut seen = None;
        download_with(&spec, &dest, &[], google_url, |url, headers| {
            seen = Some((url.to_owned(), owned(headers)));
            Ok(Box::new(Cursor::new(raw)))
        })
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), original);
        assert_eq!(entries(temp.path()), ["base.apk"]);
        let (url, headers) = seen.unwrap();
        assert_eq!(url, "https://play.googleapis.com/file");
        assert_eq!(
            headers,
            [("Accept-Encoding".to_owned(), "identity".to_owned())]
        );
    }
}

#[test]
fn rejects_missing_integrity_before_network() {
    let mut spec = item(b"abc");
    spec.sha256.clear();
    let result = download_with(&spec, Path::new("unused.apk"), &[], google_url, |_, _| {
        panic!("network used")
    });
    assert!(matches!(result, Err(Fail::Setup(ref e)) if e.code == "play_integrity"));
    let mut spec = item(b"abc");
    spec.size = download::MAX_APK + 1;
    assert!(
        download_with(
            &spec,
            Path::new("unused.apk"),
            &[],
            google_url,
            |_, _| panic!("network used")
        )
        .is_err()
    );
}

#[test]
fn cookies_are_joined_like_play_download() {
    let cookies = [
        Cookie {
            name: "MarketDA".into(),
            value: "a".into(),
        },
        Cookie {
            name: "Other".into(),
            value: "b".into(),
        },
    ];
    let temp = tempfile::tempdir().unwrap();
    let mut seen = Vec::new();
    download_with(
        &item(b"x"),
        &temp.path().join("f.apk"),
        &cookies,
        google_url,
        |_, headers| {
            seen = owned(headers);
            Ok(Box::new(Cursor::new(b"x".to_vec())))
        },
    )
    .unwrap();
    assert_eq!(
        seen[1],
        ("Cookie".to_owned(), "MarketDA=a; Other=b".to_owned())
    );
}

/// A local HTTP server answering `count` requests with `respond(head, own
/// port)`; joins to the received request heads.
fn http_server(
    count: usize,
    respond: impl Fn(&str, u16) -> Vec<u8> + Send + 'static,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut heads = Vec::new();
        for stream in listener.incoming().take(count) {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            stream.write_all(&respond(&head, port)).unwrap();
            heads.push(head);
        }
        heads
    });
    (port, handle)
}

/// The URL check injected for local servers: plain HTTP to loopback names.
fn local_url(url: &str) -> Result<(), Fail> {
    let parsed = reqwest::Url::parse(url).map_err(|_| Fail::Other)?;
    match parsed.host_str() {
        Some("127.0.0.1" | "localhost") if parsed.scheme() == "http" => Ok(()),
        _ => Err(Fail::Setup(SetupError::new(
            "play_download",
            "Google Play returned an unsupported download address.",
        ))),
    }
}

fn cookie_header(head: &str) -> Option<&str> {
    head.lines()
        .find_map(|l| l.to_lowercase().starts_with("cookie: ").then(|| &l[8..]))
}

const BODY: &[u8] = b"redirected apk";

fn ok_response() -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        BODY.len()
    );
    [head.as_bytes(), BODY].concat()
}

fn redirect(location: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .into_bytes()
}

#[test]
fn redirect_validation_and_cookie_scope_over_http() {
    let (target, target_heads) = http_server(1, |_, _| ok_response());
    let (origin, origin_heads) = http_server(4, move |head, own| {
        if head.starts_with("GET /cross") {
            redirect(&format!("http://localhost:{target}/final"))
        } else if head.starts_with("GET /evil") {
            redirect("http://example.org/a")
        } else if head.starts_with("GET /same") {
            redirect(&format!("http://127.0.0.1:{own}/final"))
        } else {
            ok_response()
        }
    });
    let client = download::opener(local_url).unwrap();
    let headers = [
        ("Accept-Encoding", "identity".to_owned()),
        ("Cookie", "MarketDA=secret".to_owned()),
    ];
    let fetch = |path: &str| -> Result<Vec<u8>, Fail> {
        let mut body = Vec::new();
        download::open(
            &client,
            &format!("http://127.0.0.1:{origin}{path}"),
            &headers,
        )?
        .read_to_end(&mut body)
        .map_err(|_| Fail::Other)?;
        Ok(body)
    };

    assert_eq!(fetch("/cross").unwrap(), BODY);
    let evil = fetch("/evil");
    assert!(
        matches!(evil, Err(Fail::Setup(ref e)) if e.code == "play_download"),
        "{:?}",
        evil.err()
    );
    assert_eq!(fetch("/same").unwrap(), BODY);

    let origin_heads = origin_heads.join().unwrap();
    let target_heads = target_heads.join().unwrap();
    assert_eq!(cookie_header(&origin_heads[0]), Some("MarketDA=secret"));
    // Cross-host redirect: cookie dropped, other headers kept.
    assert_eq!(cookie_header(&target_heads[0]), None);
    assert!(
        target_heads[0]
            .to_lowercase()
            .contains("accept-encoding: identity")
    );
    // Same-host redirect keeps it.
    assert!(origin_heads[3].starts_with("GET /final"));
    assert_eq!(cookie_header(&origin_heads[3]), Some("MarketDA=secret"));
}

#[test]
fn non_success_status_and_compressed_bodies_are_not_decoded() {
    let (port, _) = http_server(2, |head, _| {
        if head.starts_with("GET /missing") {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec()
        }
    });
    let client = download::opener(local_url).unwrap();
    assert!(matches!(
        download::open(&client, &format!("http://127.0.0.1:{port}/missing"), &[]),
        Err(Fail::Other)
    ));
    let mut read = Vec::new();
    download::open(&client, &format!("http://127.0.0.1:{port}/raw"), &[])
        .unwrap()
        .read_to_end(&mut read)
        .unwrap();
    assert_eq!(read, b"abc"); // urllib hands back the raw bytes
}

// ------------------------------------------------------------------ acquire / authenticate

#[derive(Default)]
struct FakeBackend {
    calls: Vec<String>,
    capture: Option<Fail>,
    aas: Option<Fail>,
    direct: Option<Fail>,
    details: Option<Result<Details, Fail>>,
    delivery: Option<Result<Delivery, Fail>>,
    download_fail: Option<Fail>,
    cookies_seen: Vec<Vec<Cookie>>,
    version_code: String,
    native_in_base: bool,
}

impl Backend for FakeBackend {
    fn capture_oauth_credentials(&mut self) -> Result<(String, String), Fail> {
        self.calls.push("capture".into());
        self.capture
            .clone()
            .map_or(Ok(("test@example.org".into(), "oauth2_4/test".into())), Err)
    }
    fn fetch_aas_token(&mut self, email: &str, oauth: &str) -> Result<String, Fail> {
        self.calls.push(format!("aas {email} {oauth}"));
        self.aas.clone().map_or(Ok("fake-aas".into()), Err)
    }
    fn direct_auth(&mut self, email: &str, aas_token: &str) -> Result<Auth, Fail> {
        self.calls.push(format!("direct {email} {aas_token}"));
        self.direct.clone().map_or(Ok(Auth::default()), Err)
    }
    fn get_details(&mut self, _: &Auth) -> Result<Details, Fail> {
        self.calls.push("details".into());
        self.details.clone().unwrap_or(Ok(Details {
            package: PACKAGE.into(),
            version_code: 30402,
        }))
    }
    fn purchase(&mut self, version_code: u32, _: &Auth) -> Result<String, Fail> {
        self.calls.push(format!("purchase {version_code}"));
        Ok("delivery".into())
    }
    fn get_delivery(&mut self, version_code: u32, _: &Auth, token: &str) -> Result<Delivery, Fail> {
        self.calls.push(format!("delivery {version_code} {token}"));
        self.delivery.clone().unwrap_or_else(|| {
            Ok(Delivery {
                base: FileSpec::default(),
                cookies: Vec::new(),
                splits: vec![
                    ("../../arm64".into(), FileSpec::default()),
                    ("config.en".into(), FileSpec::default()),
                ],
            })
        })
    }
    fn download_file(
        &mut self,
        _: &FileSpec,
        destination: &Path,
        cookies: &[Cookie],
    ) -> Result<(), Fail> {
        self.calls.push(format!(
            "download {}",
            destination.file_name().unwrap().to_string_lossy()
        ));
        self.cookies_seen.push(cookies.to_vec());
        if let Some(fail) = self.download_fail.clone() {
            return Err(fail);
        }
        std::fs::write(destination, b"fixture").map_err(|_| Fail::Other)
    }
    fn manifest(&mut self, _: &Path) -> Result<Manifest, Fail> {
        let code = if self.version_code.is_empty() {
            "30402".into()
        } else {
            self.version_code.clone()
        };
        Ok(Manifest {
            package: PACKAGE.into(),
            version_name: Some("3.4.0".into()),
            version_code: Some(code),
        })
    }
    fn has_entry(&mut self, apk: &Path, name: &str) -> Result<bool, Fail> {
        assert_eq!(name, NATIVE);
        Ok(apk.ends_with("play-arm64.apk") || self.native_in_base)
    }
}

fn browser_request() -> PlayRequest {
    PlayRequest {
        play_auth: "browser".into(),
        play_version_code: 0,
    }
}

#[test]
fn manual_token_auth_is_not_accepted() {
    let mut backend = FakeBackend::default();
    let request = PlayRequest {
        play_auth: "token".into(),
        play_version_code: 0,
    };
    let error = acquire_with(&mut backend, &request, Path::new("unused")).unwrap_err();
    assert_eq!(error.code, "invalid_request");
    assert!(backend.calls.is_empty());
}

#[test]
fn browser_token_is_used_in_memory() {
    let mut backend = FakeBackend::default();
    assert!(authenticate(&mut backend, &browser_request()).is_ok());
    assert_eq!(
        backend.calls,
        [
            "capture",
            "aas test@example.org oauth2_4/test",
            "direct test@example.org fake-aas"
        ]
    );
}

#[test]
fn authentication_errors_map_like_play_download() {
    let rejected = ("play_auth", REJECTED);
    type Case = (fn(&mut FakeBackend), (&'static str, &'static str));
    let cases: [Case; 6] = [
        (
            |b| b.capture = Some(Fail::BrowserOAuth),
            (
                "play_browser",
                "Google sign-in did not finish. Install or restart the isolated browser and try again.",
            ),
        ),
        (
            |b| b.capture = Some(Fail::Other),
            ("play_download", "Google Play setup failed unexpectedly."),
        ),
        (|b| b.aas = Some(Fail::AasToken), rejected),
        (
            |b| b.aas = Some(Fail::Other),
            ("play_download", "Google Play setup failed unexpectedly."),
        ),
        (|b| b.direct = Some(Fail::DirectAuth), rejected),
        (
            |b| b.direct = Some(Fail::Other),
            ("play_download", "Google Play setup failed unexpectedly."),
        ),
    ];
    for (setup, (code, message)) in cases {
        let mut backend = FakeBackend::default();
        setup(&mut backend);
        let error =
            acquire_with(&mut backend, &browser_request(), Path::new("unused")).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code, message)
        );
        assert!(!backend.calls.contains(&"details".to_owned()));
    }
}

#[test]
fn api_errors_map_like_play_download() {
    let cases = [
        (Fail::AuthExpired, "play_auth", REJECTED),
        (
            Fail::RateLimited,
            "play_rate_limit",
            "Google Play is rate limiting this request. Try again later.",
        ),
        (
            Fail::AppNotAvailable,
            "play_unavailable",
            "Momcozy is unavailable for this Google account/device region.",
        ),
        (
            Fail::VersionUnavailable,
            "play_version",
            "Google Play does not deliver the requested build for this account/device.",
        ),
        (
            Fail::Other,
            "play_download",
            "Google Play download failed. Check connectivity and account availability.",
        ),
        (
            Fail::DirectAuth,
            "play_download",
            "Google Play download failed. Check connectivity and account availability.",
        ),
    ];
    for (fail, code, message) in cases {
        let mut backend = FakeBackend {
            delivery: Some(Err(fail.clone())),
            ..FakeBackend::default()
        };
        let error =
            acquire_with(&mut backend, &browser_request(), Path::new("unused")).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code, message),
            "{fail:?}"
        );
    }
    // A SetupError from download_file passes through unchanged.
    let temp = tempfile::tempdir().unwrap();
    let integrity = SetupError::new(
        "play_integrity",
        "Downloaded APK failed its Google Play checksum.",
    );
    let mut backend = FakeBackend {
        download_fail: Some(Fail::Setup(integrity.clone())),
        ..FakeBackend::default()
    };
    assert_eq!(
        acquire_with(&mut backend, &browser_request(), temp.path()).unwrap_err(),
        integrity
    );
}

#[test]
fn wrong_package_stops_before_purchase_or_download() {
    let mut backend = FakeBackend {
        details: Some(Ok(Details {
            package: "wrong.package".into(),
            version_code: 999,
        })),
        ..FakeBackend::default()
    };
    let error = acquire_with(&mut backend, &browser_request(), Path::new("unused")).unwrap_err();
    assert_eq!(error.code, "play_version");
    assert!(!backend.calls.iter().any(|c| c.starts_with("purchase")));
}

#[test]
fn version_code_selection_and_range() {
    for (requested, details, ok) in [
        (0, 30402u128, true),
        (12345, 30402, true),
        (-5, 30402, false),
        (0, 0, false),
        (0, 1 << 31, false),
        (1 << 31, 1, false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut backend = FakeBackend {
            details: Some(Ok(Details {
                package: PACKAGE.into(),
                version_code: details,
            })),
            version_code: if requested == 0 {
                details.to_string()
            } else {
                requested.to_string()
            },
            ..FakeBackend::default()
        };
        let request = PlayRequest {
            play_auth: "browser".into(),
            play_version_code: requested,
        };
        let result = acquire_with(&mut backend, &request, temp.path());
        if ok {
            let want = if requested == 0 {
                details as i64
            } else {
                requested
            };
            assert!(result.is_ok());
            assert!(backend.calls.contains(&format!("purchase {want}")));
            assert!(backend.calls.contains(&format!("delivery {want} delivery")));
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                (error.code.as_str(), error.message.as_str()),
                (
                    "play_version",
                    "Google Play did not return a usable version code."
                )
            );
        }
    }
}

#[test]
fn base_and_arm64_selection_ignores_remote_filenames() {
    let temp = tempfile::tempdir().unwrap();
    let mut backend = FakeBackend::default();
    let (base, arm) = acquire_with(&mut backend, &browser_request(), temp.path()).unwrap();
    assert_eq!(base.file_name().unwrap(), "play-base.apk");
    assert_eq!(arm.file_name().unwrap(), "play-arm64.apk");
    assert_eq!(entries(temp.path()), ["play-arm64.apk", "play-base.apk"]);
    assert!(backend.calls.contains(&"purchase 30402".to_owned()));
    assert!(
        backend
            .calls
            .contains(&"delivery 30402 delivery".to_owned())
    );
}

#[test]
fn base_with_native_library_is_returned_twice() {
    let temp = tempfile::tempdir().unwrap();
    let mut backend = FakeBackend {
        native_in_base: true,
        ..FakeBackend::default()
    };
    let (base, arm) = acquire_with(&mut backend, &browser_request(), temp.path()).unwrap();
    assert_eq!(base, arm);
    assert_eq!(entries(temp.path()), ["play-base.apk"]);
}

#[test]
fn split_and_manifest_mismatches_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let two = Delivery {
        splits: vec![
            ("config.arm64_v8a".into(), FileSpec::default()),
            ("ARM64.extra".into(), FileSpec::default()),
        ],
        ..Delivery::default()
    };
    let mut backend = FakeBackend {
        delivery: Some(Ok(two)),
        ..FakeBackend::default()
    };
    assert_eq!(
        acquire_with(&mut backend, &browser_request(), temp.path())
            .unwrap_err()
            .code,
        "apk_unsupported"
    );

    let mut backend = FakeBackend {
        version_code: "1".into(),
        ..FakeBackend::default()
    };
    let error = acquire_with(&mut backend, &browser_request(), temp.path()).unwrap_err();
    assert_eq!(
        error.message,
        "The APK manifest does not match the requested Momcozy version."
    );
}

#[test]
fn delivery_cookie_is_used_for_base_and_arm64_split() {
    let temp = tempfile::tempdir().unwrap();
    let cookies = vec![Cookie {
        name: "MarketDA".into(),
        value: "fixture".into(),
    }];
    let delivery = Delivery {
        base: FileSpec {
            url: "https://play.googleapis.com/base".into(),
            size: 4,
            ..FileSpec::default()
        },
        cookies: cookies.clone(),
        splits: vec![("config.arm64_v8a".into(), FileSpec::default())],
    };
    let mut backend = FakeBackend {
        delivery: Some(Ok(delivery)),
        ..FakeBackend::default()
    };
    acquire_with(&mut backend, &browser_request(), temp.path()).unwrap();
    assert_eq!(backend.cookies_seen, [cookies.clone(), cookies]);
}

// ------------------------------------------------------------------ browser

#[test]
fn browser_discovery_finds_the_installed_browser_without_launching_it() {
    if std::env::var_os("GOOPDL_BROWSER").is_some() {
        return;
    }
    let candidates = browser::browser_candidates();
    let installed: Vec<&PathBuf> = candidates.iter().filter(|c| c.is_file()).collect();
    match browser::find_browser() {
        Ok(found) => assert_eq!(Some(&&found), installed.first()),
        Err(fail) => {
            assert_eq!(fail, Fail::BrowserOAuth);
            assert!(installed.is_empty());
        }
    }
    let chrome = Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
    if cfg!(target_os = "macos") && chrome.is_file() {
        assert!(browser::find_browser().is_ok());
    }
}

#[test]
fn oauth_cookie_and_email_selection() {
    let cookies: Vec<Value> = serde_json::from_str(
        r#"[{"name":"oauth_token","domain":"evil.com","value":"oauth2_4/no"},
            {"name":"oauth_token","domain":".accounts.google.com","value":"other"},
            {"name":"oauth_token","domain":".accounts.google.com","value":"oauth2_4/yes"}]"#,
    )
    .unwrap();
    assert_eq!(
        browser::oauth_token(&cookies).as_deref(),
        Some("oauth2_4/yes")
    );
    assert_eq!(browser::oauth_token(&cookies[..2]), None);
    let email = serde_json::json!({"result": {"result": {"value": " a@b.c "}}});
    assert_eq!(browser::profile_email(&email).as_deref(), Some("a@b.c"));
    assert_eq!(
        browser::profile_email(&serde_json::json!({"result": {"result": {"value": "none"}}})),
        None
    );
}

/// Fake DevTools endpoint: answers the CDP calls goopdl makes, with an event
/// and a non-JSON frame mixed in; the first cookie poll has no token yet.
#[cfg(unix)]
#[test]
fn devtools_flow_captures_cookie_and_email_then_stops_browser() {
    use tungstenite::Message;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut origin = String::new();
        let mut socket = tungstenite::accept_hdr(
            stream,
            |req: &tungstenite::handshake::server::Request, resp| {
                origin = req.headers()["origin"].to_str().unwrap().to_owned();
                Ok(resp)
            },
        )
        .unwrap();
        let mut log = Vec::new();
        let mut cookie_polls = 0;
        loop {
            let Ok(Message::Text(text)) = socket.read() else {
                break;
            };
            let msg: Value = serde_json::from_str(&text).unwrap();
            let method = msg["method"].as_str().unwrap().to_owned();
            log.push(serde_json::json!([method, msg["params"], msg["sessionId"]]));
            let result = match method.as_str() {
                "Target.getTargets" => serde_json::json!({"targetInfos": [
                    {"type": "page", "url": "about:blank", "targetId": "A"},
                    {"type": "page", "url": "https://accounts.google.com/EmbeddedSetup", "targetId": "B"}]}),
                "Target.attachToTarget" => serde_json::json!({"sessionId": "S"}),
                "Storage.getCookies" => {
                    cookie_polls += 1;
                    let value = if cookie_polls == 1 {
                        "pending"
                    } else {
                        "oauth2_4/token"
                    };
                    serde_json::json!({"cookies": [{"name": "oauth_token", "domain": ".accounts.google.com", "value": value}]})
                }
                _ => serde_json::json!({"result": {"type": "string", "value": "user@example.org"}}),
            };
            socket
                .send(Message::text(
                    r#"{"method":"Target.targetCreated","params":{}}"#,
                ))
                .unwrap();
            socket.send(Message::text("not json")).unwrap();
            socket
                .send(Message::text(
                    serde_json::json!({"id": msg["id"], "result": result}).to_string(),
                ))
                .unwrap();
        }
        (origin, log)
    });
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let origin = "http://127.0.0.1:9";
    let result = browser::wait_for_oauth_credentials(
        &format!("ws://127.0.0.1:{port}/devtools/browser/x"),
        origin,
        &mut child,
        Duration::from_secs(20),
    );
    assert_eq!(
        result.unwrap(),
        ("user@example.org".to_owned(), "oauth2_4/token".to_owned())
    );
    let started = std::time::Instant::now();
    browser::stop_browser(&mut child);
    assert!(child.try_wait().unwrap().is_some());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "SIGTERM, not the kill fallback"
    );
    let (seen_origin, log) = server.join().unwrap();
    assert_eq!(seen_origin, origin);
    let methods: Vec<&str> = log.iter().map(|l| l[0].as_str().unwrap()).collect();
    assert_eq!(
        methods,
        [
            "Target.getTargets",
            "Target.attachToTarget",
            "Storage.getCookies",
            "Storage.getCookies",
            "Runtime.evaluate"
        ]
    );
    assert_eq!(
        log[1][1],
        serde_json::json!({"targetId": "B", "flatten": true})
    );
    assert_eq!(log[4][2], "S");
    assert_eq!(log[4][1]["returnByValue"], true);
}
