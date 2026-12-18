//! Port of pkg/rtsp/server.go: the RTSP server, per-camera streams with
//! delayed shutdown and bridge recovery, and client bookkeeping.
mod access;
mod audio_encoder;
mod bridge;
mod forwarder;
mod gourl;
mod mqtt_manager;
mod protocol;

use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use bridge::{BridgeConfig, WebRtcBridge};
use forwarder::{MediaConn, RtpForwarder, TransportMode};
use mqtt_manager::MqttManager;
use protocol::{extract_camera_path, generate_session_id, parse_rtsp_request, send_rtsp_response};

use crate::error::{Error, Result};
use crate::storage::{CameraInfo, StorageManager, UserSession};
use crate::tuya::{MobileSdkClient, parse_skill};
use crate::utils::{Timer, lock};

/// A viewer's TCP connection; writes are serialized like Go's net.Conn.
pub(crate) struct RtspConn {
    stream: TcpStream,
    write_lock: Mutex<()>,
}

impl RtspConn {
    fn new(stream: TcpStream) -> Self {
        RtspConn {
            stream,
            write_lock: Mutex::new(()),
        }
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let _guard = lock(&self.write_lock);
        (&self.stream).write_all(data)
    }
}

impl MediaConn for RtspConn {
    /// A stalled viewer must not block other media clients for more than a second.
    fn write_media(&self, data: &[u8]) -> io::Result<()> {
        let _guard = lock(&self.write_lock);
        self.stream
            .set_write_timeout(Some(Duration::from_secs(1)))?;
        let result = (&self.stream).write_all(data);
        let _ = self.stream.set_write_timeout(None);
        result
    }

    fn close(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Debug)]
pub(crate) struct ClientTransport {
    mode: TransportMode,
    video_rtp_port: i64,
    video_rtcp_port: i64,
    audio_rtp_port: i64,
    audio_rtcp_port: i64,
    back_audio_rtp_port: i64,
    back_audio_rtcp_port: i64,
    video_rtp_channel: Option<u8>,
    video_rtcp_channel: u8,
    audio_rtp_channel: u8,
    audio_rtcp_channel: u8,
    back_audio_rtp_channel: u8,
    back_audio_rtcp_channel: u8,
    setup_count: i64,
}

impl Default for ClientTransport {
    fn default() -> Self {
        ClientTransport {
            mode: TransportMode::Udp,
            video_rtp_port: 0,
            video_rtcp_port: 0,
            audio_rtp_port: 0,
            audio_rtcp_port: 0,
            back_audio_rtp_port: 0,
            back_audio_rtcp_port: 0,
            video_rtp_channel: None,
            video_rtcp_channel: 0,
            audio_rtp_channel: 2,
            audio_rtcp_channel: 0,
            back_audio_rtp_channel: 4,
            back_audio_rtcp_channel: 0,
            setup_count: 0,
        }
    }
}

pub(crate) struct RtspClient {
    conn: Arc<RtspConn>,
    session: String,
    stream: Arc<CameraStream>,
    transport: Mutex<ClientTransport>,
}

#[derive(Default)]
struct ServerInner {
    clients: HashMap<String, Arc<RtspClient>>,
    streams: HashMap<String, Arc<CameraStream>>,
    running: bool,
}

pub(crate) struct RtspServer {
    pub(crate) listen_host: String,
    pub(crate) username: String,
    pub(crate) password: String,
    port: i64,
    storage_manager: Option<Arc<StorageManager>>,
    pub(crate) mobile_client: Option<Arc<MobileSdkClient>>,
    mqtt_manager: Option<Arc<MqttManager>>,
    /// Talkback asks the camera for two-way audio on every stream (issue #72).
    pub(crate) talkback: bool,
    /// copy (default) or aac for Home Assistant's HLS player.
    pub(crate) audio_format: String,
    pub(crate) ffmpeg_path: String,
    inner: Mutex<ServerInner>,
    /// The Go server context: set once on Stop.
    cancelled: (Mutex<bool>, Condvar),
    accept_stop: tokio::sync::Notify,
}

impl RtspServer {
    pub(crate) fn new(port: i64, storage_manager: Option<Arc<StorageManager>>) -> Self {
        RtspServer {
            listen_host: String::new(),
            username: String::new(),
            password: String::new(),
            port,
            storage_manager,
            mobile_client: None,
            mqtt_manager: None,
            talkback: false,
            audio_format: String::new(),
            ffmpeg_path: String::new(),
            inner: Mutex::new(ServerInner::default()),
            cancelled: (Mutex::new(false), Condvar::new()),
            accept_stop: tokio::sync::Notify::new(),
        }
    }

    fn bridge_config(&self) -> BridgeConfig {
        BridgeConfig {
            talkback: self.talkback,
            audio_format: self.audio_format.clone(),
            ffmpeg_path: self.ffmpeg_path.clone(),
        }
    }

    /// Wait up to `timeout` for Stop; true when the server was stopped.
    fn wait_cancelled(&self, timeout: Duration) -> bool {
        let (m, cv) = &self.cancelled;
        let guard = lock(m);
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |c| !*c)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard
    }

    fn listen(&self) -> Result<std::net::TcpListener> {
        let ip: IpAddr = self
            .listen_host
            .parse()
            .map_err(|_| errorf!("failed to listen on port {}: invalid address", self.port))?;
        let port = u16::try_from(self.port)
            .map_err(|_| errorf!("failed to listen on port {}: invalid port", self.port))?;
        let addr = SocketAddr::new(ip, port);
        let wrap = |e: io::Error| errorf!("failed to listen on port {}: {}", self.port, e);
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::STREAM,
            None,
        )
        .map_err(wrap)?;
        // SO_REUSEADDR lets the bridge re-bind its fixed port immediately after
        // a restart while old connections linger in TIME_WAIT (issue #43).
        socket.set_reuse_address(true).map_err(wrap)?;
        socket.bind(&addr.into()).map_err(wrap)?;
        socket.listen(1024).map_err(wrap)?;
        Ok(socket.into())
    }

    /// Start validates the configuration, listens and serves in the background.
    pub(crate) fn start(mut self) -> Result<Arc<Self>> {
        self.validate_access()?;
        self.validate_audio()?;
        let listener = self.listen()?;
        lock(&self.inner).running = true;
        if let Some(mc) = &self.mobile_client {
            self.mqtt_manager = Some(Arc::new(MqttManager::new(mc.clone())));
        }
        info!("RTSP Server started on port {}", self.port);
        info!("Available endpoints:");
        if let Err(e) = self.print_available_endpoints() {
            warn!("Could not list camera endpoints: {}", e);
        }
        let server = Arc::new(self);

        listener.set_nonblocking(true)?;
        let weak = Arc::downgrade(&server);
        crate::runtime()?.spawn(async move {
            let listener = match tokio::net::TcpListener::from_std(listener) {
                Ok(l) => l,
                Err(e) => {
                    error!(err = e; "Error accepting connection");
                    return;
                }
            };
            loop {
                let Some(server) = weak.upgrade() else { return };
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let Ok(stream) = stream.into_std().and_then(|s| s.set_nonblocking(false).map(|()| s)) else {
                                continue;
                            };
                            std::thread::spawn(move || server.handle_connection(stream));
                        }
                        Err(e) => {
                            if lock(&server.inner).running {
                                error!(err = e; "Error accepting connection");
                            }
                        }
                    },
                    _ = server.accept_stop.notified() => return,
                }
            }
        });

        let cleanup = Arc::downgrade(&server);
        std::thread::spawn(move || {
            loop {
                let Some(server) = cleanup.upgrade() else {
                    return;
                };
                if server.wait_cancelled(Duration::from_secs(30)) {
                    return;
                }
                server.cleanup_inactive_streams();
            }
        });
        Ok(server)
    }

    pub(crate) fn stop(&self) -> Result<()> {
        let mut inner = lock(&self.inner);
        if !inner.running {
            return Err(errorf!("server is not running"));
        }
        info!("Stopping RTSP server...");
        inner.running = false;
        {
            let (m, cv) = &self.cancelled;
            *lock(m) = true;
            cv.notify_all();
        }
        self.accept_stop.notify_one();
        for client in inner.clients.values() {
            client.conn.close();
        }
        let streams: Vec<_> = inner.streams.values().cloned().collect();
        for stream in streams {
            stream.stop();
        }
        if let Some(m) = &self.mqtt_manager {
            m.stop();
        }
        Ok(())
    }

    pub(crate) fn handle_connection(self: &Arc<Self>, stream: TcpStream) {
        let conn = match stream.try_clone() {
            Ok(s) => Arc::new(RtspConn::new(s)),
            Err(_) => return,
        };
        let session = generate_session_id();
        info!("New RTSP connection established, session={}", session);
        let mut reader = BufReader::new(stream);
        let _ = conn.stream.set_read_timeout(Some(Duration::from_secs(15)));

        let mut request = match parse_rtsp_request(&mut reader) {
            Ok(r) => r,
            Err(e) => {
                error!(err = e; "Error parsing initial RTSP request");
                conn.close();
                return;
            }
        };
        // Authenticate before camera lookup or cloud signaling.
        let mut attempts = 0;
        while !self.authorized(&request) {
            if self.challenge(&conn, request.cseq).is_err() || attempts >= 2 {
                conn.close();
                return;
            }
            match parse_rtsp_request(&mut reader) {
                Ok(r) => request = r,
                Err(_) => {
                    conn.close();
                    return;
                }
            }
            attempts += 1;
        }
        let (camera_path, resolution) = extract_camera_path(&request.url);
        if camera_path.is_empty() {
            error!("Invalid RTSP URL");
            let _ = send_rtsp_response(&conn, 400, "Bad Request", &[], "");
            conn.close();
            return;
        }
        // The user session is only consumed by the web-portal bridge path.
        let (camera, _user) = match self.find_camera(&camera_path) {
            Err(e) => {
                error!("Error finding camera for path {}: {}", camera_path, e);
                let _ = send_rtsp_response(&conn, 500, "Internal Server Error", &[], "");
                conn.close();
                return;
            }
            Ok(None) => {
                error!("Camera not found for path {}", camera_path);
                let _ = send_rtsp_response(&conn, 404, "Not Found", &[], "");
                conn.close();
                return;
            }
            Ok(Some(found)) => found,
        };
        info!(
            "New RTSP connection for camera: {} ({})",
            camera.device_name, camera.device_id
        );
        let stream = match self.get_or_create_stream(&camera, resolution) {
            Ok(s) => s,
            Err(e) => {
                error!(err = e; "Failed to create stream for camera {}", camera.device_name);
                let _ = send_rtsp_response(
                    &conn,
                    500,
                    "Internal Server Error",
                    &[],
                    "Failed to create stream",
                );
                conn.close();
                return;
            }
        };
        let client = Arc::new(RtspClient {
            conn: conn.clone(),
            session: session.clone(),
            stream: stream.clone(),
            transport: Mutex::new(ClientTransport::default()),
        });
        lock(&self.inner)
            .clients
            .insert(session.clone(), client.clone());
        stream.add_client(&client);

        self.handle_rtsp_method(&client, &request);
        self.handle_rtsp_protocol(&client, &mut reader);
        conn.close();
    }

    fn find_camera(&self, path: &str) -> Result<Option<(CameraInfo, UserSession)>> {
        let Some(sm) = &self.storage_manager else {
            return Err(errorf!("storage not configured"));
        };
        for camera in sm.get_all_cameras()? {
            if camera.rtsp_path == path {
                let Ok(users) = sm.list_users() else { continue };
                if let Some(user) = users.into_iter().find(|u| u.user_key == camera.user_key) {
                    return Ok(Some((camera, user)));
                }
            }
        }
        Ok(None)
    }

    fn get_or_create_stream(
        self: &Arc<Self>,
        camera: &CameraInfo,
        resolution: &str,
    ) -> Result<Arc<CameraStream>> {
        let mut inner = lock(&self.inner);
        let stream_id = format!("{}-{}", camera.device_id, resolution);
        if let Some(stream) = inner.streams.get(&stream_id)
            && (stream.is_active() || stream.is_connecting())
        {
            trace!("Reusing existing stream for camera: {}", camera.device_name);
            lock(&stream.state).last_activity = Instant::now();
            return Ok(stream.clone());
        }
        let stream = CameraStream::new(camera.clone(), resolution, Some(self));
        if let Some(m) = &self.mqtt_manager {
            let mqtt = m
                .get_client(&camera.device_id)
                .map_err(|e| errorf!("failed to get MQTT client: {}", e))?;
            lock(&stream.state).webrtc_bridge.set_mqtt_client(mqtt);
        }
        stream.attach_bridge_error_handler(&lock(&stream.state).webrtc_bridge);
        inner.streams.insert(stream_id, stream.clone());
        info!("Created new stream for camera: {}", camera.device_name);
        Ok(stream)
    }

    /// removeStream deletes `stream` only if it is still the registered
    /// instance, so a stale cleanup cannot remove a replacement.
    fn remove_stream(&self, stream: &Arc<CameraStream>) {
        let mut inner = lock(&self.inner);
        if inner
            .streams
            .get(&stream.stream_id)
            .is_some_and(|s| Arc::ptr_eq(s, stream))
        {
            inner.streams.remove(&stream.stream_id);
            trace!("Removed stream {} from server map", stream.stream_id);
        }
    }

    fn remove_client(&self, session_id: &str) {
        let mut inner = lock(&self.inner);
        if let Some(client) = inner.clients.remove(session_id) {
            client.stream.remove_client(session_id);
            client.conn.close();
        }
    }

    fn print_available_endpoints(&self) -> Result<()> {
        let Some(sm) = &self.storage_manager else {
            return Err(errorf!("storage not configured"));
        };
        let cameras = sm.get_all_cameras()?;
        if cameras.is_empty() {
            warn!("  No cameras available. Run 'cameras refresh' first.");
            return Ok(());
        }
        for camera in cameras {
            let skill = parse_skill(&camera.skill).ok().flatten();
            let support_clarity = skill.is_some_and(|s| s.webrtc & (1 << 5) != 0);
            let base_url = format!("rtsp://localhost:{}{}", self.port, camera.rtsp_path);
            if support_clarity {
                info!("  {}/hd ({})", base_url, camera.device_name);
                info!("  {}/sd ({})", base_url, camera.device_name);
            } else {
                info!("  {} ({})", base_url, camera.device_name);
            }
        }
        Ok(())
    }

    fn cleanup_inactive_streams(&self) {
        let mut inner = lock(&self.inner);
        let stale: Vec<String> = inner
            .streams
            .iter()
            .filter(|(_, s)| {
                let st = lock(&s.state);
                st.last_activity.elapsed() > Duration::from_secs(300) && st.clients.is_empty()
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(stream) = inner.streams.remove(&id) {
                trace!(
                    "Cleaning up inactive stream for camera: {}",
                    stream.camera.device_name
                );
                stream.stop();
            }
        }
    }
}

pub(crate) struct StreamState {
    webrtc_bridge: Arc<WebRtcBridge>,
    clients: HashMap<String, Arc<RtspClient>>,
    last_activity: Instant,
    /// Prevents re-entrant handling while a failed bridge is torn down.
    handling_error: bool,
    /// The current bridge has been started once; a restart replaces it.
    bridge_started: bool,
    shutdown_timer: Option<Timer>,
    shutdown_delay: Duration,
}

type StartOverride = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct CameraStream {
    camera: CameraInfo,
    resolution: String,
    server: Option<Weak<RtspServer>>,
    stream_id: String,
    /// Shared by every bridge of this stream, so viewers survive reconnects.
    forwarder: Arc<RtpForwarder>,
    /// Written under `state`, readable without it (Go reads them unlocked).
    active: AtomicBool,
    connecting: AtomicBool,
    state: Mutex<StreamState>,
    /// Replaces startStream (tests only).
    start_stream_override: Mutex<Option<StartOverride>>,
}

impl CameraStream {
    fn new(camera: CameraInfo, resolution: &str, server: Option<&Arc<RtspServer>>) -> Arc<Self> {
        let forwarder = RtpForwarder::new();
        let (config, mobile) = match server {
            Some(s) => (s.bridge_config(), s.mobile_client.clone()),
            None => (BridgeConfig::default(), None),
        };
        let bridge = WebRtcBridge::new(&camera, resolution, config, mobile, forwarder.clone());
        Arc::new(CameraStream {
            stream_id: format!("{}-{}", camera.device_id, resolution),
            camera,
            resolution: resolution.to_string(),
            server: server.map(Arc::downgrade),
            forwarder,
            active: AtomicBool::new(false),
            connecting: AtomicBool::new(false),
            state: Mutex::new(StreamState {
                webrtc_bridge: bridge,
                clients: HashMap::new(),
                last_activity: Instant::now(),
                handling_error: false,
                bridge_started: false,
                shutdown_timer: None,
                shutdown_delay: Duration::from_secs(30),
            }),
            start_stream_override: Mutex::new(None),
        })
    }

    fn server(&self) -> Option<Arc<RtspServer>> {
        self.server.as_ref().and_then(Weak::upgrade)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn is_connecting(&self) -> bool {
        self.connecting.load(Ordering::SeqCst)
    }

    fn spawn_start(self: &Arc<Self>) {
        let over = lock(&self.start_stream_override).clone();
        let stream = self.clone();
        std::thread::spawn(move || match over {
            Some(f) => f(),
            None => stream.start_stream(),
        });
    }

    fn add_client(self: &Arc<Self>, client: &Arc<RtspClient>) {
        let mut st = lock(&self.state);
        if let Some(timer) = st.shutdown_timer.take() {
            timer.stop();
            trace!(
                "Cancelled pending shutdown for camera {} - new client connected",
                self.camera.device_name
            );
        }
        st.clients.insert(client.session.clone(), client.clone());
        st.last_activity = Instant::now();
        if !self.is_active() && !self.is_connecting() {
            self.connecting.store(true, Ordering::SeqCst);
            self.spawn_start();
        }
    }

    fn remove_client(self: &Arc<Self>, session_id: &str) {
        let mut st = lock(&self.state);
        self.forwarder.remove_client(session_id);
        st.clients.remove(session_id);
        st.last_activity = Instant::now();
        if st.clients.is_empty() && self.is_active() {
            self.schedule_shutdown(&mut st);
        }
    }

    fn stop(self: &Arc<Self>) {
        let ids: Vec<String> = lock(&self.state).clients.keys().cloned().collect();
        for id in ids {
            self.remove_client(&id);
        }
        let mut st = lock(&self.state);
        self.stop_stream_internal(&mut st);
    }

    fn start_stream(self: &Arc<Self>) {
        {
            let _st = lock(&self.state);
            if self.is_active() || !self.is_connecting() {
                return;
            }
        }
        let retry_delays = [0u64, 3, 10, 30];
        let mut attempt = 1usize;
        loop {
            if attempt > 1 {
                let delay =
                    Duration::from_secs(retry_delays[(attempt - 1).min(retry_delays.len() - 1)]);
                info!(
                    "Retrying stream for camera {} (attempt {}, in {:?})",
                    self.camera.device_name, attempt, delay
                );
                match self.server() {
                    Some(server) => {
                        if server.wait_cancelled(delay) {
                            return;
                        }
                    }
                    None => std::thread::sleep(delay),
                }
            }
            let mut st = lock(&self.state);
            if self.is_active() || !self.is_connecting() {
                return;
            }
            if st.clients.is_empty() {
                self.stop_stream_internal(&mut st);
                return;
            }
            info!(
                "Starting stream for camera: {} (attempt {})",
                self.camera.device_name, attempt
            );
            // A retry, or a first attempt on a bridge that already ran, needs
            // a fresh PeerConnection with the error handler attached (#68).
            if attempt > 1 || st.bridge_started {
                self.replace_bridge(&mut st);
            }
            st.bridge_started = true;
            let bridge = st.webrtc_bridge.clone();
            match bridge.start() {
                Ok(()) => {
                    self.connecting.store(false, Ordering::SeqCst);
                    self.active.store(true, Ordering::SeqCst);
                    drop(st);
                    self.watch_video(&bridge, Duration::from_secs(8));
                    return;
                }
                Err(e) => {
                    error!(err = e; "Failed to start WebRTC bridge (attempt {})", attempt);
                    if st.clients.is_empty() {
                        self.stop_stream_internal(&mut st);
                        return;
                    }
                }
            }
            drop(st);
            attempt += 1;
        }
    }

    /// Reuse the start thread after negotiation. A track can fall silent
    /// or reach EOF while WebRTC still reports a connected peer.
    fn watch_video(self: &Arc<Self>, bridge: &Arc<WebRtcBridge>, timeout: Duration) {
        let started = Instant::now();
        let mut delay = timeout;
        loop {
            std::thread::sleep(delay);
            let st = lock(&self.state);
            if !self.is_active() || !Arc::ptr_eq(bridge, &st.webrtc_bridge) {
                return;
            }
            let Some(last) = self.forwarder.video_idle_since(started) else {
                delay = timeout;
                continue;
            };
            delay = timeout.saturating_sub(last.elapsed());
            if delay.is_zero() {
                self.recover_bridge(st, errorf!("no video RTP for {:?}", timeout));
                return;
            }
        }
    }

    /// replaceBridge swaps in a fresh bridge that keeps the forwarder (and so
    /// the RTSP viewers), rewired to the server's clients. Caller holds `state`.
    fn replace_bridge(self: &Arc<Self>, st: &mut StreamState) {
        st.webrtc_bridge.set_on_error(None);
        st.webrtc_bridge.stop_preserving_clients();

        let server = self.server();
        let (config, mobile) = match &server {
            Some(s) => (s.bridge_config(), s.mobile_client.clone()),
            None => (BridgeConfig::default(), None),
        };
        let bridge = WebRtcBridge::new(
            &self.camera,
            &self.resolution,
            config,
            mobile,
            self.forwarder.clone(),
        );
        if let Some(m) = server.as_ref().and_then(|s| s.mqtt_manager.clone())
            && let Ok(mqtt) = m.get_client(&self.camera.device_id)
        {
            bridge.set_mqtt_client(mqtt);
        }
        self.attach_bridge_error_handler(&bridge);
        st.webrtc_bridge = bridge;
    }

    fn attach_bridge_error_handler(self: &Arc<Self>, bridge: &Arc<WebRtcBridge>) {
        let weak = Arc::downgrade(self);
        bridge.set_on_error(Some(Arc::new(move |err: Error| {
            if let Some(stream) = weak.upgrade() {
                stream.handle_bridge_error(err);
            }
        })));
    }

    /// handleBridgeError replaces only the failed camera-facing session; the
    /// RTSP clients stay connected and resume with the replacement.
    fn handle_bridge_error(self: &Arc<Self>, err: Error) {
        self.recover_bridge(lock(&self.state), err);
    }

    fn recover_bridge(
        self: &Arc<Self>,
        mut st: std::sync::MutexGuard<'_, StreamState>,
        err: Error,
    ) {
        // While a replacement is connecting, Start handles its own failure.
        if st.handling_error || self.is_connecting() || !self.is_active() {
            return;
        }
        st.handling_error = true;
        error!(err = err; "WebRTC error for camera {}", self.camera.device_name);
        if st.clients.is_empty() {
            self.stop_stream_internal(&mut st);
            st.handling_error = false;
            return;
        }
        self.active.store(false, Ordering::SeqCst);
        self.connecting.store(true, Ordering::SeqCst);
        self.replace_bridge(&mut st);
        st.bridge_started = false;
        st.handling_error = false;
        drop(st);
        self.spawn_start();
    }

    fn stop_stream_internal(self: &Arc<Self>, st: &mut StreamState) {
        if !self.is_active() && !self.is_connecting() {
            return;
        }
        let was_active = self.active.swap(false, Ordering::SeqCst);
        self.connecting.store(false, Ordering::SeqCst);
        if let Some(timer) = st.shutdown_timer.take() {
            timer.stop();
        }
        if was_active {
            info!("Stopping stream for camera: {}", self.camera.device_name);
        }
        // Stop WebRTC bridge (sends SendDisconnect to clean device-side session).
        // The MQTT client stays alive for the next stream, like the app.
        st.webrtc_bridge.set_on_error(None);
        st.webrtc_bridge.stop();
        // Remove from the server map asynchronously; the pointer check keeps a
        // stale cleanup from deleting a replacement.
        let stream = self.clone();
        std::thread::spawn(move || {
            if let Some(server) = stream.server() {
                server.remove_stream(&stream);
            }
        });
    }

    fn schedule_shutdown(self: &Arc<Self>, st: &mut StreamState) {
        if !self.is_active() {
            return;
        }
        if let Some(timer) = st.shutdown_timer.take() {
            timer.stop();
        }
        trace!(
            "Scheduling shutdown for camera {} in {:?}",
            self.camera.device_name, st.shutdown_delay
        );
        let stream = self.clone();
        st.shutdown_timer = Some(Timer::after(st.shutdown_delay, move || {
            let mut st = lock(&stream.state);
            if st.clients.is_empty() && stream.is_active() {
                info!(
                    "Executing delayed shutdown for camera {}",
                    stream.camera.device_name
                );
                stream.stop_stream_internal(&mut st);
            }
            st.shutdown_timer = None;
        }));
    }
}

#[cfg(test)]
pub(crate) mod tests;
