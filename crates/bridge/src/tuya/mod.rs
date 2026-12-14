//! Port of pkg/tuya: mobile SDK API, MQTT signalling and the shared types.
mod mobile_api;
mod mqtt;
mod mqtt_camera;

pub(crate) use mobile_api::{MobileSdkClient, api_base_url, normalize_api_host};
pub(crate) use mqtt::{MobileMqttConfig, MqttClient};
pub(crate) use mqtt_camera::{AnswerFrame, CandidateFrame, MqttCameraClient};

pub use mobile_api::DEFAULT_API_HOST;

use serde::{Deserialize, Serialize};

use crate::storage::GoTime;

/// Go's encoding/json escapes <, > and & (and U+2028/9) inside strings; these
/// characters only ever occur inside strings in serde_json output.
pub(crate) fn go_json<T: Serialize + ?Sized>(v: &T) -> serde_json::Result<String> {
    Ok(go_escape(&serde_json::to_string(v)?))
}

pub(crate) fn go_escape(s: &str) -> String {
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct SessionData {
    #[serde(rename = "loginResult")]
    pub(crate) login_result: Option<LoginResult>,
    pub(crate) cookies: Option<Vec<Cookie>>,
    #[serde(rename = "lastValidated")]
    pub(crate) last_validated: GoTime,
    #[serde(rename = "serverHost")]
    pub(crate) server_host: String,
    pub(crate) region: String,
    #[serde(rename = "userEmail")]
    pub(crate) user_email: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct Cookie {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) domain: String,
    pub(crate) path: String,
    pub(crate) expires: GoTime,
    pub(crate) secure: bool,
    #[serde(rename = "httpOnly")]
    pub(crate) http_only: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LoginResult {
    pub(crate) attribute: i64,
    pub(crate) client_id: String,
    pub(crate) data_version: i64,
    pub(crate) domain: Domain,
    pub(crate) ecode: String,
    pub(crate) email: String,
    pub(crate) extras: Extras,
    pub(crate) head_pic: String,
    pub(crate) improve_company_info: bool,
    pub(crate) nickname: String,
    pub(crate) partner_identity: String,
    pub(crate) phone_code: String,
    pub(crate) receiver: String,
    pub(crate) reg_from: i64,
    pub(crate) sid: String,
    pub(crate) sns_nickname: String,
    pub(crate) temp_unit: i64,
    pub(crate) timezone: String,
    pub(crate) timezone_id: String,
    pub(crate) uid: String,
    pub(crate) user_type: i64,
    pub(crate) username: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Domain {
    pub(crate) aispeech_https_url: String,
    pub(crate) aispeech_quic_url: String,
    pub(crate) device_http_url: String,
    pub(crate) device_https_psk_url: String,
    pub(crate) device_https_url: String,
    pub(crate) device_media_mqtt_url: String,
    pub(crate) device_media_mqtts_url: String,
    pub(crate) device_mqtts_psk_url: String,
    pub(crate) device_mqtts_url: String,
    pub(crate) gw_api_url: String,
    pub(crate) gw_mqtt_url: String,
    pub(crate) http_port: i64,
    pub(crate) https_port: i64,
    pub(crate) https_psk_port: i64,
    pub(crate) mobile_api_url: String,
    pub(crate) mobile_media_mqtt_url: String,
    pub(crate) mobile_mqtt_url: String,
    pub(crate) mobile_mqtts_url: String,
    pub(crate) mobile_quic_url: String,
    pub(crate) mqtt_port: i64,
    pub(crate) mqtt_quic_url: String,
    pub(crate) mqtts_port: i64,
    pub(crate) mqtts_psk_port: i64,
    pub(crate) region_code: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Extras {
    pub(crate) home_id: String,
    pub(crate) scene_type: String,
}

/// The fields of Go's WebRTCConfig that the bridge reads.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WebRtcConfig {
    pub(crate) auth: String,
    pub(crate) moto_id: String,
    pub(crate) p2p_config: P2pConfig,
    pub(crate) skill: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct P2pConfig {
    pub(crate) ices: Vec<IceServer>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub(crate) struct IceServer {
    pub(crate) urls: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) credential: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) username: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) ttl: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AudioSkill {
    pub(crate) channels: i64,
    pub(crate) data_bit: i64,
    pub(crate) codec_type: i64,
    pub(crate) sample_rate: i64,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct VideoSkill {
    /// 2 = main stream (hd), 4 = sub stream (sd)
    pub(crate) stream_type: i64,
    pub(crate) profile_id: String,
    /// 2 = H264, 4 = H265
    pub(crate) codec_type: i64,
    pub(crate) width: i64,
    pub(crate) height: i64,
    pub(crate) sample_rate: i64,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct Skill {
    pub(crate) webrtc: i64,
    pub(crate) audios: Vec<AudioSkill>,
    pub(crate) videos: Vec<VideoSkill>,
}

/// json.Unmarshal of a skill string into `*Skill`: `None` for JSON null or
/// for a decode error.
pub(crate) fn parse_skill(s: &str) -> serde_json::Result<Option<Skill>> {
    serde_json::from_str(s)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct DataChannelMessage {
    #[serde(rename = "type")]
    pub(crate) typ: String,
    pub(crate) msg: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct RecvMessage {
    pub(crate) video: SsrcInfo,
    pub(crate) audio: SsrcInfo,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct SsrcInfo {
    pub(crate) ssrc: u32,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct UserInfoResult {
    pub(crate) id: String,
    pub(crate) email: String,
    pub(crate) nickname: String,
    pub(crate) timezone_id: String,
    pub(crate) domain: Domain,
}

/// GetStreamType picks the highest (hd) or lowest (sd) resolution stream.
pub(crate) fn get_stream_type(skill: Option<&Skill>, stream_resolution: &str) -> i64 {
    let default_stream_type = 1;
    let Some(skill) = skill.filter(|s| !s.videos.is_empty()) else {
        return default_stream_type;
    };
    let (mut highest_type, mut highest) = (default_stream_type, 0i64);
    let (mut lowest_type, mut lowest) = (default_stream_type, 0i64);
    for video in &skill.videos {
        let res = video.width.wrapping_mul(video.height);
        if res > highest {
            highest = res;
            highest_type = video.stream_type;
        }
        if lowest == 0 || res < lowest {
            lowest = res;
            lowest_type = video.stream_type;
        }
    }
    match stream_resolution {
        "hd" => highest_type,
        "sd" => lowest_type,
        _ => default_stream_type,
    }
}

pub(crate) fn is_hevc(skill: Option<&Skill>, stream_type: i64) -> bool {
    skill
        .and_then(|s| s.videos.iter().find(|v| v.stream_type == stream_type))
        .is_some_and(|v| v.codec_type == 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill() -> Skill {
        parse_skill(r#"{"videos":[{"streamType":2,"codecType":4,"width":1920,"height":1080},{"streamType":4,"codecType":2,"width":640,"height":360}]}"#)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn stream_type_selection() {
        let s = skill();
        assert_eq!(get_stream_type(Some(&s), "hd"), 2);
        assert_eq!(get_stream_type(Some(&s), "sd"), 4);
        assert_eq!(get_stream_type(Some(&s), "x"), 1);
        assert_eq!(get_stream_type(None, "hd"), 1);
        assert!(is_hevc(Some(&s), 2));
        assert!(!is_hevc(Some(&s), 4));
        assert!(!is_hevc(Some(&s), 9));
    }

    #[test]
    fn go_json_escapes_html() {
        assert_eq!(go_json("a<b>&c").unwrap(), r#""a\u003cb\u003e\u0026c""#);
    }
}
