//! Port of the goopdl 1.2.1 pieces `play_download.py` reaches:
//! `aastoken.fetch_aas_token`, `auth._direct_auth` (arm64, country DE, no
//! proxy, default profile), `auth.build_headers`, and `api.get_details`,
//! `api.purchase`, `api.get_delivery`.
use crate::Fail;
use crate::download::{Cookie, FileSpec};
use crate::http::{Req, Transport};
use crate::proto::{self, Field, Value};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use std::collections::HashMap;

const COUNTRY: &str = "DE";
const LOCALE: &str = "de_DE"; // auth._COUNTRY_LOCALE["DE"]
const CLIENT_SIG: &str = "38918a453d07199354f8b19af05ec6562ced5788";
const AUTH_URL: &str = "https://android.clients.google.com/auth";
const FDFE_URL: &str = "https://android.clients.google.com/fdfe";

// ------------------------------------------------------------------ profile

/// `profiles/Pv.properties` (Google Pixel 9a), the first entry of
/// `get_priority_profiles("arm64")` and therefore the profile `_direct_auth`
/// uses. The file keeps its upstream SPDX header (see NOTICE).
const PRIORITY_PROFILE: &str = include_str!("../data/Pv.properties");

pub(crate) type Profile = HashMap<String, String>;

/// `profiles._load_properties` (no unescaping, last key wins).
fn load_properties(text: &str) -> Profile {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// The arm64 priority profile, `None` if it does not support arm64 (then
/// `get_priority_profiles("arm64")` would not list it).
pub(crate) fn priority_profile() -> Option<Profile> {
    let profile = load_properties(PRIORITY_PROFILE);
    profile
        .get("Platforms")
        .is_some_and(|p| p.contains("arm64-v8a"))
        .then_some(profile)
}

/// `patch_profile_country(profile, "DE")`.
pub(crate) fn patched_profile() -> Option<Profile> {
    let mut profile = priority_profile()?;
    profile.insert("CellOperator".into(), "262".into());
    profile.insert("SimOperator".into(), "01".into());
    Some(profile)
}

fn get<'a>(p: &'a Profile, key: &str) -> &'a str {
    p.get(key).map_or("", String::as_str)
}

fn get_or<'a>(p: &'a Profile, key: &str, default: &'a str) -> &'a str {
    p.get(key).map_or(default, String::as_str)
}

fn int(value: &str) -> Result<u64, Fail> {
    value.trim().parse().map_err(|_| Fail::Other)
}

fn flag(p: &Profile, key: &str) -> u64 {
    u64::from(get_or(p, key, "false").to_lowercase() == "true")
}

fn csv(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').filter(|v| !v.is_empty())
}

/// `auth._device_configuration`.
pub(crate) fn device_configuration(p: &Profile) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    for (number, key) in [
        (1, "TouchScreen"),
        (2, "Keyboard"),
        (3, "Navigation"),
        (4, "ScreenLayout"),
        (7, "Screen.Density"),
        (8, "GL.Version"),
        (12, "Screen.Width"),
        (13, "Screen.Height"),
        (20, "TotalMemoryBytes"),
        (21, "MaxNumOfCPUCores"),
    ] {
        if !get(p, key).is_empty() {
            proto::put_varint(&mut out, number, int(get(p, key))?);
        }
    }
    proto::put_varint(&mut out, 5, flag(p, "HasHardKeyboard"));
    proto::put_varint(&mut out, 6, flag(p, "HasFiveWayNavigation"));
    proto::put_varint(&mut out, 19, flag(p, "LowRamDevice"));
    for (number, key) in [
        (9, "SharedLibraries"),
        (10, "Features"),
        (11, "Platforms"),
        (14, "Locales"),
        (15, "GL.Extensions"),
    ] {
        for value in csv(get(p, key)) {
            proto::put_bytes(&mut out, number, value.as_bytes());
        }
    }
    for feature in csv(get(p, "Features")) {
        let mut inner = Vec::new();
        proto::put_bytes(&mut inner, 1, feature.as_bytes());
        proto::put_varint(&mut inner, 2, 0);
        proto::put_bytes(&mut out, 26, &inner);
    }
    proto::put_varint(&mut out, 16, 0);
    Ok(out)
}

/// `auth._google_auth_user_agent`.
pub(crate) fn google_auth_user_agent(p: &Profile) -> String {
    format!(
        "GoogleAuth/1.4 ({} {})",
        get(p, "Build.DEVICE"),
        get(p, "Build.ID")
    )
}

/// `auth._finsky_user_agent`.
pub(crate) fn finsky_user_agent(p: &Profile) -> String {
    let properties = [
        ("api", "3".to_owned()),
        ("versionCode", get(p, "Vending.version").to_owned()),
        ("sdk", get(p, "Build.VERSION.SDK_INT").to_owned()),
        ("device", get(p, "Build.DEVICE").to_owned()),
        ("hardware", get(p, "Build.HARDWARE").to_owned()),
        ("product", get(p, "Build.PRODUCT").to_owned()),
        (
            "platformVersionRelease",
            get(p, "Build.VERSION.RELEASE").to_owned(),
        ),
        ("model", get(p, "Build.MODEL").replace(' ', "%20")),
        ("buildId", get(p, "Build.ID").to_owned()),
        ("isWideScreen", "0".to_owned()),
        ("supportedAbis", get(p, "Platforms").replace(',', ";")),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={v}"))
    .collect::<Vec<_>>()
    .join(",");
    format!(
        "Android-Finsky/{} ({properties})",
        get(p, "Vending.versionString")
    )
}

/// `auth._checkin_request` with `int(time.time())` passed in as `now`.
pub(crate) fn checkin_request(
    p: &Profile,
    device_config: &[u8],
    locale: &str,
    now: u64,
) -> Result<Vec<u8>, Fail> {
    let mut build = Vec::new();
    for (number, key) in [
        (1, "Build.FINGERPRINT"),
        (2, "Build.HARDWARE"),
        (3, "Build.BRAND"),
        (4, "Build.RADIO"),
        (5, "Build.BOOTLOADER"),
        (6, "Client"),
    ] {
        proto::put_bytes(
            &mut build,
            number,
            get(p, key).replace("\\:", ":").as_bytes(),
        );
    }
    proto::put_varint(&mut build, 7, now);
    proto::put_varint(&mut build, 8, int(get_or(p, "GSF.version", "0"))?);
    for (number, key) in [
        (9, "Build.DEVICE"),
        (11, "Build.MODEL"),
        (12, "Build.MANUFACTURER"),
        (13, "Build.PRODUCT"),
    ] {
        proto::put_bytes(&mut build, number, get(p, key).as_bytes());
    }
    proto::put_varint(
        &mut build,
        10,
        int(get_or(p, "Build.VERSION.SDK_INT", "0"))?,
    );
    proto::put_varint(&mut build, 14, flag(p, "OtaInstalled"));
    let mut checkin = Vec::new();
    proto::put_bytes(&mut checkin, 1, &build);
    proto::put_varint(&mut checkin, 2, 0);
    for (number, key) in [(6, "CellOperator"), (7, "SimOperator"), (8, "Roaming")] {
        proto::put_bytes(&mut checkin, number, get(p, key).as_bytes());
    }
    proto::put_varint(&mut checkin, 9, 0);
    let mut out = Vec::new();
    proto::put_varint(&mut out, 2, 0);
    proto::put_bytes(&mut out, 4, &checkin);
    proto::put_bytes(&mut out, 6, locale.as_bytes());
    proto::put_bytes(&mut out, 12, get_or(p, "TimeZone", "UTC").as_bytes());
    proto::put_varint(&mut out, 14, 3);
    proto::put_bytes(&mut out, 18, device_config);
    proto::put_varint(&mut out, 20, 0);
    Ok(out)
}

// ------------------------------------------------------------------ aastoken

const GOOGLE_PUBKEY: &str = "AAAAgMom/1a/v0lblO2Ubrt60J2gcuXSljGFQXgcyZWveWLEwo6prwgi3iJIZdodyhKZQrNWp5nKJ3srRXcUW+F1BD3baEVGcmEgqaLZUNBjm057pKRI16kB0YppeGx5qIQ5QjKzsR8ETQbKLNWgRY0QRNVz34kMJR3P/LgHax/6rmf5AAAAAwEAAQ==";

fn mgf1(seed: &[u8], length: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut counter = 0u32;
    while out.len() < length {
        out.extend(
            Sha1::new()
                .chain_update(seed)
                .chain_update(counter.to_be_bytes())
                .finalize(),
        );
        counter += 1;
    }
    out.truncate(length);
    out
}

/// Parse goopdl's `GOOGLE_PUBKEY` layout: u32 length + modulus, u32 length + exponent.
fn public_key(binary: &[u8]) -> Option<(BigUint, BigUint)> {
    let read = |at: usize| -> Option<(&[u8], usize)> {
        let len = u32::from_be_bytes(binary.get(at..at + 4)?.try_into().ok()?) as usize;
        Some((binary.get(at + 4..at + 4 + len)?, at + 4 + len))
    };
    let (modulus, next) = read(0)?;
    let (exponent, _) = read(next)?;
    Some((
        BigUint::from_bytes_be(modulus),
        BigUint::from_bytes_be(exponent),
    ))
}

/// `aastoken.encrypt_password` with the 20-byte OAEP seed passed in
/// (`secrets.token_bytes(20)` in goopdl). `key` is goopdl's binary key layout.
pub(crate) fn encrypt_password_with(
    key: &[u8],
    email: &str,
    password: &str,
    seed: [u8; 20],
) -> Result<String, Fail> {
    let (modulus, exponent) = public_key(key).ok_or(Fail::Other)?;
    let message = [email.as_bytes(), b"\0", password.as_bytes()].concat();
    let key_size = modulus.bits().div_ceil(8) as usize;
    if message.len() + 42 > key_size {
        return Err(Fail::Other); // ValueError("Email and password are too long")
    }
    let mut data_block = Sha1::digest(b"").to_vec();
    data_block.resize(key_size - message.len() - 22, 0);
    data_block.push(1);
    data_block.extend_from_slice(&message);
    let masked_block: Vec<u8> = data_block
        .iter()
        .zip(mgf1(&seed, key_size - 21))
        .map(|(a, b)| a ^ b)
        .collect();
    let masked_seed: Vec<u8> = seed
        .iter()
        .zip(mgf1(&masked_block, 20))
        .map(|(a, b)| a ^ b)
        .collect();
    let encoded = [&[0u8][..], &masked_seed, &masked_block].concat();
    let cipher = BigUint::from_bytes_be(&encoded)
        .modpow(&exponent, &modulus)
        .to_bytes_be();
    let mut out = vec![0u8];
    out.extend_from_slice(&Sha1::digest(key)[..4]);
    out.resize(5 + key_size - cipher.len(), 0);
    out.extend_from_slice(&cipher);
    Ok(URL_SAFE.encode(out))
}

fn encrypt_password(email: &str, password: &str) -> Result<String, Fail> {
    let key = STANDARD.decode(GOOGLE_PUBKEY).map_err(|_| Fail::Other)?;
    let mut seed = [0u8; 20];
    getrandom::fill(&mut seed).map_err(|_| Fail::Other)?;
    encrypt_password_with(&key, email, password, seed)
}

/// Python `str.splitlines()` boundaries; only `key=value` lines matter, so
/// splitting `\r\n` into two boundaries is equivalent.
fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split([
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ])
}

fn key_values(text: &str) -> HashMap<&str, &str> {
    split_lines(text)
        .filter_map(|line| line.split_once('='))
        .collect()
}

/// `aastoken.fetch_aas_token` request.
pub(crate) fn aas_request(email: &str, token: &str) -> Result<Req, Fail> {
    let oauth = token.starts_with("oauth2_4/");
    let encrypted;
    let data: Vec<(&str, &str)> = if oauth {
        vec![
            ("Email", email),
            ("Token", token),
            ("ACCESS_TOKEN", "1"),
            ("add_account", "1"),
            ("callerPkg", "com.google.android.gms"),
            ("callerSig", CLIENT_SIG),
            ("device_country", "us"),
            ("droidguard_results", "null"),
            ("get_accountid", "1"),
            ("google_play_services_version", "240913000"),
            ("lang", "en"),
            ("sdk_version", "28"),
            ("service", "ac2dm"),
        ]
    } else {
        encrypted = encrypt_password(email, token)?;
        vec![
            ("Email", email),
            ("EncryptedPasswd", encrypted.as_str()),
            ("add_account", "1"),
            ("accountType", "HOSTED_OR_GOOGLE"),
            ("google_play_services_version", "240913000"),
            ("has_permission", "1"),
            ("source", "android"),
            ("device_country", "us"),
            ("operatorCountry", "us"),
            ("lang", "en"),
            ("sdk_version", "17"),
            ("droidguard_results", "dummy123"),
            ("client_sig", CLIENT_SIG),
            ("callerSig", CLIENT_SIG),
            ("service", "ac2dm"),
            ("callerPkg", "com.google.android.gms"),
        ]
    };
    Ok(Req::new("POST", AUTH_URL)
        .header("Accept-Encoding", "identity")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", if oauth { "" } else { "GoogleAuth/1.4" })
        .header("app", "com.google.android.gms")
        .form(&data))
}

/// `aastoken.fetch_aas_token`. Errors: `AasToken` for `AASTokenError`,
/// `Other` for transport failures and `raise_for_status()`.
pub(crate) fn fetch_aas_token(
    http: &dyn Transport,
    email: &str,
    token: &str,
) -> Result<String, Fail> {
    let response = http.send(&aas_request(email, token)?)?;
    let text = response.text();
    let values = key_values(&text);
    if let Some(token) = values.get("Token").filter(|t| !t.is_empty()) {
        return Ok((*token).to_owned());
    }
    if values.get("Error").is_some_and(|e| !e.is_empty()) {
        return Err(Fail::AasToken);
    }
    if !(200..300).contains(&response.status) {
        return Err(Fail::Other);
    }
    Err(Fail::AasToken)
}

// ------------------------------------------------------------------ auth

/// The auth bundle `_direct_auth` returns. Account material: never printed,
/// never persisted, deliberately not `Debug`.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Auth {
    pub auth_token: String,
    pub gsf_id: String,
    pub checkin_token: String,
    pub config_token: String,
    pub dfe_cookie: String,
    pub user_agent: String,
    pub mcc_mnc: String,
}

/// `auth.build_headers(auth, country="DE")`, in dict order.
pub(crate) fn build_headers(auth: &Auth) -> Vec<(String, String)> {
    let mut headers: Vec<(&str, String)> = vec![
        ("Authorization", format!("Bearer {}", auth.auth_token)),
        ("User-Agent", auth.user_agent.clone()),
        ("X-DFE-Device-Id", auth.gsf_id.clone()),
        ("Accept-Language", LOCALE.replace('_', "-")),
        (
            "X-DFE-Encoded-Targets",
            "CAESN/qigQYC2AMBFfUbyA7SM5Ij/CvfBoIDgxXrBPsDlQUdMfOLAfoFrwEHgAcBrQYhoA0cGt4MKK0Y2gI"
                .into(),
        ),
        ("X-DFE-Client-Id", "am-android-google".into()),
        ("X-DFE-Network-Type", "4".into()),
        ("X-DFE-Content-Filters", String::new()),
        ("X-Limit-Ad-Tracking-Enabled", "false".into()),
        ("X-Ad-Id", String::new()),
        ("X-DFE-UserLanguages", LOCALE.into()),
        ("X-DFE-Request-Params", "timeoutMs=4000".into()),
        ("X-DFE-Cookie", auth.dfe_cookie.clone()),
        ("X-DFE-No-Prefetch", "true".into()),
    ];
    if !auth.checkin_token.is_empty() {
        headers.push((
            "X-DFE-Device-Checkin-Consistency-Token",
            auth.checkin_token.clone(),
        ));
    }
    if !auth.config_token.is_empty() {
        headers.push(("X-DFE-Device-Config-Token", auth.config_token.clone()));
    }
    if !auth.mcc_mnc.is_empty() {
        headers.push(("X-DFE-MCCMNC", auth.mcc_mnc.clone()));
    }
    headers
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn with_headers(mut req: Req, headers: Vec<(String, String)>) -> Req {
    req.headers.extend(headers);
    req
}

/// `auth._field`: first field with this number, any wire type.
fn field<'a>(data: &'a [u8], number: u128) -> Result<Field<'a>, Fail> {
    let fields = proto::decode(data).map_err(|_| Fail::DirectAuth)?;
    fields
        .into_iter()
        .find(|f| f.number == number)
        .ok_or(Fail::DirectAuth)
}

/// `auth._response_string`; every failure is a `DirectAuthError` at its call sites.
fn response_string(data: &[u8], path: &[u128]) -> Result<String, Fail> {
    let mut value = Value::Bytes(data);
    for &number in path {
        let Value::Bytes(bytes) = value else {
            return Err(Fail::DirectAuth);
        };
        value = field(bytes, number)?.value;
    }
    let Value::Bytes(bytes) = value else {
        return Err(Fail::DirectAuth);
    };
    String::from_utf8(bytes.to_vec()).map_err(|_| Fail::DirectAuth)
}

/// `auth._direct_auth(email, aas_token, arch="arm64", country="DE",
/// proxy=None, profile_name=None)` with `int(time.time())` passed as `now`.
/// Errors: `DirectAuth` for `DirectAuthError`, `Other` for anything else.
pub(crate) fn direct_auth(
    http: &dyn Transport,
    email: &str,
    aas_token: &str,
    now: u64,
) -> Result<Auth, Fail> {
    let profile = patched_profile().ok_or(Fail::Other)?;
    let auth_user_agent = google_auth_user_agent(&profile);
    let device_config = device_configuration(&profile)?;

    let mut checkin_req = Req::new("POST", "https://android.clients.google.com/checkin")
        .header("app", "com.google.android.gms")
        .header("Content-Type", "application/x-protobuffer")
        .header("Host", "android.clients.google.com")
        .header("User-Agent", auth_user_agent.clone());
    checkin_req.body = checkin_request(&profile, &device_config, LOCALE, now)?;
    let checkin = http.send(&checkin_req)?;
    if checkin.status != 200 {
        return Err(Fail::DirectAuth);
    }
    let android_id = field(&checkin.body, 7)?;
    let consistency_token = response_string(&checkin.body, &[12])?;
    let Value::Int(android_id) = android_id.value else {
        return Err(Fail::DirectAuth);
    };
    let gsf_id = format!("{android_id:x}");

    let mut bundle = Auth {
        gsf_id: gsf_id.clone(),
        checkin_token: consistency_token,
        user_agent: finsky_user_agent(&profile),
        mcc_mnc: get(&profile, "SimOperator").to_owned(),
        ..Auth::default()
    };
    let mut upload_headers = build_headers(&bundle);
    upload_headers.retain(|(k, _)| k != "Authorization");
    upload_headers.push(("Content-Type".into(), "application/x-protobuf".into()));
    let mut upload_req = with_headers(
        Req::new("POST", format!("{FDFE_URL}/uploadDeviceConfig")),
        upload_headers,
    );
    proto::put_bytes(&mut upload_req.body, 1, &device_config);
    let upload = http.send(&upload_req)?;
    if upload.status != 200 {
        return Err(Fail::DirectAuth);
    }
    let config_token = response_string(&upload.body, &[1, 28, 1])?;

    let gsf_version = get(&profile, "GSF.version");
    let sdk = get(&profile, "Build.VERSION.SDK_INT");
    let lang = LOCALE.split('_').next().unwrap_or_default().to_lowercase();
    let country = COUNTRY.to_lowercase();
    let auth_req = Req::new("POST", AUTH_URL)
        .header("app", "com.google.android.gms")
        .header("device", gsf_id.clone())
        .header("User-Agent", auth_user_agent)
        .form(&[
            ("Email", email),
            ("Token", aas_token),
            (
                "service",
                "oauth2:https://www.googleapis.com/auth/googleplay",
            ),
            ("app", "com.android.vending"),
            ("client_sig", CLIENT_SIG),
            ("callerPkg", "com.google.android.gms"),
            ("callerSig", CLIENT_SIG),
            ("androidId", &gsf_id),
            ("google_play_services_version", gsf_version),
            ("sdk_version", sdk),
            ("device_country", &country),
            ("lang", &lang),
            ("oauth2_foreground", "1"),
            ("token_request_options", "CAA4AVAB"),
            ("check_email", "1"),
            ("system_partition", "1"),
            ("droidguard_results", "null"),
        ]);
    let auth_response = http.send(&auth_req)?;
    if auth_response.status != 200 {
        return Err(Fail::DirectAuth);
    }
    let text = auth_response.text();
    let bearer = key_values(&text)
        .get("Auth")
        .copied()
        .unwrap_or_default()
        .to_owned();
    if bearer.is_empty() {
        return Err(Fail::DirectAuth);
    }

    bundle.auth_token = bearer;
    bundle.config_token = config_token;
    let toc = http.send(&with_headers(
        Req::new("GET", format!("{FDFE_URL}/toc")),
        build_headers(&bundle),
    ))?;
    if toc.status == 200
        && let Ok(cookie) = response_string(&toc.body, &[1, 6, 22])
    {
        bundle.dfe_cookie = cookie;
    }
    Ok(bundle)
}

// ------------------------------------------------------------------ api

fn proto_headers(auth: &Auth) -> Vec<(String, String)> {
    let mut headers = build_headers(auth);
    headers.push(("Content-Type".into(), "application/x-protobuf".into()));
    headers.push(("Accept".into(), "application/x-protobuf".into()));
    headers
}

fn decoded<T>(result: Result<T, proto::DecodeError>) -> Result<T, Fail> {
    result.map_err(|_| Fail::Other)
}

/// The two `AppDetails` fields `play_download` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Details {
    pub package: String,
    pub version_code: u128,
}

/// `api.get_details(package, auth, country="DE")`.
pub(crate) fn get_details(
    http: &dyn Transport,
    package: &str,
    auth: &Auth,
) -> Result<Details, Fail> {
    let url = format!("{FDFE_URL}/details?doc={package}&gl={COUNTRY}");
    let resp = http.send(&with_headers(Req::new("GET", url), proto_headers(auth)))?;
    match resp.status {
        404 => return Err(Fail::AppNotAvailable),
        401 => return Err(Fail::AuthExpired),
        200 => {}
        _ => return Err(Fail::Other),
    }
    // _parse_details_proto: also decodes the rating and AppDetails
    // sub-messages, whose decode errors propagate.
    let doc = decoded(proto::navigate(&resp.body, &[1, 2, 4]))?;
    let mut details = Details {
        package: proto::first_string(&doc, 1),
        version_code: 0,
    };
    if let Some(rating) = proto::first_bytes(&doc, 14).filter(|b| !b.is_empty()) {
        decoded(proto::decode(rating))?;
    }
    if let Some(doc_details) = proto::first_bytes(&doc, 13).filter(|b| !b.is_empty()) {
        let dd = decoded(proto::decode(doc_details))?;
        if let Some(app) = proto::first_bytes(&dd, 1).filter(|b| !b.is_empty()) {
            details.version_code = proto::first_int(&decoded(proto::decode(app))?, 3).unwrap_or(0);
        }
    }
    if details.package.is_empty() {
        return Err(Fail::AppNotAvailable);
    }
    Ok(details)
}

/// `api.purchase(package, version_code, auth, country="DE")`.
pub(crate) fn purchase(
    http: &dyn Transport,
    package: &str,
    version_code: u32,
    auth: &Auth,
) -> Result<String, Fail> {
    let mut headers = build_headers(auth);
    headers.push((
        "Content-Type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let mut req = with_headers(Req::new("POST", format!("{FDFE_URL}/purchase")), headers);
    req.body = format!("doc={package}&ot=1&vc={version_code}").into_bytes();
    let resp = http.send(&req)?;
    if resp.status == 401 {
        return Err(Fail::AuthExpired);
    }
    if resp.status != 200 && resp.status != 204 {
        return Ok(String::new());
    }
    Ok(proto::first_string(
        &decoded(proto::navigate(&resp.body, &[1, 4]))?,
        55,
    ))
}

/// The `DeliveryResult` fields `play_download` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub base: FileSpec,
    pub cookies: Vec<Cookie>,
    pub splits: Vec<(String, FileSpec)>,
}

/// `api._safe_cdn_url`.
/// `urlparse` raising `ValueError` propagates like in goopdl.
fn safe_cdn_url(url: String) -> Result<String, Fail> {
    if !url.starts_with("https://") {
        return Ok(String::new());
    }
    let host = crate::download::hostname(&url)?.unwrap_or_default();
    let ok = host == "android.clients.google.com"
        || [
            ".google.com",
            ".googleapis.com",
            ".ggpht.com",
            ".googleusercontent.com",
        ]
        .iter()
        .any(|s| host.ends_with(s));
    Ok(if ok { url } else { String::new() })
}

/// `api._first_ascii`.
fn first_ascii(fields: &[Field<'_>], num: u128) -> Result<String, Fail> {
    match proto::first_bytes(fields, num) {
        None => Ok(String::new()),
        Some(b) if b.is_ascii() => Ok(proto::decode_string(b)),
        Some(_) => Err(Fail::Other),
    }
}

fn size(value: Option<u128>) -> u64 {
    // Larger than any accepted size either way.
    u64::try_from(value.unwrap_or(0)).unwrap_or(u64::MAX)
}

/// `api._parse_delivery`.
pub(crate) fn parse_delivery(raw: &[u8]) -> Result<Delivery, Fail> {
    for payload in [21, 5, 4, 6] {
        let fields = decoded(proto::navigate(raw, &[1, payload, 2]))?;
        if !fields.is_empty() && !safe_cdn_url(proto::first_string(&fields, 3))?.is_empty() {
            return extract_delivery(&fields);
        }
    }
    let mut result = Delivery::default();
    for candidate in proto::extract_strings(raw) {
        if !safe_cdn_url(candidate.clone())?.is_empty() {
            result.base.url = candidate;
            break;
        }
    }
    Ok(result)
}

/// `api._extract_delivery_from_fields` (OBB/asset-pack and dex metadata are
/// parsed only for their error side effects; `play_download` ignores them).
fn extract_delivery(fields: &[Field<'_>]) -> Result<Delivery, Fail> {
    let mut result = Delivery {
        base: FileSpec {
            url: safe_cdn_url(proto::first_string(fields, 3))?,
            size: size(proto::first_int(fields, 1)),
            gzipped_url: safe_cdn_url(proto::first_string(fields, 13))?,
            sha1: first_ascii(fields, 2)?,
            sha256: first_ascii(fields, 19)?,
        },
        ..Delivery::default()
    };
    if result.base.gzipped_url.is_empty() {
        for compressed in proto::all_bytes(fields, 18) {
            let cf = decoded(proto::decode(compressed))?;
            let url = safe_cdn_url(proto::first_string(&cf, 3))?;
            if !url.is_empty() && proto::first_int(&cf, 1).unwrap_or(0) == 2 {
                result.base.gzipped_url = url;
                break;
            }
        }
    }
    for cookie in proto::all_bytes(fields, 5) {
        let cf = decoded(proto::decode(cookie))?;
        let name = proto::first_string(&cf, 1);
        if !name.is_empty() {
            result.cookies.push(Cookie {
                name,
                value: proto::first_string(&cf, 2),
            });
        }
    }
    for legacy in proto::all_bytes(fields, 4) {
        let cf = decoded(proto::decode(legacy))?;
        if cf.iter().find(|f| f.number == 1).map(|f| f.wire) == Some(2) {
            let name = proto::first_string(&cf, 1);
            if !name.is_empty() {
                result.cookies.push(Cookie {
                    name,
                    value: proto::first_string(&cf, 2),
                });
            }
        }
    }
    for split in proto::all_bytes(fields, 15) {
        let sf = decoded(proto::decode(split))?;
        let url = safe_cdn_url(proto::first_string(&sf, 5))?;
        if url.is_empty() {
            continue;
        }
        let mut gzipped_url = safe_cdn_url(proto::first_string(&sf, 6))?;
        if gzipped_url.is_empty()
            && let Some(compressed) = proto::first_bytes(&sf, 8).filter(|b| !b.is_empty())
        {
            let cf = decoded(proto::decode(compressed))?;
            if proto::first_int(&cf, 1).unwrap_or(0) == 2 {
                gzipped_url = safe_cdn_url(proto::first_string(&cf, 3))?;
            }
        }
        let mut name = proto::first_string(&sf, 1);
        if name.is_empty() {
            name = format!("split{}", result.splits.len());
        }
        let spec = FileSpec {
            url,
            size: size(proto::first_int(&sf, 2)),
            sha1: first_ascii(&sf, 4)?,
            sha256: first_ascii(&sf, 9)?,
            gzipped_url,
        };
        result.splits.push((name, spec));
    }
    for dex in proto::all_bytes(fields, 21) {
        let df = decoded(proto::decode(dex))?;
        if !safe_cdn_url(proto::first_string(&df, 3))?.is_empty() {
            first_ascii(&df, 2)?;
            break;
        }
    }
    Ok(result)
}

/// `api._parse_retry_after`.
fn retry_after(raw: Option<&str>) -> Option<f64> {
    // shortcut: Rust float syntax; Python's float() also accepts digit
    // underscores ("1_0"), which no real Retry-After uses.
    let value: f64 = raw.unwrap_or("").trim().parse().ok()?;
    (value.is_finite() && (0.0..=30.0).contains(&value)).then_some(value)
}

/// `api.get_delivery(package, version_code, auth, country="DE", delivery_token=...)`.
pub(crate) fn get_delivery(
    http: &dyn Transport,
    package: &str,
    version_code: u32,
    auth: &Auth,
    delivery_token: &str,
) -> Result<Delivery, Fail> {
    let mut url = format!("{FDFE_URL}/delivery?doc={package}&ot=1&vc={version_code}");
    if !delivery_token.is_empty() {
        url += &format!("&dtok={delivery_token}");
    }
    url += &format!("&gl={COUNTRY}");
    let req = with_headers(Req::new("GET", url), proto_headers(auth));
    const BACKOFF: [f64; 2] = [1.0, 3.0];
    let mut attempt = 0;
    let resp = loop {
        let resp = http.send(&req)?;
        match resp.status {
            401 => return Err(Fail::AuthExpired),
            404 => return Err(Fail::VersionUnavailable),
            429 if attempt == BACKOFF.len() => return Err(Fail::RateLimited),
            429 => {
                http.sleep(retry_after(resp.retry_after.as_deref()).unwrap_or(BACKOFF[attempt]));
                attempt += 1;
            }
            200 => break resp,
            _ => return Err(Fail::Other),
        }
    };
    let result = parse_delivery(&resp.body)?;
    if result.base.url.is_empty() {
        let status = proto::first_int(&decoded(proto::navigate(&resp.body, &[1, 21]))?, 1);
        // 2: AppNotSupportedError (a VersionUnavailableError); 3: AppNotPurchasedError.
        return Err(if status == Some(3) {
            Fail::Other
        } else {
            Fail::VersionUnavailable
        });
    }
    Ok(result)
}
