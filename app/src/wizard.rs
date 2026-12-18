//! First-run setup assistant on an ephemeral loopback port (port of
//! `bridge/cmd/setupwizard`, without the Home Assistant app mode).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::{desktop, gojson, platform};

const PAGE: &str = include_str!("../assets/ui.html");
const MAX_APK_UPLOAD_BYTES: usize = 1024 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 1 << 20;

/// How to start the setup helper: normally this executable with `setup-helper`.
#[derive(Clone, Debug)]
pub struct Helper {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Helper {
    pub fn bundled() -> Helper {
        let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("momcozy-desktop"));
        Helper {
            program,
            args: vec!["setup-helper".into()],
        }
    }
}

/// An operation context: cancelled by `cancel`, the 20 minute limit or shutdown.
#[derive(Clone)]
pub struct OpCtx {
    token: CancellationToken,
    timed_out: Arc<AtomicBool>,
}

impl OpCtx {
    fn new(parent: &CancellationToken, limit: Duration) -> OpCtx {
        let ctx = OpCtx {
            token: parent.child_token(),
            timed_out: Arc::new(AtomicBool::new(false)),
        };
        let (token, timed_out) = (ctx.token.clone(), ctx.timed_out.clone());
        tokio::spawn(async move {
            tokio::select! {
                () = token.cancelled() => {}
                () = tokio::time::sleep(limit) => { timed_out.store(true, Ordering::SeqCst); token.cancel(); }
            }
        });
        ctx
    }
    #[cfg(test)]
    pub fn background() -> OpCtx {
        OpCtx {
            token: CancellationToken::new(),
            timed_out: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct Operation {
    id: Arc<()>,
    cancel: CancellationToken,
    done: CancellationToken,
}

#[derive(Default)]
struct WizardState {
    ready_dir: String,
    /// The folder the camera buttons use once a new setup was launched.
    active_dir: String,
}

/// The app stops when its window has not polled for this long.
const IDLE_LIMIT: Duration = Duration::from_secs(2 * 60);

pub struct Server {
    token: String,
    origin: String,
    helper: Helper,
    data_dir: String,
    shutdown: CancellationToken,
    state: Mutex<WizardState>,
    operation: Mutex<Option<Operation>>,
    viewer: Arc<desktop::Viewer>,
    stop: desktop::Cancel,
    last_seen: Mutex<Instant>,
    /// Cameras a PTZ move started and no stop ended yet, stopped on shutdown.
    /// The blocking PTZ call owns the lock, so shutdown waits for a move in flight.
    moving: Arc<tokio::sync::Mutex<Vec<(PathBuf, usize)>>>,
}

/// The answer to one app command.
#[derive(Debug)]
pub enum Reply {
    Json(Value),
    /// Another setup operation is still running.
    Busy,
    /// A malformed request.
    Invalid(&'static str),
}

fn fail(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": code, "message": message})
}

fn security_headers(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

/// Go's `http.Error`.
fn http_error(status: StatusCode, message: &str) -> Response {
    let mut response = (status, format!("{message}\n")).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn write_json(value: &Value) -> Response {
    json_response(StatusCode::OK, value)
}

fn json_response(status: StatusCode, value: &Value) -> Response {
    let mut response = (status, gojson::encode(value) + "\n").into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn busy() -> Response {
    json_response(
        StatusCode::CONFLICT,
        &json!({"ok": false, "error": "setup_busy", "message": "Another setup operation is still running."}),
    )
}

/// html/template escaping of `{{.DataDir}}` in an attribute value.
fn escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&#34;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '+' => out.push_str("&#43;"),
            '\0' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

pub fn render_page(token: &str, data_dir: &str) -> String {
    PAGE.replace("{{.DataDir}}", &escape_attr(data_dir))
        .replace("{{.Token}}", &gojson::encode(&Value::String(token.into())))
}

impl Server {
    pub fn new(
        token: String,
        origin: String,
        helper: Helper,
        data_dir: String,
        shutdown: CancellationToken,
    ) -> Server {
        Server {
            token,
            origin,
            helper,
            data_dir,
            shutdown,
            state: Mutex::new(WizardState::default()),
            operation: Mutex::new(None),
            viewer: Arc::default(),
            stop: desktop::Cancel::default(),
            last_seen: Mutex::new(Instant::now()),
            moving: Arc::default(),
        }
    }

    /// The data directory the app started with.
    pub fn data_dir(&self) -> &str {
        &self.data_dir
    }

    fn touch(&self) {
        if let Ok(mut seen) = self.last_seen.lock() {
            *seen = Instant::now();
        }
    }

    fn idle(&self) -> bool {
        self.last_seen
            .lock()
            .map_or(true, |seen| seen.elapsed() > IDLE_LIMIT)
    }

    /// The configuration the camera buttons use: the last completed setup,
    /// else the data directory.
    fn viewer_dir(&self) -> String {
        match self.state.lock() {
            Ok(state) if !state.active_dir.is_empty() => state.active_dir.clone(),
            _ => self.data_dir.clone(),
        }
    }

    /// Open cameras in the background; progress and errors go to the log.
    fn open_cameras(&self, dir: String, which: Option<Vec<usize>>, restart: bool) {
        let (viewer, stop) = (self.viewer.clone(), self.stop.clone());
        std::thread::spawn(move || {
            if restart {
                viewer.stop_all();
            }
            if let Err(e) = viewer.open(&stop, Path::new(&dir), which.as_deref()) {
                desktop::log(format!("Error: {e}"));
            }
        });
    }

    fn app_state(&self, since: u64) -> Value {
        let dir = self.viewer_dir();
        let (cameras, error) = match desktop::load_cameras(Path::new(&dir)) {
            Ok(cameras) => (cameras.into_iter().map(|c| c.name).collect(), None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let (log, next) = desktop::log_since(since);
        json!({
            "ok": true,
            "configured": command_for_dir(Path::new(&dir)) == "desktop",
            "dataDir": dir,
            "cameras": cameras,
            "error": error,
            "running": self.viewer.running(),
            "log": log,
            "next": next,
        })
    }

    fn begin_operation(self: &Arc<Self>) -> Option<(OpCtx, Finish)> {
        let mut operation = self.operation.lock().ok()?;
        if operation.is_some() {
            return None;
        }
        let ctx = OpCtx::new(&self.shutdown, Duration::from_secs(20 * 60));
        let done = CancellationToken::new();
        let id = Arc::new(());
        *operation = Some(Operation {
            id: id.clone(),
            cancel: ctx.token.clone(),
            done: done.clone(),
        });
        Some((
            ctx.clone(),
            Finish {
                id,
                server: self.clone(),
                ctx,
                done,
            },
        ))
    }

    async fn cancel_operation(&self) -> bool {
        let current = self
            .operation
            .lock()
            .ok()
            .and_then(|op| op.as_ref().map(|o| (o.cancel.clone(), o.done.clone())));
        let Some((cancel, done)) = current else {
            return false;
        };
        cancel.cancel();
        done.cancelled().await;
        true
    }

    pub async fn serve(self: Arc<Self>, request: Request) -> Response {
        let mut response = self.route(request).await;
        security_headers(response.headers_mut());
        response
    }

    async fn route(self: &Arc<Self>, request: Request) -> Response {
        let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; frame-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
        let mut response = self.route_inner(request).await;
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(csp),
        );
        response
    }

    async fn route_inner(self: &Arc<Self>, request: Request) -> Response {
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if host != self.origin.trim_start_matches("http://") {
            return http_error(StatusCode::FORBIDDEN, "Invalid host");
        }
        let path = percent_encoding::percent_decode_str(request.uri().path())
            .decode_utf8_lossy()
            .into_owned();
        let base = format!("/{}/", self.token);
        if path == base && request.method() == Method::GET {
            self.touch();
            let mut response = render_page(&self.token, &self.data_dir).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            return response;
        }
        let is_api = path == format!("{base}api");
        let is_upload = path == format!("{base}upload");
        if !is_api && !is_upload {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        if request.method() != Method::POST {
            return http_error(StatusCode::METHOD_NOT_ALLOWED, "POST required");
        }
        let headers = request.headers().clone();
        let header_value = |name: &str| {
            headers
                .get(name)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        if header_value("origin") != self.origin || header_value("x-setup-token") != self.token {
            return http_error(StatusCode::FORBIDDEN, "Invalid setup request");
        }
        self.touch();
        let content_type = header_value("content-type");
        if (is_api && !content_type.starts_with("application/json"))
            || (is_upload && !content_type.starts_with("multipart/form-data"))
        {
            return http_error(StatusCode::FORBIDDEN, "Invalid setup request");
        }
        if is_upload {
            let Some((ctx, _finish)) = self.begin_operation() else {
                return busy();
            };
            return write_json(
                &self
                    .handle_apk_upload(&ctx, &content_type, request.into_body())
                    .await,
            );
        }
        let body = read_limited(request.into_body(), 1 << 20).await;
        let input = serde_json::Deserializer::from_slice(&body)
            .into_iter::<Value>()
            .next();
        let Some(Ok(Value::Object(input))) = input else {
            return http_error(StatusCode::BAD_REQUEST, "Invalid JSON");
        };
        match self.call(input).await {
            Reply::Json(value) => write_json(&value),
            Reply::Busy => busy(),
            Reply::Invalid(message) => http_error(StatusCode::BAD_REQUEST, message),
        }
    }

    /// Runs one app command, as the page's `api` requests and the app window send it.
    pub async fn call(self: &Arc<Self>, mut input: Map<String, Value>) -> Reply {
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if command == "cancel" {
            let cancelled = self.cancel_operation().await;
            return Reply::Json(json!({"ok": true, "cancelled": cancelled}));
        }
        if command == "state" {
            let since = input.get("since").and_then(Value::as_u64).unwrap_or(0);
            return Reply::Json(self.app_state(since));
        }
        if command == "open" {
            let which = input
                .get("cameras")
                .and_then(Value::as_array)
                .and_then(|list| {
                    list.iter()
                        .map(|i| i.as_u64().and_then(|i| usize::try_from(i).ok()))
                        .collect::<Option<Vec<usize>>>()
                });
            let Some(which) = which.filter(|w| !w.is_empty() && w.iter().all(|&i| i < 64)) else {
                return Reply::Invalid("Invalid cameras");
            };
            self.open_cameras(self.viewer_dir(), Some(which), false);
            return Reply::Json(json!({"ok": true}));
        }
        if command == "ptz" || command == "zoom" {
            let index = input
                .get("camera")
                .and_then(Value::as_u64)
                .and_then(|i| usize::try_from(i).ok());
            let direction = input
                .get("direction")
                .and_then(Value::as_str)
                .and_then(crate::ptz_command);
            let level = input
                .get("level")
                .and_then(Value::as_u64)
                .and_then(|l| u32::try_from(l).ok())
                .filter(|l| (1..=8).contains(l));
            let (dir, viewer) = (PathBuf::from(self.viewer_dir()), self.viewer.clone());
            let result = match (index, command.as_str(), direction, level) {
                (Some(i), "ptz", Some(d), _) => {
                    let mut moving = self.moving.clone().lock_owned().await;
                    let stop = d == momcozy_bridge::Ptz::Stop;
                    if !stop && self.shutdown.is_cancelled() {
                        return Reply::Json(
                            json!({"ok": false, "message": "The app is quitting."}),
                        );
                    }
                    tokio::task::spawn_blocking(move || {
                        let target = (dir.clone(), i);
                        if !stop && !moving.contains(&target) {
                            moving.push(target.clone());
                        }
                        let result = desktop::ptz(&dir, i, d);
                        // A failed stop keeps the camera tracked for the shutdown stop.
                        if stop && result.is_ok() {
                            moving.retain(|t| *t != target);
                        }
                        result
                    })
                    .await
                }
                (Some(i), "zoom", _, Some(l)) => {
                    tokio::task::spawn_blocking(move || viewer.zoom(&dir, i, l)).await
                }
                _ => return Reply::Invalid("Invalid camera control"),
            };
            return Reply::Json(match result {
                Ok(Ok(())) => json!({"ok": true}),
                Ok(Err(e)) => {
                    desktop::log(format!("Error: {e}"));
                    json!({"ok": false, "message": e})
                }
                Err(_) => json!({"ok": false, "message": "Camera control failed."}),
            });
        }
        if command == "close" {
            // Shutdown also cancels a running setup operation.
            self.shutdown.cancel();
            return Reply::Json(json!({"ok": true}));
        }
        let Some((ctx, _finish)) = self.begin_operation() else {
            return Reply::Busy;
        };
        if command == "launch" {
            let Ok(mut state) = self.state.lock() else {
                return Reply::Json(fail("setup_failed", "Setup state unavailable."));
            };
            if state.ready_dir.is_empty() {
                return Reply::Json(json!({"ok": false, "message": "Complete setup first."}));
            }
            let dir = state.ready_dir.clone();
            state.active_dir.clone_from(&dir);
            drop(state);
            // A new configuration replaces the bridges of the previous one.
            self.open_cameras(dir, None, true);
            return Reply::Json(json!({"ok": true}));
        }
        if input
            .get("dataDir")
            .and_then(Value::as_str)
            .is_none_or(|d| d.trim().is_empty())
        {
            input.insert("dataDir".into(), Value::String(self.data_dir.clone()));
        }
        if command != "preparePlay" && command != "configure" {
            return Reply::Invalid("Unknown action");
        }
        let result = invoke_helper(&ctx, &self.helper, &Value::Object(input)).await;
        if command == "configure"
            && result.get("ok").and_then(Value::as_bool) == Some(true)
            && let Ok(mut state) = self.state.lock()
        {
            state.ready_dir = result
                .get("dataDir")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        Reply::Json(result)
    }

    async fn handle_apk_upload(&self, ctx: &OpCtx, content_type: &str, body: Body) -> Value {
        let Ok(boundary) = multer::parse_boundary(content_type) else {
            return fail("apk_upload", "The APK upload could not be read.");
        };
        let limited = http_body_util::Limited::new(body, MAX_APK_UPLOAD_BYTES);
        let stream = http_body_util::BodyDataStream::new(limited);
        let mut multipart = multer::Multipart::new(stream, boundary);
        let upload_dir = match tempfile::Builder::new()
            .prefix("momcozy-apk-upload-")
            .tempdir()
        {
            Ok(dir) => dir,
            Err(_) => {
                return fail(
                    "apk_upload",
                    "The APK upload could not be stored temporarily.",
                );
            }
        };
        let _ = platform::protect_directory(upload_dir.path());
        let mut input = Map::new();
        input.insert("command".into(), "prepareApks".into());
        input.insert("allowFallback".into(), false.into());
        let mut base_apk: Option<PathBuf> = None;
        let mut arm64_apk: Option<PathBuf> = None;
        loop {
            let next = tokio::select! {
                () = ctx.token.cancelled() => return fail("apk_upload", "The APK upload was interrupted."),
                next = multipart.next_field() => next,
            };
            let mut field = match next {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(_) => return fail("apk_upload", "The APK upload was interrupted."),
            };
            let name = field.name().unwrap_or("").to_string();
            let has_file = field.file_name().is_some_and(|f| !f.is_empty());
            if (name == "baseApk" || name == "arm64Apk") && has_file {
                let slot = if name == "baseApk" {
                    &mut base_apk
                } else {
                    &mut arm64_apk
                };
                if slot.is_some() {
                    return fail("apk_upload", "Each APK may only be uploaded once.");
                }
                let path = upload_dir.path().join(format!("{name}.apk"));
                let Ok(mut file) = create_new_private(&path).await else {
                    return fail(
                        "apk_upload",
                        "The APK upload could not be stored temporarily.",
                    );
                };
                let mut written = 0usize;
                loop {
                    let chunk = tokio::select! {
                        () = ctx.token.cancelled() => return fail("apk_upload", "Both APK files must be complete and non-empty."),
                        chunk = field.chunk() => chunk,
                    };
                    match chunk {
                        Ok(Some(bytes)) => {
                            written += bytes.len();
                            if file.write_all(&bytes).await.is_err() {
                                return fail(
                                    "apk_upload",
                                    "Both APK files must be complete and non-empty.",
                                );
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            return fail(
                                "apk_upload",
                                "Both APK files must be complete and non-empty.",
                            );
                        }
                    }
                }
                if file.flush().await.is_err() || written == 0 {
                    return fail(
                        "apk_upload",
                        "Both APK files must be complete and non-empty.",
                    );
                }
                *slot = Some(path);
                continue;
            }
            let mut value = Vec::new();
            loop {
                let chunk = tokio::select! {
                    () = ctx.token.cancelled() => return fail("invalid_request", "An upload field is invalid."),
                    chunk = field.chunk() => chunk,
                };
                match chunk {
                    Ok(Some(bytes)) => {
                        value.extend_from_slice(&bytes);
                        if value.len() > 4096 {
                            return fail("invalid_request", "An upload field is invalid.");
                        }
                    }
                    Ok(None) => break,
                    Err(_) => return fail("invalid_request", "An upload field is invalid."),
                }
            }
            let text = String::from_utf8_lossy(&value).trim().to_string();
            if name == "dataDir" {
                input.insert(name, text.into());
            } else if name == "replaceExisting" {
                input.insert(name, (text == "true").into());
            }
        }
        let (Some(base), Some(arm64)) = (base_apk, arm64_apk) else {
            return fail("apk_missing", "Select both the base APK and the ARM64 APK.");
        };
        self.prepare_apks_with(ctx, input, &base, &arm64).await
    }

    /// Checks two APK files the user picked in the app window; they stay where they are.
    pub async fn prepare_apks(
        self: &Arc<Self>,
        data_dir: &str,
        replace_existing: bool,
        base: &Path,
        arm64: &Path,
    ) -> Reply {
        let Some((ctx, _finish)) = self.begin_operation() else {
            return Reply::Busy;
        };
        let mut input = Map::new();
        input.insert("command".into(), "prepareApks".into());
        input.insert("allowFallback".into(), false.into());
        input.insert("dataDir".into(), data_dir.trim().into());
        input.insert("replaceExisting".into(), replace_existing.into());
        Reply::Json(self.prepare_apks_with(&ctx, input, base, arm64).await)
    }

    async fn prepare_apks_with(
        &self,
        ctx: &OpCtx,
        mut input: Map<String, Value>,
        base: &Path,
        arm64: &Path,
    ) -> Value {
        let mut data_dir = input
            .get("dataDir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if data_dir.is_empty() {
            data_dir.clone_from(&self.data_dir);
        }
        input.insert(
            "appCacheDir".into(),
            Path::new(&data_dir)
                .join("app-cache")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        input.insert("dataDir".into(), data_dir.into());
        input.insert("baseApk".into(), base.to_string_lossy().into_owned().into());
        input.insert(
            "arm64Apk".into(),
            arm64.to_string_lossy().into_owned().into(),
        );
        invoke_helper(ctx, &self.helper, &Value::Object(input)).await
    }
}

/// Releases the operation slot (Go's `finish`), also when the request is dropped.
struct Finish {
    id: Arc<()>,
    server: Arc<Server>,
    ctx: OpCtx,
    done: CancellationToken,
}

impl Drop for Finish {
    fn drop(&mut self) {
        self.ctx.token.cancel();
        if let Ok(mut operation) = self.server.operation.lock()
            && operation
                .as_ref()
                .is_some_and(|o| Arc::ptr_eq(&o.id, &self.id))
        {
            *operation = None;
        }
        self.done.cancel();
    }
}

async fn create_new_private(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

async fn read_limited(body: Body, limit: usize) -> Bytes {
    let mut stream = body.into_data_stream();
    let mut buffer = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let room = limit.saturating_sub(buffer.len());
        buffer.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buffer.len() >= limit {
            break;
        }
    }
    Bytes::from(buffer)
}

/// Run the helper with `input` on stdin and return its JSON object
/// (port of `invokeHelper`).
pub async fn invoke_helper(ctx: &OpCtx, helper: &Helper, input: &Value) -> Value {
    if std::fs::metadata(&helper.program).is_err() {
        return fail(
            "helper_missing",
            "The setup helper is missing. Extract the complete setup bundle, including its setup-helper folder.",
        );
    }
    let payload = gojson::encode(input);
    let mut command = tokio::process::Command::new(&helper.program);
    command
        .args(&helper.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let Ok(mut child) = command.spawn() else {
        return fail("helper_failed", "The setup helper could not start.");
    };
    let Ok(_group) = HelperGroup::attach(&child) else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return fail("helper_failed", "Cannot supervise the setup helper.");
    };
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            let _ = stdin.write_all(payload.as_bytes()).await;
        });
    }
    let reader = child.stdout.take().map(|mut stdout| {
        tokio::spawn(async move {
            let mut output = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => return (output, false),
                    Ok(n) if output.len() + n > OUTPUT_LIMIT => return (output, true),
                    Ok(n) => output.extend_from_slice(&chunk[..n]),
                }
            }
        })
    });
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        () = ctx.token.cancelled() => { let _ = child.start_kill(); child.wait().await.ok() }
    };
    let (output, overflow) = match reader {
        Some(task) => match tokio::time::timeout(Duration::from_secs(2), task).await {
            Ok(Ok(result)) => result,
            _ => (Vec::new(), false),
        },
        None => (Vec::new(), false),
    };
    if !overflow && let Ok(Value::Object(result)) = serde_json::from_slice::<Value>(&output) {
        return Value::Object(result);
    }
    let wait_failed = overflow || ctx.token.is_cancelled() || !status.is_some_and(|s| s.success());
    if wait_failed {
        desktop::log(format!(
            "Momcozy setup helper ended unexpectedly: {}",
            describe(status.as_ref(), overflow)
        ));
        if ctx.token.is_cancelled() {
            if ctx.timed_out.load(Ordering::SeqCst) {
                return fail(
                    "helper_timeout",
                    "The setup helper timed out before it could return an error.",
                );
            }
            return fail("helper_cancelled", "The setup operation was cancelled.");
        }
        if status.is_some_and(|s| s.code().is_none()) {
            return fail(
                "helper_terminated",
                "The setup helper was terminated unexpectedly, usually because the system ran out of memory. Check the log.",
            );
        }
        return fail(
            "helper_failed",
            "The setup helper stopped before it could return an error. Check the log.",
        );
    }
    fail(
        "helper_failed",
        "The setup helper returned an invalid response.",
    )
}

fn describe(status: Option<&std::process::ExitStatus>, overflow: bool) -> String {
    match (status, overflow) {
        (_, true) => "helper output limit".into(),
        (Some(status), _) => status.to_string(),
        (None, _) => "wait failed".into(),
    }
}

/// Kills everything the helper started (browser, adb) once it is done.
struct HelperGroup {
    #[cfg(unix)]
    pid: Option<u32>,
    #[cfg(windows)]
    _job: win32job::Job,
}

impl HelperGroup {
    #[cfg(unix)]
    fn attach(child: &tokio::process::Child) -> Result<HelperGroup, ()> {
        Ok(HelperGroup { pid: child.id() })
    }

    #[cfg(windows)]
    fn attach(child: &tokio::process::Child) -> Result<HelperGroup, ()> {
        let mut info = win32job::ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = win32job::Job::create_with_limit_info(&info).map_err(|_| ())?;
        let handle = child.raw_handle().ok_or(())?;
        job.assign_process(handle as isize).map_err(|_| ())?;
        Ok(HelperGroup { _job: job })
    }
}

#[cfg(unix)]
impl Drop for HelperGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            platform::kill_group(pid);
        }
    }
}

fn random_token() -> std::io::Result<String> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    Ok(hex::encode(nonce))
}

async fn handle(State(server): State<Arc<Server>>, request: Request) -> Response {
    server.serve(request).await
}

/// The app: setup assistant, camera buttons and log in one window. `show`
/// presents the app and returns whether a native window owns the app's lifetime;
/// otherwise the page at the URL is served to a browser.
pub async fn run(
    helper: Helper,
    data_dir: PathBuf,
    shutdown: CancellationToken,
    show: impl FnOnce(String, Arc<Server>) -> bool + Send + 'static,
) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let token = random_token().map_err(|e| e.to_string())?;
    let origin = format!("http://{address}");
    let server = Arc::new(Server::new(
        token.clone(),
        origin.clone(),
        helper,
        data_dir.to_string_lossy().into_owned(),
        shutdown.clone(),
    ));
    let app = axum::Router::new()
        .fallback(handle)
        .layer(DefaultBodyLimit::disable())
        .with_state(server.clone());
    let url = format!("{origin}/{token}/");
    let shown = server.clone();
    let windowed = tokio::task::spawn_blocking(move || show(url, shown))
        .await
        .unwrap_or(false);
    desktop::log(match windowed {
        true if cfg!(target_os = "macos") => {
            "Momcozy Desktop started. Closing the window keeps the cameras running; quit from the Dock or with Cmd+Q."
        }
        true if cfg!(windows) => {
            "Momcozy Desktop started. Closing the window keeps the cameras running in the tray; quit from the tray icon."
        }
        _ => "Momcozy Desktop started. Keep this window open; closing it stops the cameras.",
    });
    // Ctrl+C in a terminal and the window's Quit button end the app alike.
    let interrupt = desktop::interrupt_context();
    // Stop camera starts as soon as shutdown begins, not after requests drain.
    let (stop_cameras, stopping) = (server.stop.clone(), shutdown.clone());
    tokio::spawn(async move {
        stopping.cancelled().await;
        stop_cameras.cancel();
    });
    let on_interrupt = shutdown.clone();
    std::thread::spawn(move || {
        while !interrupt.sleep(Duration::from_secs(3600)) {}
        on_interrupt.cancel();
    });
    let (watched, idle) = (server.clone(), shutdown.clone());
    // A browser tab gives no close event, so an idle page ends the app instead.
    if !windowed {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if watched.idle() {
                    println!("The app window was closed; stopping.");
                    idle.cancel();
                    return;
                }
            }
        });
    }
    if windowed {
        // The window calls the server directly; nothing is served over HTTP.
        drop(listener);
        shutdown.cancelled().await;
    } else {
        serve(listener, app, &shutdown).await?;
    }
    // Waits for a PTZ call in flight; later moves see the shutdown and are refused.
    let (viewer, moving) = (
        server.viewer.clone(),
        std::mem::take(&mut *server.moving.lock().await),
    );
    tokio::task::spawn_blocking(move || {
        // A move whose stop never came (quit while holding an arrow) would turn to the end stop.
        for (dir, i) in moving {
            if let Err(e) = desktop::ptz(&dir, i, momcozy_bridge::Ptz::Stop) {
                desktop::log(format!("Error: {e}"));
            }
        }
        viewer.stop_all()
    })
    .await
    .map_err(|e| e.to_string())
}

async fn serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    shutdown: &CancellationToken,
) -> Result<(), String> {
    let graceful = shutdown.clone();
    let serving = axum::serve(listener, app)
        .with_graceful_shutdown(async move { graceful.cancelled().await });
    let mut serving = std::pin::pin!(serving.into_future());
    tokio::select! {
        result = &mut serving => result.map_err(|e| e.to_string())?,
        () = shutdown.cancelled() => {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut serving).await;
        }
    }
    Ok(())
}

/// `setup` command entry: serve the app until it is closed.
pub fn command(data_dir: &Path, no_browser: bool) -> bool {
    let Ok(dir) = desktop::absolute(data_dir) else {
        return false;
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(_) => return false,
    };
    if no_browser {
        return runtime
            .block_on(run(
                Helper::bundled(),
                dir,
                CancellationToken::new(),
                |url, _| {
                    println!("Open camera setup: {url}");
                    false
                },
            ))
            .is_ok();
    }
    crate::window::run(runtime, Helper::bundled(), dir)
}

/// Go's `commandForDir`: existing or damaged configurations stay in desktop mode.
pub fn command_for_dir(dir: &Path) -> &'static str {
    match std::fs::metadata(dir.join("cameras.private.json")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return "desktop",
    }
    let has_bridge_files = std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|e| {
            e.file_name().to_str().is_some_and(|n| {
                n.starts_with("bridge-") && n.ends_with(".private.json") && n.len() >= 20
            })
        })
    });
    if has_bridge_files { "desktop" } else { "setup" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;

    const ORIGIN: &str = "http://127.0.0.1:12345";

    fn server(helper: Helper, data_dir: &str) -> Arc<Server> {
        Arc::new(Server::new(
            "secret".into(),
            ORIGIN.into(),
            helper,
            data_dir.into(),
            CancellationToken::new(),
        ))
    }

    fn no_helper() -> Helper {
        Helper {
            program: PathBuf::from("/nonexistent/helper"),
            args: vec![],
        }
    }

    async fn send(server: &Arc<Server>, request: HttpRequest<Body>) -> (StatusCode, String) {
        let response = server.clone().serve(request).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn api(host: &str, origin: &str, token: &str, body: &str) -> HttpRequest<Body> {
        let mut builder = HttpRequest::post(format!("{ORIGIN}/secret/api"))
            .header("host", host)
            .header("content-type", "application/json");
        if !origin.is_empty() {
            builder = builder.header("origin", origin);
        }
        if !token.is_empty() {
            builder = builder.header("x-setup-token", token);
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    #[tokio::test]
    async fn shutdown_knows_the_unstopped_move() {
        let dir = std::env::temp_dir().join(format!("momcozy-moving-{}", std::process::id()));
        let s = server(no_helper(), dir.to_str().expect("dir"));
        let ptz = |camera: usize, direction: &str| {
            let mut input = Map::new();
            input.insert("command".into(), json!("ptz"));
            input.insert("camera".into(), json!(camera));
            input.insert("direction".into(), json!(direction));
            input
        };
        // Without a camera configuration every call fails: the move stays tracked,
        // a failed stop does not clear it, and after shutdown no new move starts.
        s.call(ptz(1, "left")).await;
        s.call(ptz(1, "stop")).await;
        s.call(ptz(0, "up")).await;
        assert_eq!(*s.moving.lock().await, [(dir.clone(), 1), (dir.clone(), 0)]);
        s.moving.lock().await.clear();
        s.shutdown.cancel();
        s.call(ptz(1, "right")).await;
        assert!(s.moving.lock().await.is_empty());
    }

    #[tokio::test]
    async fn browser_boundary() {
        for (name, host, origin, token, want) in [
            ("valid", "127.0.0.1:12345", ORIGIN, "secret", 200),
            ("rebind", "attacker.example:12345", ORIGIN, "secret", 403),
            (
                "crossOrigin",
                "127.0.0.1:12345",
                "https://attacker.example",
                "secret",
                403,
            ),
            ("missingOrigin", "127.0.0.1:12345", "", "secret", 403),
            ("missingToken", "127.0.0.1:12345", ORIGIN, "", 403),
        ] {
            let s = server(no_helper(), "/tmp");
            let (status, _) = send(&s, api(host, origin, token, r#"{"command":"close"}"#)).await;
            assert_eq!(status.as_u16(), want, "{name}");
        }
    }

    fn get_page(s: &Arc<Server>) -> HttpRequest<Body> {
        let _ = s;
        HttpRequest::get(format!("{ORIGIN}/secret/"))
            .header("host", "127.0.0.1:12345")
            .body(Body::empty())
            .expect("request")
    }

    #[tokio::test]
    async fn page_escapes_private_directory() {
        let s = server(no_helper(), r#"C:\a"><script>bad()</script>"#);
        let (status, body) = send(&s, get_page(&s)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("<script>bad()"));
        assert!(body.contains(r#"const token="secret""#));
    }

    #[tokio::test]
    async fn page_offers_only_google_play_and_apk_upload() {
        let s = server(no_helper(), "/tmp");
        let (_, body) = send(&s, get_page(&s)).await;
        for removed in [
            r#"value="android""#,
            r#"value="cached""#,
            r#"value="signing""#,
            r#"value="config""#,
            r#"id="playEmail""#,
            r#"id="playToken""#,
            "AAS-Token",
            r#"value="ha""#,
            "{{",
        ] {
            assert!(
                !body.contains(removed),
                "obsolete control remains: {removed}"
            );
        }
        for required in [
            r#"value="play""#,
            r#"value="apks""#,
            r#"id="baseApk" type="file""#,
            r#"id="arm64Apk" type="file""#,
            "setup_busy",
            "command:'cancel'",
        ] {
            assert!(
                body.contains(required),
                "required control missing: {required}"
            );
        }
    }

    #[tokio::test]
    async fn camera_buttons_report_through_the_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = server(no_helper(), &dir.path().to_string_lossy());
        let state = |since: u64| {
            api(
                "127.0.0.1:12345",
                ORIGIN,
                "secret",
                &format!(r#"{{"command":"state","since":{since}}}"#),
            )
        };
        let (status, body) = send(&s, state(0)).await;
        assert_eq!(status, StatusCode::OK);
        let first: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(first["configured"], false);
        assert_eq!(first["cameras"], json!([]));
        for bad in [r#"[]"#, r#"["0"]"#, r#"[-1]"#, r#"[64]"#] {
            let body = format!(r#"{{"command":"open","cameras":{bad}}}"#);
            let request = api("127.0.0.1:12345", ORIGIN, "secret", &body);
            assert_eq!(send(&s, request).await.0, StatusCode::BAD_REQUEST, "{bad}");
        }
        let request = api(
            "127.0.0.1:12345",
            ORIGIN,
            "secret",
            r#"{"command":"open","cameras":[1]}"#,
        );
        assert_eq!(send(&s, request).await.0, StatusCode::OK);
        let since = first["next"].as_u64().expect("next");
        for _ in 0..100 {
            let (_, body) = send(&s, state(since)).await;
            let log: Value = serde_json::from_str(&body).expect("json");
            let lines = log["log"].as_array().expect("log").clone();
            if lines.iter().any(|l| {
                l.as_str()
                    .is_some_and(|l| l.starts_with("Error: no cameras configured"))
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("open error not logged");
    }

    #[tokio::test]
    async fn unknown_paths_methods_and_actions() {
        let s = server(no_helper(), "/tmp");
        let request = HttpRequest::get(format!("{ORIGIN}/other"))
            .header("host", "127.0.0.1:12345")
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            send(&s, request).await,
            (StatusCode::NOT_FOUND, "404 page not found\n".into())
        );
        let request = HttpRequest::get(format!("{ORIGIN}/secret/api"))
            .header("host", "127.0.0.1:12345")
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            send(&s, request).await,
            (StatusCode::METHOD_NOT_ALLOWED, "POST required\n".into())
        );
        assert_eq!(
            send(
                &s,
                api(
                    "127.0.0.1:12345",
                    ORIGIN,
                    "secret",
                    r#"{"command":"bogus"}"#
                )
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(&s, api("127.0.0.1:12345", ORIGIN, "secret", "null"))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let (status, body) = send(
            &s,
            api(
                "127.0.0.1:12345",
                ORIGIN,
                "secret",
                r#"{"command":"launch"}"#,
            ),
        )
        .await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::OK,
                "{\"message\":\"Complete setup first.\",\"ok\":false}\n"
            )
        );
    }

    #[cfg(unix)]
    fn script_helper(dir: &Path, script: &str) -> Helper {
        let path = dir.join("helper");
        std::fs::write(&path, script).expect("write helper");
        // Run through sh: exec'ing a just-written file fails with ETXTBSY on
        // Linux when a parallel test forks while the write handle is open.
        Helper {
            program: PathBuf::from("/bin/sh"),
            args: vec![path.to_string_lossy().into_owned()],
        }
    }

    fn upload_request(data_dir: Option<&str>, include_arm64: bool) -> HttpRequest<Body> {
        let boundary = "XBOUNDARY";
        let mut body = String::new();
        if let Some(dir) = data_dir {
            body += &format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"dataDir\"\r\n\r\n{dir}\r\n"
            );
        }
        body += &format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"baseApk\"; filename=\"base.apk\"\r\nContent-Type: application/octet-stream\r\n\r\nbase fixture\r\n"
        );
        if include_arm64 {
            body += &format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"arm64Apk\"; filename=\"split_config.arm64_v8a.apk\"\r\nContent-Type: application/octet-stream\r\n\r\narm64 fixture\r\n"
            );
        }
        body += &format!("--{boundary}--\r\n");
        HttpRequest::post(format!("{ORIGIN}/secret/upload"))
            .header("host", "127.0.0.1:12345")
            .header("origin", ORIGIN)
            .header("x-setup-token", "secret")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .expect("request")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apk_upload_requires_both_files() {
        let helper_dir = tempfile::tempdir().expect("tempdir");
        let data = tempfile::tempdir().expect("tempdir");
        let helper = script_helper(
            helper_dir.path(),
            "#!/bin/sh\nprintf '{\"ok\":true,\"prepared\":true}'\n",
        );
        let s = server(helper, &data.path().to_string_lossy());
        let dir = data.path().to_string_lossy().into_owned();
        let (status, body) = send(&s, upload_request(Some(&dir), false)).await;
        assert!(
            status == StatusCode::OK && body.contains(r#""error":"apk_missing""#),
            "{status} {body}"
        );
        let (status, body) = send(&s, upload_request(Some(&dir), true)).await;
        assert!(
            status == StatusCode::OK && body.contains(r#""prepared":true"#),
            "{status} {body}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_apk_preparation_can_be_cancelled_and_retried() {
        let helper_dir = tempfile::tempdir().expect("tempdir");
        let data = tempfile::tempdir().expect("tempdir");
        let marker = helper_dir.path().join("first-started");
        let script = format!(
            "#!/bin/sh\nif [ ! -e '{m}' ]; then\n  : > '{m}'\n  while :; do sleep 1; done\nfi\nprintf '{{\"ok\":true,\"prepared\":true}}'\n",
            m = marker.display()
        );
        let s = server(
            script_helper(helper_dir.path(), &script),
            &data.path().to_string_lossy(),
        );
        let first = tokio::spawn({
            let s = s.clone();
            async move { send(&s, upload_request(None, true)).await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "blocking helper did not start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (status, body) = send(
            &s,
            api(
                "127.0.0.1:12345",
                ORIGIN,
                "secret",
                r#"{"command":"cancel"}"#,
            ),
        )
        .await;
        assert!(
            status == StatusCode::OK
                && body.contains(r#""ok":true"#)
                && body.contains(r#""cancelled":true"#),
            "{status} {body}"
        );
        let (_, first_body) = tokio::time::timeout(Duration::from_secs(2), first)
            .await
            .expect("cancelled preparation did not stop")
            .expect("join");
        assert!(first_body.contains("helper_cancelled"), "{first_body}");
        let (status, body) = send(&s, upload_request(None, true)).await;
        assert!(
            status == StatusCode::OK && body.contains(r#""prepared":true"#),
            "retry failed: {status} {body}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quit_during_setup_cancels_the_helper() {
        let helper_dir = tempfile::tempdir().expect("tempdir");
        let data = tempfile::tempdir().expect("tempdir");
        let marker = helper_dir.path().join("started");
        let script = format!(
            "#!/bin/sh\n: > '{m}'\nwhile :; do sleep 1; done\n",
            m = marker.display()
        );
        let s = server(
            script_helper(helper_dir.path(), &script),
            &data.path().to_string_lossy(),
        );
        let setup = tokio::spawn({
            let s = s.clone();
            async move { send(&s, upload_request(None, true)).await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !marker.exists() {
            assert!(std::time::Instant::now() < deadline, "helper did not start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let close = api(
            "127.0.0.1:12345",
            ORIGIN,
            "secret",
            r#"{"command":"close"}"#,
        );
        assert_eq!(send(&s, close).await.0, StatusCode::OK);
        let (_, body) = tokio::time::timeout(Duration::from_secs(2), setup)
            .await
            .expect("setup did not stop on quit")
            .expect("join");
        assert!(body.contains("helper_cancelled"), "{body}");
    }

    #[tokio::test]
    async fn helper_failure_does_not_expose_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = Helper {
            program: dir.path().join("private-secret.exe"),
            args: vec![],
        };
        let result = invoke_helper(&OpCtx::background(), &helper, &Value::Null).await;
        assert!(!result.to_string().contains("private-secret"));
        assert_eq!(result["error"], "helper_missing");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_json_error_survives_nonzero_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = script_helper(
            dir.path(),
            "#!/bin/sh\nprintf '{\"ok\":false,\"error\":\"play_auth\",\"message\":\"Google rejected the completed sign-in.\"}'\nexit 1\n",
        );
        let result = invoke_helper(
            &OpCtx::background(),
            &helper,
            &json!({"command": "preparePlay"}),
        )
        .await;
        assert_eq!(result["error"], "play_auth");
        assert_eq!(result["message"], "Google rejected the completed sign-in.");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn killed_helper_reports_termination() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = script_helper(dir.path(), "#!/bin/sh\nkill -KILL $$\n");
        let result = invoke_helper(
            &OpCtx::background(),
            &helper,
            &json!({"command": "preparePlay"}),
        )
        .await;
        assert_eq!(result["error"], "helper_terminated");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_receives_go_encoded_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("stdin.json");
        let helper = script_helper(
            dir.path(),
            &format!(
                "#!/bin/sh\ncat > '{}'\nprintf '{{\"ok\":true}}'\n",
                out.display()
            ),
        );
        let result = invoke_helper(
            &OpCtx::background(),
            &helper,
            &json!({"command": "configure", "basePort": 18554.0, "dataDir": "<d>"}),
        )
        .await;
        assert_eq!(result["ok"], true);
        assert_eq!(
            std::fs::read_to_string(out).expect("stdin"),
            r#"{"basePort":18554,"command":"configure","dataDir":"\u003cd\u003e"}"#
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn window_prepares_picked_apks_in_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("stdin.json");
        let helper = script_helper(
            dir.path(),
            &format!(
                "#!/bin/sh\ncat > '{}'\nprintf '{{\"ok\":true}}'\n",
                out.display()
            ),
        );
        let s = server(helper, "/default");
        let (base, arm64) = (dir.path().join("base.apk"), dir.path().join("arm.apk"));
        let reply = s.prepare_apks(" /data ", true, &base, &arm64).await;
        assert!(
            matches!(reply, Reply::Json(ref v) if v["ok"] == true),
            "{reply:?}"
        );
        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("stdin")).expect("json");
        assert_eq!(request["command"], "prepareApks");
        assert_eq!(request["dataDir"], "/data");
        assert_eq!(request["replaceExisting"], true);
        assert_eq!(request["appCacheDir"], "/data/app-cache");
        assert_eq!(request["baseApk"], base.to_string_lossy().as_ref());
        assert_eq!(request["arm64Apk"], arm64.to_string_lossy().as_ref());
        // An operation still running makes the window cancel before it retries.
        let (_ctx, _finish) = s.begin_operation().expect("free");
        assert!(matches!(
            s.prepare_apks("", false, &base, &arm64).await,
            Reply::Busy
        ));
        let configure = json!({"command": "configure"});
        assert!(matches!(
            s.call(configure.as_object().cloned().unwrap_or_default())
                .await,
            Reply::Busy
        ));
    }
}
