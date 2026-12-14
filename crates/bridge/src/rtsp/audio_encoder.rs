//! Port of audio_encoder.go and audio_process_{unix,windows}.go: G.711 RTP
//! payloads through an FFmpeg child to AAC-LC MPEG4-GENERIC RTP.
use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;

use crate::error::{Error, Result};
use crate::utils::lock;

const AUDIO_QUEUE_SIZE: usize = 128;
pub(crate) const MAX_AUDIO_INPUT: usize = 4096;

pub(crate) type Emit = Arc<dyn Fn(&Packet) + Send + Sync>;

#[derive(Default)]
struct Clock {
    first_timestamp: u32,
    ssrc: u32,
    started: bool,
}

/// AudioEncoder converts G.711 RTP payloads to AAC-LC MPEG4-GENERIC RTP.
/// `emit` must return promptly and must not call `close`. A full input queue
/// stops encoding instead of silently accumulating audio drift.
pub(crate) struct AudioEncoder {
    child: Mutex<Option<Child>>,
    reaped: AtomicBool,
    queue: SyncSender<Packet>,
    done: Mutex<Option<Option<Error>>>,
    done_cv: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
    clock: Mutex<Clock>,
    silence: u8,
    input_sample_rate: usize,
    #[cfg(windows)]
    _job: Mutex<Option<win32job::Job>>,
}

/// NewAudioEncoderAtRate: the G.711 sample rate is distinct from the fixed
/// 8 kHz source RTP clock (BM04 sends 16 kHz samples on that clock).
pub(crate) fn new_audio_encoder_at_rate(
    ffmpeg_path: &str,
    alaw: bool,
    input_sample_rate: usize,
    emit: Emit,
) -> Result<Arc<AudioEncoder>> {
    if input_sample_rate != 8000 && input_sample_rate != 16000 {
        return Err(errorf!(
            "AAC encoder input sample rate must be 8000 or 16000"
        ));
    }
    let format = if alaw { "alaw" } else { "mulaw" };
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        format,
        "-ar",
    ])
    .arg(input_sample_rate.to_string())
    .args([
        "-ac",
        "1",
        "-i",
        "pipe:0",
        "-vn",
        "-c:a",
        "aac",
        "-profile:a",
        "aac_low",
        "-ar",
        "16000",
        "-ac",
        "1",
        "-b:a",
        "32k",
        "-flush_packets",
        "1",
        "-f",
        "adts",
        "pipe:1",
    ]);
    start_audio_encoder_at_rate(cmd, input_sample_rate, if alaw { 0xd5 } else { 0xff }, emit)
}

#[cfg(windows)]
fn configure_audio_process(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn configure_audio_process(_cmd: &mut Command) {}

/// A private kill-on-close job also reaps FFmpeg if the bridge is hard-killed.
#[cfg(windows)]
fn attach_audio_process(child: &Child) -> io::Result<win32job::Job> {
    use std::os::windows::io::AsRawHandle;
    let mut info = win32job::ExtendedLimitInfo::new();
    info.limit_kill_on_job_close();
    let job = win32job::Job::create_with_limit_info(&info).map_err(io::Error::other)?;
    job.assign_process(child.as_raw_handle() as isize)
        .map_err(io::Error::other)?;
    Ok(job)
}

pub(crate) fn start_audio_encoder_at_rate(
    mut cmd: Command,
    input_sample_rate: usize,
    silence: u8,
    emit: Emit,
) -> Result<Arc<AudioEncoder>> {
    configure_audio_process(&mut cmd);
    // FFmpeg receives only media on stdin, never a camera URL or credentials.
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|_| errorf!("cannot start FFmpeg AAC encoder; check ffmpeg-path"))?;
    #[cfg(windows)]
    let job = match attach_audio_process(&child) {
        Ok(job) => job,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(errorf!("cannot supervise FFmpeg AAC encoder"));
        }
    };
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(errorf!("cannot open AAC encoder input"));
    };
    let (tx, rx) = sync_channel(AUDIO_QUEUE_SIZE);
    let a = Arc::new(AudioEncoder {
        child: Mutex::new(Some(child)),
        reaped: AtomicBool::new(false),
        queue: tx,
        done: Mutex::new(None),
        done_cv: Condvar::new(),
        workers: Mutex::new(Vec::new()),
        clock: Mutex::new(Clock::default()),
        silence,
        input_sample_rate,
        #[cfg(windows)]
        _job: Mutex::new(Some(job)),
    });
    let w = a.clone();
    let writer = std::thread::spawn(move || w.write_loop(rx, input));
    let r = a.clone();
    let reader = std::thread::spawn(move || r.read_loop(output, emit));
    lock(&a.workers).extend([writer, reader]);
    Ok(a)
}

impl AudioEncoder {
    /// Write never waits for FFmpeg.
    pub(crate) fn write(&self, packet: &Packet) {
        if packet.payload.is_empty() || self.is_done() {
            return;
        }
        if packet.payload.len() > MAX_AUDIO_INPUT {
            self.stop(Some(errorf!("AAC encoder input packet too large")));
            return;
        }
        {
            let mut c = lock(&self.clock);
            if !c.started {
                c.first_timestamp = packet.header.timestamp.wrapping_mul(2);
                c.ssrc = packet.header.ssrc;
                c.started = true;
            }
        }
        if let Err(TrySendError::Full(_)) = self.queue.try_send(packet.clone()) {
            self.stop(Some(errorf!("AAC encoder input queue overflow")));
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        lock(&self.done).is_some()
    }

    /// Blocks until encoding terminates; returns the sanitized terminal error.
    pub(crate) fn wait_done(&self) -> Option<Error> {
        let mut d = lock(&self.done);
        loop {
            if let Some(err) = d.as_ref() {
                return err.clone();
            }
            d = self
                .done_cv
                .wait(d)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(crate) fn err(&self) -> Option<Error> {
        lock(&self.done).clone().flatten()
    }

    fn stop(&self, err: Option<Error>) {
        {
            let mut d = lock(&self.done);
            if d.is_some() {
                return;
            }
            *d = Some(err);
            self.done_cv.notify_all();
        }
        if let Some(child) = lock(&self.child).as_mut() {
            let _ = child.kill();
        }
    }

    /// Close stops the subprocess and joins both workers; safe to repeat.
    pub(crate) fn close(&self) {
        self.stop(None);
        let workers: Vec<_> = lock(&self.workers).drain(..).collect();
        for w in workers {
            let _ = w.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn reaped(&self) -> bool {
        self.reaped.load(Ordering::SeqCst)
    }

    fn write_loop(&self, rx: Receiver<Packet>, mut input: ChildStdin) {
        let mut expected = 0u32;
        let mut started = false;
        let samples_per_tick = (self.input_sample_rate / 8000).max(1);
        loop {
            if self.is_done() {
                return;
            }
            let p = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(p) => p,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if let Err(e) = write_samples(
                &mut input,
                &p,
                &mut expected,
                &mut started,
                samples_per_tick,
                self.silence,
            ) {
                self.stop(Some(e));
                return;
            }
        }
    }

    fn read_loop(&self, mut output: ChildStdout, emit: Emit) {
        let mut frame_index = 0u32;
        loop {
            let frame = match read_adts_frame(&mut output) {
                Ok(f) => f,
                Err(_) => {
                    self.stop(Some(errorf!(
                        "AAC encoder returned invalid or incomplete audio"
                    )));
                    break;
                }
            };
            let (ts, ssrc) = {
                let c = lock(&self.clock);
                (c.first_timestamp, c.ssrc)
            };
            // FFmpeg's native AAC encoder adds one 1024-sample priming frame.
            // Timestamp that frame before the first source sample to retain sync.
            let p = packetize_aac(
                &frame,
                frame_index as u16,
                ts.wrapping_add(frame_index.wrapping_sub(1).wrapping_mul(1024)),
                ssrc,
            );
            if self.is_done() {
                break;
            }
            emit(&p);
            frame_index = frame_index.wrapping_add(1);
        }
        self.stop(Some(errorf!("AAC encoder stopped")));
        drop(output);
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
            self.reaped.store(true, Ordering::SeqCst);
        }
    }
}

/// One writeLoop step: fill RTP clock gaps with silence, drop late packets.
fn write_samples(
    input: &mut impl Write,
    p: &Packet,
    expected: &mut u32,
    started: &mut bool,
    samples_per_tick: usize,
    silence: u8,
) -> Result<()> {
    if !p.payload.len().is_multiple_of(samples_per_tick) {
        return Err(errorf!(
            "AAC encoder packet has incomplete RTP clock interval"
        ));
    }
    if !*started {
        *expected = p.header.timestamp;
        *started = true;
    }
    // Signed subtraction handles RTP rollover. Late/duplicate packets have
    // already been replaced by silence and cannot be appended to the clock.
    let delta = p.header.timestamp.wrapping_sub(*expected) as i32;
    if delta < 0 {
        return Ok(());
    }
    if delta > 8000 {
        return Err(errorf!("AAC encoder RTP clock discontinuity"));
    }
    if delta > 0 {
        let gap = vec![silence; delta as usize * samples_per_tick];
        input
            .write_all(&gap)
            .map_err(|_| errorf!("AAC encoder input closed"))?;
    }
    input
        .write_all(&p.payload)
        .map_err(|_| errorf!("AAC encoder input closed"))?;
    *expected = p
        .header
        .timestamp
        .wrapping_add((p.payload.len() / samples_per_tick) as u32);
    Ok(())
}

/// readADTSFrame accepts exactly AAC-LC, 16 kHz, mono, one raw data block.
/// The 13-bit ADTS length bounds every allocation.
pub(crate) fn read_adts_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut h = [0u8; 7];
    r.read_exact(&mut h)?;
    if h[0] != 0xff
        || h[1] & 0xf6 != 0xf0
        || h[2] >> 6 != 1
        || (h[2] >> 2) & 15 != 8
        || ((h[2] & 1) << 2 | h[3] >> 6) != 1
        || h[6] & 3 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported ADTS header",
        ));
    }
    let header_size = if h[1] & 1 == 0 { 9 } else { 7 };
    let length = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
    if length <= header_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ADTS frame length",
        ));
    }
    if header_size == 9 {
        let mut crc = [0u8; 2];
        r.read_exact(&mut crc)?;
    }
    let mut frame = vec![0u8; length - header_size];
    r.read_exact(&mut frame)?;
    Ok(frame)
}

/// RFC 3640 AAC-hbr: one 16-bit AU header (13-bit size, 3-bit index).
pub(crate) fn packetize_aac(frame: &[u8], sequence: u16, timestamp: u32, ssrc: u32) -> Packet {
    let mut payload = Vec::with_capacity(4 + frame.len());
    payload.extend_from_slice(&16u16.to_be_bytes());
    payload.extend_from_slice(&((frame.len() as u16) << 3).to_be_bytes());
    payload.extend_from_slice(frame);
    Packet {
        header: Header {
            version: 2,
            payload_type: 97,
            marker: true,
            sequence_number: sequence,
            timestamp,
            ssrc,
            ..Default::default()
        },
        payload: Bytes::from(payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::forwarder::tests::pkt;
    use std::io::Cursor;
    use std::sync::mpsc;
    use webrtc::util::Marshal;

    fn adts_fixture(payload: &[u8], crc: bool) -> Vec<u8> {
        let mut header = vec![0xff, 0xf1, 0x60, 0x40, 0, 0x1f, 0xfc];
        if crc {
            header[1] = 0xf0;
            header.extend_from_slice(&[0, 0]);
        }
        let n = header.len() + payload.len();
        header[3] |= (n >> 11) as u8;
        header[4] = (n >> 3) as u8;
        header[5] |= ((n & 7) as u8) << 5;
        header.extend_from_slice(payload);
        header
    }

    #[test]
    fn adts_frames() {
        for crc in [false, true] {
            let want = [1u8, 2, 3, 4];
            let mut encoded = adts_fixture(&want, crc);
            encoded.extend(adts_fixture(&want, crc));
            let mut r = Cursor::new(encoded);
            for _ in 0..2 {
                assert_eq!(read_adts_frame(&mut r).unwrap(), want);
            }
            assert_eq!(
                read_adts_frame(&mut r).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn adts_rejects_malformed() {
        let valid = adts_fixture(&[1, 2, 3], false);
        let mut cases = vec![vec![], valid[..6].to_vec(), valid[..8].to_vec()];
        for index in [0, 2, 3, 6] {
            let mut b = valid.clone();
            b[index] ^= 0xff;
            cases.push(b);
        }
        for b in cases {
            assert!(
                read_adts_frame(&mut Cursor::new(&b)).is_err(),
                "accepted {b:x?}"
            );
        }
    }

    #[test]
    fn aac_packetization() {
        let frame = [0xa5u8; 300];
        let p = packetize_aac(&frame, 65535, 0xfffffc00, 123);
        let h = &p.header;
        assert!(h.payload_type == 97 && h.marker && h.version == 2);
        assert_eq!(
            (h.sequence_number, h.timestamp, h.ssrc),
            (65535, 0xfffffc00, 123)
        );
        assert_eq!(&p.payload[..2], &16u16.to_be_bytes());
        assert_eq!(&p.payload[2..4], &(300u16 << 3).to_be_bytes());
        assert_eq!(&p.payload[4..], &frame[..]);
        // Bytes recorded from Go's packetizeAAC([1,2,3], 7, 0x01020304, 0xaabbccdd).
        let golden = packetize_aac(&[1, 2, 3], 7, 0x01020304, 0xaabbccdd)
            .marshal()
            .unwrap();
        assert_eq!(
            hex::encode(golden),
            "80e1000701020304aabbccdd00100018010203"
        );
    }

    /// A child that echoes stdin to stdout: the test writes ADTS frames as
    /// "G.711" payload and reads them back (Go uses a re-executed test helper).
    fn echo_command() -> Command {
        #[cfg(unix)]
        {
            Command::new("cat")
        }
        #[cfg(windows)]
        {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "$i=[Console]::OpenStandardInput();$o=[Console]::OpenStandardOutput();$b=New-Object byte[] 4096;while(($n=$i.Read($b,0,4096)) -gt 0){$o.Write($b,0,$n);$o.Flush()}",
            ]);
            c
        }
    }

    #[test]
    fn audio_encoder_lifecycle() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let a = start_audio_encoder_at_rate(
            echo_command(),
            8000,
            0xd5,
            Arc::new(move |p: &Packet| {
                let _ = lock(&tx).send(p.clone());
            }),
        )
        .unwrap();
        a.write(&pkt(0, 10000, 42, &adts_fixture(&[7, 2, 3], false)));
        let p = rx
            .recv_timeout(Duration::from_secs(30)) // PowerShell starts slowly on CI
            .expect("no encoded output");
        assert_eq!(p.header.timestamp, 20000 - 1024);
        assert_eq!(p.header.ssrc, 42);
        assert_eq!(p.payload[4], 7);
        let (done_tx, done_rx) = mpsc::channel();
        let closer = a.clone();
        std::thread::spawn(move || {
            closer.close();
            closer.close();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Close blocked");
        assert!(a.reaped(), "child not reaped");
        a.write(&pkt(0, 0, 0, &[8]));
    }

    #[test]
    fn audio_encoder_oversized_input() {
        let a = start_audio_encoder_at_rate(echo_command(), 8000, 0xd5, Arc::new(|_: &Packet| {}))
            .unwrap();
        a.write(&pkt(0, 0, 0, &vec![0; MAX_AUDIO_INPUT + 1]));
        assert!(a.is_done(), "oversized packet did not stop encoder");
        assert!(a.err().is_some(), "missing failure reason");
        a.close();
    }

    fn run_writes(rate: usize, packets: &[Packet]) -> Vec<Vec<u8>> {
        struct Rec(Vec<Vec<u8>>);
        impl Write for Rec {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.push(b.to_vec());
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut rec = Rec(Vec::new());
        let (mut expected, mut started) = (0, false);
        for p in packets {
            write_samples(
                &mut rec,
                p,
                &mut expected,
                &mut started,
                (rate / 8000).max(1),
                0xd5,
            )
            .unwrap();
        }
        rec.0
    }

    #[test]
    fn audio_encoder_preserves_clock_across_loss_and_rollover() {
        let writes = run_writes(
            8000,
            &[
                pkt(0, 0xfffffffe, 0, &[1, 2]),
                pkt(0, 0xfffffffe, 0, &[1, 2]),
                pkt(0, 2, 0, &[3, 4]),
            ],
        );
        assert_eq!(writes, vec![vec![1, 2], vec![0xd5, 0xd5], vec![3, 4]]);
    }

    #[test]
    fn audio_encoder_16k_clock_and_gap() {
        let (first, second) = (vec![1u8; 256], vec![2u8; 256]);
        let writes = run_writes(
            16000,
            &[
                pkt(0, 8000, 0, &first),
                pkt(0, 8128, 0, &second),
                pkt(0, 8384, 0, &first),
            ],
        );
        assert_eq!(writes, vec![first.clone(), second, vec![0xd5; 256], first]);
    }

    #[test]
    fn audio_encoder_rejects_unsupported_sample_rate() {
        for rate in [0usize, 44100, usize::MAX] {
            assert!(
                new_audio_encoder_at_rate("unused-ffmpeg", true, rate, Arc::new(|_: &Packet| {}))
                    .is_err()
            );
        }
    }

    fn ffmpeg() -> Option<String> {
        std::env::var("MOMCOZY_TEST_FFMPEG").ok().or_else(|| {
            which::which("ffmpeg")
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
    }

    #[test]
    fn audio_encoder_ffmpeg() {
        let Some(path) = ffmpeg() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        for alaw in [true, false] {
            let (tx, rx) = mpsc::sync_channel(256);
            let a = new_audio_encoder_at_rate(
                &path,
                alaw,
                8000,
                Arc::new(move |p: &Packet| {
                    let _ = tx.try_send(p.clone());
                }),
            )
            .unwrap();
            for i in 0..150u32 {
                a.write(&pkt(0, 8000 + i * 160, 12, &[0xd5; 160]));
                std::thread::sleep(Duration::from_millis(10));
            }
            let p = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("FFmpeg produced no AAC");
            assert_eq!(p.header.payload_type, 97);
            assert_eq!(p.header.timestamp, 16000 - 1024);
            assert!(p.payload.len() > 4);
            a.close();
        }
    }

    #[test]
    fn audio_encoder_ffmpeg_16k() {
        let Some(path) = ffmpeg() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let (tx, rx) = mpsc::sync_channel(256);
        let a = new_audio_encoder_at_rate(
            &path,
            true,
            16000,
            Arc::new(move |p: &Packet| {
                let _ = tx.try_send(p.clone());
            }),
        )
        .unwrap();
        // 65,536 samples must yield roughly 64 AAC frames, not 32.
        for i in 0..256u32 {
            a.write(&pkt(0, 8000 + i * 128, 12, &[0xd5; 256]));
            std::thread::sleep(Duration::from_millis(4));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        for count in 0..55u32 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let p = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("only {count} AAC frames; input samples lost"));
            assert_eq!(
                p.header.timestamp,
                16000u32.wrapping_add(count.wrapping_sub(1).wrapping_mul(1024))
            );
        }
        a.close();
    }
}
