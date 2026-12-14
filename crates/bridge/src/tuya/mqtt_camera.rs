//! Port of pkg/tuya/mqttCamera.go: per-session WebRTC signalling frames.
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::mqtt::{MqttClient, MqttFrame, MqttFrameHeader, MqttMessage};
use super::{IceServer, WebRtcConfig, go_json};
use crate::error::{Error, Result};
use crate::utils::{lock, rand_string};

#[derive(Serialize)]
struct Replay {
    is_replay: i64,
}

#[derive(Serialize)]
struct OfferFrame<'a> {
    mode: &'a str,
    sdp: &'a str,
    stream_type: i64,
    auth: &'a str,
    token: &'a [IceServer],
    replay: Replay,
    datachannel_enable: bool,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(crate) struct AnswerFrame {
    pub(crate) mode: String,
    pub(crate) sdp: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(crate) struct CandidateFrame {
    pub(crate) mode: String,
    pub(crate) candidate: String,
}

/// ResolutionFrame (0: HD, 1: SD) and SpeakerFrame share this shape.
#[derive(Serialize)]
struct CmdFrame<'a> {
    mode: &'a str,
    #[serde(rename = "cmdValue")]
    value: i64,
}

#[derive(Serialize)]
struct DisconnectFrame<'a> {
    mode: &'a str,
}

type Handler<T> = Mutex<Option<Arc<dyn Fn(T) + Send + Sync>>>;

pub(crate) struct MqttCameraClient {
    mqtt_client: Arc<MqttClient>,
    ices: Vec<IceServer>,
    auth: String,
    moto_id: String,
    device_id: String,
    pub(crate) session_id: String,
    publish_topic: String,

    pub(crate) handle_answer: Handler<AnswerFrame>,
    pub(crate) handle_candidate: Handler<CandidateFrame>,
    pub(crate) handle_disconnect: Handler<()>,
    pub(crate) handle_error: Handler<Error>,
}

/// The MQTT payload for one signalling frame, as `sendMqttMessage` builds it.
fn mqtt_payload(
    message_type: &str,
    protocol: i64,
    t: i64,
    header: MqttFrameHeader,
    data: &impl Serialize,
) -> Result<String> {
    let json = go_json(data)?;
    let msg = MqttMessage {
        protocol,
        pv: "2.2".to_string(),
        t,
        data: MqttFrame {
            header: MqttFrameHeader {
                typ: message_type.to_string(),
                ..header
            },
            message: Some(serde_json::value::RawValue::from_string(json)?),
        },
    };
    Ok(go_json(&msg)?)
}

impl MqttCameraClient {
    pub(crate) fn new(
        mqtt_client: Arc<MqttClient>,
        device_id: &str,
        config: &WebRtcConfig,
    ) -> Self {
        MqttCameraClient {
            mqtt_client,
            ices: config.p2p_config.ices.clone(),
            auth: config.auth.clone(),
            moto_id: config.moto_id.clone(),
            device_id: device_id.to_string(),
            session_id: rand_string(32, 16),
            publish_topic: format!("/av/moto/{}/u/{}", config.moto_id, device_id),
            handle_answer: Mutex::new(None),
            handle_candidate: Mutex::new(None),
            handle_disconnect: Mutex::new(None),
            handle_error: Mutex::new(None),
        }
    }

    pub(crate) async fn send_offer(
        &self,
        sdp: &str,
        stream_resolution: &str,
        mut stream_type: i64,
        is_hevc: bool,
    ) -> Result<()> {
        if is_hevc {
            // On HEVC we use streamType 0 for main stream (hd) and 1 for sub stream (sd)
            stream_type = if stream_resolution == "hd" { 0 } else { 1 };
        }
        self.send_mqtt_message(
            "offer",
            302,
            &OfferFrame {
                mode: "webrtc",
                sdp,
                stream_type,
                auth: &self.auth,
                token: &self.ices,
                replay: Replay { is_replay: 0 },
                datachannel_enable: is_hevc,
            },
        )
        .await
    }

    pub(crate) async fn send_candidate(&self, candidate: &str) -> Result<()> {
        self.send_mqtt_message(
            "candidate",
            302,
            &CandidateFrame {
                mode: "webrtc".to_string(),
                candidate: candidate.to_string(),
            },
        )
        .await
    }

    /// Protocol 312 is used for clarity.
    pub(crate) async fn send_resolution(&self, resolution: i64) -> Result<()> {
        self.send_mqtt_message(
            "resolution",
            312,
            &CmdFrame {
                mode: "webrtc",
                value: resolution,
            },
        )
        .await
    }

    pub(crate) async fn send_disconnect(&self) -> Result<()> {
        self.send_mqtt_message("disconnect", 302, &DisconnectFrame { mode: "webrtc" })
            .await
    }

    pub(crate) fn on_mqtt_answer(&self, msg: &MqttMessage) {
        match parse_frame::<AnswerFrame>(msg) {
            Ok(answer) => {
                if let Some(h) = lock(&self.handle_answer).clone() {
                    h(answer);
                }
            }
            Err(e) => self.on_error(e),
        }
    }

    pub(crate) fn on_mqtt_candidate(&self, msg: &MqttMessage) {
        match parse_frame::<CandidateFrame>(msg) {
            Ok(mut frame) => {
                // candidate from device start with "a=", end with "\r", which are not needed by Chrome webRTC
                frame.candidate = frame
                    .candidate
                    .strip_prefix("a=")
                    .unwrap_or(&frame.candidate)
                    .to_string();
                frame.candidate = frame
                    .candidate
                    .strip_suffix('\r')
                    .unwrap_or(&frame.candidate)
                    .to_string();
                if let Some(h) = lock(&self.handle_candidate).clone() {
                    h(frame);
                }
            }
            Err(e) => self.on_error(e),
        }
    }

    pub(crate) fn on_mqtt_disconnect(&self) {
        if let Some(h) = lock(&self.handle_disconnect).clone() {
            h(());
        }
    }

    fn on_error(&self, err: Error) {
        if let Some(h) = lock(&self.handle_error).clone() {
            h(err);
        }
    }

    async fn send_mqtt_message(
        &self,
        message_type: &str,
        protocol: i64,
        data: &impl Serialize,
    ) -> Result<()> {
        if self.mqtt_client.is_closed() {
            return Err(errorf!("mqtt client is closed, send mqtt message fail"));
        }
        let payload = mqtt_payload(
            message_type,
            protocol,
            chrono::Utc::now().timestamp_millis(),
            MqttFrameHeader {
                from: self.mqtt_client.uid.clone(),
                to: self.device_id.clone(),
                session_id: self.session_id.clone(),
                moto_id: self.moto_id.clone(),
                ..Default::default()
            },
            data,
        )?;
        if let Err(e) = self
            .mqtt_client
            .publish(&self.publish_topic, payload.into_bytes())
            .await
        {
            error!(err = e; "Send mqtt message error");
            return Err(e);
        }
        Ok(())
    }
}

fn parse_frame<T: serde::de::DeserializeOwned>(msg: &MqttMessage) -> Result<T> {
    let raw = msg.data.message.as_ref().map_or("null", |m| m.get());
    Ok(serde_json::from_str(raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Recorded from the Go code (scratch golden_test.go).
    #[test]
    fn golden_offer_payload() {
        let ices = vec![
            IceServer {
                urls: "turn:1.2.3.4:3478?transport=udp".into(),
                username: "u".into(),
                credential: "p".into(),
                ttl: 0,
            },
            IceServer {
                urls: "stun:1.2.3.4:3478".into(),
                ..Default::default()
            },
        ];
        let frame = OfferFrame {
            mode: "webrtc",
            sdp: "v=0\r\na=x<y&z>",
            stream_type: 2,
            auth: "au",
            token: &ices,
            replay: Replay { is_replay: 0 },
            datachannel_enable: false,
        };
        let header = MqttFrameHeader {
            from: "uid".into(),
            to: "dev".into(),
            session_id: "sess".into(),
            moto_id: "moto".into(),
            ..Default::default()
        };
        assert_eq!(
            mqtt_payload("offer", 302, 1765708490123, header, &frame).unwrap(),
            r#"{"protocol":302,"pv":"2.2","t":1765708490123,"data":{"header":{"type":"offer","from":"uid","to":"dev","sub_dev_id":"","sessionid":"sess","moto_id":"moto","tid":"","seq":0,"rtx":0},"msg":{"mode":"webrtc","sdp":"v=0\r\na=x\u003cy\u0026z\u003e","stream_type":2,"auth":"au","token":[{"urls":"turn:1.2.3.4:3478?transport=udp","credential":"p","username":"u"},{"urls":"stun:1.2.3.4:3478"}],"replay":{"is_replay":0},"datachannel_enable":false}}}"#
        );
        assert_eq!(
            go_json(&CmdFrame {
                mode: "webrtc",
                value: 0
            })
            .unwrap(),
            r#"{"mode":"webrtc","cmdValue":0}"#
        );
    }

    #[test]
    fn incoming_candidate_frame() {
        let msg: MqttMessage = serde_json::from_str(
            r#"{"protocol":302,"data":{"header":{"type":"candidate","sessionid":"s"},"msg":{"mode":"webrtc","candidate":"a=candidate:1 1 udp 2 1.2.3.4 5 typ host\r"}}}"#,
        )
        .unwrap();
        let frame: CandidateFrame = parse_frame(&msg).unwrap();
        assert_eq!(
            frame.candidate,
            "a=candidate:1 1 udp 2 1.2.3.4 5 typ host\r"
        );
    }
}
