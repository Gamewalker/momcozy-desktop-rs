//! The per-camera RTSP bridge: Tuya mobile SDK API, MQTT signalling, WebRTC
//! and the local RTSP server. Port of `bridge/pkg/*` and `bridge/cmd/direct`.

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

/// Run the bridge until SIGINT/SIGTERM (Ctrl+C on Windows), like `runDirect`.
pub fn run_direct(_args: DirectArgs) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    todo!("bridge agent")
}
