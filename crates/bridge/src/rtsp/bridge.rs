//! Port of bridge.go: one camera-facing WebRTC session signalled over MQTT,
//! feeding the RTP forwarder.
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage as DcMessage;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::bundle_policy::RTCBundlePolicy;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};
use webrtc::track::track_remote::TrackRemote;
use webrtc::util::Unmarshal;

use super::access::copy_audio_description;
use super::audio_encoder::new_audio_encoder_at_rate;
use super::forwarder::RtpForwarder;
use super::mqtt_manager::mobile_mqtt_config;
use crate::error::{Error, Result};
use crate::storage::CameraInfo;
use crate::tuya::{
    AnswerFrame, CandidateFrame, DataChannelMessage, MobileSdkClient, MqttCameraClient, MqttClient,
    RecvMessage, Skill, WebRtcConfig, get_stream_type, go_json, is_hevc, parse_skill,
};
use crate::utils::{Waiter, lock};
use crate::webrtc as wrtc;

type ErrorHandler = Arc<dyn Fn(Error) + Send + Sync>;

#[derive(Default, Clone)]
pub(crate) struct BridgeConfig {
    /// Talkback offers the camera two-way audio. Off by default: a sendrecv
    /// audio offer makes the camera take the speaker and stop a playing
    /// lullaby (issue #72).
    pub(crate) talkback: bool,
    pub(crate) audio_format: String,
    pub(crate) ffmpeg_path: String,
}

#[derive(Default)]
struct Signalling {
    answer_received: bool,
    pending_candidates: Vec<RTCIceCandidateInit>,
}

pub(crate) struct WebRtcBridge {
    camera: CameraInfo,
    resolution: String,
    pub(crate) config: BridgeConfig,
    mobile_client: Option<Arc<MobileSdkClient>>,
    mqtt_client: Mutex<Option<Arc<MqttClient>>>,
    pub(crate) rtp_forwarder: Arc<RtpForwarder>,

    /// Serializes Start and stop like the Go bridge mutex.
    op: Mutex<()>,
    connected: AtomicBool,
    owns_client: AtomicBool,
    stream_type: AtomicI64,
    is_hevc: AtomicBool,
    peer_connection: Mutex<Option<Arc<RTCPeerConnection>>>,
    data_channel: Mutex<Option<Arc<RTCDataChannel>>>,
    camera_client: Mutex<Option<Arc<MqttCameraClient>>>,
    signalling: Mutex<Signalling>,
    waiter: Waiter,
    cancelled: Arc<AtomicBool>,
    backchannel: Mutex<Option<Arc<TrackLocalStaticRTP>>>,
    on_error: Mutex<Option<ErrorHandler>>,
}

impl WebRtcBridge {
    pub(crate) fn new(
        camera: &CameraInfo,
        resolution: &str,
        config: BridgeConfig,
        mobile_client: Option<Arc<MobileSdkClient>>,
        forwarder: Arc<RtpForwarder>,
    ) -> Arc<Self> {
        let bridge = Arc::new(WebRtcBridge {
            camera: camera.clone(),
            resolution: resolution.to_string(),
            config,
            mobile_client,
            mqtt_client: Mutex::new(None),
            rtp_forwarder: forwarder,
            op: Mutex::new(()),
            connected: AtomicBool::new(false),
            owns_client: AtomicBool::new(false),
            stream_type: AtomicI64::new(0),
            is_hevc: AtomicBool::new(false),
            peer_connection: Mutex::new(None),
            data_channel: Mutex::new(None),
            camera_client: Mutex::new(None),
            signalling: Mutex::new(Signalling::default()),
            waiter: Waiter::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            backchannel: Mutex::new(None),
            on_error: Mutex::new(None),
        });
        let weak = Arc::downgrade(&bridge);
        bridge
            .rtp_forwarder
            .set_backchannel_handler(Arc::new(move |p: &Packet| {
                if let Some(b) = weak.upgrade() {
                    b.forward_backchannel_audio_packet(p);
                }
            }));
        bridge
    }

    pub(crate) fn set_mqtt_client(&self, client: Arc<MqttClient>) {
        *lock(&self.mqtt_client) = Some(client);
    }

    pub(crate) fn set_on_error(&self, handler: Option<ErrorHandler>) {
        *lock(&self.on_error) = handler;
    }

    #[cfg(test)]
    pub(crate) fn has_on_error(&self) -> bool {
        lock(&self.on_error).is_some()
    }

    fn pc(&self) -> Option<Arc<RTCPeerConnection>> {
        lock(&self.peer_connection).clone()
    }

    fn camera_client(&self) -> Option<Arc<MqttCameraClient>> {
        lock(&self.camera_client).clone()
    }

    pub(crate) fn start(self: &Arc<Self>) -> Result<()> {
        let _op = lock(&self.op);
        if self.connected.load(Ordering::SeqCst) {
            return Err(errorf!("bridge already connected"));
        }
        info!(
            "Starting WebRTC bridge for camera: {}",
            self.camera.device_name
        );
        let result = self.start_locked();
        if self.config.audio_format == "aac" && !self.connected.load(Ordering::SeqCst) {
            self.rtp_forwarder.stop_audio_encoder();
        }
        result
    }

    fn start_locked(self: &Arc<Self>) -> Result<()> {
        // The Go bridge's legacy web-portal path is only used by the `rtsp`
        // command; `direct` always supplies the mobile client.
        let Some(mc) = self.mobile_client.clone() else {
            return Err(errorf!("failed to create HTTP client"));
        };
        info!("Using Tuya Mobile SDK API");
        let (device_id, device_name) = (&self.camera.device_id, &self.camera.device_name);
        if let Err(e) = mc.p2p_pre_link(device_id) {
            warn!(err = e; "P2P pre-link failed for camera {} (non-fatal, but the WebRTC config may be refused)", device_name);
        }
        let config = mc.get_webrtc_config(device_id).map_err(|e| {
            errorf!(
                "failed to get WebRTC config for camera {} (id {}): {}",
                device_name,
                device_id,
                e
            )
        })?;
        if let Err(e) = mc.rtc_session_init(device_id) {
            warn!(err = e; "RTC session init failed (non-fatal)");
        }
        if lock(&self.mqtt_client).is_none() {
            // No pre-set MQTT client: create one (fallback for non-managed mode).
            let user_info = mc
                .get_user_info()
                .map_err(|e| errorf!("failed to get user info: {}", e))?;
            let client = MqttClient::new_mobile(&mobile_mqtt_config(
                &mc,
                &user_info.domain.mobile_mqtts_url,
            ))
            .map_err(|e| errorf!("failed to connect to MQTT: {}", e))?;
            *lock(&self.mqtt_client) = Some(client.clone());
            client
                .connected
                .wait()
                .map_err(|e| errorf!("MQTT connection failed: {}", e))?;
            self.owns_client.store(true, Ordering::SeqCst);
        }

        // Parse skill information (may be empty for direct mode)
        let mut skill = Skill::default();
        if !config.skill.is_empty() {
            match parse_skill(&config.skill) {
                Ok(s) => skill = s.unwrap_or_default(),
                Err(e) => warn!(err = e; "Could not parse skill, using defaults"),
            }
        }
        let stream_type = get_stream_type(Some(&skill), &self.resolution);
        let hevc = is_hevc(Some(&skill), stream_type);
        self.stream_type.store(stream_type, Ordering::SeqCst);
        self.is_hevc.store(hevc, Ordering::SeqCst);
        {
            let (payload, rate, _) = copy_audio_description(Some(&skill));
            let mut f = lock(&self.rtp_forwarder.state);
            f.is_hevc = hevc;
            f.audio_payload_type = payload;
            f.audio_clock_scale = rate / 8000;
        }
        if self.config.audio_format == "aac" {
            self.start_aac_encoder(&skill)?;
        }

        info!(
            "Stream settings - Resolution: {}, Type: {}, HEVC: {}",
            self.resolution, stream_type, hevc
        );
        // Triage aid for models that answer an offer with a disconnect
        // (issue #59). No auth token or credential is logged.
        debug!(
            "Camera capabilities for {}: skill={:?} ice_servers={} requesting mode=webrtc stream_type={}",
            device_name,
            config.skill,
            config.p2p_config.ices.len(),
            stream_type
        );

        self.setup_peer_connection(&config)
            .map_err(|e| errorf!("failed to setup peer connection: {}", e))?;
        self.setup_mqtt_camera_client(&config)?;
        self.create_and_send_offer()
            .map_err(|e| errorf!("failed to create offer: {}", e))?;
        self.waiter
            .wait()
            .map_err(|e| errorf!("failed to establish connection: {}", e))?;

        self.connected.store(true, Ordering::SeqCst);
        info!(
            "WebRTC bridge started successfully for camera: {}",
            device_name
        );
        Ok(())
    }

    fn start_aac_encoder(self: &Arc<Self>, skill: &Skill) -> Result<()> {
        let Some(audio) = skill
            .audios
            .first()
            .filter(|a| a.codec_type == 105 || a.codec_type == 106)
        else {
            return Err(errorf!(
                "AAC conversion requires an advertised G.711 PCMA or PCMU audio track"
            ));
        };
        let input_rate = if audio.sample_rate == 0 {
            8000
        } else {
            audio.sample_rate
        };
        let forwarder = Arc::downgrade(&self.rtp_forwarder);
        let encoder = new_audio_encoder_at_rate(
            &self.config.ffmpeg_path,
            audio.codec_type == 106,
            usize::try_from(input_rate).unwrap_or(0),
            Arc::new(move |p: &Packet| {
                if let Some(f) = forwarder.upgrade() {
                    lock(&f.state).forward_audio_packet(p);
                }
            }),
        )
        .map_err(|e| errorf!("cannot start AAC audio encoder: {}", e))?;
        {
            let mut f = lock(&self.rtp_forwarder.state);
            f.audio_encoder = Some(encoder.clone());
            f.audio_payload_type = 97;
            f.audio_aac = true;
        }
        let bridge = Arc::downgrade(self);
        std::thread::spawn(move || {
            if let Some(err) = encoder.wait_done() {
                error!(err = err; "AAC audio encoder failed");
                if let Some(b) = bridge.upgrade() {
                    b.handle_error(err);
                }
            }
        });
        Ok(())
    }

    pub(crate) fn stop(&self) {
        self.stop_with(false);
    }

    /// stopPreservingClients tears down only the camera-facing session; the
    /// forwarder keeps the RTSP transports for the replacement bridge.
    pub(crate) fn stop_preserving_clients(&self) {
        self.stop_with(true);
    }

    fn stop_with(&self, preserve_clients: bool) {
        let _op = lock(&self.op);
        let was_connected = self.connected.swap(false, Ordering::SeqCst);
        if was_connected {
            info!(
                "Stopping WebRTC bridge for camera: {}",
                self.camera.device_name
            );
        }
        self.cancelled.store(true, Ordering::SeqCst);
        let camera_client = self.camera_client();
        if let Some(cc) = &camera_client {
            let _ = crate::block_on(cc.send_disconnect());
        }
        if let Some(pc) = self.pc() {
            let _ = crate::block_on(pc.close());
        }
        let mqtt = lock(&self.mqtt_client).clone();
        if let (Some(m), Some(cc)) = (&mqtt, &camera_client) {
            m.remove_camera_client(&cc.session_id);
        }
        if self.owns_client.load(Ordering::SeqCst)
            && let Some(m) = &mqtt
        {
            m.stop();
        }
        if preserve_clients {
            self.rtp_forwarder.reset_media();
        } else {
            self.rtp_forwarder.stop();
        }
        if was_connected {
            info!(
                "WebRTC bridge stopped for camera: {}",
                self.camera.device_name
            );
        }
    }

    fn forward_backchannel_audio_packet(&self, packet: &Packet) {
        let track = lock(&self.backchannel).clone();
        if let Some(t) = track {
            let _ = crate::block_on(t.write_rtp(packet));
        }
    }

    fn setup_peer_connection(self: &Arc<Self>, config: &WebRtcConfig) -> Result<()> {
        let conf = RTCConfiguration {
            ice_servers: wrtc::ice_servers(&config.p2p_config.ices),
            ice_transport_policy: RTCIceTransportPolicy::All,
            bundle_policy: RTCBundlePolicy::MaxBundle,
            ..Default::default()
        };
        let api = wrtc::new_api().map_err(|e| errorf!("failed to create WebRTC API: {}", e))?;
        let pc = Arc::new(
            crate::block_on(api.new_peer_connection(conf))?
                .map_err(|e| errorf!("failed to create peer connection: {}", e))?,
        );
        *lock(&self.peer_connection) = Some(pc.clone());
        let hevc = self.is_hevc.load(Ordering::SeqCst);

        // On HEVC, use DataChannel to receive video/audio
        if hevc {
            let dc = crate::block_on(pc.create_data_channel(
                "fmp4Stream",
                Some(RTCDataChannelInit {
                    max_retransmits: Some(5),
                    ordered: Some(true),
                    ..Default::default()
                }),
            ))??;
            *lock(&self.data_channel) = Some(dc.clone());

            let weak = Arc::downgrade(self);
            dc.on_message(Box::new(move |msg: DcMessage| {
                let weak = weak.clone();
                Box::pin(async move {
                    if let Some(b) = weak.upgrade() {
                        b.on_data_channel_message(msg).await;
                    }
                })
            }));
            let weak = Arc::downgrade(self);
            dc.on_error(Box::new(move |err| {
                if let Some(b) = weak.upgrade() {
                    b.handle_error(err.into());
                }
                Box::pin(async {})
            }));
            let weak = Arc::downgrade(self);
            dc.on_close(Box::new(move || {
                if let Some(b) = weak.upgrade() {
                    b.handle_error(errorf!("datachannel: closed"));
                }
                Box::pin(async {})
            }));
            let weak = Arc::downgrade(self);
            dc.on_open(Box::new(move || {
                Box::pin(async move {
                    let Some(b) = weak.upgrade() else { return };
                    let request = DataChannelMessage {
                        typ: "codec".into(),
                        msg: String::new(),
                    };
                    if let Err(e) = b.send_message_to_data_channel(&request).await {
                        b.handle_error(errorf!("failed to send codec request: {}", e));
                    }
                })
            }));
        }

        let weak = Arc::downgrade(self);
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let weak = weak.clone();
            Box::pin(async move {
                let Some(b) = weak.upgrade() else { return };
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    b.handle_error(errorf!("WebRTC connection failed/closed"));
                }
                if state == RTCPeerConnectionState::Connected {
                    info!("WebRTC connection established");
                    if !b.is_hevc.load(Ordering::SeqCst) && b.resolution == "hd" {
                        if let Some(cc) = b.camera_client() {
                            let _ = cc.send_resolution(0).await;
                        }
                        b.waiter.done(None);
                    }
                }
            })
        }));

        let weak = Arc::downgrade(self);
        pc.on_track(Box::new(move |track, _receiver, transceiver| {
            let weak = weak.clone();
            Box::pin(async move {
                let Some(b) = weak.upgrade() else { return };
                let codec = track.codec();
                trace!(
                    "Received track: {}, PayloadType: {}",
                    codec.capability.mime_type, codec.payload_type
                );
                match track.kind() {
                    RTPCodecType::Video => {
                        if !b.is_hevc.load(Ordering::SeqCst) {
                            b.spawn_track_reader(track, true);
                        }
                    }
                    RTPCodecType::Audio => {
                        if matches!(
                            transceiver.direction(),
                            RTCRtpTransceiverDirection::Sendrecv
                                | RTCRtpTransceiverDirection::Sendonly
                        ) {
                            let local = Arc::new(TrackLocalStaticRTP::new(
                                RTCRtpCodecCapability {
                                    mime_type: codec.capability.mime_type.clone(),
                                    ..Default::default()
                                },
                                "audio-backchannel".to_string(),
                                "pion".to_string(),
                            ));
                            let as_local: Arc<dyn TrackLocal + Send + Sync> = local.clone();
                            let _ = transceiver
                                .sender()
                                .await
                                .replace_track(Some(as_local))
                                .await;
                            *lock(&b.backchannel) = Some(local);
                            trace!("Setup backchannel track");
                        }
                        b.spawn_track_reader(track, false);
                    }
                    _ => {}
                }
            })
        }));
        Ok(())
    }

    /// handleVideoTrack / handleAudioTrack: read RTP until the track closes.
    fn spawn_track_reader(&self, track: Arc<TrackRemote>, video: bool) {
        let forwarder = self.rtp_forwarder.clone();
        let cancelled = self.cancelled.clone();
        let kind = if video { "video" } else { "audio" };
        std::thread::spawn(move || {
            trace!("Starting {} track handler", kind);
            loop {
                if cancelled.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(result) = crate::block_on(track.read_rtp()) else {
                    return;
                };
                match result {
                    Ok((packet, _)) => {
                        if video {
                            forwarder.forward_video_packet(&packet);
                        } else {
                            forwarder.forward_audio_packet(&packet);
                        }
                    }
                    Err(e) => {
                        let text = e.to_string();
                        if text.contains("closed")
                            || text.contains("EOF")
                            || text.contains("use of closed network connection")
                        {
                            return;
                        }
                        warn!(err = e; "Unexpected error reading {} RTP packet", kind);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        });
    }

    async fn on_data_channel_message(&self, msg: DcMessage) {
        if msg.is_string {
            match self.probe(&msg.data).await {
                Err(e) => self.handle_error(e),
                Ok(true) => self.waiter.done(None),
                Ok(false) => {}
            }
            return;
        }
        let Ok(packet) = Packet::unmarshal(&mut msg.data.clone()) else {
            return; // skip
        };
        let (video_ssrc, audio_ssrc) = {
            let s = lock(&self.rtp_forwarder.state);
            (s.video_ssrc, s.audio_ssrc)
        };
        let forwarder = &self.rtp_forwarder;
        // A stalled viewer write may block for up to a second.
        tokio::task::block_in_place(|| {
            if packet.header.ssrc == video_ssrc {
                forwarder.forward_video_packet(&packet);
            } else if packet.header.ssrc == audio_ssrc {
                forwarder.forward_audio_packet(&packet);
            }
        });
    }

    async fn probe(&self, data: &[u8]) -> Result<bool> {
        let message: DataChannelMessage = serde_json::from_slice(data)?;
        match message.typ.as_str() {
            "codec" => {
                let request = DataChannelMessage {
                    typ: "start".into(),
                    msg: "frame".into(),
                };
                self.send_message_to_data_channel(&request).await?;
            }
            "recv" => {
                let recv: RecvMessage = serde_json::from_str(&message.msg)?;
                {
                    let mut s = lock(&self.rtp_forwarder.state);
                    s.video_ssrc = recv.video.ssrc;
                    s.audio_ssrc = recv.audio.ssrc;
                }
                let complete = DataChannelMessage {
                    typ: "complete".into(),
                    msg: String::new(),
                };
                self.send_message_to_data_channel(&complete).await?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    async fn send_message_to_data_channel(&self, message: &DataChannelMessage) -> Result<()> {
        let dc = lock(&self.data_channel).clone();
        if let Some(dc) = dc {
            dc.send(&Bytes::from(go_json(message)?)).await?;
        }
        Ok(())
    }

    fn setup_mqtt_camera_client(self: &Arc<Self>, config: &WebRtcConfig) -> Result<()> {
        let Some(mqtt) = lock(&self.mqtt_client).clone() else {
            return Err(errorf!("mqtt client is closed, send mqtt message fail"));
        };
        let cc = Arc::new(MqttCameraClient::new(
            mqtt.clone(),
            &self.camera.device_id,
            config,
        ));
        mqtt.add_camera_client(&cc.session_id, cc.clone());
        *lock(&self.signalling) = Signalling::default();

        let weak: Weak<Self> = Arc::downgrade(self);
        let w = weak.clone();
        *lock(&cc.handle_answer) = Some(Arc::new(move |answer: AnswerFrame| {
            if let Some(b) = w.upgrade() {
                b.on_answer(answer);
            }
        }));
        let w = weak.clone();
        *lock(&cc.handle_candidate) = Some(Arc::new(move |c: CandidateFrame| {
            if let Some(b) = w.upgrade() {
                b.on_candidate(c);
            }
        }));
        let w = weak.clone();
        *lock(&cc.handle_error) = Some(Arc::new(move |err: Error| {
            if let Some(b) = w.upgrade() {
                b.handle_error(err);
            }
        }));
        *lock(&cc.handle_disconnect) = Some(Arc::new(move |()| {
            if let Some(b) = weak.upgrade() {
                b.handle_error(errorf!("camera client disconnected"));
                b.connected.store(false, Ordering::SeqCst);
            }
        }));
        *lock(&self.camera_client) = Some(cc);
        Ok(())
    }

    fn on_answer(&self, answer: AnswerFrame) {
        trace!("Received WebRTC answer");
        let Some(pc) = self.pc() else { return };
        let result = crate::block_on(async {
            pc.set_remote_description(RTCSessionDescription::pranswer(answer.sdp.clone())?)
                .await?;
            wrtc::set_answer(&pc, &answer.sdp).await
        })
        .and_then(|r| r);
        if let Err(e) = result {
            self.handle_error(e);
            return;
        }
        // Flush any ICE candidates that arrived before the answer
        let pending = {
            let mut s = lock(&self.signalling);
            s.answer_received = true;
            std::mem::take(&mut s.pending_candidates)
        };
        for c in pending {
            if let Err(e) =
                crate::block_on(pc.add_ice_candidate(c)).and_then(|r| r.map_err(Error::from))
            {
                warn!(err = e; "Failed to add buffered ICE candidate");
            }
        }
    }

    fn on_candidate(&self, candidate: CandidateFrame) {
        let mut c = candidate.candidate.trim().to_string();
        if c.is_empty() {
            return;
        }
        if let Some(rest) = c.strip_prefix("a=") {
            c = rest.to_string();
        }
        if !c.ends_with("\r\n") && !c.ends_with('\n') {
            c.push_str("\r\n");
        }
        let c = c.trim().to_string();
        let ice = RTCIceCandidateInit {
            candidate: c.clone(),
            ..Default::default()
        };
        {
            let mut s = lock(&self.signalling);
            if !s.answer_received {
                trace!("Buffering ICE candidate (answer not yet received): {}", c);
                s.pending_candidates.push(ice);
                return;
            }
        }
        trace!("Adding ICE candidate: {}", c);
        let Some(pc) = self.pc() else { return };
        if let Err(e) =
            crate::block_on(pc.add_ice_candidate(ice)).and_then(|r| r.map_err(Error::from))
        {
            warn!(err = e; "Failed to add ICE candidate");
        }
    }

    fn create_and_send_offer(self: &Arc<Self>) -> Result<()> {
        let pc = self.pc().ok_or_else(|| errorf!("no peer connection"))?;
        let weak = Arc::downgrade(self);
        pc.on_ice_candidate(Box::new(move |candidate| {
            let weak = weak.clone();
            Box::pin(async move {
                let (Some(candidate), Some(b)) = (candidate, weak.upgrade()) else {
                    return;
                };
                let Ok(init) = candidate.to_json() else {
                    return;
                };
                trace!("Generated ICE candidate: {}", init.candidate);
                if let Some(cc) = b.camera_client()
                    && let Err(e) = cc.send_candidate(&format!("a={}", init.candidate)).await
                {
                    error!(err = e; "Error sending ICE candidate");
                }
            })
        }));

        let audio_direction = if self.config.talkback {
            wrtc::DIRECTION_SENDRECV
        } else {
            wrtc::DIRECTION_RECVONLY
        };
        let offer = crate::block_on(wrtc::create_offer(
            &pc,
            &[
                (RTPCodecType::Audio, audio_direction),
                (RTPCodecType::Video, wrtc::DIRECTION_RECVONLY),
            ],
        ))?
        .map_err(|e| errorf!("failed to create offer: {}", e))?;
        // Remove extmap lines to reduce payload size (device limitation)
        let offer = remove_extmap_lines(&offer);
        trace!("Sending WebRTC offer");
        let cc = self
            .camera_client()
            .ok_or_else(|| errorf!("no camera client"))?;
        crate::block_on(cc.send_offer(
            &offer,
            &self.resolution,
            self.stream_type.load(Ordering::SeqCst),
            self.is_hevc.load(Ordering::SeqCst),
        ))?
        .map_err(|e| errorf!("failed to send offer: {}", e))
    }

    /// handleError: release Start and notify the stream. The handler runs on
    /// its own thread because it may take the stream lock held by Start.
    fn handle_error(&self, err: Error) {
        let handler = lock(&self.on_error).clone();
        if let Some(h) = handler {
            self.waiter.done(Some(err.clone()));
            std::thread::spawn(move || h(err));
        }
    }
}

/// regexp `\r\na=extmap[^\r\n]*` replaced with "".
fn remove_extmap_lines(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    let mut rest = sdp;
    while let Some(i) = rest.find("\r\na=extmap") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        let end = tail.find(['\r', '\n']).unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extmap_lines_removed() {
        let sdp =
            "v=0\r\na=extmap:1 urn:x\r\na=extmap:2 urn:y\r\na=recvonly\r\na=extmap-allow-mixed\r\n";
        assert_eq!(remove_extmap_lines(sdp), "v=0\r\na=recvonly\r\n");
    }
}
