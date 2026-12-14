//! Port of access.go and audio_config.go: listener/credential validation,
//! Basic authentication and the copy-mode audio SDP.
use std::net::IpAddr;

use base64::Engine;
use sha2::{Digest, Sha256};

use super::RtspServer;
use super::protocol::{RtspRequest, send_rtsp_response};
use crate::error::Result;
use crate::tuya::Skill;

impl RtspServer {
    pub(crate) fn validate_access(&mut self) -> Result<()> {
        if self.listen_host.is_empty() {
            self.listen_host = "127.0.0.1".to_string();
        }
        let ip: IpAddr = self
            .listen_host
            .parse()
            .map_err(|_| errorf!("listen-host must be an IP address"))?;
        if self.username.is_empty() != self.password.is_empty() {
            return Err(errorf!("both RTSP username and password are required"));
        }
        if self.username.contains([':', '\r', '\n']) || self.password.contains(['\r', '\n']) {
            return Err(errorf!("invalid RTSP credentials"));
        }
        if !is_loopback(ip) && (self.username.is_empty() || self.password.len() < 16) {
            return Err(errorf!(
                "non-loopback RTSP requires a username and a password of at least 16 characters"
            ));
        }
        Ok(())
    }

    pub(crate) fn authorized(&self, request: &RtspRequest) -> bool {
        if self.username.is_empty() && self.password.is_empty() {
            return true;
        }
        let header = request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Authorization"))
            .map(|(_, v)| v.as_str())
            .unwrap_or_default();
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 2 || !parts[0].eq_ignore_ascii_case("Basic") {
            return false;
        }
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(parts[1]) else {
            return false;
        };
        let expected = Sha256::digest(format!("{}:{}", self.username, self.password).as_bytes());
        let supplied = Sha256::digest(&raw);
        // Comparing fixed-size digests does not leak the credential length.
        expected
            .iter()
            .zip(supplied.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }

    pub(crate) fn challenge(&self, conn: &super::RtspConn, cseq: i64) -> std::io::Result<()> {
        send_rtsp_response(
            conn,
            401,
            "Unauthorized",
            &[
                ("CSeq", cseq.to_string()),
                ("WWW-Authenticate", r#"Basic realm="Momcozy""#.to_string()),
            ],
            "",
        )
    }

    pub(crate) fn validate_audio(&mut self) -> Result<()> {
        if self.audio_format.is_empty() {
            self.audio_format = "copy".to_string();
        }
        if self.audio_format != "copy" && self.audio_format != "aac" {
            return Err(errorf!("audio-format must be copy or aac"));
        }
        if self.audio_format == "aac" {
            if self.ffmpeg_path.is_empty() {
                self.ffmpeg_path = "ffmpeg".to_string();
            }
            let path = which::which(&self.ffmpeg_path).map_err(|_| {
                errorf!(
                    "AAC audio requires FFmpeg; install it and set ffmpeg-path to its executable"
                )
            })?;
            self.ffmpeg_path = path.to_string_lossy().into_owned();
        }
        Ok(())
    }
}

/// net.IP.IsLoopback: 127.0.0.0/8, ::1 and IPv4-mapped loopback.
pub(crate) fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// copyAudioDescription keeps G.711 samples intact. BM04 sends 16 kHz
/// samples on an 8 kHz source RTP clock; the RTSP clock must match the
/// samples. Static PCMA/PCMU payload types are reserved for 8 kHz audio.
pub(crate) fn copy_audio_description(skill: Option<&Skill>) -> (u8, u32, String) {
    let mut codec = "PCMU";
    let mut payload = 0u8;
    let mut rate = 8000u32;
    if let Some(audio) = skill.and_then(|s| s.audios.first()) {
        if audio.codec_type == 106 {
            codec = "PCMA";
            payload = 8;
        }
        if (audio.codec_type == 105 || audio.codec_type == 106) && audio.sample_rate == 16000 {
            rate = 16000;
            payload = 98;
        }
    }
    let mut mapping = format!("{codec}/{rate}");
    if rate != 8000 {
        mapping.push_str("/1");
    }
    (
        payload,
        rate,
        format!("m=audio 0 RTP/AVP {payload}\r\na=rtpmap:{payload} {mapping}\r\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::protocol::parse_rtsp_request;
    use crate::tuya::AudioSkill;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Cursor, Write};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn remote_listener_requires_credentials() {
        for host in ["0.0.0.0", "192.0.2.1", "::"] {
            let mut s = RtspServer::new(0, None);
            s.listen_host = host.to_string();
            assert!(
                s.validate_access().is_err(),
                "remote listener without credentials"
            );
            s.username = "viewer".into();
            s.password = "short".into();
            assert!(
                s.validate_access().is_err(),
                "short remote password accepted"
            );
            s.password = "synthetic-test-password".into();
            s.validate_access().unwrap();
        }
    }

    fn auth_request(key: &str, value: &str) -> RtspRequest {
        RtspRequest {
            headers: HashMap::from([(key.to_string(), value.to_string())]),
            ..Default::default()
        }
    }

    #[test]
    fn basic_authentication() {
        let mut s = RtspServer::new(0, None);
        s.username = "viewer".into();
        s.password = "synthetic-test-password".into();
        let b64 = |v: &str| base64::engine::general_purpose::STANDARD.encode(v);
        for value in [
            "".to_string(),
            "Basic ???".into(),
            "Bearer test".into(),
            format!("Basic {}", b64("viewer:wrong")),
        ] {
            assert!(
                !s.authorized(&auth_request("Authorization", &value)),
                "unauthenticated request accepted"
            );
        }
        let header = format!("Basic {}", b64("viewer:synthetic-test-password"));
        assert!(
            s.authorized(&auth_request("authorization", &header)),
            "valid credentials rejected"
        );
    }

    #[test]
    fn initial_auth_challenge_before_camera_lookup() {
        let mut s = RtspServer::new(0, None);
        s.username = "viewer".into();
        s.password = "synthetic-test-password".into();
        let s = Arc::new(s);
        let (mut client, server) = crate::rtsp::tests::tcp_pair();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            s.handle_connection(server);
            let _ = tx.send(());
        });
        client
            .write_all(b"DESCRIBE rtsp://localhost/bm04_1 RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("401"), "missing auth challenge: {line}");
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        client.shutdown(std::net::Shutdown::Both).unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("connection did not close");
    }

    #[test]
    fn parser_removes_url_credentials() {
        let mut r = Cursor::new(
            b"OPTIONS rtsp://viewer:secret@localhost/bm04_1 RTSP/1.0\r\nauthorization: Basic dGVzdA==\r\nCSeq: 7\r\n\r\n".to_vec(),
        );
        let req = parse_rtsp_request(&mut r).unwrap();
        assert!(!req.url.contains("secret"));
        assert_eq!(req.cseq, 7);
        assert!(!req.headers["Authorization"].is_empty());
    }

    #[test]
    fn audio_configuration() {
        let mut s = RtspServer::new(0, None);
        s.validate_audio().unwrap();
        assert_eq!(s.audio_format, "copy", "default must copy audio");
        s.audio_format = "mp3".into();
        assert!(s.validate_audio().is_err(), "unsupported format accepted");
        s.audio_format = "aac".into();
        s.ffmpeg_path = "missing-momcozy-ffmpeg-executable".into();
        assert!(s.validate_audio().is_err(), "missing FFmpeg accepted");
    }

    #[test]
    fn copy_audio_payload_matches_sdp() {
        for codec in [105, 106] {
            for rate in [0, 8000, 16000] {
                let skill = Skill {
                    audios: vec![AudioSkill {
                        codec_type: codec,
                        sample_rate: rate,
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                let (payload, clock, sdp) = copy_audio_description(Some(&skill));
                assert!(
                    sdp.contains(&format!("a=rtpmap:{payload} ")),
                    "payload mapping mismatch"
                );
                if rate == 16000 {
                    assert!(payload >= 96 && clock == 16000 && sdp.contains("/16000/1"));
                } else {
                    assert_eq!(clock, 8000);
                    assert_eq!(
                        payload,
                        if codec == 105 { 0 } else { 8 },
                        "legacy mapping changed"
                    );
                }
            }
        }
    }
}
