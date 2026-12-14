//! Port of pkg/webrtc (go2rtc): API setup, offer/answer helpers, ICE servers.
mod track;

use std::io::Cursor;
use std::sync::Arc;

use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU, MediaEngine,
};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{API, APIBuilder};
use webrtc::ice::network_type::NetworkType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::{RTCPFeedback, RTCRtpTransceiverInit};
use webrtc::sdp::SessionDescription;

use crate::error::Result;
use crate::tuya::IceServer;
use crate::xnet;

pub(crate) const DIRECTION_RECVONLY: &str = "recvonly";
pub(crate) const DIRECTION_SENDONLY: &str = "sendonly";
pub(crate) const DIRECTION_SENDRECV: &str = "sendrecv";

/// NewAPI: go2rtc's codec set, default interceptors, Docker-filtered ICE.
pub(crate) fn new_api() -> Result<API> {
    let mut m = MediaEngine::default();
    register_default_codecs(&mut m)?;
    let registry = register_default_interceptors(Registry::new(), &mut m)?;

    let mut s = SettingEngine::default();
    // Try to filter all Docker-like interfaces; if there are no others,
    // disable the filter.
    let ip_filter = |ip| !xnet::docker_contains(ip);
    if !xnet::ip_nets(ip_filter).is_empty() {
        s.set_ip_filter(Box::new(ip_filter));
    }
    // Default network types - all (webrtc-rs, like pion without a TCP mux,
    // gathers no TCP host candidates).
    s.set_network_types(vec![
        NetworkType::Udp4,
        NetworkType::Udp6,
        NetworkType::Tcp4,
        NetworkType::Tcp6,
    ]);

    Ok(APIBuilder::new()
        .with_media_engine(m)
        .with_interceptor_registry(registry)
        .with_setting_engine(s)
        .build())
}

fn codec(
    mime: &str,
    clock_rate: u32,
    channels: u16,
    fmtp: &str,
    feedback: &[RTCPFeedback],
    pt: u8,
) -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        capability: RTCRtpCodecCapability {
            mime_type: mime.to_string(),
            clock_rate,
            channels,
            sdp_fmtp_line: fmtp.to_string(),
            rtcp_feedback: feedback.to_vec(),
        },
        payload_type: pt,
        ..Default::default()
    }
}

fn register_default_codecs(m: &mut MediaEngine) -> Result<()> {
    for c in [
        codec(
            MIME_TYPE_OPUS,
            48000,
            2,
            "minptime=10;useinbandfec=1",
            &[],
            101,
        ),
        codec(MIME_TYPE_PCMU, 8000, 0, "", &[], 0),
        codec(MIME_TYPE_PCMA, 8000, 0, "", &[], 8),
    ] {
        m.register_codec(c, RTPCodecType::Audio)?;
    }
    let fb: Vec<RTCPFeedback> = [
        ("goog-remb", ""),
        ("ccm", "fir"),
        ("nack", ""),
        ("nack", "pli"),
    ]
    .into_iter()
    .map(|(typ, parameter)| RTCPFeedback {
        typ: typ.to_string(),
        parameter: parameter.to_string(),
    })
    .collect();
    for c in [
        codec(
            MIME_TYPE_H264,
            90000,
            0,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
            &fb,
            96,
        ),
        codec(
            MIME_TYPE_H264,
            90000,
            0,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            &fb,
            97,
        ),
        codec(
            MIME_TYPE_H264,
            90000,
            0,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032",
            &fb,
            98,
        ),
        // macOS Safari 15.1
        codec(MIME_TYPE_HEVC, 90000, 0, "", &fb, 100),
    ] {
        m.register_codec(c, RTPCodecType::Video)?;
    }
    Ok(())
}

/// UnmarshalICEServers from the Tuya token list. Like the Go code, only a
/// string `urls` is taken; the TTL is dropped.
pub(crate) fn ice_servers(src: &[IceServer]) -> Vec<RTCIceServer> {
    src.iter()
        .map(|s| RTCIceServer {
            urls: vec![s.urls.clone()],
            username: s.username.clone(),
            credential: s.credential.clone(),
        })
        .collect()
}

/// CreateOffer adds one transceiver per (kind, direction), creates the offer,
/// starts gathering and returns the local SDP.
pub(crate) async fn create_offer(
    pc: &RTCPeerConnection,
    medias: &[(RTPCodecType, &str)],
) -> Result<String> {
    for &(kind, direction) in medias {
        match direction {
            DIRECTION_RECVONLY => {
                pc.add_transceiver_from_kind(
                    kind,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        send_encodings: vec![],
                    }),
                )
                .await?;
            }
            DIRECTION_SENDONLY => {
                pc.add_transceiver_from_track(
                    Arc::new(track::Track::new(kind)),
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Sendonly,
                        send_encodings: vec![],
                    }),
                )
                .await?;
            }
            // default transceiver is sendrecv
            DIRECTION_SENDRECV => {
                pc.add_transceiver_from_track(Arc::new(track::Track::new(kind)), None)
                    .await?;
            }
            // Nest cameras require data channel
            _ => {
                pc.create_data_channel(&kind.to_string(), None).await?;
            }
        }
    }
    let desc = pc.create_offer(None).await?;
    pc.set_local_description(desc).await?;
    Ok(pc
        .local_description()
        .await
        .map(|d| d.sdp)
        .unwrap_or_default())
}

pub(crate) async fn set_answer(pc: &RTCPeerConnection, answer: &str) -> Result<()> {
    let offer = pc
        .local_description()
        .await
        .map(|d| d.sdp)
        .unwrap_or_default();
    let desc = RTCSessionDescription::answer(fake_formats_in_answer(&offer, answer))?;
    pc.set_remote_description(desc).await?;
    Ok(())
}

fn parse_sdp(s: &str) -> Option<SessionDescription> {
    SessionDescription::unmarshal(&mut Cursor::new(s.as_bytes())).ok()
}

/// fakeFormatsInAnswer: when the answer has a recvonly audio section, give
/// the first answer audio media all formats (and codec attributes) of the
/// first offer audio media, working around pion's remote SDP parsing.
pub(crate) fn fake_formats_in_answer(offer: &str, answer: &str) -> String {
    let Some(mut sd2) = parse_sdp(answer) else {
        return answer.to_string();
    };
    let has_recvonly_audio = sd2
        .media_descriptions
        .iter()
        .any(|md| md.media_name.media == "audio" && md.attribute("recvonly").is_some());
    if !has_recvonly_audio {
        return answer.to_string();
    }
    let Some(sd1) = parse_sdp(offer) else {
        return answer.to_string();
    };
    let is_codec_attr = |key: &str| matches!(key, "rtpmap" | "fmtp" | "rtcp-fb" | "extmap");

    let mut formats = Vec::new();
    let mut attrs = Vec::new();
    if let Some(md1) = sd1
        .media_descriptions
        .iter()
        .find(|md| md.media_name.media == "audio")
    {
        attrs.extend(
            md1.attributes
                .iter()
                .filter(|a| is_codec_attr(&a.key))
                .cloned(),
        );
        formats = md1.media_name.formats.clone();
    }
    if let Some(md2) = sd2
        .media_descriptions
        .iter_mut()
        .find(|md| md.media_name.media == "audio")
    {
        attrs.extend(
            md2.attributes
                .iter()
                .filter(|a| !is_codec_attr(&a.key))
                .cloned(),
        );
        md2.media_name.formats = formats;
        md2.attributes = attrs;
    }
    sd2.marshal()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Offer from pion's CreateOffer and expected output from Go's
    // fakeFormatsInAnswer (scratch golden_test.go).
    #[test]
    fn golden_fake_formats_in_answer() {
        let offer = include_str!("../../tests/fixtures/offer_recvonly.sdp");
        let answer = include_str!("../../tests/fixtures/answer_recvonly.sdp");
        let want = include_str!("../../tests/fixtures/answer_recvonly.fake.sdp");
        assert_eq!(fake_formats_in_answer(offer, answer), want);
    }

    #[test]
    fn fake_formats_keeps_answers_without_recvonly_audio() {
        let offer = include_str!("../../tests/fixtures/offer_recvonly.sdp");
        let answer = include_str!("../../tests/fixtures/answer_sendrecv.sdp");
        assert_eq!(fake_formats_in_answer(offer, answer), answer);
        assert_eq!(
            fake_formats_in_answer(offer, "not an sdp\r\n"),
            "not an sdp\r\n"
        );
    }

    #[test]
    fn ice_servers_from_tuya_tokens() {
        let src: Vec<IceServer> = serde_json::from_str(
            r#"[{"urls":"turn:1.2.3.4:3478?transport=udp","credential":"p","username":"u","ttl":600},{"urls":"stun:5.6.7.8:3478"}]"#,
        )
        .unwrap();
        let got = ice_servers(&src);
        assert_eq!(got[0].urls, vec!["turn:1.2.3.4:3478?transport=udp"]);
        assert_eq!(
            (got[0].username.as_str(), got[0].credential.as_str()),
            ("u", "p")
        );
        assert_eq!(got[1].urls, vec!["stun:5.6.7.8:3478"]);
        assert!(got[1].username.is_empty());
    }

    #[test]
    fn offer_has_requested_directions() {
        let sdp = crate::block_on(async {
            let api = new_api().unwrap();
            let pc = api.new_peer_connection(Default::default()).await.unwrap();
            let sdp = create_offer(
                &pc,
                &[
                    (RTPCodecType::Audio, DIRECTION_SENDRECV),
                    (RTPCodecType::Video, DIRECTION_RECVONLY),
                ],
            )
            .await
            .unwrap();
            pc.close().await.unwrap();
            sdp
        })
        .unwrap();
        assert!(sdp.contains("m=audio 9 UDP/TLS/RTP/SAVPF 101 0 8"), "{sdp}");
        assert!(
            sdp.contains("m=video 9 UDP/TLS/RTP/SAVPF 96 97 98 100"),
            "{sdp}"
        );
        assert!(
            sdp.contains("a=sendrecv") && sdp.contains("a=recvonly"),
            "{sdp}"
        );
    }
}
