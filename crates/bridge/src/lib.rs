//! The per-camera RTSP bridge: Tuya mobile SDK API, MQTT signalling, WebRTC
//! and the local RTSP server. Port of `bridge/pkg/*` and `bridge/cmd/direct`.
#![cfg_attr(test, allow(clippy::unwrap_used))]

#[macro_use]
mod log;
#[macro_use]
mod error;
mod rtsp;
mod storage;
mod tuya;
mod utils;
mod webrtc;
mod xnet;

use std::future::Future;
use std::sync::{Arc, OnceLock};

pub use tuya::DEFAULT_API_HOST;

use error::Error;

/// Flags of the `direct` command, with the Go defaults.
#[derive(Debug, Clone)]
pub struct DirectArgs {
    pub signing_key: String,
    pub sid: String,
    pub ecode: String,
    pub partner: String,
    /// default "3.3.0"
    pub app_version: String,
    pub app_key: String,
    pub device_id: String,
    /// default "071d81fa"
    pub ch_key: String,
    /// default tuya::DEFAULT_API_HOST
    pub api_host: String,
    pub package: String,
    pub camera_id: String,
    pub camera_name: String,
    /// default 8554
    pub port: i64,
    /// default "127.0.0.1"
    pub listen_host: String,
    /// default "copy"
    pub audio_format: String,
    /// default "ffmpeg"
    pub ffmpeg_path: String,
    pub rtsp_user: String,
    pub rtsp_password: String,
    pub talkback: bool,
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// The shared multi-thread runtime that drives WebRTC, MQTT and HTTP.
fn runtime() -> std::io::Result<&'static tokio::runtime::Runtime> {
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    Ok(RUNTIME.get_or_init(|| rt))
}

/// Run a future to completion from synchronous code, like a blocking Go call.
/// Works on plain threads and on runtime worker threads.
fn block_on<F: Future>(f: F) -> Result<F::Output, Error> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(f))),
        Err(_) => Ok(runtime()?.block_on(f)),
    }
}

/// rustls needs a process-wide crypto provider for reqwest; ring matches the
/// provider webrtc-rs already uses. A provider installed by someone else wins.
fn install_crypto_provider() {
    let _ = ring_provider().install_default();
}

/// ring keeps the build free of aws-lc's C toolchain needs. Go's TLS stack
/// has no post-quantum key exchange either on these endpoints.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Run the bridge until SIGINT/SIGTERM (Ctrl+C on Windows), like `runDirect`.
pub fn run_direct(args: DirectArgs) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    log::init();
    install_crypto_provider();
    let storage_manager = match storage::StorageManager::new() {
        Ok(sm) => Arc::new(sm),
        Err(_) => {
            println!("Failed to initialize storage");
            return Err("Failed to initialize storage".into());
        }
    };
    run_direct_with(args, storage_manager).map_err(Into::into)
}

/// Pan/tilt commands of the BM04, as the Momcozy app's direction pad sends
/// them: a direction on `ptz_control` (DP 119) while held, `ptz_stop` (DP 116)
/// on release. The camera has no zoom DP; the app's zoom is digital.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ptz {
    Up,
    Right,
    Down,
    Left,
    Stop,
}

impl Ptz {
    fn dps(self) -> &'static str {
        match self {
            Ptz::Up => r#"{"119":"0"}"#,
            Ptz::Right => r#"{"119":"2"}"#,
            Ptz::Down => r#"{"119":"4"}"#,
            Ptz::Left => r#"{"119":"6"}"#,
            Ptz::Stop => r#"{"116":true}"#,
        }
    }
}

/// Send one pan/tilt command to the camera of a bridge configuration. A
/// direction keeps the motor running until `Ptz::Stop`.
pub fn ptz(
    args: &DirectArgs,
    command: Ptz,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    install_crypto_provider();
    mobile_client(args)
        .publish_dps(&args.camera_id, command.dps())
        .map_err(Into::into)
}

fn mobile_client(args: &DirectArgs) -> tuya::MobileSdkClient {
    let mut client = tuya::MobileSdkClient::new(
        &args.signing_key,
        &args.sid,
        &args.app_key,
        &args.device_id,
        &args.ch_key,
    );
    client.base_url = tuya::api_base_url(&args.api_host);
    client.ecode = args.ecode.clone();
    client.partner_identity = args.partner.clone();
    client.package_name = args.package.clone();
    client.app_version = args.app_version.clone();
    client
}

fn run_direct_with(
    args: DirectArgs,
    storage_manager: Arc<storage::StorageManager>,
) -> Result<(), Error> {
    let rtsp_path = storage::sanitize_rtsp_path(&args.camera_name, &args.camera_id);

    let api_host = tuya::normalize_api_host(&args.api_host);
    let mut client = mobile_client(&args);

    info!("Tuya API host: {}", api_host);
    info!("Verifying API access...");
    if let Err(e) = client.call("smartlife.p.time.get", "1.0", None) {
        return Err(errorf!("API verification failed: {}", e));
    }
    info!("API access OK");

    let user_info = client
        .get_user_info()
        .map_err(|e| errorf!("failed to get user info: {}", e))?;
    info!(
        "User: {} ({})",
        user_info.nickname,
        utils::mask_email(&user_info.email)
    );
    info!("MQTT domain: {}", user_info.domain.mobile_mqtts_url);
    client.uid = user_info.id.clone();

    let user_key = format!(
        "direct_{}",
        user_info.email.replace('@', "_at_").replace('.', "_")
    );
    let session_data = tuya::SessionData {
        login_result: Some(tuya::LoginResult {
            uid: user_info.id.clone(),
            email: user_info.email.clone(),
            nickname: user_info.nickname.clone(),
            domain: user_info.domain.clone(),
            ..Default::default()
        }),
        server_host: api_host.clone(),
        region: "direct".to_string(),
        user_email: user_info.email.clone(),
        ..Default::default()
    };

    let rtc_config = client
        .get_webrtc_config(&args.camera_id)
        .map_err(|e| errorf!("camera capabilities: {}", e))?;
    let camera = storage::CameraInfo {
        skill: rtc_config.skill,
        device_id: args.camera_id.clone(),
        device_name: args.camera_name.clone(),
        category: "sp".to_string(),
        rtsp_path: rtsp_path.clone(),
        user_key: user_key.clone(),
        ..Default::default()
    };

    if let Err(e) = storage_manager.save_user("direct", &user_info.email, &session_data) {
        warn!("Could not save user session: {}", e);
    }
    if let Err(e) = storage_manager.update_cameras_for_user(&user_key, vec![camera]) {
        warn!("Could not save camera: {}", e);
    }

    // Go's flag is an int; a port outside u16 fails at listen like net.Listen does.
    let mut server = rtsp::RtspServer::new(args.port, Some(storage_manager));
    server.listen_host = args.listen_host.clone();
    server.username = args.rtsp_user.clone();
    server.password = args.rtsp_password.clone();
    server.mobile_client = Some(Arc::new(client));
    server.talkback = args.talkback;
    server.audio_format = args.audio_format.clone();
    server.ffmpeg_path = args.ffmpeg_path.clone();

    let server = server
        .start()
        .map_err(|e| errorf!("failed to start RTSP server: {}", e))?;

    info!("RTSP endpoints:");
    info!("  HD: rtsp://localhost:{}{}", args.port, rtsp_path);
    info!("  SD: rtsp://localhost:{}{}/sd", args.port, rtsp_path);

    block_on(wait_for_shutdown_signal())??;

    info!("Shutting down...");
    let _ = server.stop();
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

/// Go maps Ctrl+C/Ctrl+Break to SIGINT and console close, logoff and
/// shutdown to SIGTERM on Windows.
#[cfg(windows)]
async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::windows;
    let mut c = windows::ctrl_c()?;
    let mut brk = windows::ctrl_break()?;
    let mut close = windows::ctrl_close()?;
    let mut logoff = windows::ctrl_logoff()?;
    let mut shutdown = windows::ctrl_shutdown()?;
    tokio::select! {
        _ = c.recv() => {}
        _ = brk.recv() => {}
        _ = close.recv() => {}
        _ = logoff.recv() => {}
        _ = shutdown.recv() => {}
    }
    Ok(())
}
