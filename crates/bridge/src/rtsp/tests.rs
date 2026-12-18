//! Ports of server_test.go, stream_error_test.go, bm04_test.go (SDP part)
//! and audio_config_test.go (bridge propagation), plus loopback tests of the
//! whole RTSP path with a minimal client and with ffprobe.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::rtsp::forwarder::tests::pkt;

/// A connected loopback TCP pair (Go tests use net.Pipe).
pub(crate) fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (server, _) = l.accept().unwrap();
    (client, server)
}

fn test_camera() -> CameraInfo {
    CameraInfo {
        device_id: "testdev".into(),
        device_name: "Test Cam".into(),
        ..Default::default()
    }
}

fn new_test_camera_stream(server: RtspServer) -> (Arc<RtspServer>, Arc<CameraStream>) {
    let server = Arc::new(server);
    let stream = CameraStream::new(test_camera(), "hd", Some(&server));
    stream.attach_bridge_error_handler(&lock(&stream.state).webrtc_bridge);
    lock(&server.inner)
        .streams
        .insert(stream.stream_id.clone(), stream.clone());
    (server, stream)
}

fn add_test_client(stream: &Arc<CameraStream>, session: &str) -> TcpStream {
    let (client, server_side) = tcp_pair();
    let c = Arc::new(RtspClient {
        conn: Arc::new(RtspConn::new(server_side)),
        session: session.into(),
        stream: stream.clone(),
        transport: Mutex::new(ClientTransport::default()),
    });
    lock(&stream.state).clients.insert(session.into(), c);
    client
}

fn set_override(stream: &CameraStream, f: impl Fn() + Send + Sync + 'static) {
    *lock(&stream.start_stream_override) = Some(Arc::new(f));
}

fn registered(server: &RtspServer, stream: &Arc<CameraStream>) -> bool {
    lock(&server.inner)
        .streams
        .get(&stream.stream_id)
        .is_some_and(|s| Arc::ptr_eq(s, stream))
}

#[test]
fn handle_bridge_error_keeps_clients_and_starts_recovery() {
    let (server, stream) = new_test_camera_stream(RtspServer::new(0, None));
    stream.active.store(true, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    set_override(&stream, move || {
        let _ = lock(&tx).send(());
    });
    let mut viewer = add_test_client(&stream, "sess1");

    stream.handle_bridge_error(errorf!("WebRTC connection failed/closed"));
    assert!(
        !stream.is_active() && stream.is_connecting(),
        "expected recovering stream after error"
    );
    rx.recv_timeout(Duration::from_secs(1))
        .expect("bridge error did not start recovery");
    assert!(
        registered(&server, &stream),
        "recovering stream was removed from the server"
    );

    viewer
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let err = viewer.read(&mut [0u8; 1]).unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "expected live RTSP connection during recovery, got {err}"
    );
}

#[test]
fn handle_bridge_error_reentrancy() {
    let (server, stream) = new_test_camera_stream(RtspServer::new(0, None));
    stream.active.store(true, Ordering::SeqCst);
    set_override(&stream, || {});
    let _viewer = add_test_client(&stream, "sess1");
    stream.handle_bridge_error(errorf!("first"));
    // Second call must be a no-op.
    stream.handle_bridge_error(errorf!("second"));
    assert!(!stream.is_active(), "expected inactive while recovering");
    assert!(
        !lock(&stream.state).handling_error,
        "handlingError should be cleared"
    );
    assert!(
        registered(&server, &stream),
        "duplicate error removed the recovering stream"
    );
}

#[test]
fn remove_stream_skips_replacement_instance() {
    let (server, old) = new_test_camera_stream(RtspServer::new(0, None));
    old.active.store(true, Ordering::SeqCst);
    {
        let mut st = lock(&old.state);
        old.stop_stream_internal(&mut st);
    }
    let replacement = CameraStream::new(old.camera.clone(), &old.resolution, Some(&server));
    replacement.active.store(true, Ordering::SeqCst);
    lock(&server.inner)
        .streams
        .insert(replacement.stream_id.clone(), replacement.clone());
    // Stale cleanup from the old stream must not delete the replacement.
    server.remove_stream(&old);
    assert!(
        registered(&server, &replacement),
        "stale removeStream deleted replacement stream"
    );
    server.remove_stream(&replacement);
    assert!(
        !lock(&server.inner)
            .streams
            .contains_key(&replacement.stream_id)
    );
}

#[test]
fn add_client_restarts_after_bridge_error() {
    let (_server, stream) = new_test_camera_stream(RtspServer::new(0, None));
    stream.active.store(true, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    set_override(&stream, move || {
        let _ = lock(&tx).send(());
    });
    stream.handle_bridge_error(errorf!("WebRTC connection failed/closed"));
    let (_c, server_side) = tcp_pair();
    let client = Arc::new(RtspClient {
        conn: Arc::new(RtspConn::new(server_side)),
        session: "sess2".into(),
        stream: stream.clone(),
        transport: Mutex::new(ClientTransport::default()),
    });
    stream.add_client(&client);
    rx.recv_timeout(Duration::from_secs(1))
        .expect("AddClient did not restart stream after bridge error");
    assert!(
        stream.is_connecting(),
        "expected connecting=true after AddClient on inactive stream"
    );
}

#[test]
fn replace_bridge_reattaches_error_handler() {
    // A stream reused by a fast reconnect must get a fresh bridge with the
    // handler attached (issue #68), keeping the viewer and its PLAY state.
    let (_server, stream) = new_test_camera_stream(RtspServer::new(0, None));
    stream.active.store(true, Ordering::SeqCst);
    let first = lock(&stream.state).webrtc_bridge.clone();
    assert!(
        first.has_on_error(),
        "expected a bridge with an error handler on a new stream"
    );
    let (_c, s) = tcp_pair();
    let conn = Arc::new(RtspConn::new(s));
    first
        .rtp_forwarder
        .add_tcp_client("viewer", conn.clone(), Some(0), 2, 4)
        .unwrap();
    first.rtp_forwarder.play_client("viewer");
    lock(&stream.state).clients.insert(
        "viewer".into(),
        Arc::new(RtspClient {
            conn,
            session: "viewer".into(),
            stream: stream.clone(),
            transport: Mutex::new(ClientTransport::default()),
        }),
    );
    set_override(&stream, || {});
    let forwarder = first.rtp_forwarder.clone();

    stream.handle_bridge_error(errorf!("WebRTC connection failed/closed"));
    assert!(
        !first.has_on_error(),
        "teardown should clear OnError on the failed bridge"
    );
    {
        let mut st = lock(&stream.state);
        stream.replace_bridge(&mut st);
    }
    let current = lock(&stream.state).webrtc_bridge.clone();
    assert!(
        !Arc::ptr_eq(&current, &first),
        "expected a replacement bridge"
    );
    assert!(
        current.has_on_error(),
        "replacement bridge must have the error handler attached"
    );
    assert!(Arc::ptr_eq(&current.rtp_forwarder, &forwarder) && forwarder.client_count() == 1);
    assert!(
        forwarder.is_playing("viewer"),
        "replacement bridge must retain the viewer's PLAY state"
    );
}

#[test]
fn start_stream_replaces_an_already_started_bridge() {
    let (_server, stream) = new_test_camera_stream(RtspServer::new(0, None));
    let first = {
        let mut st = lock(&stream.state);
        st.bridge_started = true;
        let first = st.webrtc_bridge.clone();
        stream.replace_bridge(&mut st);
        first
    };
    assert!(
        !Arc::ptr_eq(&lock(&stream.state).webrtc_bridge, &first),
        "a started bridge must be replaced"
    );
    let (_s, fresh) = new_test_camera_stream(RtspServer::new(0, None));
    assert!(
        !lock(&fresh.state).bridge_started,
        "a new stream must not be marked as already started"
    );
}

#[test]
fn talkback_off_by_default_on_the_bridge() {
    let (_s, stream) = new_test_camera_stream(RtspServer::new(0, None));
    assert!(!lock(&stream.state).webrtc_bridge.config.talkback);
    let mut server = RtspServer::new(0, None);
    server.talkback = true;
    let server = Arc::new(server);
    let replacement = CameraStream::new(test_camera(), "hd", Some(&server));
    assert!(lock(&replacement.state).webrtc_bridge.config.talkback);
    {
        let mut st = lock(&replacement.state);
        replacement.replace_bridge(&mut st);
    }
    assert!(
        lock(&replacement.state).webrtc_bridge.config.talkback,
        "a replacement bridge must keep the server's talkback setting"
    );
}

#[test]
fn sdp_advertises_backchannel_only_with_talkback() {
    let camera = CameraInfo {
        device_id: "dev1".into(),
        device_name: "Erik".into(),
        ..Default::default()
    };
    let off = RtspServer::new(0, None);
    let sdp = off.generate_sdp(&camera, "rtsp://host:38554/Erik");
    assert!(!sdp.contains("/backchannel"));
    assert!(sdp.contains("a=recvonly") && sdp.contains("m=audio"));
    let mut on = RtspServer::new(0, None);
    on.talkback = true;
    let sdp = on.generate_sdp(&camera, "rtsp://host:38554/Erik");
    assert!(sdp.contains("/backchannel") && sdp.contains("a=sendonly"));
}

const H265_SKILL: &str = r#"{"videos":[{"streamType":2,"codecType":4,"width":1920,"height":1080}],"audios":[{"codecType":106}]}"#;

#[test]
fn bm04_sdp_advertises_camera_codecs() {
    let s = RtspServer::new(0, None);
    let camera = CameraInfo {
        skill: H265_SKILL.into(),
        ..Default::default()
    };
    let got = s.generate_sdp(&camera, "rtsp://localhost/bm04");
    assert!(
        got.contains("H265/90000") && got.contains("PCMA/8000") && !got.contains("H264/90000"),
        "{got}"
    );
}

#[test]
fn aac_sdp_and_bridge_propagation() {
    let camera = CameraInfo {
        device_id: "test".into(),
        skill: H265_SKILL.into(),
        ..Default::default()
    };
    let mut s = RtspServer::new(0, None);
    s.audio_format = "aac".into();
    s.ffmpeg_path = "configured-ffmpeg".into();
    s.talkback = true;
    let sdp = s.generate_sdp(&camera, "rtsp://localhost:8554/test");
    for want in [
        "H265/90000",
        "MPEG4-GENERIC/16000/1",
        "config=1408",
        "SizeLength=13",
        "a=rtpmap:8 PCMA/8000",
    ] {
        assert!(sdp.contains(want), "SDP missing {want}");
    }
    let server = Arc::new(s);
    let stream = CameraStream::new(camera.clone(), "hd", Some(&server));
    let check = |stream: &Arc<CameraStream>| {
        let c = lock(&stream.state).webrtc_bridge.config.clone();
        c.audio_format == "aac" && c.ffmpeg_path == "configured-ffmpeg"
    };
    assert!(check(&stream), "audio configuration not propagated");
    {
        let mut st = lock(&stream.state);
        stream.replace_bridge(&mut st);
    }
    assert!(check(&stream), "reconnect lost audio configuration");
    let mut copy = RtspServer::new(0, None);
    copy.audio_format = "copy".into();
    let sdp = copy.generate_sdp(&camera, "rtsp://localhost:8554/test");
    assert!(
        !sdp.contains("MPEG4-GENERIC") && sdp.contains("PCMA/8000"),
        "copy mode changed the original codec"
    );
}

#[test]
fn bm04_copy_audio_sample_rate() {
    let camera = CameraInfo {
        skill: r#"{"audios":[{"codecType":106,"sampleRate":16000}]}"#.into(),
        ..Default::default()
    };
    let mut s = RtspServer::new(0, None);
    s.audio_format = "copy".into();
    assert!(
        s.generate_sdp(&camera, "rtsp://localhost/test")
            .contains("a=rtpmap:98 PCMA/16000/1")
    );
}

/// server_test.go (Windows-only in Go; the socket option is set everywhere).
#[test]
fn reuse_addr_allows_immediate_rebind() {
    // A parallel test may take the freed port before the re-bind; that looks
    // like a missing SO_REUSEADDR, so retry with fresh ports. A real regression
    // (TIME_WAIT blocking the re-bind) fails every attempt.
    let mut last = String::new();
    for _ in 0..5 {
        let mut s = RtspServer::new(0, None);
        s.listen_host = "127.0.0.1".into();
        let ln = s.listen().unwrap();
        let port = ln.local_addr().unwrap().port();
        assert!(
            socket2::SockRef::from(&ln).reuse_address().unwrap(),
            "SO_REUSEADDR is not set"
        );
        let conn = TcpStream::connect(ln.local_addr().unwrap()).unwrap();
        let (srv, _) = ln.accept().unwrap();
        drop((conn, srv, ln));
        let mut s2 = RtspServer::new(i64::from(port), None);
        s2.listen_host = "127.0.0.1".into();
        match s2.listen() {
            Ok(_) => return,
            Err(e) => last = format!("re-bind on port {port} failed: {e}"),
        }
    }
    panic!("{last}");
}

// --- Loopback tests through the real server, with a test seam for media ---

const H264_SKILL: &str = r#"{"webrtc":0,"videos":[{"streamType":2,"codecType":2,"width":320,"height":240}],"audios":[{"codecType":105}]}"#;

/// A started server with one stored camera at /Erik whose stream is already
/// "active" (the start seam), so no cloud call happens.
fn loopback_server(tag: &str) -> (Arc<RtspServer>, Arc<CameraStream>, u16, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("momcozy-bridge-{tag}-{}", std::process::id()));
    let sm = Arc::new(StorageManager::with_dir(dir.clone()).unwrap());
    sm.save_user("direct", "a@x.de", &Default::default())
        .unwrap();
    let camera = CameraInfo {
        user_key: "direct_a_at_x_de".into(),
        device_id: "dev".into(),
        device_name: "Erik".into(),
        category: "sp".into(),
        rtsp_path: "/Erik".into(),
        skill: H264_SKILL.into(),
        ..Default::default()
    };
    sm.update_cameras_for_user("direct_a_at_x_de", vec![camera.clone()])
        .unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let server = RtspServer::new(i64::from(port), Some(sm)).start().unwrap();
    let stream = CameraStream::new(camera, "hd", Some(&server));
    stream.active.store(true, Ordering::SeqCst);
    set_override(&stream, || {});
    lock(&server.inner)
        .streams
        .insert(stream.stream_id.clone(), stream.clone());
    (server, stream, port, dir)
}

/// Feed `packets` into the stream's forwarder repeatedly until `stop`.
fn feed(
    stream: Arc<CameraStream>,
    packets: Vec<webrtc::rtp::packet::Packet>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut seq = 0u16;
        let mut ts = 0u32;
        while !stop.load(Ordering::SeqCst) {
            for p in &packets {
                let mut p = p.clone();
                p.header.sequence_number = seq;
                p.header.timestamp = p.header.timestamp.wrapping_add(ts);
                seq = seq.wrapping_add(1);
                stream.forwarder.forward_video_packet(&p);
            }
            ts = ts.wrapping_add(9000);
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

fn read_response(r: &mut impl BufRead) -> (String, Vec<String>, String) {
    let mut status = String::new();
    r.read_line(&mut status).unwrap();
    let mut headers = Vec::new();
    let mut len = 0;
    loop {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        if l == "\r\n" {
            break;
        }
        if let Some(v) = l.strip_prefix("Content-Length: ") {
            len = v.trim().parse().unwrap();
        }
        headers.push(l.trim_end().to_string());
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).unwrap();
    (
        status.trim_end().to_string(),
        headers,
        String::from_utf8(body).unwrap(),
    )
}

#[test]
fn loopback_minimal_client_tcp_interleaved() {
    let (server, stream, port, dir) = loopback_server("mini");
    let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r = BufReader::new(conn.try_clone().unwrap());
    let url = format!("rtsp://127.0.0.1:{port}/Erik");

    write!(conn, "OPTIONS {url} RTSP/1.0\r\nCSeq: 1\r\n\r\n").unwrap();
    let (status, headers, _) = read_response(&mut r);
    assert_eq!(status, "RTSP/1.0 200 OK");
    assert!(
        headers.contains(
            &"Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER".to_string()
        )
    );
    assert!(headers.contains(&"Server: AventWebRTCBridge/1.0".to_string()));

    write!(conn, "DESCRIBE {url} RTSP/1.0\r\nCSeq: 2\r\n\r\n").unwrap();
    let (status, headers, sdp) = read_response(&mut r);
    assert_eq!(status, "RTSP/1.0 200 OK");
    assert!(headers.contains(&format!("Content-Base: {url}")));
    assert!(headers.contains(&"Content-Type: application/sdp".to_string()));
    assert!(
        sdp.contains("a=rtpmap:96 H264/90000") && sdp.contains(&format!("a=control:{url}/video"))
    );

    write!(conn, "SETUP {url}/video RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n").unwrap();
    let (status, headers, _) = read_response(&mut r);
    assert_eq!(status, "RTSP/1.0 200 OK");
    assert!(headers.contains(&"Transport: RTP/AVP/TCP;unicast;interleaved=0-1".to_string()));
    let session = headers
        .iter()
        .find_map(|h| h.strip_prefix("Session: "))
        .unwrap()
        .trim_end_matches(";timeout=60")
        .to_string();

    write!(
        conn,
        "PLAY {url} RTSP/1.0\r\nCSeq: 4\r\nSession: wrong\r\n\r\n"
    )
    .unwrap();
    assert_eq!(read_response(&mut r).0, "RTSP/1.0 454 Session Not Found");
    write!(
        conn,
        "PLAY {url} RTSP/1.0\r\nCSeq: 5\r\nSession: {session}\r\n\r\n"
    )
    .unwrap();
    let (status, headers, _) = read_response(&mut r);
    assert_eq!(status, "RTSP/1.0 200 OK");
    assert!(headers.contains(&"Range: npt=0.000-".to_string()));
    // Like Go, the server answers PLAY before it marks the client as playing;
    // wait for that, or a slow runner drops the test packet as pre-PLAY media.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !stream.forwarder.is_playing(&session) {
        assert!(std::time::Instant::now() < deadline, "PLAY not applied");
        std::thread::sleep(Duration::from_millis(5));
    }

    stream
        .forwarder
        .forward_video_packet(&pkt(7, 1234, 99, &[0x65, 0x88]));
    let mut head = [0u8; 4];
    r.read_exact(&mut head).unwrap();
    assert_eq!((head[0], head[1]), (b'$', 0));
    let mut body = vec![0u8; (usize::from(head[2]) << 8) | usize::from(head[3])];
    r.read_exact(&mut body).unwrap();
    assert_eq!(&body[12..], &[0x65, 0x88]);
    assert_eq!(body[1] & 0x7f, 96);

    // A silent camera must trigger recovery without another RTSP handshake.
    let (tx, rx) = mpsc::channel();
    set_override(&stream, move || tx.send(()).unwrap());
    let bridge = lock(&stream.state).webrtc_bridge.clone();
    let watching = stream.clone();
    std::thread::spawn(move || watching.watch_video(&bridge, Duration::from_millis(100)));
    rx.recv_timeout(Duration::from_secs(2))
        .expect("silent video did not restart");
    assert!(stream.forwarder.is_playing(&session));
    stream
        .forwarder
        .forward_video_packet(&pkt(1, 0, 42, &[0x65, 0x99]));
    r.read_exact(&mut head).unwrap();
    assert_eq!((head[0], head[1]), (b'$', 0));
    r.read_exact(&mut body).unwrap();
    assert_eq!(&body[12..], &[0x65, 0x99]);
    assert_eq!(u16::from_be_bytes([body[2], body[3]]), 8);
    assert_eq!(&body[8..12], &99u32.to_be_bytes());

    write!(
        conn,
        "TEARDOWN {url} RTSP/1.0\r\nCSeq: 6\r\nSession: {session}\r\n\r\n"
    )
    .unwrap();
    assert_eq!(read_response(&mut r).0, "RTSP/1.0 200 OK");
    server.stop().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// Split an Annex B stream into NAL units.
fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..].starts_with(&[0, 0, 1]) {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |&e| e - 3);
            while end > s && data[end - 1] == 0 {
                end -= 1;
            }
            &data[s..end]
        })
        .collect()
}

/// RFC 6184 packetization: single NAL units, FU-A above 1200 bytes; one
/// frame per access unit (all NALs of a picture share a timestamp).
fn packetize_h264(nals: &[&[u8]]) -> Vec<webrtc::rtp::packet::Packet> {
    let mut out = Vec::new();
    for nal in nals {
        let typ = nal[0] & 0x1f;
        let marker = matches!(typ, 1 | 5);
        if nal.len() <= 1200 {
            let mut p = pkt(0, 0, 1, nal);
            p.header.marker = marker;
            out.push(p);
            continue;
        }
        let chunks: Vec<&[u8]> = nal[1..].chunks(1200).collect();
        for (i, c) in chunks.iter().enumerate() {
            let mut fu = vec![(nal[0] & 0xe0) | 28, typ];
            if i == 0 {
                fu[1] |= 0x80;
            }
            if i == chunks.len() - 1 {
                fu[1] |= 0x40;
            }
            fu.extend_from_slice(c);
            let mut p = pkt(0, 0, 1, &fu);
            p.header.marker = marker && i == chunks.len() - 1;
            out.push(p);
        }
    }
    out
}

#[test]
fn loopback_ffprobe_reads_h264_over_tcp() {
    let (Ok(ffmpeg), Ok(ffprobe)) = (which::which("ffmpeg"), which::which("ffprobe")) else {
        eprintln!("skipped: ffmpeg/ffprobe not installed");
        return;
    };
    let (server, stream, port, dir) = loopback_server("ffprobe");
    // One IDR frame from FFmpeg's test source, repeated as a 10 fps stream.
    let out = Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=10",
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-pix_fmt",
            "yuv420p",
            "-x264-params",
            "keyint=1",
            "-f",
            "h264",
            "-",
        ])
        .output()
        .unwrap();
    if !out.status.success() || out.stdout.is_empty() {
        eprintln!("skipped: ffmpeg cannot encode H.264");
        return;
    }
    let nals = annexb_nals(&out.stdout);
    let picture: Vec<&[u8]> = nals
        .into_iter()
        .filter(|n| matches!(n[0] & 0x1f, 1 | 5 | 7 | 8))
        .collect();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    feed(stream, packetize_h264(&picture), stop.clone());

    let probe = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-rtsp_transport",
            "tcp",
            "-timeout",
            "10000000",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(format!("rtsp://127.0.0.1:{port}/Erik"))
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let text = String::from_utf8_lossy(&probe.stdout);
    assert!(
        probe.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(text.contains("codec_name=h264"), "{text}");
    assert!(
        text.contains("width=320") && text.contains("height=240"),
        "{text}"
    );
    server.stop().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
