//! Port of protocol.go: RTSP request parsing, responses and method handlers.
use std::collections::HashMap;
use std::io::{self, BufRead, Read};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use webrtc::rtp::packet::Packet;
use webrtc::util::Unmarshal;

use super::access::{copy_audio_description, is_loopback};
use super::forwarder::{MediaConn, TransportMode};
use super::{RtspClient, RtspConn, RtspServer, gourl};
use crate::error::{Error, Result};
use crate::storage::CameraInfo;
use crate::tuya::{Skill, get_stream_type, is_hevc, parse_skill};
use crate::utils::lock;

#[derive(Default, Debug)]
pub(crate) struct RtspRequest {
    pub(crate) method: String,
    pub(crate) url: String,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) cseq: i64,
}

/// sendRTSPResponse: status line, Server and Date, the given headers, and
/// Content-Length/Content-Type when there is a body.
pub(crate) fn send_rtsp_response(
    conn: &RtspConn,
    status_code: u16,
    status: &str,
    headers: &[(&str, String)],
    body: &str,
) -> io::Result<()> {
    let mut r = format!("RTSP/1.0 {status_code} {status}\r\n");
    r.push_str("Server: AventWebRTCBridge/1.0\r\n");
    r.push_str(&format!(
        "Date: {}\r\n",
        chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT")
    ));
    for (key, value) in headers {
        r.push_str(&format!("{key}: {value}\r\n"));
    }
    if !body.is_empty() {
        r.push_str(&format!("Content-Length: {}\r\n", body.len()));
        if !headers.iter().any(|(k, _)| *k == "Content-Type") {
            r.push_str("Content-Type: application/sdp\r\n");
        }
    }
    r.push_str("\r\n");
    r.push_str(body);
    conn.write_all(r.as_bytes())
}

/// extractCameraPath: the decoded URL path without a trailing /hd or /sd,
/// and the resolution (hd by default).
pub(crate) fn extract_camera_path(rtsp_url: &str) -> (String, &'static str) {
    let Some(parsed) = gourl::parse(rtsp_url) else {
        return (String::new(), "");
    };
    let mut path = parsed.path;
    if path.is_empty() || path == "/" {
        return (String::new(), "");
    }
    let mut resolution = "hd";
    if let Some(p) = path.strip_suffix("/hd") {
        path = p.to_string();
    } else if let Some(p) = path.strip_suffix("/sd") {
        resolution = "sd";
        path = p.to_string();
    }
    (path, resolution)
}

pub(crate) fn generate_session_id() -> String {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    hex::encode(b)
}

/// bufio.Reader.ReadLine with the default 4096-byte buffer: the line without
/// its "\n" or "\r\n"; longer lines are reported as partial.
fn read_line(reader: &mut impl BufRead, what: &str) -> Result<String> {
    let mut line = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(errorf!("failed to read {}: {}", what, io_error_text(&e))),
        };
        if buf.is_empty() {
            if line.is_empty() {
                return Err(errorf!("failed to read {}: EOF", what));
            }
            break;
        }
        let room = 4096 - line.len();
        if let Some(i) = buf.iter().take(room).position(|&b| b == b'\n') {
            line.extend_from_slice(&buf[..i]);
            reader.consume(i + 1);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        let n = buf.len().min(room);
        line.extend_from_slice(&buf[..n]);
        reader.consume(n);
        if line.len() >= 4096 {
            return Err(errorf!("partial"));
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Go's error text for read failures the server distinguishes in its logs.
fn io_error_text(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "i/o timeout".to_string(),
        io::ErrorKind::ConnectionReset => "connection reset by peer".to_string(),
        _ => e.to_string(),
    }
}

/// textproto.CanonicalMIMEHeaderKey.
fn canonical_mime_header_key(key: &str) -> String {
    let token = |c: u8| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c);
    if !key.bytes().all(token) {
        return key.to_string();
    }
    let mut upper = true;
    key.bytes()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == b'-';
            out as char
        })
        .collect()
}

pub(crate) fn parse_rtsp_request(reader: &mut impl BufRead) -> Result<RtspRequest> {
    let line = read_line(reader, "request line").map_err(|e| match e.to_string().as_str() {
        "partial" => errorf!("request line too long"),
        _ => e,
    })?;
    let parts: Vec<&str> = line.split(' ').collect();
    if parts.len() != 3 {
        return Err(errorf!("invalid request line"));
    }
    let mut request = RtspRequest {
        method: parts[0].to_string(),
        url: parts[1].to_string(),
        ..Default::default()
    };
    // Read bounded headers. Never log credentials or raw RTSP URLs.
    for count in 0.. {
        if count >= 64 {
            return Err(errorf!("too many headers"));
        }
        let line = read_line(reader, "header").map_err(|e| match e.to_string().as_str() {
            "partial" => errorf!("header too long"),
            _ => e,
        })?;
        if line.is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        request
            .headers
            .insert(canonical_mime_header_key(key), value.to_string());
        if key.eq_ignore_ascii_case("cseq")
            && let Ok(cseq) = value.parse::<i64>()
        {
            request.cseq = cseq;
        }
    }
    if let Some(parsed) = gourl::parse(&request.url) {
        request.url = parsed.to_string_without_user();
    }
    Ok(request)
}

/// fmt.Sscanf(s, "%d", &v): a leading integer, or `None`.
fn scan_int(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '+' || c == '-'))))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().ok()
}

impl RtspServer {
    pub(crate) fn handle_rtsp_protocol(
        self: &Arc<Self>,
        client: &Arc<RtspClient>,
        reader: &mut io::BufReader<std::net::TcpStream>,
    ) {
        loop {
            if client
                .conn
                .stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .is_err()
            {
                break;
            }
            // Check for interleaved RTP (backchannel)
            let first = match reader.fill_buf() {
                Ok([]) => Err(errorf!("EOF")),
                Ok(b) => Ok(b[0]),
                Err(e) => Err(Error::new(io_error_text(&e))),
            };
            match first {
                Err(e) => {
                    if client.stream.is_active()
                        && !e.to_string().contains("connection reset by peer")
                    {
                        error!(err = e; "Error peeking connection");
                    }
                    break;
                }
                Ok(b'$') => {
                    if let Err(e) = self.handle_interleaved_rtp(client, reader) {
                        error!(err = e; "Error handling interleaved RTP");
                        break;
                    }
                    continue;
                }
                Ok(_) => {}
            }
            let request = match parse_rtsp_request(reader) {
                Ok(r) => r,
                Err(e) => {
                    if client.stream.is_active()
                        && !e.to_string().contains("connection reset by peer")
                    {
                        error!(err = e; "Error parsing RTSP request");
                    }
                    break;
                }
            };
            if self.handle_rtsp_method(client, &request) {
                break;
            }
        }
        self.remove_client(&client.session);
    }

    fn handle_interleaved_rtp(&self, client: &RtspClient, reader: &mut impl Read) -> Result<()> {
        let mut header = [0u8; 4];
        reader
            .read_exact(&mut header)
            .map_err(|e| errorf!("failed to read interleaved header: {}", io_error_text(&e)))?;
        if header[0] != b'$' {
            return Err(errorf!("invalid interleaved magic byte: {:x}", header[0]));
        }
        let channel = header[1];
        let length = (usize::from(header[2]) << 8) | usize::from(header[3]);
        let mut data = vec![0u8; length];
        reader
            .read_exact(&mut data)
            .map_err(|e| errorf!("failed to read RTP data: {}", io_error_text(&e)))?;
        if channel == lock(&client.transport).back_audio_rtp_channel {
            let packet = Packet::unmarshal(&mut Bytes::from(data))
                .map_err(|e| errorf!("failed to parse backchannel RTP packet: {}", e))?;
            client.stream.forwarder.forward_backchannel(&packet);
        }
        Ok(())
    }

    pub(crate) fn handle_rtsp_method(
        &self,
        client: &Arc<RtspClient>,
        request: &RtspRequest,
    ) -> bool {
        if !self.authorized(request) {
            let _ = self.challenge(&client.conn, request.cseq);
            return false;
        }
        match request.method.as_str() {
            "GET_PARAMETER" | "OPTIONS" => self.handle_options(client, request),
            "DESCRIBE" => self.handle_describe(client, request),
            "SETUP" => self.handle_setup(client, request),
            "PLAY" => self.handle_play(client, request),
            "TEARDOWN" => {
                self.handle_teardown(client, request);
                return true;
            }
            _ => {
                let _ = send_rtsp_response(
                    &client.conn,
                    501,
                    "Not Implemented",
                    &[("CSeq", request.cseq.to_string())],
                    "",
                );
            }
        }
        false
    }

    fn handle_options(&self, client: &RtspClient, request: &RtspRequest) {
        let _ = send_rtsp_response(
            &client.conn,
            200,
            "OK",
            &[
                ("CSeq", request.cseq.to_string()),
                (
                    "Public",
                    "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER".to_string(),
                ),
            ],
            "",
        );
    }

    fn handle_describe(&self, client: &RtspClient, request: &RtspRequest) {
        let sdp = self.generate_sdp(&client.stream.camera, &request.url);
        let _ = send_rtsp_response(
            &client.conn,
            200,
            "OK",
            &[
                ("CSeq", request.cseq.to_string()),
                ("Content-Base", request.url.clone()),
                ("Cache-Control", "no-cache".to_string()),
            ],
            &sdp,
        );
    }

    fn handle_setup(&self, client: &Arc<RtspClient>, request: &RtspRequest) {
        let conn = &client.conn;
        let transport = request
            .headers
            .get("Transport")
            .cloned()
            .unwrap_or_default();
        if transport.is_empty() {
            let _ = send_rtsp_response(conn, 400, "Bad Request", &[], "Transport header missing");
            return;
        }
        let is_backchannel = request.url.contains("/backchannel");
        let is_video = request.url.contains("/video");
        let is_audio = request.url.contains("/audio");
        trace!(
            "Setup track - Video: {}, Audio: {}, Backchannel: {}",
            is_video, is_audio, is_backchannel
        );
        let forwarder = &client.stream.forwarder;
        let mut t = lock(&client.transport);
        let response_transport;

        if transport.contains("RTP/AVP/TCP") {
            t.mode = TransportMode::Tcp;
            let (mut rtp_ch, mut rtcp_ch) = (0u8, 0u8);
            if let Some((_, after)) = transport.split_once("interleaved=") {
                let spec = after.split(';').next().unwrap_or_default();
                let mut channels = spec.split('-');
                if let Some(c) = channels.next() {
                    rtp_ch = scan_int(c).unwrap_or(0) as u8;
                }
                rtcp_ch = match channels.next() {
                    Some(c) => scan_int(c).unwrap_or(0) as u8,
                    None => rtp_ch.wrapping_add(1),
                };
            } else if is_video {
                (rtp_ch, rtcp_ch) = (0, 1);
            } else if is_audio {
                (rtp_ch, rtcp_ch) = (2, 3);
            } else if is_backchannel {
                (rtp_ch, rtcp_ch) = (4, 5);
            }
            if is_video {
                (t.video_rtp_channel, t.video_rtcp_channel) = (Some(rtp_ch), rtcp_ch);
                trace!(
                    "Setup video track - RTP channel: {}, RTCP channel: {}",
                    rtp_ch, rtcp_ch
                );
            } else if is_audio {
                (t.audio_rtp_channel, t.audio_rtcp_channel) = (rtp_ch, rtcp_ch);
                trace!(
                    "Setup audio track - RTP channel: {}, RTCP channel: {}",
                    rtp_ch, rtcp_ch
                );
            } else if is_backchannel {
                (t.back_audio_rtp_channel, t.back_audio_rtcp_channel) = (rtp_ch, rtcp_ch);
                trace!(
                    "Setup backchannel track - RTP channel: {}, RTCP channel: {}",
                    rtp_ch, rtcp_ch
                );
            }
            response_transport = format!("RTP/AVP/TCP;unicast;interleaved={rtp_ch}-{rtcp_ch}");
            let media_conn: Arc<dyn MediaConn> = client.conn.clone();
            if let Err(e) = forwarder.add_tcp_client(
                &client.session,
                media_conn,
                t.video_rtp_channel,
                t.audio_rtp_channel,
                t.back_audio_rtp_channel,
            ) {
                error!(err = e; "Error adding TCP RTP client");
                let _ = send_rtsp_response(
                    conn,
                    500,
                    "Internal Server Error",
                    &[],
                    "Failed to setup RTP forwarding",
                );
                return;
            }
        } else if transport.contains("RTP/AVP") {
            let loopback = self.listen_host.parse::<IpAddr>().is_ok_and(is_loopback);
            if !loopback && !self.listen_host.is_empty() {
                let _ = send_rtsp_response(
                    conn,
                    461,
                    "Unsupported Transport",
                    &[("CSeq", request.cseq.to_string())],
                    "",
                );
                return;
            }
            t.mode = TransportMode::Udp;
            let (mut client_rtp, mut client_rtcp) = (0i64, 0i64);
            if let Some((_, after)) = transport.split_once("client_port=") {
                let spec = after.split(';').next().unwrap_or_default();
                let mut ports = spec.split('-');
                if let Some(p) = ports.next() {
                    client_rtp = scan_int(p).unwrap_or(0);
                }
                if let Some(p) = ports.next() {
                    client_rtcp = scan_int(p).unwrap_or(0);
                }
            }
            if client_rtp == 0 {
                let _ = send_rtsp_response(conn, 400, "Bad Request", &[], "Invalid client ports");
                return;
            }
            if is_video {
                (t.video_rtp_port, t.video_rtcp_port) = (client_rtp, client_rtcp);
                trace!(
                    "Setup video track - Client RTP port: {}, RTCP port: {}",
                    client_rtp, client_rtcp
                );
            } else if is_audio {
                (t.audio_rtp_port, t.audio_rtcp_port) = (client_rtp, client_rtcp);
                trace!(
                    "Setup audio track - Client RTP port: {}, RTCP port: {}",
                    client_rtp, client_rtcp
                );
            } else if is_backchannel {
                match forwarder.setup_udp_backchannel(&client.session, client_rtp) {
                    Ok(port) => {
                        t.back_audio_rtp_port = i64::from(port);
                        t.back_audio_rtcp_port = i64::from(port) + 1;
                    }
                    Err(e) => {
                        error!(err = e; "Failed to setup UDP backchannel");
                        let _ = send_rtsp_response(
                            conn,
                            500,
                            "Internal Server Error",
                            &[],
                            "Failed to setup backchannel",
                        );
                        return;
                    }
                }
                trace!(
                    "Setup backchannel track - Client RTP port: {}, Server RTP port: {}",
                    client_rtp, t.back_audio_rtp_port
                );
            }
            response_transport = if is_backchannel && t.back_audio_rtp_port > 0 {
                format!(
                    "RTP/AVP;unicast;client_port={}-{};server_port={}-{}",
                    client_rtp, client_rtcp, t.back_audio_rtp_port, t.back_audio_rtcp_port
                )
            } else {
                format!("RTP/AVP;unicast;client_port={client_rtp}-{client_rtcp}")
            };
            trace!(
                "UDP setup - Track type: video={} audio={} backchannel={}, Video port: {}, Audio port: {}, Server port: {}",
                is_video,
                is_audio,
                is_backchannel,
                t.video_rtp_port,
                t.audio_rtp_port,
                t.back_audio_rtp_port
            );
            if (is_video || is_audio)
                && let Err(e) =
                    forwarder.add_udp_client(&client.session, t.video_rtp_port, t.audio_rtp_port)
            {
                error!(err = e; "Error adding UDP RTP client");
                let _ = send_rtsp_response(
                    conn,
                    500,
                    "Internal Server Error",
                    &[],
                    "Failed to setup RTP forwarding",
                );
                return;
            }
        } else {
            let _ = send_rtsp_response(
                conn,
                461,
                "Unsupported Transport",
                &[],
                "Only RTP/AVP and RTP/AVP/TCP supported",
            );
            return;
        }

        t.setup_count += 1;
        trace!("Client {} setup count: {}", client.session, t.setup_count);
        drop(t);
        let _ = send_rtsp_response(
            conn,
            200,
            "OK",
            &[
                ("CSeq", request.cseq.to_string()),
                ("Transport", response_transport),
                ("Session", format!("{};timeout=60", client.session)),
            ],
            "",
        );
    }

    fn handle_play(&self, client: &RtspClient, request: &RtspRequest) {
        let session = request.headers.get("Session").cloned().unwrap_or_default();
        if session.is_empty() || !session.contains(&client.session) {
            let _ = send_rtsp_response(&client.conn, 454, "Session Not Found", &[], "");
            return;
        }
        let _ = send_rtsp_response(
            &client.conn,
            200,
            "OK",
            &[
                ("CSeq", request.cseq.to_string()),
                ("Session", client.session.clone()),
                ("Range", "npt=0.000-".to_string()),
            ],
            "",
        );
        client.stream.forwarder.play_client(&client.session);
        info!("Starting RTSP stream for client {}", client.session);
    }

    fn handle_teardown(&self, client: &RtspClient, request: &RtspRequest) {
        let _ = send_rtsp_response(
            &client.conn,
            200,
            "OK",
            &[
                ("CSeq", request.cseq.to_string()),
                ("Session", client.session.clone()),
            ],
            "",
        );
        info!("Tearing down RTSP stream for client {}", client.session);
    }

    pub(crate) fn generate_sdp(&self, camera: &CameraInfo, base_url: &str) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut sdp = String::from("v=0\r\n");
        sdp.push_str(&format!("o=- {now} {now} IN IP4 0.0.0.0\r\n"));
        sdp.push_str("s=Tuya Camera Stream\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\na=control:*\r\na=range:npt=0-\r\n");

        let mut skill: Option<Skill> = None;
        if !camera.skill.is_empty() {
            match parse_skill(&camera.skill) {
                Ok(s) => skill = s,
                Err(e) => warn!(err = e; "Could not parse skill, using defaults"),
            }
        }

        const H264: &str = "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=42001e\r\n";
        let mut video_sdp = String::new();
        match skill.as_ref().filter(|s| !s.videos.is_empty()) {
            Some(s) => {
                let (_, resolution) = extract_camera_path(base_url);
                let stream_type = get_stream_type(Some(s), resolution);
                if s.videos.iter().any(|v| v.stream_type == stream_type) {
                    if is_hevc(Some(s), stream_type) {
                        video_sdp.push_str("m=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=fmtp:96 profile-id=1\r\n");
                    } else {
                        video_sdp.push_str(H264);
                    }
                }
            }
            None => video_sdp.push_str(H264),
        }
        video_sdp.push_str(&format!("a=control:{base_url}/video\r\na=recvonly\r\n"));

        let (_, _, mut audio_sdp) = copy_audio_description(skill.as_ref());
        // Talkback retains the camera-facing 8 kHz RTP clock.
        let mut back_skill = skill.clone().unwrap_or_default();
        if let Some(a) = back_skill.audios.first_mut() {
            a.sample_rate = 8000;
        }
        let (_, _, mut backchannel_audio) = copy_audio_description(Some(&back_skill));
        backchannel_audio.push_str(&format!(
            "a=control:{base_url}/backchannel\r\na=sendonly\r\n"
        ));
        if self.audio_format == "aac" {
            // AAC-LC, 16 kHz mono. RFC 3640 AU headers use 13-bit sizes.
            audio_sdp = "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1408;SizeLength=13;IndexLength=3;IndexDeltaLength=3\r\n".to_string();
        }
        audio_sdp.push_str(&format!("a=control:{base_url}/audio\r\na=recvonly\r\n"));

        let mut final_sdp = sdp + &video_sdp + &audio_sdp;
        // Only advertise a return channel when talkback is on (issue #72).
        if self.talkback {
            final_sdp.push_str(&backchannel_audio);
        }
        final_sdp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn golden() -> &'static str {
        include_str!("../../tests/fixtures/rtsp_golden.txt")
    }

    /// Go's %q of the golden file, decoded for the escapes it uses.
    fn unquote(s: &str) -> String {
        serde_json::from_str(s).unwrap()
    }

    /// Splits `"a" "b" ...` into the quoted fields.
    fn quoted_fields(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = line;
        while let Some(start) = rest.find('"') {
            let mut end = start + 1;
            let b = rest.as_bytes();
            while b[end] != b'"' {
                end += if b[end] == b'\\' { 2 } else { 1 };
            }
            out.push(unquote(&rest[start..=end]));
            rest = &rest[end + 1..];
        }
        out
    }

    #[test]
    fn golden_extract_camera_path() {
        for line in golden().lines().filter(|l| l.starts_with("EXTRACT ")) {
            let f = quoted_fields(line);
            let (path, res) = extract_camera_path(&f[0]);
            assert_eq!(
                (path.as_str(), res),
                (f[1].as_str(), f[2].as_str()),
                "{}",
                f[0]
            );
        }
    }

    #[test]
    fn golden_request_url_sanitizing() {
        for line in golden().lines().filter(|l| l.starts_with("PARSE ")) {
            let f = quoted_fields(line);
            let raw = format!(
                "OPTIONS {} RTSP/1.0\r\ncseq: 7\r\nx-custom-hEADER : v \r\nnocolon\r\n\r\n",
                f[0]
            );
            let got = parse_rtsp_request(&mut Cursor::new(raw.into_bytes()));
            if line.contains(" ERR ") {
                assert!(got.is_err(), "{}", f[0]);
                continue;
            }
            let got = got.unwrap();
            assert_eq!(got.url, f[1], "{}", f[0]);
            assert_eq!(got.cseq, 7);
            assert_eq!(got.headers["Cseq"], "7");
            assert_eq!(got.headers["X-Custom-Header"], "v");
            assert_eq!(got.headers.len(), 2);
        }
    }

    #[test]
    fn golden_sdp() {
        let camera = CameraInfo {
            skill: r#"{"webrtc":63,"videos":[{"streamType":2,"codecType":2,"width":1920,"height":1080},{"streamType":4,"codecType":2,"width":640,"height":360}],"audios":[{"codecType":105,"sampleRate":16000}]}"#.into(),
            ..Default::default()
        };
        let strip = |sdp: String| sdp[sdp.find("\r\ns=").unwrap()..].to_string();
        let mut checked = 0;
        for line in golden().lines() {
            if let Some(rest) = line.strip_prefix("SDP ") {
                let mut it = rest.splitn(4, ' ');
                let talkback = it.next() == Some("true");
                let format = it.next().unwrap().to_string();
                let url = it.next().unwrap().to_string();
                let want = unquote(it.next().unwrap());
                let mut s = RtspServer::new(0, None);
                s.talkback = talkback;
                s.audio_format = format;
                assert_eq!(strip(s.generate_sdp(&camera, &url)), want, "{line}");
                checked += 1;
            } else if line.starts_with("SDPSKILL ") {
                let f = quoted_fields(line);
                let mut s = RtspServer::new(0, None);
                s.talkback = true;
                let cam = CameraInfo {
                    skill: f[0].clone(),
                    ..Default::default()
                };
                assert_eq!(strip(s.generate_sdp(&cam, "rtsp://h/c")), f[1], "{line}");
                checked += 1;
            }
        }
        assert_eq!(checked, 12);
    }

    #[test]
    fn long_lines_and_header_limits() {
        let long = format!("OPTIONS rtsp://h/{} RTSP/1.0\r\n\r\n", "a".repeat(5000));
        let err = parse_rtsp_request(&mut Cursor::new(long.into_bytes())).unwrap_err();
        assert_eq!(err.to_string(), "request line too long");
        let many = format!("OPTIONS * RTSP/1.0\r\n{}\r\n", "A: b\r\n".repeat(64));
        let err = parse_rtsp_request(&mut Cursor::new(many.into_bytes())).unwrap_err();
        assert_eq!(err.to_string(), "too many headers");
    }

    #[test]
    fn scan_int_like_sscanf() {
        assert_eq!(scan_int("8000"), Some(8000));
        assert_eq!(scan_int(" 12abc"), Some(12));
        assert_eq!(scan_int("x"), None);
        assert_eq!(scan_int("-3"), Some(-3));
    }

    #[test]
    fn canonical_header_keys() {
        assert_eq!(canonical_mime_header_key("cseq"), "Cseq");
        assert_eq!(
            canonical_mime_header_key("www-authenticate"),
            "Www-Authenticate"
        );
        assert_eq!(canonical_mime_header_key("bad key"), "bad key");
    }
}
