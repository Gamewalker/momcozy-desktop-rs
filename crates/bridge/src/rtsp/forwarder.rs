//! Port of pkg/rtsp/forwarder.go: fans camera RTP out to RTSP viewers over
//! UDP or TCP interleaved, with SPS/PPS injection and RTP rebasing.
use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use webrtc::rtp::packet::Packet;
use webrtc::util::{Marshal, Unmarshal};

use super::audio_encoder::AudioEncoder;
use crate::error::Result;
use crate::utils::{get_consecutive_udp_ports, lock};

/// A TCP viewer connection the forwarder writes interleaved RTP to.
pub(crate) trait MediaConn: Send + Sync {
    /// Write the whole buffer with a one second deadline.
    fn write_media(&self, data: &[u8]) -> io::Result<()>;
    fn close(&self);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TransportMode {
    Udp,
    Tcp,
}

type BackchannelHandler = Arc<dyn Fn(&Packet) + Send + Sync>;

/// rtpRebase keeps one SSRC and continuous sequence numbers and timestamps
/// for RTSP viewers across camera-side reconnects (VLC/live555 freezes on a
/// jump back).
#[derive(Default)]
pub(crate) struct RtpRebase {
    started: bool,
    reset: bool,
    ssrc: u32,
    ts_off: u32,
    seq_off: u16,
    last_seq: u16,
    last_ts: u32,
    last_at: Option<Instant>,
    last_src_ts: u32,
    /// Output timestamp and time of the last packet before the reconnect.
    anchor: Option<(u32, Instant)>,
    settle_until: Option<Instant>,
}

/// After a reconnect the camera's first frames arrive early relative to the
/// rest; anchoring on the first packet alone left video ~1 s behind audio per
/// reconnect until VLC dropped all audio (timestamp conversion failed).
const REBASE_SETTLE: Duration = Duration::from_secs(5);

impl RtpRebase {
    fn apply(&mut self, p: &mut Packet, rate: u32) {
        let now = Instant::now();
        if !self.started {
            self.started = true;
            self.ssrc = p.header.ssrc;
        } else if self.reset {
            self.seq_off = self
                .last_seq
                .wrapping_add(1)
                .wrapping_sub(p.header.sequence_number);
            let at = self.last_at.unwrap_or(now);
            self.anchor = Some((self.last_ts, at));
            self.settle_until = Some(now + REBASE_SETTLE);
            self.ts_off = self.wall_offset(p.header.timestamp, rate, now);
        } else if self.settle_until.is_some_and(|t| now < t)
            && p.header.timestamp != self.last_src_ts
        {
            // Only forward, and only on a new frame so fragments share a timestamp.
            let off = self.wall_offset(p.header.timestamp, rate, now);
            if (off.wrapping_sub(self.ts_off) as i32) > 0 {
                self.ts_off = off;
            }
        }
        self.reset = false;
        self.last_src_ts = p.header.timestamp;
        p.header.ssrc = self.ssrc;
        p.header.sequence_number = p.header.sequence_number.wrapping_add(self.seq_off);
        p.header.timestamp = p.header.timestamp.wrapping_add(self.ts_off);
        self.last_seq = p.header.sequence_number;
        self.last_ts = p.header.timestamp;
        self.last_at = Some(now);
    }

    /// Offset that maps `src` to the anchor's timestamp advanced by wall time.
    fn wall_offset(&self, src: u32, rate: u32, now: Instant) -> u32 {
        let (ts, at) = self.anchor.unwrap_or((self.last_ts, now));
        let elapsed = now.saturating_duration_since(at).as_secs_f64();
        ts.wrapping_add((elapsed * f64::from(rate)) as u32)
            .wrapping_sub(src)
    }
}

struct UdpBackchannel {
    closed: Arc<AtomicBool>,
    server_port: u16,
}

pub(crate) struct RtpClient {
    playing_since: Option<Instant>,
    transport_mode: TransportMode,
    video_conn: Option<UdpSocket>,
    audio_conn: Option<UdpSocket>,
    video_rtp_port: i64,
    audio_rtp_port: i64,
    backchannel_client_port: i64,
    backchannel: Option<UdpBackchannel>,
    tcp_conn: Option<Arc<dyn MediaConn>>,
    video_rtp_channel: Option<u8>,
    audio_rtp_channel: u8,
    back_audio_rtp_channel: u8,
}

impl RtpClient {
    fn close_udp(&mut self) {
        self.video_conn = None;
        self.audio_conn = None;
        if let Some(b) = self.backchannel.take() {
            b.closed.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) struct ForwarderState {
    pub(crate) clients: HashMap<String, RtpClient>,
    pub(crate) audio_payload_type: u8,
    pub(crate) audio_encoder: Option<Arc<AudioEncoder>>,
    pub(crate) audio_aac: bool,
    pub(crate) audio_clock_scale: u32,
    pub(crate) is_hevc: bool,
    pub(crate) video_ssrc: u32,
    pub(crate) audio_ssrc: u32,
    first_video_packet: bool,
    first_audio_packet: bool,
    sps_packet: Option<Packet>,
    pps_packet: Option<Packet>,
    video: RtpRebase,
    audio: RtpRebase,
    on_backchannel_audio: Option<BackchannelHandler>,
}

pub(crate) struct RtpForwarder {
    pub(crate) state: Mutex<ForwarderState>,
}

/// isDeadClientError: timeouts, broken pipes, resets and closed sockets.
fn is_dead_client_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

fn get_nal_type(packet: &Packet) -> u8 {
    let p = &packet.payload;
    if p.is_empty() {
        return 0;
    }
    let nal_type = p[0] & 0x1f;
    if nal_type == 28 && p.len() > 1 {
        // FU-A: real NAL type is in second byte, only on start bit
        if p[1] & 0x80 != 0 {
            return p[1] & 0x1f;
        }
        return 0;
    }
    nal_type
}

/// Interleaved frame: '$' + channel + 16-bit length + RTP data.
pub(crate) fn interleaved(channel: u8, rtp: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + rtp.len());
    full.extend_from_slice(&[b'$', channel, (rtp.len() >> 8) as u8, rtp.len() as u8]);
    full.extend_from_slice(rtp);
    full
}

/// net.DialUDP("udp", nil, "localhost:port").
fn dial_udp_localhost(port: i64) -> io::Result<UdpSocket> {
    let addrs: Vec<SocketAddr> = format!("localhost:{port}").to_socket_addrs()?.collect();
    let addr = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or(addrs.first())
        .copied()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such host"))?;
    let local: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().map_err(io::Error::other)?
    } else {
        "[::]:0".parse().map_err(io::Error::other)?
    };
    let sock = UdpSocket::bind(local)?;
    sock.connect(addr)?;
    Ok(sock)
}

impl ForwarderState {
    fn cache_stap(&mut self, packet: &Packet) {
        // STAP-A (type 24): contains multiple NAL units including SPS/PPS
        let mut payload = &packet.payload[1..];
        while payload.len() > 2 {
            let nal_size = (usize::from(payload[0]) << 8) | usize::from(payload[1]);
            payload = &payload[2..];
            if nal_size > payload.len() {
                break;
            }
            match payload.first().map(|b| b & 0x1f) {
                Some(7) => self.sps_packet = Some(packet.clone()),
                Some(8) => self.pps_packet = Some(packet.clone()),
                _ => {}
            }
            payload = &payload[nal_size..];
        }
    }

    fn forward_video_data(&mut self, packet: &Packet) {
        let data = match packet.marshal() {
            Ok(d) => d,
            Err(e) => {
                error!(err = e; "Error marshaling video RTP packet");
                return;
            }
        };
        let mut dead_clients = Vec::new();
        for (session_id, client) in self.clients.iter() {
            if client.playing_since.is_none() {
                continue;
            }
            match client.transport_mode {
                TransportMode::Udp => {
                    let Some(conn) = &client.video_conn else {
                        continue;
                    };
                    match conn.send(&data) {
                        Err(e) if is_dead_client_error(&e) => dead_clients.push(session_id.clone()),
                        Err(e) => {
                            error!(err = e; "Error forwarding video packet to UDP client {}", session_id)
                        }
                        Ok(_) if self.first_video_packet => {
                            self.first_video_packet = false;
                            trace!(
                                "Successfully sent first video packet to UDP client {} on port {}",
                                session_id, client.video_rtp_port
                            );
                        }
                        Ok(_) => {}
                    }
                }
                TransportMode::Tcp => {
                    let (Some(conn), Some(channel)) = (&client.tcp_conn, client.video_rtp_channel)
                    else {
                        continue;
                    };
                    match conn.write_media(&interleaved(channel, &data)) {
                        Err(e) if is_dead_client_error(&e) => dead_clients.push(session_id.clone()),
                        Err(e) => {
                            error!(err = e; "Error forwarding video packet to TCP client {}", session_id)
                        }
                        Ok(()) if self.first_video_packet => {
                            self.first_video_packet = false;
                            info!(
                                "Successfully sent first video packet to TCP client {} on channel {}",
                                session_id, channel
                            );
                        }
                        Ok(()) => {}
                    }
                }
            }
        }
        for id in dead_clients {
            info!("Removing dead video client {}", id);
            if let Some(c) = self.clients.remove(&id)
                && let Some(conn) = c.tcp_conn
            {
                conn.close();
            }
        }
    }

    pub(crate) fn forward_audio_packet(&mut self, packet: &Packet) {
        if self.clients.is_empty() {
            return;
        }
        let mut packet = packet.clone();
        packet.header.payload_type = self.audio_payload_type;
        // AAC already uses its output clock; scale only original BM04 G.711.
        if !self.audio_aac && self.audio_clock_scale > 1 {
            packet.header.timestamp = packet.header.timestamp.wrapping_mul(self.audio_clock_scale);
        }
        let rate = if self.audio_aac {
            16000 // AAC output clock advertised in the SDP
        } else {
            8000 * self.audio_clock_scale.max(1)
        };
        self.audio.apply(&mut packet, rate);

        let data = match packet.marshal() {
            Ok(d) => d,
            Err(e) => {
                error!(err = e; "Error marshaling audio RTP packet");
                return;
            }
        };
        let mut dead = Vec::new();
        for (session_id, client) in self.clients.iter() {
            if client.playing_since.is_none() {
                continue;
            }
            match client.transport_mode {
                TransportMode::Udp => {
                    let Some(conn) = &client.audio_conn else {
                        continue;
                    };
                    match conn.send(&data) {
                        Err(e) => {
                            error!(err = e; "Error forwarding audio packet to UDP client {}", session_id)
                        }
                        Ok(_) if self.first_audio_packet => {
                            self.first_audio_packet = false;
                            trace!(
                                "Successfully sent first audio packet to UDP client {} on port {}",
                                session_id, client.audio_rtp_port
                            );
                        }
                        Ok(_) => {}
                    }
                }
                TransportMode::Tcp => {
                    let Some(conn) = &client.tcp_conn else {
                        continue;
                    };
                    match conn.write_media(&interleaved(client.audio_rtp_channel, &data)) {
                        Err(e) => {
                            if is_dead_client_error(&e) {
                                conn.close();
                                dead.push(session_id.clone());
                            }
                            error!(err = e; "Error forwarding audio packet to TCP client {}", session_id);
                        }
                        Ok(()) if self.first_audio_packet => {
                            self.first_audio_packet = false;
                            trace!(
                                "Successfully sent first audio packet to TCP client {} on channel {}",
                                session_id, client.audio_rtp_channel
                            );
                        }
                        Ok(()) => {}
                    }
                }
            }
        }
        for id in dead {
            self.clients.remove(&id);
        }
    }
}

impl RtpForwarder {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(RtpForwarder {
            state: Mutex::new(ForwarderState {
                clients: HashMap::new(),
                audio_payload_type: 0,
                audio_encoder: None,
                audio_aac: false,
                audio_clock_scale: 0,
                is_hevc: false,
                video_ssrc: 0, // Default SSRC for video
                audio_ssrc: 1, // Default SSRC for audio
                first_video_packet: true,
                first_audio_packet: true,
                sps_packet: None,
                pps_packet: None,
                video: RtpRebase::default(),
                audio: RtpRebase::default(),
                on_backchannel_audio: None,
            }),
        })
    }

    /// ResetMedia prepares the forwarder for a replacement WebRTC session
    /// while retaining RTSP transports and their playing state.
    pub(crate) fn reset_media(&self) {
        self.stop_audio_encoder();
        let mut s = lock(&self.state);
        s.audio_payload_type = 0;
        s.audio_aac = false;
        s.audio_clock_scale = 0;
        s.is_hevc = false;
        s.video_ssrc = 0;
        s.audio_ssrc = 1;
        s.first_video_packet = true;
        s.first_audio_packet = true;
        s.sps_packet = None;
        s.pps_packet = None;
        s.video.reset = true;
        s.audio.reset = true;
    }

    pub(crate) fn set_backchannel_handler(&self, handler: BackchannelHandler) {
        lock(&self.state).on_backchannel_audio = Some(handler);
    }

    pub(crate) fn forward_backchannel(&self, packet: &Packet) {
        let handler = lock(&self.state).on_backchannel_audio.clone();
        if let Some(h) = handler {
            h(packet);
        }
    }

    pub(crate) fn add_udp_client(
        &self,
        session_id: &str,
        video_rtp_port: i64,
        audio_rtp_port: i64,
    ) -> Result<()> {
        let mut s = lock(&self.state);
        if let Some(client) = s.clients.get_mut(session_id) {
            client.video_rtp_port = video_rtp_port;
            client.audio_rtp_port = audio_rtp_port;
            if video_rtp_port > 0 && client.video_conn.is_none() {
                client.video_conn = dial_udp_localhost(video_rtp_port).ok();
            }
            if audio_rtp_port > 0 && client.audio_conn.is_none() {
                client.audio_conn = dial_udp_localhost(audio_rtp_port).ok();
            }
            return Ok(());
        }
        let mut client = RtpClient {
            playing_since: None,
            transport_mode: TransportMode::Udp,
            video_conn: None,
            audio_conn: None,
            video_rtp_port,
            audio_rtp_port,
            backchannel_client_port: 0,
            backchannel: None,
            tcp_conn: None,
            video_rtp_channel: None,
            audio_rtp_channel: 0,
            back_audio_rtp_channel: 0,
        };
        if video_rtp_port > 0 {
            client.video_conn = Some(
                dial_udp_localhost(video_rtp_port)
                    .map_err(|e| errorf!("failed to create video UDP connection: {}", e))?,
            );
        }
        if audio_rtp_port > 0 {
            client.audio_conn = Some(
                dial_udp_localhost(audio_rtp_port)
                    .map_err(|e| errorf!("failed to create audio UDP connection: {}", e))?,
            );
        }
        s.clients.insert(session_id.to_string(), client);
        trace!(
            "Added UDP RTP client {} (video port:{}, audio port:{})",
            session_id, video_rtp_port, audio_rtp_port
        );
        Ok(())
    }

    pub(crate) fn setup_udp_backchannel(
        self: &Arc<Self>,
        session_id: &str,
        client_port: i64,
    ) -> Result<u16> {
        let mut s = lock(&self.state);
        let client = s
            .clients
            .get_mut(session_id)
            .ok_or_else(|| errorf!("client {} not found", session_id))?;
        if client.transport_mode != TransportMode::Udp {
            return Err(errorf!("client {} is not using UDP transport", session_id));
        }
        client.backchannel_client_port = client_port;
        if let Some(b) = &client.backchannel {
            return Ok(b.server_port);
        }
        let pair = get_consecutive_udp_ports(10)
            .map_err(|e| errorf!("failed to allocate UDP ports for backchannel: {}", e))?;
        let closed = Arc::new(AtomicBool::new(false));
        client.backchannel = Some(UdpBackchannel {
            closed: closed.clone(),
            server_port: pair.rtp_port,
        });
        let forwarder = Arc::downgrade(self);
        let id = session_id.to_string();
        let rtp_closed = closed.clone();
        let rtp = pair.rtp;
        std::thread::spawn(move || handle_udp_backchannel_rtp(&id, &rtp, &rtp_closed, forwarder));
        let rtcp = pair.rtcp;
        std::thread::spawn(move || handle_udp_backchannel_rtcp(&rtcp, &closed));
        trace!(
            "Setup UDP backchannel for client {} (client ports:{}-{}, server ports:{}-{})",
            session_id,
            client_port,
            client_port + 1,
            pair.rtp_port,
            pair.rtcp_port
        );
        Ok(pair.rtp_port)
    }

    pub(crate) fn add_tcp_client(
        &self,
        session_id: &str,
        conn: Arc<dyn MediaConn>,
        video_rtp_channel: Option<u8>,
        audio_rtp_channel: u8,
        back_audio_rtp_channel: u8,
    ) -> Result<()> {
        let mut s = lock(&self.state);
        if let Some(c) = s.clients.get_mut(session_id) {
            trace!(
                "TCP client {} already exists, updating channels (video:{:?}->{:?}, audio:{}->{}, back:{}->{})",
                session_id,
                c.video_rtp_channel,
                video_rtp_channel,
                c.audio_rtp_channel,
                audio_rtp_channel,
                c.back_audio_rtp_channel,
                back_audio_rtp_channel
            );
            c.video_rtp_channel = video_rtp_channel;
            c.audio_rtp_channel = audio_rtp_channel;
            c.back_audio_rtp_channel = back_audio_rtp_channel;
            return Ok(());
        }
        s.clients.insert(
            session_id.to_string(),
            RtpClient {
                playing_since: None,
                transport_mode: TransportMode::Tcp,
                video_conn: None,
                audio_conn: None,
                video_rtp_port: 0,
                audio_rtp_port: 0,
                backchannel_client_port: 0,
                backchannel: None,
                tcp_conn: Some(conn),
                video_rtp_channel,
                audio_rtp_channel,
                back_audio_rtp_channel,
            },
        );
        trace!(
            "Added TCP RTP client {} (video channel:{:?}, audio channel:{}, back audio channel:{})",
            session_id, video_rtp_channel, audio_rtp_channel, back_audio_rtp_channel
        );
        Ok(())
    }

    pub(crate) fn remove_client(&self, session_id: &str) {
        let mut s = lock(&self.state);
        if let Some(mut client) = s.clients.remove(session_id) {
            if client.transport_mode == TransportMode::Udp {
                client.close_udp();
            }
            trace!("Removed RTP client {}", session_id);
        }
    }

    /// Only PLAY sessions expect video. Audio and RTSP keepalives must
    /// never mask a stalled video track.
    pub(super) fn video_idle_since(&self, started: Instant) -> Option<Instant> {
        let s = lock(&self.state);
        s.clients
            .values()
            .filter(|c| c.video_conn.is_some() || c.video_rtp_channel.is_some())
            .filter_map(|c| c.playing_since)
            .min()
            .map(|play| s.video.last_at.unwrap_or(started).max(started).max(play))
    }

    pub(crate) fn forward_video_packet(&self, packet: &Packet) {
        let mut s = lock(&self.state);
        if s.clients.is_empty() {
            return;
        }
        // Preserve camera frame timestamps across fragmented RTP packets.
        let mut packet = packet.clone();
        packet.header.payload_type = 96;

        if s.is_hevc {
            s.video.apply(&mut packet, 90000);
            s.forward_video_data(&packet);
            return;
        }
        let nal_type = get_nal_type(&packet);
        // Cache SPS (7), PPS (8), and STAP-A (24) which may contain both
        match nal_type {
            7 => s.sps_packet = Some(packet.clone()),
            8 => s.pps_packet = Some(packet.clone()),
            24 => s.cache_stap(&packet),
            _ => {}
        }
        // Before an IDR keyframe (5), inject cached SPS/PPS with the IDR's
        // timestamp and the next sequence numbers.
        if nal_type == 5
            && let (Some(sps), Some(pps)) = (s.sps_packet.clone(), s.pps_packet.clone())
        {
            for mut ps in [sps, pps] {
                ps.header.sequence_number = packet.header.sequence_number;
                ps.header.timestamp = packet.header.timestamp;
                ps.header.marker = false;
                s.video.apply(&mut ps, 90000);
                s.video.seq_off = s.video.seq_off.wrapping_add(1);
                s.forward_video_data(&ps);
            }
        }
        s.video.apply(&mut packet, 90000);
        s.forward_video_data(&packet);
    }

    pub(crate) fn forward_audio_packet(&self, packet: &Packet) {
        let (encoder, aac) = {
            let s = lock(&self.state);
            (s.audio_encoder.clone(), s.audio_aac)
        };
        if aac {
            if let Some(encoder) = encoder {
                encoder.write(packet);
            }
            return;
        }
        lock(&self.state).forward_audio_packet(packet);
    }

    pub(crate) fn stop_audio_encoder(&self) {
        let encoder = lock(&self.state).audio_encoder.take();
        if let Some(e) = encoder {
            e.close();
        }
    }

    pub(crate) fn stop(&self) {
        self.stop_audio_encoder();
        let ids: Vec<String> = {
            let mut s = lock(&self.state);
            s.video_ssrc = 0;
            s.audio_ssrc = 1;
            s.first_video_packet = true;
            s.first_audio_packet = true;
            s.clients.keys().cloned().collect()
        };
        for id in ids {
            self.remove_client(&id);
        }
        trace!("RTPForwarder stopped and all clients cleared");
    }

    #[cfg(test)]
    pub(crate) fn client_count(&self) -> usize {
        lock(&self.state).clients.len()
    }

    #[cfg(test)]
    pub(crate) fn is_playing(&self, id: &str) -> bool {
        lock(&self.state)
            .clients
            .get(id)
            .is_some_and(|c| c.playing_since.is_some())
    }

    pub(crate) fn play_client(&self, id: &str) {
        if let Some(c) = lock(&self.state).clients.get_mut(id) {
            c.playing_since.get_or_insert_with(Instant::now);
        }
    }
}

// std sockets cannot be closed from another thread; readers poll a flag.
const UDP_POLL: Duration = Duration::from_millis(250);

fn handle_udp_backchannel_rtp(
    session_id: &str,
    sock: &UdpSocket,
    closed: &AtomicBool,
    forwarder: std::sync::Weak<RtpForwarder>,
) {
    let _ = sock.set_read_timeout(Some(UDP_POLL));
    let mut buffer = [0u8; 1500];
    while !closed.load(Ordering::SeqCst) {
        let n = match sock.recv_from(&mut buffer) {
            Ok((n, _)) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => {
                error!(err = e; "Error reading UDP RTP backchannel for client {}", session_id);
                break;
            }
        };
        let Ok(packet) = Packet::unmarshal(&mut Bytes::copy_from_slice(&buffer[..n])) else {
            continue;
        };
        let Some(f) = forwarder.upgrade() else { break };
        f.forward_backchannel(&packet);
    }
}

fn handle_udp_backchannel_rtcp(sock: &UdpSocket, closed: &AtomicBool) {
    let _ = sock.set_read_timeout(Some(UDP_POLL));
    let mut buffer = [0u8; 1500];
    while !closed.load(Ordering::SeqCst) {
        match sock.recv_from(&mut buffer) {
            Ok(_) => {} // Simply discard RTCP packets
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// captureConn: records everything written.
    #[derive(Default)]
    pub(crate) struct CaptureConn(pub(crate) Mutex<Vec<u8>>);

    impl MediaConn for CaptureConn {
        fn write_media(&self, data: &[u8]) -> io::Result<()> {
            lock(&self.0).extend_from_slice(data);
            Ok(())
        }
        fn close(&self) {}
    }

    impl CaptureConn {
        pub(crate) fn take(&self) -> Vec<u8> {
            std::mem::take(&mut *lock(&self.0))
        }
    }

    pub(crate) fn pkt(seq: u16, ts: u32, ssrc: u32, payload: &[u8]) -> Packet {
        let mut p = Packet::default();
        p.header.version = 2;
        p.header.sequence_number = seq;
        p.header.timestamp = ts;
        p.header.ssrc = ssrc;
        p.payload = Bytes::copy_from_slice(payload);
        p
    }

    fn unmarshal_interleaved(b: &[u8]) -> Packet {
        assert!(b.len() >= 4 && b[0] == b'$', "missing interleaved RTP");
        Packet::unmarshal(&mut Bytes::copy_from_slice(&b[4..])).unwrap()
    }

    fn tcp_forwarder() -> (Arc<RtpForwarder>, Arc<CaptureConn>) {
        let f = RtpForwarder::new();
        let c = Arc::new(CaptureConn::default());
        f.add_tcp_client("test", c.clone(), Some(0), 2, 4).unwrap();
        (f, c)
    }

    #[test]
    fn bm04_rtp_waits_for_play_and_preserves_frame_timing() {
        let (f, c) = tcp_forwarder();
        lock(&f.state).is_hevc = true;
        let mut p = pkt(50, 123456, 10, &[0x62, 1, 0x81, 0xaa]);
        p.header.payload_type = 108;
        f.forward_video_packet(&p);
        assert!(c.take().is_empty(), "RTP sent before PLAY");
        f.play_client("test");
        for i in 0..2u16 {
            p.header.sequence_number = 50 + i;
            f.forward_video_packet(&p);
            let got = unmarshal_interleaved(&c.take());
            assert_eq!(got.header.timestamp, 123456);
            assert_eq!(got.header.sequence_number, p.header.sequence_number);
            assert_eq!(got.header.payload_type, 96);
            assert_eq!(p.header.payload_type, 108, "mutated source packet");
        }
    }

    #[test]
    fn copy_audio_clock_matches_samples() {
        for (name, scale, aac) in [
            ("BM04", 2u32, false),
            ("legacy8k", 1, false),
            ("AACAlreadyScaled", 2, true),
        ] {
            let (f, c) = tcp_forwarder();
            {
                let mut s = lock(&f.state);
                s.audio_clock_scale = scale;
                s.audio_aac = aac;
            }
            f.play_client("test");
            let mut prev = 0u32;
            // Cross the 32-bit source timestamp boundary.
            for i in 0..3u32 {
                let stamp = 0xffffff80u32.wrapping_add(i * 128);
                let p = pkt(i as u16, stamp, 42, &[0xd5; 256]);
                lock(&f.state).forward_audio_packet(&p);
                let got = unmarshal_interleaved(&c.take());
                let want_delta = if aac { 128 } else { 128 * scale };
                if i > 0 {
                    assert_eq!(
                        got.header.timestamp.wrapping_sub(prev),
                        want_delta,
                        "{name}"
                    );
                }
                assert_eq!(got.payload, p.payload, "{name}");
                assert_eq!(p.header.timestamp, stamp);
                assert_eq!(got.header.sequence_number, p.header.sequence_number);
                assert_eq!(got.header.ssrc, p.header.ssrc);
                prev = got.header.timestamp;
            }
        }
    }

    #[test]
    fn video_timeout_starts_at_play_and_ignores_audio_only_clients() {
        let (f, _) = tcp_forwarder();
        let started = Instant::now() - Duration::from_secs(30);
        f.add_udp_client("audio", 0, 5004).unwrap();
        f.play_client("audio");
        let audio = Arc::new(CaptureConn::default());
        f.add_tcp_client("audio-tcp", audio.clone(), None, 0, 2)
            .unwrap();
        f.play_client("audio-tcp");
        assert_eq!(f.video_idle_since(started), None);
        let before_play = Instant::now();
        f.play_client("test");
        let play = f.video_idle_since(started).unwrap();
        assert!(play >= before_play);
        f.play_client("test");
        assert_eq!(f.video_idle_since(started), Some(play));
        f.forward_video_packet(&pkt(1, 0, 42, &[0x65]));
        assert!(f.video_idle_since(started).unwrap() >= play);
        assert!(audio.take().is_empty());
    }

    #[test]
    fn rtp_continues_across_camera_reconnect() {
        let (f, c) = tcp_forwarder();
        lock(&f.state).is_hevc = true;
        f.play_client("test");
        let send = |seq, ts, ssrc| {
            f.forward_video_packet(&pkt(seq, ts, ssrc, &[1]));
            unmarshal_interleaved(&c.take())
        };
        let before = send(40000, 900000, 7);
        f.reset_media();
        lock(&f.state).is_hevc = true;
        let after = send(12, 3000, 99);
        let next = send(13, 6000, 99);
        assert_eq!(after.header.ssrc, 7);
        assert_eq!(after.header.sequence_number, 40001);
        assert!((after.header.timestamp.wrapping_sub(before.header.timestamp) as i32) >= 0);
        assert_eq!(next.header.sequence_number, 40002);
        assert_eq!(
            next.header.timestamp.wrapping_sub(after.header.timestamp),
            3000
        );
    }

    #[test]
    fn late_frames_after_reconnect_do_not_fall_behind_wall_clock() {
        let (f, c) = tcp_forwarder();
        lock(&f.state).is_hevc = true;
        f.play_client("test");
        let send = |seq, ts| {
            f.forward_video_packet(&pkt(seq, ts, 7, &[1]));
            unmarshal_interleaved(&c.take()).header.timestamp
        };
        send(1, 0);
        f.reset_media();
        lock(&f.state).is_hevc = true;
        let first = send(10, 5000);
        let frag = send(11, 5000);
        std::thread::sleep(Duration::from_millis(300));
        // The camera's clock says 10 ms passed; 300 ms really did.
        let late = send(12, 5900);
        let next = send(13, 6800);
        assert_eq!(frag, first, "fragments of one frame keep their timestamp");
        assert!(
            late.wrapping_sub(first) >= 27000,
            "{}",
            late.wrapping_sub(first)
        );
        assert_eq!(next.wrapping_sub(late), 900);
    }

    #[test]
    fn injected_parameter_sets_get_fresh_sequence_numbers() {
        let (f, c) = tcp_forwarder();
        f.play_client("test");
        for (i, nal) in [0x67u8, 0x68, 0x65].into_iter().enumerate() {
            f.forward_video_packet(&pkt(100 + i as u16, 5000, 1, &[nal, 0]));
        }
        let all = c.take();
        let mut b = &all[..];
        let mut seqs = Vec::new();
        while b.len() >= 4 {
            let n = (usize::from(b[2]) << 8) | usize::from(b[3]);
            seqs.push(unmarshal_interleaved(&b[..4 + n]).header.sequence_number);
            b = &b[4 + n..];
        }
        assert_eq!(seqs.len(), 5, "{seqs:?}");
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
    }

    // Byte output recorded from the Go forwarder (scratch golden_test.go).
    #[test]
    fn golden_stap_injection_and_audio_bytes() {
        let (f, c) = tcp_forwarder();
        f.play_client("test");
        let mk = |seq, ts, marker, payload: &[u8]| {
            let mut p = pkt(seq, ts, 0x11223344, payload);
            p.header.payload_type = 100;
            p.header.marker = marker;
            p
        };
        f.forward_video_packet(&mk(
            100,
            5000,
            false,
            &[0x18, 0x00, 0x02, 0x67, 0x42, 0x00, 0x02, 0x68, 0xce],
        ));
        f.forward_video_packet(&mk(101, 5000, false, &[0x7c, 0x85, 0xaa]));
        f.forward_video_packet(&mk(102, 5000, true, &[0x7c, 0x45, 0xbb]));
        f.forward_video_packet(&mk(103, 8000, true, &[0x41, 0x9a]));
        assert_eq!(
            hex::encode(c.take()),
            "240000158060006400001388112233441800026742000268ce240000158060006500001388112233441800026742000268ce240000158060006600001388112233441800026742000268ce2400000f8060006700001388112233447c85aa2400000f80e0006800001388112233447c45bb2400000e80e0006900001f4011223344419a"
        );
        {
            let mut s = lock(&f.state);
            s.audio_payload_type = 98;
            s.audio_clock_scale = 2;
        }
        let mut a = pkt(9, 1000, 5, &[0xd5, 0xd5]);
        a.header.payload_type = 8;
        lock(&f.state).forward_audio_packet(&a);
        assert_eq!(
            hex::encode(c.take()),
            "2402000e80620009000007d000000005d5d5"
        );
    }

    #[test]
    fn udp_client_receives_after_play() {
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        viewer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let port = i64::from(viewer.local_addr().unwrap().port());
        let f = RtpForwarder::new();
        f.add_udp_client("u", port, 0).unwrap();
        f.play_client("u");
        lock(&f.state).is_hevc = true;
        f.forward_video_packet(&pkt(1, 2, 3, &[9]));
        let mut buf = [0u8; 64];
        let n = viewer.recv(&mut buf).unwrap();
        let got = Packet::unmarshal(&mut Bytes::copy_from_slice(&buf[..n])).unwrap();
        assert_eq!(got.payload.as_ref(), &[9]);
        assert_eq!(f.setup_udp_backchannel("u", 5000).unwrap() % 2, 0);
        f.remove_client("u");
        assert_eq!(f.client_count(), 0);
    }
}
