//! Port of pkg/tuya/mobile_api.go: the signed Tuya mobile SDK `api.json` client.
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde::Deserialize;
use sha2::Sha256;

use super::{UserInfoResult, WebRtcConfig, go_json};
use crate::error::{Error, Result};

/// DefaultAPIHost is the Central Europe data center, used when the integration
/// did not report a host (config files written before data-center routing).
pub const DEFAULT_API_HOST: &str = "a1.tuyaeu.com";

const SIGN_KEY_WHITELIST: [&str; 20] = [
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

#[derive(Debug, Clone)]
pub(crate) struct MobileSdkClient {
    pub(crate) signing_key: String,
    pub(crate) sid: String,
    pub(crate) app_key: String,
    /// phone device ID
    pub(crate) device_id: String,
    pub(crate) ch_key: String,
    pub(crate) ttid: String,
    pub(crate) base_url: String,
    pub(crate) app_version: String,
    pub(crate) sdk_version: String,
    pub(crate) ecode: String,
    pub(crate) partner_identity: String,
    pub(crate) uid: String,
    pub(crate) package_name: String,
}

/// NormalizeAPIHost reduces a configured value to a bare API host, accepting
/// both "a1.tuyaus.com" and "https://a1.tuyaus.com/api.json".
pub(crate) fn normalize_api_host(host: &str) -> String {
    let h = host.trim();
    let h = h.strip_prefix("https://").unwrap_or(h);
    let h = h.strip_prefix("http://").unwrap_or(h);
    let h = h.split('/').next().unwrap_or_default();
    if h.is_empty() {
        DEFAULT_API_HOST.to_string()
    } else {
        h.to_string()
    }
}

/// APIBaseURL builds the mobile SDK endpoint for a Tuya API host. A Tuya
/// session is only valid in the data center that issued it (issues #44, #58).
pub(crate) fn api_base_url(host: &str) -> String {
    format!("https://{}/api.json", normalize_api_host(host))
}

fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}

fn swap_sign_string(s: &str) -> String {
    if s.len() != 32 || !s.is_ascii() {
        return s.to_string();
    }
    format!("{}{}{}{}", &s[8..16], &s[0..8], &s[24..32], &s[16..24])
}

/// url.QueryEscape: everything but [A-Za-z0-9-_.~] is %XX, space is '+'.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// url.Values.Encode: keys sorted, `k=v` joined by '&'.
fn form_encode(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", query_escape(k), query_escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `{"devId":"..."}` exactly as Go marshals `map[string]string{"devId": id}`.
fn dev_id_payload(device_id: &str) -> Result<String> {
    Ok(go_json(&BTreeMap::from([("devId", device_id)]))?)
}

/// parseAPIResponse decodes a Tuya api.json response, surfacing the
/// machine-readable errorCode alongside errorMsg.
fn parse_api_response(body: &[u8]) -> Result<serde_json::Value> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default)]
        success: bool,
        #[serde(default, rename = "errorCode")]
        error_code: String,
        #[serde(default, rename = "errorMsg")]
        error_msg: String,
    }
    let result: Response = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            let snippet = &body[..body.len().min(200)];
            return Err(errorf!(
                "JSON decode error: {}, body: {}",
                e,
                String::from_utf8_lossy(snippet)
            ));
        }
    };
    if !result.success {
        if !result.error_code.is_empty() {
            return Err(errorf!(
                "API error: {} (code: {})",
                result.error_msg,
                result.error_code
            ));
        }
        return Err(errorf!("API error: {}", result.error_msg));
    }
    Ok(result.result)
}

fn http_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let c = reqwest::Client::builder().build()?;
    Ok(CLIENT.get_or_init(|| c))
}

impl MobileSdkClient {
    pub(crate) fn new(
        signing_key: &str,
        sid: &str,
        app_key: &str,
        device_id: &str,
        ch_key: &str,
    ) -> Self {
        MobileSdkClient {
            signing_key: signing_key.to_string(),
            sid: sid.to_string(),
            app_key: app_key.to_string(),
            device_id: device_id.to_string(),
            ch_key: ch_key.to_string(),
            ttid: format!("sdk_international@{app_key}"),
            base_url: api_base_url(""),
            app_version: "1.8.0".to_string(),
            sdk_version: "6.7.0".to_string(),
            ecode: String::new(),
            partner_identity: String::new(),
            uid: String::new(),
            package_name: String::new(),
        }
    }

    fn sign(&self, params: &BTreeMap<String, String>) -> String {
        let mut filtered: BTreeMap<&str, String> = params
            .iter()
            .filter(|(k, v)| SIGN_KEY_WHITELIST.contains(&k.as_str()) && !v.is_empty())
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        if let Some(pd) = filtered.get_mut("postData") {
            *pd = swap_sign_string(&md5_hex(pd));
        }
        let sign_str = filtered
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("||");
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(self.signing_key.as_bytes()) else {
            return String::new(); // unreachable: HMAC accepts any key length
        };
        mac.update(sign_str.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    fn build_params_at(
        &self,
        action: &str,
        version: &str,
        post_data: Option<&str>,
        time: &str,
        request_id: &str,
    ) -> BTreeMap<String, String> {
        let mut params: BTreeMap<String, String> = [
            ("a", action),
            ("v", version),
            ("time", time),
            ("appVersion", &self.app_version),
            ("appRnVersion", "5.92"),
            ("channel", "oem"),
            ("chKey", &self.ch_key),
            ("clientId", &self.app_key),
            ("cp", "gzip"),
            ("deviceCoreVersion", &self.sdk_version),
            ("deviceId", &self.device_id),
            ("et", "0.0.1"),
            ("nd", "1"),
            ("lang", "en_US"),
            ("os", "Android"),
            ("osSystem", "14"),
            ("platform", "tuya_bridge"),
            ("requestId", request_id),
            ("sdkVersion", &self.sdk_version),
            ("sid", &self.sid),
            ("timeZoneId", "Europe/Rome"),
            ("ttid", &self.ttid),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        if let Some(pd) = post_data {
            params.insert("postData".to_string(), pd.to_string());
        }
        let sign = self.sign(&params);
        params.insert("sign".to_string(), sign);
        params
    }

    fn build_params(
        &self,
        action: &str,
        version: &str,
        post_data: Option<&str>,
    ) -> BTreeMap<String, String> {
        let time = chrono::Utc::now().timestamp().to_string();
        let request_id = uuid::Uuid::new_v4().to_string();
        self.build_params_at(action, version, post_data, &time, &request_id)
    }

    /// Call posts a signed request; `post_data` is the JSON payload, if any.
    pub(crate) fn call(
        &self,
        action: &str,
        version: &str,
        post_data: Option<&str>,
    ) -> Result<serde_json::Value> {
        let params = self.build_params(action, version, post_data);
        let body = form_encode(&params);
        let request = http_client()?
            .post(&self.base_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header(
                "User-Agent",
                format!(
                    "Thing-UA=APP/Android/{}/SDK/{}",
                    self.app_version, self.sdk_version
                ),
            )
            .timeout(Duration::from_secs(15))
            .body(body);
        let body = crate::block_on(async move {
            let resp = request.send().await?;
            resp.bytes().await
        })??;
        parse_api_response(&body)
    }

    /// P2PPreLink signals the intent to stream from a device before asking
    /// for its WebRTC config, the way the vendor app does (issue #48).
    pub(crate) fn p2p_pre_link(&self, device_id: &str) -> Result<()> {
        self.call(
            "smartlife.m.p2p.main.pre.link.get",
            "1.0",
            Some(&dev_id_payload(device_id)?),
        )
        .map(drop)
    }

    pub(crate) fn rtc_session_init(&self, device_id: &str) -> Result<()> {
        self.call(
            "smartlife.m.rtc.session.init",
            "1.0",
            Some(&dev_id_payload(device_id)?),
        )
        .map(drop)
    }

    pub(crate) fn get_webrtc_config(&self, device_id: &str) -> Result<WebRtcConfig> {
        let raw = self.call(
            "smartlife.m.rtc.config.get",
            "1.0",
            Some(&dev_id_payload(device_id)?),
        )?;
        Ok(serde_json::from_value(raw)?)
    }

    /// Set data points through the cloud, like the SDK's
    /// `thing.m.device.dp.publish` (renamed to `smartlife.` on the wire).
    /// `dps` is a JSON object keyed by DP id, sent as a string.
    pub(crate) fn publish_dps(&self, device_id: &str, dps: &str) -> Result<()> {
        let payload = go_json(&BTreeMap::from([
            ("devId", device_id),
            ("dps", dps),
            ("gwId", device_id),
        ]))?;
        self.call("smartlife.m.device.dp.publish", "1.0", Some(&payload))
            .map(drop)
    }

    /// The MQTT password derived from the signing key and ecode (`MQTConfig`).
    pub(crate) fn derive_mqtt_password(&self, ecode: &str) -> String {
        let md5_sign_key = md5_hex(&self.signing_key);
        let pw_full = md5_hex(&format!("{md5_sign_key}{ecode}"));
        pw_full[8..24].to_string()
    }

    fn user_tail(&self, ecode: &str) -> String {
        let md5_app_key = md5_hex(&self.app_key);
        let tail = md5_hex(&format!("{md5_app_key}{ecode}"));
        tail[tail.len() - 16..].to_string()
    }

    pub(crate) fn derive_mqtt_username(
        &self,
        sid: &str,
        ecode: &str,
        partner_identity: &str,
    ) -> String {
        format!(
            "{}_v1_{}_{}_mb_{}{}",
            partner_identity,
            self.app_key,
            self.ch_key,
            sid,
            self.user_tail(ecode)
        )
    }

    pub(crate) fn derive_mqtt_client_id(&self, uid: &str) -> String {
        let uid_hash = md5_hex(&format!("{uid}sdkfasodifca"));
        let pkg = if self.package_name.is_empty() {
            "tuya_bridge"
        } else {
            &self.package_name
        };
        format!("{}_mb_{}_{}_DEFAULT", pkg, self.device_id, uid_hash)
    }

    pub(crate) fn get_user_info(&self) -> Result<UserInfoResult> {
        let raw = self.call("smartlife.m.user.info.get", "1.0", None)?;
        serde_json::from_value(raw).map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn parse_api_response_surfaces_error_code() {
        let err = parse_api_response(
            br#"{"success":false,"errorMsg":"No access","errorCode":"NO_AUTH"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("No access") && err.contains("NO_AUTH"),
            "{err}"
        );
    }

    #[test]
    fn parse_api_response_without_error_code() {
        let err = parse_api_response(br#"{"success":false,"errorMsg":"No access"}"#).unwrap_err();
        assert_eq!(err.to_string(), "API error: No access");
    }

    #[test]
    fn parse_api_response_success() {
        let raw = parse_api_response(br#"{"success":true,"result":{"motoId":"abc"}}"#).unwrap();
        assert!(raw.to_string().contains("motoId"));
    }

    #[test]
    fn parse_api_response_short_invalid_body() {
        assert!(parse_api_response(b"not json").is_err());
    }

    #[test]
    fn normalize_api_host_cases() {
        for (input, want) in [
            ("a1.tuyaus.com", "a1.tuyaus.com"),
            ("https://a1.tuyain.com/api.json", "a1.tuyain.com"),
            ("http://a1.tuyacn.com/", "a1.tuyacn.com"),
            ("  a1.tuyaeu.com  ", "a1.tuyaeu.com"),
            ("", DEFAULT_API_HOST),
            ("   ", DEFAULT_API_HOST),
        ] {
            assert_eq!(
                normalize_api_host(input),
                want,
                "NormalizeAPIHost({input:?})"
            );
        }
    }

    #[test]
    fn api_base_url_cases() {
        assert_eq!(
            api_base_url("a1.tuyaus.com"),
            "https://a1.tuyaus.com/api.json"
        );
        assert_eq!(api_base_url(""), "https://a1.tuyaeu.com/api.json");
        assert_eq!(
            api_base_url("https://a1.tuyain.com/api.json"),
            "https://a1.tuyain.com/api.json"
        );
    }

    #[test]
    fn new_client_defaults_to_eu() {
        let c = MobileSdkClient::new("sk", "sid", "ak", "dev", "ch");
        assert_eq!(c.base_url, "https://a1.tuyaeu.com/api.json");
    }

    fn golden_client() -> MobileSdkClient {
        let mut c = MobileSdkClient::new(
            "sk-test-signing-key",
            "eu123456sid",
            "appkey123",
            "phone-dev-1",
            "071d81fa",
        );
        c.app_version = "3.3.0".to_string();
        c.package_name = "com.momcozy.app".to_string();
        c
    }

    // Expected values recorded by running the Go code (scratch golden_test.go).
    #[test]
    fn golden_signing_and_form() {
        assert_eq!(
            swap_sign_string("0123456789abcdef0123456789ABCDEF"),
            "89abcdef0123456789ABCDEF01234567"
        );
        assert_eq!(swap_sign_string("abc"), "abc");
        let c = golden_client();
        let pd = dev_id_payload("bfd7058236384~58c46*rqoi").unwrap();
        let params = c.build_params_at(
            "smartlife.m.rtc.config.get",
            "1.0",
            Some(&pd),
            "1765708490",
            "123e4567-e89b-12d3-a456-426614174000",
        );
        assert_eq!(
            params["sign"],
            "d4a79c4a96504d266ddcc4a9b77dd044ac3158dc851a0a363542addab2e767d8"
        );
        assert_eq!(
            form_encode(&params),
            "a=smartlife.m.rtc.config.get&appRnVersion=5.92&appVersion=3.3.0&chKey=071d81fa&channel=oem&clientId=appkey123&cp=gzip&deviceCoreVersion=6.7.0&deviceId=phone-dev-1&et=0.0.1&lang=en_US&nd=1&os=Android&osSystem=14&platform=tuya_bridge&postData=%7B%22devId%22%3A%22bfd7058236384~58c46%2Arqoi%22%7D&requestId=123e4567-e89b-12d3-a456-426614174000&sdkVersion=6.7.0&sid=eu123456sid&sign=d4a79c4a96504d266ddcc4a9b77dd044ac3158dc851a0a363542addab2e767d8&time=1765708490&timeZoneId=Europe%2FRome&ttid=sdk_international%40appkey123&v=1.0"
        );
        let mut no_pd = params.clone();
        no_pd.remove("postData");
        no_pd.remove("sign");
        assert_eq!(
            c.sign(&no_pd),
            "eadee9df37eacf2ac2b4b62171f0b74cd9750639da8677b37d04d208d5b4cf19"
        );
    }

    #[test]
    fn golden_mqtt_derivation() {
        let mut c = golden_client();
        assert_eq!(c.derive_mqtt_password("ecode-xyz"), "43827c51c15f4a26");
        assert_eq!(c.user_tail("ecode-xyz"), "5354ab8ad3eff87a");
        assert_eq!(
            c.derive_mqtt_username(&c.sid, "ecode-xyz", "partner-p"),
            "partner-p_v1_appkey123_071d81fa_mb_eu123456sid5354ab8ad3eff87a"
        );
        assert_eq!(
            c.derive_mqtt_client_id("uid-42"),
            "com.momcozy.app_mb_phone-dev-1_f4d5463fef9840905d82ad34865f1982_DEFAULT"
        );
        c.package_name.clear();
        assert_eq!(
            c.derive_mqtt_client_id("uid-42"),
            "tuya_bridge_mb_phone-dev-1_f4d5463fef9840905d82ad34865f1982_DEFAULT"
        );
    }

    /// captureRequest: one HTTP exchange against a local server; returns the
    /// request head and the decoded form.
    fn capture_request(
        call: impl FnOnce(&MobileSdkClient) -> Result<()> + Send,
    ) -> (String, BTreeMap<String, String>) {
        crate::install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = MobileSdkClient::new("sk", "sid", "ak", "dev", "ch");
        c.base_url = format!("http://{}/api.json", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let resp = r#"{"success":true,"result":{}}"#;
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                resp.len(),
                resp
            )
            .unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        call(&c).unwrap();
        let (head, body) = server.join().unwrap();
        let form = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        (head, form)
    }

    #[test]
    fn p2p_pre_link_matches_the_app_capture() {
        let (head, form) = capture_request(|c| c.p2p_pre_link("bfd705823638458c46rqoi"));
        assert_eq!(form["a"], "smartlife.m.p2p.main.pre.link.get");
        assert_eq!(form["postData"], r#"{"devId":"bfd705823638458c46rqoi"}"#);
        assert!(!form["sign"].is_empty(), "request must be signed");
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /api.json http/1.1\r\n"));
        assert!(head.contains("user-agent: thing-ua=app/android/1.8.0/sdk/6.7.0\r\n"));
        assert!(head.contains("content-type: application/x-www-form-urlencoded\r\n"));
    }

    #[test]
    fn publish_dps_matches_the_sdk_request() {
        let (_, form) = capture_request(|c| c.publish_dps("cam1", r#"{"119":"0"}"#));
        assert_eq!(form["a"], "smartlife.m.device.dp.publish");
        assert_eq!(form["v"], "1.0");
        assert_eq!(
            form["postData"],
            r#"{"devId":"cam1","dps":"{\"119\":\"0\"}","gwId":"cam1"}"#
        );
    }

    #[test]
    fn webrtc_config_request_shape() {
        let (_, form) =
            capture_request(|c| c.get_webrtc_config("bfd705823638458c46rqoi").map(drop));
        assert_eq!(form["a"], "smartlife.m.rtc.config.get");
        assert_eq!(form["postData"], r#"{"devId":"bfd705823638458c46rqoi"}"#);
    }
}
