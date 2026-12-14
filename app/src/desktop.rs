//! Supervises local camera bridges (port of `bridge/cmd/desktop`).
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::platform;

#[derive(Debug, Clone)]
pub struct Camera {
    pub config: PathBuf,
    pub name: String,
    pub host: String,
    pub authenticated: bool,
    pub port: u16,
}

const REQUIRED: [&str; 7] = [
    "signing-key",
    "sid",
    "ecode",
    "partner",
    "app-key",
    "device-id",
    "camera-id",
];

fn is_camera_name(name: &str) -> bool {
    name.strip_prefix("bm04_")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Go's `filepath.Ext` for a bare file name.
fn go_ext(name: &str) -> &str {
    name.rfind('.').map_or("", |i| &name[i..])
}

fn is_bare_name(name: &str) -> bool {
    Path::new(name).file_name().is_some_and(|base| base == name)
}

/// Absolute path like Go's `filepath.Abs` (lexically cleaned, not resolved).
pub fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    std::path::absolute(path)
}

fn go_glob_bridge_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| {
                    n.starts_with("bridge-")
                        && n.ends_with(".private.json")
                        && n.len() >= "bridge-.private.json".len()
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

pub fn load_cameras(dir: &Path) -> Result<Vec<Camera>, String> {
    let mut dir = absolute(dir).map_err(|_| "invalid data directory".to_string())?;
    if let Ok(resolved) = dunce::canonicalize(&dir) {
        dir = resolved;
    }
    let names: Vec<String> = match fs::read(dir.join("cameras.private.json")) {
        Ok(data) => serde_json::from_slice::<Option<Vec<String>>>(&data)
            .map_err(|_| "invalid camera manifest".to_string())?
            .unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => go_glob_bridge_files(&dir),
        Err(_) => return Err("cannot read camera manifest".into()),
    };
    if names.is_empty() {
        return Err("no cameras configured; follow docs/BINARIES.md to prepare or import your private configuration".into());
    }
    let mut result = Vec::new();
    let mut ports = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if !is_bare_name(&name) || go_ext(&name) != ".json" {
            return Err(
                "camera configurations must be JSON files inside the data directory".into(),
            );
        }
        let path = dir.join(&name);
        let inside = dunce::canonicalize(&path)
            .ok()
            .is_some_and(|resolved| resolved.parent() == Some(dir.as_path()));
        if !inside {
            return Err("camera configuration missing or outside the data directory".into());
        }
        let contents =
            fs::read(&path).map_err(|_| "cannot read camera configuration".to_string())?;
        let config: std::collections::HashMap<String, String> =
            serde_json::from_slice::<Option<_>>(&contents)
                .map_err(|_| "invalid camera configuration".to_string())?
                .unwrap_or_default();
        let get = |key: &str| config.get(key).map(String::as_str).unwrap_or("");
        let port = get("port")
            .parse::<i64>()
            .ok()
            .filter(|p| (1024..=65535).contains(p));
        let camera_name = get("camera-name");
        let port = match port {
            Some(p)
                if !ports.contains(&p)
                    && is_camera_name(camera_name)
                    && !seen.contains(camera_name) =>
            {
                p
            }
            _ => return Err(
                "camera names must be unique bm04_N values and ports unique between 1024 and 65535"
                    .into(),
            ),
        };
        if REQUIRED.iter().any(|key| get(key).is_empty()) {
            return Err("incomplete private configuration; renew the account configuration".into());
        }
        ports.insert(port);
        seen.insert(camera_name.to_string());
        result.push(Camera {
            config: path,
            name: camera_name.to_string(),
            host: get("listen-host").to_string(),
            authenticated: !get("rtsp-user").is_empty() || !get("rtsp-password").is_empty(),
            port: u16::try_from(port).map_err(|_| "invalid port".to_string())?,
        });
    }
    Ok(result)
}

pub fn find_player() -> Option<PathBuf> {
    let env = |key: &str| std::env::var_os(key).map(PathBuf::from).unwrap_or_default();
    let candidates = [
        env("ProgramFiles")
            .join("VideoLAN")
            .join("VLC")
            .join("vlc.exe"),
        env("ProgramFiles(x86)")
            .join("VideoLAN")
            .join("VLC")
            .join("vlc.exe"),
        PathBuf::from("/Applications/VLC.app/Contents/MacOS/VLC"),
    ];
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| which::which("vlc").ok())
}

fn local_host(host: &str) -> &str {
    match host {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    }
}

/// Go's `net.JoinHostPort`.
fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub fn port_ready(host: &str, port: u16) -> bool {
    let addrs: Vec<SocketAddr> = match (local_host(host), port).to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(_) => return false,
    };
    addrs
        .iter()
        .any(|addr| TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok())
}

/// Cancellation shared with the Ctrl+C/SIGTERM handler, like `signal.NotifyContext`.
#[derive(Clone, Default)]
pub struct Cancel(Arc<(Mutex<bool>, Condvar)>);

impl Cancel {
    pub fn cancel(&self) {
        let (flag, wake) = &*self.0;
        if let Ok(mut f) = flag.lock() {
            *f = true;
        }
        wake.notify_all();
    }
    /// Sleep up to `d`; returns true when cancelled.
    pub fn sleep(&self, d: Duration) -> bool {
        let (flag, wake) = &*self.0;
        let Ok(guard) = flag.lock() else { return true };
        match wake.wait_timeout_while(guard, d, |cancelled| !*cancelled) {
            Ok((cancelled, _)) => *cancelled,
            Err(_) => true,
        }
    }
}

/// The process-wide interrupt context; the handler is installed on first use.
pub fn interrupt_context() -> Cancel {
    static CTX: OnceLock<Cancel> = OnceLock::new();
    CTX.get_or_init(|| {
        let ctx = Cancel::default();
        let handler = ctx.clone();
        // A failure leaves default signal handling (immediate exit) in place.
        let _ = ctrlc::set_handler(move || handler.cancel());
        ctx
    })
    .clone()
}

pub struct ChildBridge {
    child: Mutex<Child>,
}

impl ChildBridge {
    fn exited(&self) -> bool {
        self.child
            .lock()
            .map(|mut c| !matches!(c.try_wait(), Ok(None)))
            .unwrap_or(true)
    }

    pub fn stop(&self) {
        let Ok(mut child) = self.child.lock() else {
            return;
        };
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        platform::interrupt_child(&mut child);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn start_child(exe: &Path, cam: &Camera, dir: &Path) -> Result<ChildBridge, String> {
    let runtime_dir = dir.join("runtime").join(&cam.name);
    let created = platform::create_private_dir_all(&runtime_dir).is_ok()
        && runtime_dir
            .parent()
            .is_some_and(|p| platform::protect_directory(p).is_ok())
        && platform::protect_directory(&runtime_dir).is_ok();
    if !created {
        return Err("cannot create private runtime directory".into());
    }
    let log = platform::create_private_file(&runtime_dir.join("bridge.log"))
        .map_err(|_| "cannot create private bridge log".to_string())?;
    if platform::protect_file(&log).is_err() {
        return Err("cannot protect private bridge log".into());
    }
    let stderr = log
        .try_clone()
        .map_err(|_| "cannot create private bridge log".to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg(&cam.config)
        .current_dir(&runtime_dir)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(stderr);
    platform::configure_child(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|_| "cannot start camera bridge".to_string())?;
    Ok(ChildBridge {
        child: Mutex::new(child),
    })
}

enum ReadyError {
    Cancelled,
    Failed(String),
}

fn wait_ready(
    ctx: &Cancel,
    child: &ChildBridge,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), ReadyError> {
    let deadline = Instant::now() + timeout;
    loop {
        if ctx.sleep(Duration::from_millis(150)) {
            return Err(ReadyError::Cancelled);
        }
        if child.exited() {
            return Err(ReadyError::Failed(
                "camera bridge exited; renew the session or inspect private logs".into(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(ReadyError::Failed(
                "camera startup timed out; inspect private logs".into(),
            ));
        }
        if port_ready(host, port) {
            return Ok(());
        }
    }
}

struct Children(Vec<ChildBridge>);

impl Drop for Children {
    fn drop(&mut self) {
        for child in &self.0 {
            child.stop();
        }
    }
}

struct Log {
    first: u64,
    lines: VecDeque<String>,
}

/// The in-app log: what used to appear only in the terminal window.
static LOG: Mutex<Log> = Mutex::new(Log {
    first: 0,
    lines: VecDeque::new(),
});
const LOG_LINES: usize = 500;

/// Print `line` to stderr and keep it for the app window.
pub fn log(line: impl Into<String>) {
    let line = line.into();
    eprintln!("{line}");
    let mut log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    log.lines.push_back(line);
    if log.lines.len() > LOG_LINES {
        log.lines.pop_front();
        log.first += 1;
    }
}

/// Log lines from sequence number `since` on, and the next sequence number.
pub fn log_since(since: u64) -> (Vec<String>, u64) {
    let log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let skip = usize::try_from(since.saturating_sub(log.first)).unwrap_or(usize::MAX);
    let next = log.first + log.lines.len() as u64;
    (log.lines.iter().skip(skip).cloned().collect(), next)
}

fn check_player_config(cam: &Camera) -> Result<(), String> {
    let lan = !cam.host.is_empty() && cam.host != "127.0.0.1" && cam.host != "::1";
    if cam.authenticated || lan {
        return Err("authenticated or LAN configurations require --no-player; enter RTSP credentials directly in your player".into());
    }
    Ok(())
}

fn stream_url(cam: &Camera) -> String {
    format!(
        "rtsp://{}/{}",
        join_host_port(local_host(&cam.host), cam.port),
        cam.name
    )
}

/// Start VLC for a camera; returns the loopback port of its remote-control
/// interface, which the app uses for digital zoom.
fn spawn_player(player: &Path, cam: &Camera, url: &str) -> Result<u16, String> {
    let rc_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|_| "cannot reserve a local port for VLC".to_string())?
        .port();
    let mut vlc = Command::new(player);
    // macOS VLC has no --no-one-instance and exits on unknown options;
    // each process started from the bundle binary is its own instance.
    if !cfg!(target_os = "macos") {
        vlc.arg("--no-one-instance");
    }
    vlc.args(["--rtsp-tcp", "--network-caching=500", "--extraintf=rc"])
        .arg(format!("--rc-host=127.0.0.1:{rc_port}"))
        .arg(format!("--meta-title={}", cam.name))
        .arg(url);
    if cfg!(windows) {
        // Without it VLC opens a console window for the rc interface.
        vlc.arg("--rc-quiet");
    }
    let mut process = vlc
        .spawn()
        .map_err(|_| "cannot launch VLC; try --no-player".to_string())?;
    std::thread::spawn(move || {
        let _ = process.wait();
    });
    Ok(rc_port)
}

/// VLC crop borders (left+top+right+bottom) showing the centre 1/`level` of
/// the picture. VLC 3 shifts the `WxH+X+Y` form on HEVC, the border form not.
// shortcut: assumes the BM04 main stream (1920x1080); read the size from VLC if other cameras appear.
fn crop_command(level: u32) -> String {
    let level = level.clamp(1, 8);
    let (x, y) = ((1920 - 1920 / level) / 2, (1080 - 1080 / level) / 2);
    format!("vcrop {x}+{y}+{x}+{y}\n")
}

fn configured_camera(dir: &Path, index: usize) -> Result<Camera, String> {
    load_cameras(dir)?
        .into_iter()
        .nth(index)
        .ok_or_else(|| format!("camera {} is not configured", index + 1))
}

/// Pan or tilt a configured camera; a direction runs until `Ptz::Stop`.
pub fn ptz(dir: &Path, index: usize, command: momcozy_bridge::Ptz) -> Result<(), String> {
    let cam = configured_camera(dir, index)?;
    let args = crate::direct_args(&cam.config)?;
    momcozy_bridge::ptz(&args, command)
        .map_err(|e| format!("{}: camera control failed: {e}", cam.name))
}

/// Camera bridges started on demand from the app window.
#[derive(Default)]
pub struct Viewer {
    bridges: Mutex<Vec<(String, ChildBridge)>>,
    /// VLC remote-control port per camera name.
    players: Mutex<std::collections::HashMap<String, u16>>,
    opening: Mutex<()>,
}

impl Viewer {
    /// Names of the running bridges; logs and forgets the ones that stopped.
    pub fn running(&self) -> Vec<String> {
        let mut bridges = self.bridges.lock().unwrap_or_else(PoisonError::into_inner);
        bridges.retain(|(name, child)| {
            let exited = child.exited();
            if exited {
                log(format!(
                    "{name}: camera bridge stopped; inspect private logs and refresh the session if needed"
                ));
            }
            !exited
        });
        bridges.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Stop every bridge, after a running `open` has returned.
    pub fn stop_all(&self) {
        let _serial = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        let stopped: Vec<_> = self
            .bridges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        for (_, child) in stopped {
            child.stop();
        }
    }

    /// Start the bridges of the cameras at `which` (0-based; `None`: all)
    /// unless they run, and open each camera in VLC. A camera that fails is
    /// logged and the others are still tried.
    pub fn open(&self, ctx: &Cancel, dir: &Path, which: Option<&[usize]>) -> Result<(), String> {
        let _serial = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        if ctx.sleep(Duration::ZERO) {
            return Ok(());
        }
        let cameras = load_cameras(dir)?;
        let all: Vec<usize> = (0..cameras.len()).collect();
        let player = find_player().ok_or_else(|| "install VLC".to_string())?;
        let exe =
            std::env::current_exe().map_err(|_| "cannot locate viewer executable".to_string())?;
        for &index in which.unwrap_or(&all) {
            if ctx.sleep(Duration::ZERO) {
                return Ok(());
            }
            let Some(cam) = cameras.get(index) else {
                log(format!("Error: camera {} is not configured", index + 1));
                continue;
            };
            match self.open_one(ctx, &exe, &player, dir, cam) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) => log(format!("Error: {}: {e}", cam.name)),
            }
        }
        Ok(())
    }

    /// Returns false when cancelled.
    fn open_one(
        &self,
        ctx: &Cancel,
        exe: &Path,
        player: &Path,
        dir: &Path,
        cam: &Camera,
    ) -> Result<bool, String> {
        check_player_config(cam)?;
        if !self.running().contains(&cam.name) {
            if port_ready(&cam.host, cam.port) {
                return Err(format!(
                    "local port {} is in use; stop the other viewer first",
                    cam.port
                ));
            }
            log(format!("{}: connecting to the camera …", cam.name));
            let mut started = Children(vec![start_child(exe, cam, dir)?]);
            match wait_ready(
                ctx,
                &started.0[0],
                &cam.host,
                cam.port,
                Duration::from_secs(45),
            ) {
                Ok(()) => {}
                Err(ReadyError::Cancelled) => return Ok(false),
                Err(ReadyError::Failed(e)) => return Err(e),
            }
            if let Some(child) = started.0.pop() {
                self.bridges
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((cam.name.clone(), child));
            }
        }
        let url = stream_url(cam);
        let rc_port = spawn_player(player, cam, &url)?;
        self.players
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cam.name.clone(), rc_port);
        log(format!("{}: {url} opened in VLC", cam.name));
        Ok(true)
    }

    /// Digital zoom in the camera's VLC window (the BM04 has no optical zoom).
    pub fn zoom(&self, dir: &Path, index: usize, level: u32) -> Result<(), String> {
        let cam = configured_camera(dir, index)?;
        let port = self
            .players
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&cam.name)
            .copied()
            .ok_or_else(|| format!("{}: open the camera first", cam.name))?;
        let closed = || format!("{}: VLC is closed; open the camera again", cam.name);
        let mut rc = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(2),
        )
        .map_err(|_| closed())?;
        rc.write_all(crop_command(level).as_bytes())
            .map_err(|_| closed())
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.stop_all();
    }
}

pub fn run(
    ctx: &Cancel,
    dir: &Path,
    no_player: bool,
    seconds: Duration,
    out: &mut dyn Write,
) -> Result<(), String> {
    let cameras = load_cameras(dir)?;
    if !no_player {
        cameras.iter().try_for_each(check_player_config)?;
    }
    let player = if no_player {
        None
    } else {
        Some(find_player().ok_or_else(|| "install VLC or use --no-player".to_string())?)
    };
    for cam in &cameras {
        if port_ready(&cam.host, cam.port) {
            return Err(format!(
                "local port {} is in use; stop the other viewer first",
                cam.port
            ));
        }
    }
    let exe = std::env::current_exe().map_err(|_| "cannot locate viewer executable".to_string())?;
    let mut children = Children(Vec::new());
    for cam in &cameras {
        children.0.push(start_child(&exe, cam, dir)?);
        let started = children.0.last().ok_or("cannot start camera bridge")?;
        match wait_ready(ctx, started, &cam.host, cam.port, Duration::from_secs(45)) {
            Ok(()) => {}
            Err(ReadyError::Cancelled) => return Ok(()),
            Err(ReadyError::Failed(e)) => return Err(e),
        }
        let url = stream_url(cam);
        let _ = writeln!(out, "{}: {}", cam.name, url);
        if let Some(player) = &player {
            spawn_player(player, cam, &url)?;
        }
    }
    let _ = writeln!(
        out,
        "Viewer running. Keep this window open; Ctrl+C stops the camera connections."
    );
    let deadline = (seconds > Duration::ZERO).then(|| Instant::now() + seconds);
    loop {
        if ctx.sleep(Duration::from_millis(500)) || deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(());
        }
        if children.0.iter().any(ChildBridge::exited) {
            return Err(
                "a camera bridge stopped; inspect private logs and refresh the session if needed"
                    .into(),
            );
        }
    }
}

/// `desktop` command: returns false on failure after printing `Desktop: <error>`.
pub fn command(dir: &Path, no_player: bool, seconds: i64) -> bool {
    // Argument errors are returned without the "Desktop:" prefix, like RunE.
    let Ok(secs) = u64::try_from(seconds) else {
        return false;
    };
    let Ok(dir) = absolute(dir) else { return false };
    let ctx = interrupt_context();
    match run(
        &ctx,
        &dir,
        no_player,
        Duration::from_secs(secs),
        &mut std::io::stdout(),
    ) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("Desktop: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &Path, name: &str, port: &str) {
        let mut data = serde_json::Map::new();
        data.insert("port".into(), port.into());
        data.insert("camera-name".into(), name.into());
        for key in REQUIRED {
            data.insert(key.into(), "TEST-SECRET".into());
        }
        fs::write(
            dir.join(format!("bridge-{name}.private.json")),
            serde_json::Value::Object(data).to_string(),
        )
        .expect("write");
    }

    #[test]
    fn load_cameras_rejects_duplicate_ports() {
        let dir = tempfile::tempdir().expect("tempdir");
        fixture(dir.path(), "bm04_1", "18554");
        fixture(dir.path(), "bm04_2", "18555");
        assert_eq!(load_cameras(dir.path()).expect("load").len(), 2);
        fixture(dir.path(), "bm04_2", "18554");
        assert!(load_cameras(dir.path()).is_err(), "duplicate port accepted");
    }

    #[test]
    fn manifest_traversal_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("cameras.private.json"),
            r#"["../secret.json"]"#,
        )
        .expect("write");
        assert!(load_cameras(dir.path()).is_err());
    }

    #[test]
    fn malformed_config_does_not_leak() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("bridge-1.private.json"),
            r#"{"password":"TEST-SECRET""#,
        )
        .expect("write");
        let err = load_cameras(dir.path()).expect_err("accepted");
        assert!(!err.contains("TEST-SECRET"));
    }

    #[test]
    fn camera_names_and_ports_validated() {
        let dir = tempfile::tempdir().expect("tempdir");
        fixture(dir.path(), "bm04_x", "18554");
        assert!(load_cameras(dir.path()).is_err());
        let dir = tempfile::tempdir().expect("tempdir");
        fixture(dir.path(), "bm04_1", "80");
        assert!(load_cameras(dir.path()).is_err());
        let dir = tempfile::tempdir().expect("tempdir");
        fixture(dir.path(), "bm04_1", "+18554");
        assert_eq!(load_cameras(dir.path()).expect("load")[0].port, 18554);
    }

    #[test]
    fn empty_manifest_reports_no_cameras() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("cameras.private.json"), "null").expect("write");
        assert!(
            load_cameras(dir.path())
                .expect_err("accepted")
                .starts_with("no cameras configured")
        );
    }

    #[test]
    fn wait_ready_detects_exit_and_cancellation() {
        let child = ChildBridge {
            child: Mutex::new(
                Command::new(std::env::current_exe().expect("exe"))
                    .arg("--list")
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("spawn"),
            ),
        };
        std::thread::sleep(Duration::from_millis(500));
        assert!(matches!(
            wait_ready(
                &Cancel::default(),
                &child,
                "127.0.0.1",
                1,
                Duration::from_secs(5)
            ),
            Err(ReadyError::Failed(_))
        ));
        let ctx = Cancel::default();
        ctx.cancel();
        let sleeper = ChildBridge {
            child: Mutex::new(sleeper()),
        };
        assert!(matches!(
            wait_ready(&ctx, &sleeper, "127.0.0.1", 1, Duration::from_secs(5)),
            Err(ReadyError::Cancelled)
        ));
        sleeper.stop();
    }

    fn sleeper() -> Child {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("60");
            c
        };
        platform::configure_child(&mut cmd);
        cmd.stdout(Stdio::null()).spawn().expect("spawn")
    }

    #[test]
    fn supervisor_stops_only_its_child() {
        let child = ChildBridge {
            child: Mutex::new(sleeper()),
        };
        let started = Instant::now();
        child.stop();
        assert!(child.exited(), "child not reaped");
        assert!(started.elapsed() < Duration::from_secs(4));
        child.stop();
    }

    #[test]
    fn authenticated_viewer_requires_manual_player() {
        let dir = tempfile::tempdir().expect("tempdir");
        fixture(dir.path(), "bm04_1", "18554");
        let path = dir.path().join("bridge-bm04_1.private.json");
        let mut config: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
        config.insert("rtsp-user".into(), "private-user".into());
        config.insert("rtsp-password".into(), "TEST-SECRET".into());
        fs::write(&path, serde_json::Value::Object(config).to_string()).expect("write");
        let err = run(
            &Cancel::default(),
            dir.path(),
            false,
            Duration::ZERO,
            &mut Vec::new(),
        )
        .expect_err("accepted");
        assert!(err.contains("--no-player") && !err.contains("TEST-SECRET"));
    }

    #[test]
    fn protect_runtime_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        platform::protect_directory(dir.path()).expect("protect");
        fs::write(dir.path().join("probe"), "test").expect("write after protect");
    }

    #[test]
    fn zoom_crops_the_centre() {
        assert_eq!(crop_command(1), "vcrop 0+0+0+0\n");
        assert_eq!(crop_command(2), "vcrop 480+270+480+270\n");
        assert_eq!(crop_command(4), "vcrop 720+405+720+405\n");
        assert_eq!(crop_command(0), crop_command(1));
        assert_eq!(crate::ptz_command("left"), Some(momcozy_bridge::Ptz::Left));
        assert_eq!(crate::ptz_command("zoom"), None);
    }

    #[test]
    fn url_formatting() {
        assert_eq!(join_host_port(local_host("::"), 18554), "[::1]:18554");
        assert_eq!(join_host_port(local_host(""), 18554), "127.0.0.1:18554");
    }
}
