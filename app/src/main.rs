//! `momcozy-desktop`: setup assistant, VLC viewer and per-camera bridge
//! (port of `bridge/main.go` and `bridge/cmd/root.go`, desktop commands only).
// The app runs in its own window; Windows opens no console for it.
#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]
// Without the GUI the viewer helpers of these modules are unused.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod desktop;
#[cfg(feature = "gui")]
mod gojson;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod platform;
#[cfg(feature = "gui")]
mod window;
#[cfg(feature = "gui")]
mod wizard;

use std::collections::BTreeMap;
use std::ffi::OsString;
#[cfg(feature = "gui")]
use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(name = "momcozy-bridge", version = VERSION, about = "Tuya Smart Camera RTSP Bridge")]
#[command(help_template = "{about}\n\n{usage-heading} {usage}\n\n{all-args}")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[cfg_attr(
        feature = "gui",
        doc = "Open configured cameras in VLC (no Python required)"
    )]
    #[cfg_attr(not(feature = "gui"), doc = "Serve all configured cameras over RTSP")]
    Desktop {
        /// Private configuration directory
        #[arg(long = "data-dir", default_value_os_t = default_data_dir())]
        data_dir: PathBuf,
        /// Serve RTSP without launching VLC
        #[arg(long = "no-player")]
        no_player: bool,
        /// Stop after N seconds once cameras are ready (0: until Ctrl+C)
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        seconds: i64,
    },
    /// Open the local first-time camera setup assistant
    #[cfg(feature = "gui")]
    Setup {
        /// Private configuration directory
        #[arg(long = "data-dir", default_value_os_t = default_data_dir())]
        data_dir: PathBuf,
        /// Print the local setup URL without opening the app window
        #[arg(long = "no-browser")]
        no_browser: bool,
    },
    /// Start RTSP server using Tuya Mobile SDK API
    Direct(Box<DirectFlags>),
    /// Pan or tilt the camera of a bridge configuration
    Ptz {
        /// Bridge configuration (bridge-N.private.json)
        config: PathBuf,
        /// up, down, left, right or stop
        #[arg(value_parser = ["up", "down", "left", "right", "stop"])]
        direction: String,
        /// Move for this many milliseconds, then stop (0: keep moving)
        #[arg(long, default_value_t = 500)]
        ms: u64,
    },
    /// Private JSON stdin/stdout setup helper used by the assistant
    #[cfg(feature = "gui")]
    #[command(name = "setup-helper", hide = true)]
    SetupHelper {
        #[arg(long = "self-test")]
        self_test: bool,
    },
}

#[derive(Args)]
struct DirectFlags {
    /// HMAC-SHA256 signing key
    #[arg(long = "signing-key", required = true)]
    signing_key: String,
    /// Tuya session ID
    #[arg(long, required = true)]
    sid: String,
    /// Tuya ecode (from login response)
    #[arg(long, required = true)]
    ecode: String,
    /// Partner identity (from login response)
    #[arg(long, required = true)]
    partner: String,
    /// Momcozy app version matching the private signing configuration
    #[arg(long = "app-version", default_value = "3.3.0")]
    app_version: String,
    /// Tuya app key (clientId)
    #[arg(long = "app-key", required = true)]
    app_key: String,
    /// Phone device ID
    #[arg(long = "device-id", required = true)]
    device_id: String,
    /// Channel key
    #[arg(long = "ch-key", default_value = "071d81fa")]
    ch_key: String,
    /// Tuya API host for the account's data center
    #[arg(long = "api-host", default_value = momcozy_bridge::DEFAULT_API_HOST)]
    api_host: String,
    /// App package name (for MQTT client ID)
    #[arg(long, default_value = "")]
    package: String,
    /// Camera device ID
    #[arg(long = "camera-id", required = true)]
    camera_id: String,
    /// Camera display name (used in RTSP path)
    #[arg(long = "camera-name", default_value = "")]
    camera_name: String,
    /// RTSP server port
    #[arg(long, default_value_t = 8554, allow_negative_numbers = true)]
    port: i64,
    /// RTSP bind IP; non-loopback requires RTSP credentials
    #[arg(long = "listen-host", default_value = "127.0.0.1")]
    listen_host: String,
    /// RTSP audio: copy (original G.711) or aac (requires FFmpeg)
    #[arg(long = "audio-format", default_value = "copy")]
    audio_format: String,
    /// FFmpeg executable used when audio-format is aac
    #[arg(long = "ffmpeg-path", default_value = "ffmpeg")]
    ffmpeg_path: String,
    /// Local RTSP username (prefer private JSON config)
    #[arg(long = "rtsp-user", default_value = "")]
    rtsp_user: String,
    /// Local RTSP password (prefer private JSON config)
    #[arg(long = "rtsp-password", default_value = "")]
    rtsp_password: String,
    /// Ask the camera for two-way audio. Off by default: it makes the camera stop and restart a playing lullaby
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", default_value = "false")]
    talkback: bool,
    /// Cobra accepts and ignores stray positional arguments here.
    #[arg(hide = true, num_args = 0..)]
    _rest: Vec<String>,
}

impl From<DirectFlags> for momcozy_bridge::DirectArgs {
    fn from(f: DirectFlags) -> Self {
        momcozy_bridge::DirectArgs {
            signing_key: f.signing_key,
            sid: f.sid,
            ecode: f.ecode,
            partner: f.partner,
            app_version: f.app_version,
            app_key: f.app_key,
            device_id: f.device_id,
            ch_key: f.ch_key,
            api_host: f.api_host,
            package: f.package,
            camera_id: f.camera_id,
            camera_name: f.camera_name,
            port: f.port,
            listen_host: f.listen_host,
            audio_format: f.audio_format,
            ffmpeg_path: f.ffmpeg_path,
            rtsp_user: f.rtsp_user,
            rtsp_password: f.rtsp_password,
            talkback: f.talkback,
        }
    }
}

/// `MOMCOZY_DATA_DIR`, else `~/.momcozy-desktop`.
fn default_data_dir() -> PathBuf {
    match std::env::var_os("MOMCOZY_DATA_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::home_dir()
            .unwrap_or_default()
            .join(".momcozy-desktop"),
    }
}

fn fail_and_exit(message: &str) -> ! {
    println!("{message}");
    std::process::exit(1);
}

/// A single `*.json` argument runs `direct` with that file's flags.
fn expand_config_argument(args: &mut Vec<OsString>) {
    let is_json = args.len() == 2 && args[1].to_string_lossy().to_lowercase().ends_with(".json");
    if !is_json {
        return;
    }
    let config = PathBuf::from(&args[1]);
    args.truncate(1);
    args.extend(config_flags(&config).unwrap_or_else(|e| fail_and_exit(e)));
}

/// `direct --key value ...` from a bridge configuration file.
fn config_flags(path: &std::path::Path) -> Result<Vec<OsString>, &'static str> {
    let data = std::fs::read(path).map_err(|_| "Cannot read local bridge configuration")?;
    let flags = serde_json::from_slice::<BTreeMap<String, String>>(&data)
        .map_err(|_| "Invalid bridge configuration")?;
    let mut args = vec![OsString::from("direct")];
    for (key, value) in flags {
        args.push(format!("--{key}").into());
        args.push(value.into());
    }
    Ok(args)
}

/// The bridge arguments of a configuration file, validated like `direct`.
pub fn direct_args(path: &std::path::Path) -> Result<momcozy_bridge::DirectArgs, String> {
    let mut args = vec![OsString::from("momcozy-desktop")];
    args.extend(config_flags(path)?);
    match Cli::try_parse_from(args) {
        Ok(Cli {
            command: Command::Direct(flags),
        }) => Ok((*flags).into()),
        _ => Err("Invalid bridge configuration".into()),
    }
}

pub fn ptz_command(direction: &str) -> Option<momcozy_bridge::Ptz> {
    use momcozy_bridge::Ptz;
    Some(match direction {
        "up" => Ptz::Up,
        "down" => Ptz::Down,
        "left" => Ptz::Left,
        "right" => Ptz::Right,
        "stop" => Ptz::Stop,
        _ => return None,
    })
}

fn ptz(config: &std::path::Path, direction: &str, ms: u64) -> bool {
    let run = || -> Result<(), String> {
        let args = direct_args(config)?;
        let command = ptz_command(direction).ok_or("unknown direction")?;
        momcozy_bridge::ptz(&args, command).map_err(|e| e.to_string())?;
        if command != momcozy_bridge::Ptz::Stop && ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            momcozy_bridge::ptz(&args, momcozy_bridge::Ptz::Stop).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    run().map_err(|e| println!("{e}")).is_ok()
}

#[cfg(feature = "gui")]
fn setup_helper(self_test: bool) -> bool {
    if self_test {
        let result = run_helper_request(serde_json::json!({"command": "selfTest"}));
        println!("{result}");
        return result.get("ok").and_then(serde_json::Value::as_bool) == Some(true);
    }
    let mut input = Vec::new();
    let _ = std::io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut input);
    let request = match serde_json::from_slice::<serde_json::Value>(&input) {
        Ok(request @ serde_json::Value::Object(_)) => run_helper_request(request),
        _ => generic_helper_failure(),
    };
    println!("{request}");
    true
}

#[cfg(feature = "gui")]
fn generic_helper_failure() -> serde_json::Value {
    serde_json::json!({"ok": false, "error": "setup_failed", "message": "Setup could not complete. Check the supplied files and USB connection."})
}

#[cfg(feature = "gui")]
fn run_helper_request(request: serde_json::Value) -> serde_json::Value {
    std::panic::catch_unwind(|| momcozy_setup::handle_json(request))
        .unwrap_or_else(|_| generic_helper_failure())
}

fn execute(args: Vec<OsString>) -> bool {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            let _ = e.print();
            return true;
        }
        Err(_) => return false,
    };
    match cli.command {
        Command::Desktop {
            data_dir,
            no_player,
            seconds,
            // Without the GUI there is never a VLC to start.
        } => desktop::command(&data_dir, no_player || !cfg!(feature = "gui"), seconds),
        #[cfg(feature = "gui")]
        Command::Setup {
            data_dir,
            no_browser,
        } => wizard::command(&data_dir, no_browser),
        Command::Direct(flags) => momcozy_bridge::run_direct((*flags).into()).is_ok(),
        Command::Ptz {
            config,
            direction,
            ms,
        } => ptz(&config, &direction, ms),
        #[cfg(feature = "gui")]
        Command::SetupHelper { self_test } => setup_helper(self_test),
    }
}

/// Command-line use on Windows: print to the terminal that started us.
/// The setup helper and camera bridges keep their redirected output.
#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_parent_console(args: &[OsString]) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    let child_mode = args.get(1).is_some_and(|a| {
        a == "setup-helper"
            || a == "direct"
            || a.to_string_lossy().to_lowercase().ends_with(".json")
    });
    if args.len() > 1 && !child_mode {
        // SAFETY: plain Win32 call without pointers; failure leaves no console.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    #[cfg(windows)]
    attach_parent_console(&args);
    if args.len() == 1 {
        #[cfg(feature = "gui")]
        args.push("setup".into());
        #[cfg(not(feature = "gui"))]
        args.extend(["desktop".into(), "--no-player".into()]);
    }
    expand_config_argument(&mut args);
    if !execute(args) {
        fail_and_exit("Command execution failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "gui")]
    #[test]
    fn first_run_preserves_existing_configurations() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(wizard::command_for_dir(dir.path()), "setup");
        let path = dir.path().join("bridge-1.private.json");
        std::fs::write(&path, "damaged").expect("write");
        assert_eq!(wizard::command_for_dir(dir.path()), "desktop");
        std::fs::remove_file(&path).expect("remove");
        std::fs::write(dir.path().join("cameras.private.json"), "[]").expect("write");
        assert_eq!(wizard::command_for_dir(dir.path()), "desktop");
    }

    #[test]
    fn direct_flags_parse_like_cobra() {
        let args = [
            "x",
            "direct",
            "--sid",
            "s",
            "--signing-key",
            "k",
            "--ecode",
            "e",
            "--partner",
            "p",
            "--app-key",
            "a",
            "--device-id",
            "d",
            "--camera-id",
            "c",
            "--port",
            "18554",
            "--talkback",
            "true",
        ];
        let cli = Cli::try_parse_from(args).expect("parse");
        let Command::Direct(flags) = cli.command else {
            panic!("not direct")
        };
        assert!(
            flags.talkback,
            "a bare --talkback enables talkback; the value is a stray argument"
        );
        assert_eq!(flags.port, 18554);
        assert_eq!(flags.ch_key, "071d81fa");
        assert!(
            Cli::try_parse_from(["x", "direct", "--sid", "s"]).is_err(),
            "required flags"
        );
        assert!(
            Cli::try_parse_from(["x", "direct", "--unknown", "1"]).is_err(),
            "unknown flag"
        );
    }
}
