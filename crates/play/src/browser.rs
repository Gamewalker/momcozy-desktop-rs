//! Port of `goopdl.browser_oauth.capture_oauth_credentials`: open Google's
//! EmbeddedSetup in an isolated Chromium-family browser and read the one-time
//! `oauth_token` cookie and account email over the DevTools protocol.
use crate::Fail;
use serde_json::{Value, json};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const EMBEDDED_SETUP_URL: &str = "https://accounts.google.com/EmbeddedSetup";

type Socket = WebSocket<TcpStream>;

/// `capture_oauth_credentials(timeout)` -> (email, oauth_token).
/// `BrowserOAuth` for goopdl's `BrowserOAuthError`, `Other` for the
/// exceptions it lets escape.
pub(crate) fn capture_oauth_credentials(timeout: Duration) -> Result<(String, String), Fail> {
    let browser = find_browser()?;
    let port = free_port()?;
    let origin = format!("http://127.0.0.1:{port}");
    let profile = tempfile::Builder::new()
        .prefix("goopdl-browser-")
        .tempdir()
        .map_err(|_| Fail::Other)?;
    let mut process = Command::new(&browser)
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--remote-allow-origins={origin}"))
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            EMBEDDED_SETUP_URL,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Fail::BrowserOAuth)?;
    let result = wait_for_debugger(port, &mut process)
        .and_then(|url| wait_for_oauth_credentials(&url, &origin, &mut process, timeout));
    stop_browser(&mut process);
    // TemporaryDirectory cleanup errors escape in goopdl as well.
    profile.close().map_err(|_| Fail::Other)?;
    result
}

/// `_find_browser`.
pub(crate) fn find_browser() -> Result<PathBuf, Fail> {
    let configured = std::env::var("GOOPDL_BROWSER").unwrap_or_default();
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = expand_user(configured);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(Fail::BrowserOAuth)
        };
    }
    browser_candidates()
        .into_iter()
        .find(|c| c.is_file())
        .ok_or(Fail::BrowserOAuth)
}

fn expand_user(path: &str) -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    match (path.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(path),
    }
}

/// `_browser_candidates`.
pub(crate) fn browser_candidates() -> Vec<PathBuf> {
    let names = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
        "brave-browser",
    ];
    let mut candidates: Vec<PathBuf> = names.iter().filter_map(|name| which(name)).collect();
    if cfg!(windows) {
        let relative = [
            "Google/Chrome/Application/chrome.exe",
            "Microsoft/Edge/Application/msedge.exe",
            "BraveSoftware/Brave-Browser/Application/brave.exe",
        ];
        for root in ["LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)"] {
            if let Some(root) = std::env::var_os(root).filter(|r| !r.is_empty()) {
                candidates.extend(relative.iter().map(|r| Path::new(&root).join(r)));
            }
        }
    } else if cfg!(target_os = "macos") {
        candidates.extend(
            [
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ]
            .map(PathBuf::from),
        );
    }
    candidates
}

/// `shutil.which` over `PATH` (Windows: with `PATHEXT`; the current
/// directory is not searched first).
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            extensions
                .iter()
                .map(|ext| dir.join(format!("{name}{ext}")))
                .find(|candidate| is_executable(candidate))
        })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// `_free_port`.
fn free_port() -> Result<u16, Fail> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .map(|addr| addr.port())
        .map_err(|_| Fail::BrowserOAuth)
}

fn exited(process: &mut Child) -> bool {
    !matches!(process.try_wait(), Ok(None))
}

/// `_wait_for_debugger` (15 s, polling `/json/version` every 0.1 s).
fn wait_for_debugger(port: u16, process: &mut Child) -> Result<String, Fail> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let url = format!("http://127.0.0.1:{port}/json/version");
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .map_err(|_| Fail::BrowserOAuth)?;
    while Instant::now() < deadline {
        if exited(process) {
            return Err(Fail::BrowserOAuth);
        }
        let body = client.get(&url).send().and_then(|r| r.bytes());
        if let Some(version) = body
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            if !version.is_object() {
                return Err(Fail::Other); // `.get` on a non-dict raises AttributeError
            }
            if let Some(ws) = version["webSocketDebuggerUrl"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                return Ok(ws.to_owned());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(Fail::BrowserOAuth)
}

/// `websocket.create_connection(url, origin=origin, timeout=2)` without proxies.
fn connect(websocket_url: &str, origin: &str) -> Result<Socket, Fail> {
    let mut request = websocket_url
        .into_client_request()
        .map_err(|_| Fail::BrowserOAuth)?;
    let origin = origin.parse().map_err(|_| Fail::BrowserOAuth)?;
    request.headers_mut().insert("Origin", origin);
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(Fail::BrowserOAuth)?
        .trim_matches(['[', ']']);
    let addr: SocketAddr = (
        host.parse::<std::net::IpAddr>()
            .map_err(|_| Fail::BrowserOAuth)?,
        uri.port_u16().unwrap_or(80),
    )
        .into();
    let timeout = Some(Duration::from_secs(2));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|_| Fail::BrowserOAuth)?;
    stream
        .set_read_timeout(timeout)
        .map_err(|_| Fail::BrowserOAuth)?;
    stream
        .set_write_timeout(timeout)
        .map_err(|_| Fail::BrowserOAuth)?;
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|_| Fail::BrowserOAuth)
}

/// A DevTools request failure: a socket timeout (retried while polling
/// cookies) or any other failure.
enum CdpError {
    Timeout,
    Fail(Fail),
}

impl From<CdpError> for Fail {
    fn from(error: CdpError) -> Self {
        match error {
            CdpError::Timeout => Fail::BrowserOAuth,
            CdpError::Fail(fail) => fail,
        }
    }
}

fn socket_error(error: tungstenite::Error) -> CdpError {
    match error {
        tungstenite::Error::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            CdpError::Timeout
        }
        _ => CdpError::Fail(Fail::BrowserOAuth),
    }
}

/// `_cdp_request` + `_receive_response`.
fn cdp_request(
    socket: &mut Socket,
    request_id: &mut u64,
    method: &str,
    params: Option<Value>,
    session_id: Option<&str>,
) -> Result<Value, CdpError> {
    let id = *request_id + 1;
    let mut message = json!({"id": id, "method": method});
    if let Some(params) = params {
        message["params"] = params;
    }
    if let Some(session_id) = session_id {
        message["sessionId"] = json!(session_id);
    }
    socket
        .send(Message::text(message.to_string()))
        .map_err(socket_error)?;
    *request_id = id;
    loop {
        let text = match socket.read().map_err(socket_error)? {
            Message::Text(text) => text.as_bytes().to_vec(),
            Message::Binary(bytes) => bytes.to_vec(),
            _ => continue,
        };
        let Ok(message) = serde_json::from_slice::<Value>(&text) else {
            continue;
        };
        if !message.is_object() {
            return Err(CdpError::Fail(Fail::Other)); // AttributeError in goopdl
        }
        if message["id"] == json!(id) {
            return Ok(message);
        }
    }
}

/// `_raise_cdp_error`.
fn check(response: &Value) -> Result<(), Fail> {
    match response.get("error") {
        Some(error) if is_truthy(error) => Err(Fail::BrowserOAuth),
        _ => Ok(()),
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `_attach_page`.
fn attach_page(socket: &mut Socket, request_id: &mut u64) -> Result<String, Fail> {
    let response = cdp_request(socket, request_id, "Target.getTargets", None, None)?;
    check(&response)?;
    let targets = response["result"]["targetInfos"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let pages: Vec<&Value> = targets.iter().filter(|t| t["type"] == "page").collect();
    let target = pages
        .iter()
        .find(|t| {
            t["url"]
                .as_str()
                .unwrap_or("")
                .contains("accounts.google.com")
        })
        .or(pages.first())
        .ok_or(Fail::BrowserOAuth)?;
    let target_id = target.get("targetId").cloned().ok_or(Fail::Other)?; // KeyError
    let response = cdp_request(
        socket,
        request_id,
        "Target.attachToTarget",
        Some(json!({"targetId": target_id, "flatten": true})),
        None,
    )?;
    check(&response)?;
    match &response["result"]["sessionId"] {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        _ => Err(Fail::BrowserOAuth),
    }
}

/// `_oauth_token`.
pub(crate) fn oauth_token(cookies: &[Value]) -> Option<String> {
    cookies.iter().find_map(|cookie| {
        let domain = cookie["domain"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches('.');
        let value = cookie["value"].as_str().unwrap_or("");
        (cookie["name"] == "oauth_token"
            && (domain == "accounts.google.com" || domain.ends_with(".accounts.google.com"))
            && value.starts_with("oauth2_4/"))
        .then(|| value.to_owned())
    })
}

/// `_profile_email`.
pub(crate) fn profile_email(response: &Value) -> Option<String> {
    let value = response["result"]["result"]["value"].as_str()?;
    value.contains('@').then(|| value.trim().to_owned())
}

/// `_wait_for_oauth_credentials`.
pub(crate) fn wait_for_oauth_credentials(
    websocket_url: &str,
    origin: &str,
    process: &mut Child,
    timeout: Duration,
) -> Result<(String, String), Fail> {
    let deadline = Instant::now() + timeout;
    let mut socket = connect(websocket_url, origin)?;
    let result = poll_credentials(&mut socket, process, deadline);
    let _ = socket.close(None);
    let _ = socket.flush();
    result
}

fn poll_credentials(
    socket: &mut Socket,
    process: &mut Child,
    deadline: Instant,
) -> Result<(String, String), Fail> {
    let mut request_id = 0;
    let session_id = attach_page(socket, &mut request_id)?;
    while Instant::now() < deadline {
        if exited(process) {
            return Err(Fail::BrowserOAuth);
        }
        let response = match cdp_request(socket, &mut request_id, "Storage.getCookies", None, None)
        {
            Err(CdpError::Timeout) => continue,
            other => other?,
        };
        check(&response)?;
        let cookies = response["result"]["cookies"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(token) = oauth_token(&cookies) {
            let expression = "document.querySelector('[data-profile-identifier][data-email]')?.getAttribute('data-email') || ''";
            let response = cdp_request(
                socket,
                &mut request_id,
                "Runtime.evaluate",
                Some(json!({"expression": expression, "returnByValue": true})),
                Some(&session_id),
            )?;
            check(&response)?;
            if let Some(email) = profile_email(&response) {
                return Ok((email, token));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(Fail::BrowserOAuth)
}

/// `_stop_browser`: terminate, wait up to 5 s, then kill.
pub(crate) fn stop_browser(process: &mut Child) {
    if exited(process) {
        return;
    }
    #[cfg(unix)]
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_child(process),
        rustix::process::Signal::TERM,
    );
    #[cfg(not(unix))]
    let _ = process.kill();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if exited(process) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = process.kill();
    let _ = process.wait();
}
