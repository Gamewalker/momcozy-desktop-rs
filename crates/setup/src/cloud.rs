//! Momcozy and Tuya mobile cloud steps. Ports of `state.app_version`,
//! `momcozy_login.py`, `list_momcozy_devices.py`, `tuya_mobile.call`,
//! `tuya_login.py`, `tuya_camera_info.py` and `make_bridge_config.py`.
//! Each step reads and writes the same files in the stage directory.
use crate::util::{dumps, item, read_json, string, truthy, uuid4, write_json};
use crate::{Error, Hooks};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use sha2::Sha256;
use std::path::Path;
use std::time::Duration;

const BASE: &str = "https://app-api.mcozycloud.com";
const TUYA: &str = "https://a1.tuyaeu.com/api.json";
/// urllib's default User-Agent of the shipped (Python 3.12) helper.
const USER_AGENT: &str = "Python-urllib/3.12";
const WHITELIST: [&str; 20] = [
    "a",
    "v",
    "lat",
    "lon",
    "lang",
    "deviceId",
    "appVersion",
    "ttid",
    "isH5",
    "h5Token",
    "os",
    "clientId",
    "postData",
    "time",
    "requestId",
    "et",
    "n4h5",
    "sid",
    "chKey",
    "sp",
];

/// One HTTPS request exactly as urllib would build it (headers in order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
}

/// No proxies, no redirects, any non-2xx status fails (urllib + NoRedirect).
pub fn http(request: &HttpRequest) -> Result<Vec<u8>, Error> {
    // Same process-wide provider as the bridge; a provider installed first wins.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(request.timeout)
        .build()
        .map_err(|_| Error::Internal)?;
    let method =
        reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| Error::Internal)?;
    let mut builder = client
        .request(method, &request.url)
        .header("Accept-Encoding", "identity");
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    let response = builder.send().map_err(|_| Error::Internal)?;
    if !response.status().is_success() {
        return Err(Error::Internal);
    }
    Ok(response.bytes().map_err(|_| Error::Internal)?.to_vec())
}

fn fetch(hooks: &Hooks, request: HttpRequest) -> Result<Value, Error> {
    let body = (hooks.http)(&request)?;
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&body);
    Ok(serde_json::from_slice(body)?)
}

fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `state.app_version()` for the stage directory.
pub fn app_version(stage: &Path) -> Result<String, Error> {
    let file = stage.join("signing.private.json");
    if file.exists() {
        let config = read_json(&file, false)?;
        match config.as_object().ok_or(Error::Internal)?.get("appVersion") {
            None => return Ok("3.3.0".into()),
            Some(Value::String(v))
                if (1..=40).contains(&v.len())
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".+_-".contains(&b)) =>
            {
                return Ok(v.clone());
            }
            _ => {}
        }
    }
    Ok("3.3.0".into())
}

/// `momcozy_login.password_hash`: argon2id v19, t=2, m=4096, p=1, 32 bytes.
pub fn password_hash(password: &str) -> Result<String, Error> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let salt = STANDARD
        .decode("5waV6ARzSxRgap4h")
        .map_err(|_| Error::Internal)?;
    let params = Params::new(4096, 2, 1, Some(32)).map_err(|_| Error::Internal)?;
    let mut raw = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), &salt, &mut raw)
        .map_err(|_| Error::Internal)?;
    Ok(STANDARD.encode(raw))
}

/// `momcozy_login.py <credentials>` (JSON credentials only; the wizard never
/// wrote the INI form).
pub fn momcozy_login(hooks: &Hooks, stage: &Path, credentials: &Path) -> Result<(), Error> {
    let credentials = read_json(credentials, true)?;
    let country = string(item(&credentials, "countryCode")?)?;
    if country.is_empty() {
        return Err(Error::Internal);
    }
    let version = app_version(stage)?;
    let mut headers = headers(&[
        ("Content-Type", "application/json"),
        ("Client", "Android"),
        ("Version", &version),
        ("X-COZY-APPID", "momcozy-0719"),
        ("CountryCode", country),
        ("Language", "de"),
        ("ZoneId", "Europe/Berlin"),
        ("User-Agent", USER_AGENT),
    ]);
    let call = |headers: &Vec<(String, String)>, path: &str, body: Option<&Value>| {
        let request = HttpRequest {
            method: if body.is_some() { "POST" } else { "GET" },
            url: format!("{BASE}{path}"),
            headers: headers.clone(),
            body: body.map(|b| dumps(b, false).into_bytes()),
            timeout: Duration::from_secs(25),
        };
        fetch(hooks, request)
    };
    let body = json!({"type": 1, "email": item(&credentials, "email")?, "phone": "",
                      "password": password_hash(string(item(&credentials, "password")?)?)?,
                      "platForm": "BREAST_PUMP", "remember": 0});
    let result = call(&headers, "/api/app/user/login/v3", Some(&body))?;
    write_json(&stage.join("login-response.private.json"), &result)?;
    let object = result.as_object().ok_or(Error::Internal)?;
    let data = object
        .get("result")
        .or_else(|| object.get("data"))
        .unwrap_or(&result);
    if !data.is_object() || !truthy(data.get("token")) {
        return Err(Error::Internal);
    }
    headers.push((
        "authorization".into(),
        format!("Bearer {}", string(item(data, "token")?)?),
    ));
    let tuya = call(&headers, "/api/app/third/tuya/user", None)?;
    write_json(
        &stage.join("direct-session.private.json"),
        &json!({"base": BASE, "login": data, "tuya": tuya}),
    )?;
    Ok(())
}

/// `list_momcozy_devices.py`.
pub fn list_devices(hooks: &Hooks, stage: &Path) -> Result<(), Error> {
    let session = read_json(&stage.join("direct-session.private.json"), false)?;
    let token = string(item(item(&session, "login")?, "token")?)?;
    let request = HttpRequest {
        method: "GET",
        url: format!(
            "{}/api/app/device/queryDevices?pageNum=1&pageSize=50",
            string(item(&session, "base")?)?
        ),
        headers: headers(&[
            ("authorization", &format!("Bearer {token}")),
            ("Client", "Android"),
            ("Version", &app_version(stage)?),
            ("X-COZY-APPID", "momcozy-0719"),
            ("CountryCode", "DE"),
            ("User-Agent", USER_AGENT),
        ]),
        body: None,
        timeout: Duration::from_secs(20),
    };
    let result = fetch(hooks, request)?;
    write_json(&stage.join("devices.private.json"), &result)?;
    // str(result.get('code')) != '200'
    let ok = match result.as_object().ok_or(Error::Internal)?.get("code") {
        Some(Value::String(code)) => code == "200",
        Some(Value::Number(code)) => (code.is_i64() || code.is_u64()) && code.to_string() == "200",
        _ => false,
    };
    // The original printed len(result['result']['deviceList']), which must succeed.
    if !ok
        || !matches!(
            item(item(&result, "result")?, "deviceList")?,
            Value::Array(_) | Value::Object(_) | Value::String(_)
        )
    {
        return Err(Error::Internal);
    }
    Ok(())
}

fn hmac_hex(key: &str, message: &str) -> Result<String, Error> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).map_err(|_| Error::Internal)?;
    mac.update(message.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// `chKey`: HMAC-SHA256(appKey, "<package>_<certificateHash>")[8:16].
pub fn ch_key(app_key: &str, signing_key: &str) -> Result<String, Error> {
    let package_cert = signing_key.split('_').take(2).collect::<Vec<_>>().join("_");
    Ok(hmac_hex(app_key, &package_cert)?[8..16].to_string())
}

/// `urllib.parse.quote_plus`.
fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `tuya_mobile.call` with the signing configuration cached in the stage.
pub fn tuya_call(
    hooks: &Hooks,
    stage: &Path,
    action: &str,
    body: Option<&Value>,
    sid: Option<&str>,
    version: &str,
) -> Result<Value, Error> {
    // parameters(): the stage always holds signing.private.json here; deriving
    // it from APK data is momcozy_apk's job.
    let config = read_json(&stage.join("signing.private.json"), false)?;
    let app_key = string(item(&config, "appKey")?)?;
    let signing_key = string(item(&config, "signingKey")?)?;
    let app_version = match config.get("appVersion") {
        None => "3.3.0",
        Some(v) => string(v)?,
    };
    let uuid = hex::encode(uuid4(hooks.random)?);
    let request_id = format!(
        "{}-{}-{}-{}-{}",
        &uuid[..8],
        &uuid[8..12],
        &uuid[12..16],
        &uuid[16..20],
        &uuid[20..]
    );
    let mut params: Vec<(&str, String)> = vec![
        ("a", action.into()),
        ("v", version.into()),
        ("clientId", app_key.into()),
        ("os", "Android".into()),
        ("appVersion", app_version.into()),
        ("deviceId", string(item(&config, "deviceId")?)?.into()),
        ("lang", "en".into()),
        ("time", (hooks.now)().to_string()),
        ("requestId", request_id),
        ("et", "0.0.1".into()),
        ("chKey", ch_key(app_key, signing_key)?),
    ];
    if let Some(body) = body {
        params.push(("postData", dumps(body, true)));
    }
    if let Some(sid) = sid.filter(|s| !s.is_empty()) {
        params.push(("sid", sid.into()));
    }
    let mut sorted: Vec<&(&str, String)> = params
        .iter()
        .filter(|(k, _)| WHITELIST.contains(k))
        .collect();
    sorted.sort_by_key(|(k, _)| *k);
    let signed: Vec<String> = sorted
        .iter()
        .map(|(key, value)| {
            if *key == "postData" {
                let d = hex::encode(Md5::digest(value.as_bytes()));
                format!("{key}={}{}{}{}", &d[8..16], &d[..8], &d[24..32], &d[16..24])
            } else {
                format!("{key}={value}")
            }
        })
        .collect();
    params.push(("sign", hmac_hex(signing_key, &signed.join("||"))?));
    let form: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect();
    fetch(
        hooks,
        HttpRequest {
            method: "POST",
            url: TUYA.into(),
            headers: headers(&[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("User-Agent", USER_AGENT),
            ]),
            body: Some(form.join("&").into_bytes()),
            timeout: Duration::from_secs(25),
        },
    )
}

/// `int(x)` for an RSA number given as a decimal string or JSON integer.
fn big_int(value: &Value) -> Result<rsa::BoxedUint, Error> {
    let text = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) if n.is_u64() => n.to_string(),
        _ => return Err(Error::Internal),
    };
    rsa::BoxedUint::from_str_radix_vartime(text.trim_start_matches('+'), 10)
        .map_err(|_| Error::Internal)
}

/// `RSAPublicNumbers(e, n).public_key()`. rsa 0.10 defaults to a 1024-bit
/// minimum; the original accepts smaller keys.
fn tuya_public_key(n: &Value, e: &Value) -> Result<rsa::PublicKey, Error> {
    rsa::PublicKey::new_with_size_limits(big_int(n)?, big_int(e)?, 1..=rsa::PublicKey::MAX_SIZE)
        .map_err(|_| Error::Internal)
}

/// `tuya_login.py`.
pub fn tuya_login(hooks: &Hooks, stage: &Path) -> Result<(), Error> {
    let session = read_json(&stage.join("direct-session.private.json"), false)?;
    let credentials = item(item(&session, "tuya")?, "result")?;
    let region = item(credentials, "region")?;
    let uid = item(credentials, "uid")?;
    let body = json!({"countryCode": region, "username": uid, "isUid": true});
    let result = tuya_call(
        hooks,
        stage,
        "thing.m.user.username.token.get",
        Some(&body),
        None,
        "2.0",
    )?;
    write_json(&stage.join("tuya-login-token.private.json"), &result)?;
    if !truthy(result.as_object().ok_or(Error::Internal)?.get("success")) {
        return Err(Error::Internal);
    }
    let token = item(&result, "result")?;
    let public = tuya_public_key(item(token, "publicKey")?, item(token, "exponent")?)?;
    let digest = hex::encode(Md5::digest(string(item(credentials, "token")?)?.as_bytes()));
    let encrypted = public
        .pkcs1v15_encrypt(digest.as_bytes())
        .map_err(|_| Error::Internal)?;
    let body = json!({"countryCode": region, "uid": uid, "passwd": hex::encode(encrypted),
                      "token": item(token, "token")?, "ifencrypt": 1, "createGroup": false,
                      "options": "{\"group\": 1}"});
    let login = tuya_call(
        hooks,
        stage,
        "thing.m.user.uid.password.login.reg",
        Some(&body),
        None,
        "1.0",
    )?;
    write_json(&stage.join("tuya-session.private.json"), &login)?;
    if !truthy(login.as_object().ok_or(Error::Internal)?.get("success")) {
        return Err(Error::Internal);
    }
    Ok(())
}

/// `tuya_camera_info.py`.
pub fn camera_info(hooks: &Hooks, stage: &Path) -> Result<(), Error> {
    let session = read_json(&stage.join("tuya-session.private.json"), false)?;
    let sid = item(item(&session, "result")?, "sid")?;
    let sid = if truthy(Some(sid)) {
        Some(string(sid)?)
    } else {
        None
    };
    let devices = read_json(&stage.join("devices.private.json"), false)?;
    let devices = item(item(&devices, "result")?, "deviceList")?
        .as_array()
        .ok_or(Error::Internal)?;
    let mut results = Vec::new();
    for device in devices {
        let dev_id = item(item(device, "metadata")?, "extDeviceId")?;
        let body = json!({"devId": dev_id});
        let info = tuya_call(hooks, stage, "tuya.m.device.get", Some(&body), sid, "1.0")?;
        let rtc = tuya_call(
            hooks,
            stage,
            "smartlife.m.rtc.config.get",
            Some(&body),
            sid,
            "1.0",
        )?;
        if !truthy(info.get("success")) || !truthy(rtc.get("success")) {
            return Err(Error::Internal);
        }
        results.push(json!({"deviceId": dev_id, "info": info, "rtc": rtc}));
    }
    write_json(
        &stage.join("camera-config.private.json"),
        &Value::Array(results),
    )?;
    Ok(())
}

/// `make_bridge_config.py`.
pub fn make_bridge_config(stage: &Path) -> Result<(), Error> {
    let sign = read_json(&stage.join("signing.private.json"), false)?;
    let session = read_json(&stage.join("tuya-session.private.json"), false)?;
    let login = item(&session, "result")?;
    let devices = read_json(&stage.join("camera-config.private.json"), false)?;
    let app_key = item(&sign, "appKey")?;
    let signing_key = item(&sign, "signingKey")?;
    let ch = ch_key(string(app_key)?, string(signing_key)?)?;
    let device_id = string(item(&sign, "deviceId")?)?;
    let app_version = sign
        .get("appVersion")
        .cloned()
        .unwrap_or_else(|| json!("3.3.0"));
    let mut manifest = Vec::new();
    for (i, device) in devices
        .as_array()
        .ok_or(Error::Internal)?
        .iter()
        .enumerate()
    {
        let i = i + 1;
        let config = json!({
            "signing-key": signing_key, "sid": item(login, "sid")?, "ecode": item(login, "ecode")?,
            "partner": item(login, "partnerIdentity")?, "app-key": app_key,
            "device-id": format!("{device_id}{i}"), "ch-key": ch, "package": "com.lute.momcozy",
            "app-version": app_version, "camera-id": item(device, "deviceId")?,
            "camera-name": format!("bm04_{i}"), "port": (18553 + i).to_string()});
        let filename = format!("bridge-{i}.private.json");
        write_json(&stage.join(&filename), &config)?;
        manifest.push(Value::String(filename));
    }
    write_json(&stage.join("cameras.private.json"), &Value::Array(manifest))?;
    Ok(())
}

#[cfg(test)]
mod rsa_tests {
    use super::*;

    #[test]
    fn tuya_public_key_accepts_legacy_512_bit_keys() {
        // 512-bit modulus from `openssl genrsa 512`; Python's cryptography encrypts with it.
        let n = json!(
            "8291478679700339082259953714516418794487636919855654716616072363042541594527422693683214000971535515356560227477486543625772763227416505776124472678170233"
        );
        let key = tuya_public_key(&n, &json!(65537)).expect("512-bit key");
        let cipher = key.pkcs1v15_encrypt(&[b'0'; 32]).expect("encrypt");
        assert_eq!(cipher.len(), 64);
    }
}
