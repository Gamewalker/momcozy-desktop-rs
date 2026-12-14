//! Port of pkg/storage: `.tuya-data/user_*.json` and `cameras.json`, written
//! like Go's `json.MarshalIndent(v, "", "  ")` with 0600 permissions.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, Timelike};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Result;
use crate::tuya::{SessionData, go_escape};

/// A `time.Time` in Go's JSON form (RFC 3339 with trimmed nanoseconds);
/// `None` is Go's zero time.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GoTime(pub(crate) Option<DateTime<FixedOffset>>);

impl GoTime {
    pub(crate) fn now() -> Self {
        GoTime(Some(Local::now().fixed_offset()))
    }

    fn format(&self) -> String {
        let Some(t) = self.0 else {
            return "0001-01-01T00:00:00Z".to_string();
        };
        let mut s = t.format("%Y-%m-%dT%H:%M:%S").to_string();
        let nanos = t.nanosecond() % 1_000_000_000;
        if nanos != 0 {
            let frac = format!("{nanos:09}");
            s.push('.');
            s.push_str(frac.trim_end_matches('0'));
        }
        if t.offset().local_minus_utc() == 0 {
            s.push('Z');
        } else {
            s.push_str(&t.format("%:z").to_string());
        }
        s
    }
}

impl Serialize for GoTime {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.format())
    }
}

impl<'de> Deserialize<'de> for GoTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let t = DateTime::parse_from_rfc3339(&s).map_err(serde::de::Error::custom)?;
        if t.timestamp() == -62135596800 && t.nanosecond() == 0 {
            return Ok(GoTime(None));
        }
        Ok(GoTime(Some(t)))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct UserSession {
    pub(crate) region: String,
    pub(crate) email: String,
    #[serde(rename = "sessionData")]
    pub(crate) session_data: Option<SessionData>,
    #[serde(rename = "lastRefresh")]
    pub(crate) last_refresh: GoTime,
    #[serde(rename = "userKey")]
    pub(crate) user_key: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CameraInfo {
    /// region_email
    pub(crate) user_key: String,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) category: String,
    /// e.g. "/MyCamera"
    #[serde(rename = "rtspPath")]
    pub(crate) rtsp_path: String,
    pub(crate) product_id: String,
    pub(crate) uuid: String,
    pub(crate) skill: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CameraRegistry {
    pub(crate) cameras: Option<Vec<CameraInfo>>,
    pub(crate) last_updated: GoTime,
}

pub(crate) struct StorageManager {
    data_dir: PathBuf,
}

/// SanitizeRTSPPath converts a camera display name into an RTSP path: spaces,
/// slashes and backslashes become underscores; an empty or "_" result falls
/// back to the camera id. The result starts with "/".
pub(crate) fn sanitize_rtsp_path(name: &str, id: &str) -> String {
    let sanitized = name.replace([' ', '/', '\\'], "_");
    if sanitized.is_empty() || sanitized == "_" {
        return format!("/{id}");
    }
    format!("/{sanitized}")
}

fn user_key(region: &str, email: &str) -> String {
    let safe_email = email.replace('@', "_at_").replace('.', "_");
    format!("{region}_{safe_email}")
}

fn marshal_indent<T: Serialize>(v: &T) -> Result<String> {
    Ok(go_escape(&serde_json::to_string_pretty(v)?))
}

/// os.WriteFile(path, data, 0600).
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(data)?;
    Ok(())
}

impl StorageManager {
    /// The data directory is `.tuya-data` in the working directory (0700).
    pub(crate) fn new() -> Result<Self> {
        let data_dir = std::env::current_dir()?.join(".tuya-data");
        Self::with_dir(data_dir)
    }

    pub(crate) fn with_dir(data_dir: PathBuf) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&data_dir)?;
        Ok(StorageManager { data_dir })
    }

    #[cfg(test)]
    pub(crate) fn generate_rtsp_path(&self, device_name: &str, device_id: &str) -> String {
        sanitize_rtsp_path(device_name, device_id)
    }

    fn user_file_path(&self, region: &str, email: &str) -> PathBuf {
        self.data_dir
            .join(format!("user_{}.json", user_key(region, email)))
    }

    fn camera_registry_path(&self) -> PathBuf {
        self.data_dir.join("cameras.json")
    }

    /// ListUsers reads every `user_*.json` in name order, skipping files that
    /// cannot be read or parsed.
    pub(crate) fn list_users(&self) -> Result<Vec<UserSession>> {
        let mut files: Vec<PathBuf> = fs::read_dir(&self.data_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("user_") && n.ends_with(".json"))
            })
            .collect();
        files.sort();
        Ok(files
            .iter()
            .filter_map(|f| fs::read(f).ok())
            .filter_map(|data| serde_json::from_slice(&data).ok())
            .collect())
    }

    pub(crate) fn save_user(
        &self,
        region: &str,
        email: &str,
        session_data: &SessionData,
    ) -> Result<()> {
        let user = UserSession {
            region: region.to_string(),
            email: email.to_string(),
            session_data: Some(session_data.clone()),
            last_refresh: GoTime::now(),
            user_key: user_key(region, email),
        };
        let data = marshal_indent(&user)?;
        write_private(&self.user_file_path(region, email), data.as_bytes())
    }

    pub(crate) fn get_camera_registry(&self) -> Result<CameraRegistry> {
        match fs::read(self.camera_registry_path()) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CameraRegistry {
                cameras: Some(Vec::new()),
                last_updated: GoTime(None),
            }),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn save_camera_registry(&self, registry: &mut CameraRegistry) -> Result<()> {
        registry.last_updated = GoTime::now();
        let data = marshal_indent(registry)?;
        write_private(&self.camera_registry_path(), data.as_bytes())
    }

    pub(crate) fn update_cameras_for_user(
        &self,
        user_key: &str,
        cameras: Vec<CameraInfo>,
    ) -> Result<()> {
        let mut registry = self.get_camera_registry()?;
        let mut new_cameras: Vec<CameraInfo> = registry
            .cameras
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.user_key != user_key)
            .collect();
        new_cameras.extend(cameras);
        // Go appends to a nil slice; with no cameras at all it stays nil (null).
        registry.cameras = (!new_cameras.is_empty()).then_some(new_cameras);
        self.save_camera_registry(&mut registry)
    }

    pub(crate) fn get_all_cameras(&self) -> Result<Vec<CameraInfo>> {
        Ok(self.get_camera_registry()?.cameras.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuya::{Domain, LoginResult};

    #[test]
    fn sanitize_rtsp_path_cases() {
        for (name, input, want) in [
            ("simple name", "Erik", "/Erik"),
            ("name with spaces", "Baby Room", "/Baby_Room"),
            ("empty name falls back to id", "", "/abc123"),
            ("multiple spaces", "Erik  Two", "/Erik__Two"),
            ("slash in name", "Room/Camera", "/Room_Camera"),
            ("backslash in name", "Room\\Camera", "/Room_Camera"),
            ("name sanitizes to underscore", "/", "/abc123"),
        ] {
            assert_eq!(sanitize_rtsp_path(input, "abc123"), want, "{name}");
        }
    }

    #[test]
    fn generate_rtsp_path_delegates_to_sanitize() {
        let dir = std::env::temp_dir().join(format!("momcozy-bridge-gen-{}", std::process::id()));
        let sm = StorageManager::with_dir(dir.clone()).unwrap();
        assert_eq!(
            sm.generate_rtsp_path("Baby Room", "dev456"),
            sanitize_rtsp_path("Baby Room", "dev456")
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn at(s: &str) -> GoTime {
        GoTime(Some(DateTime::parse_from_rfc3339(s).unwrap()))
    }

    // Expected strings recorded from Go's json.Marshal(time.Time).
    #[test]
    fn golden_time_format() {
        for (input, want) in [
            ("2026-01-02T03:04:05-05:30", "2026-01-02T03:04:05-05:30"),
            (
                "2026-01-02T03:04:05.000000001-05:30",
                "2026-01-02T03:04:05.000000001-05:30",
            ),
            (
                "2026-01-02T03:04:05.000000100-05:30",
                "2026-01-02T03:04:05.0000001-05:30",
            ),
            (
                "2026-01-02T03:04:05.123456789-05:30",
                "2026-01-02T03:04:05.123456789-05:30",
            ),
            (
                "2026-01-02T03:04:05.500-05:30",
                "2026-01-02T03:04:05.5-05:30",
            ),
            ("2026-01-02T03:04:05+00:00", "2026-01-02T03:04:05Z"),
        ] {
            assert_eq!(at(input).format(), want);
        }
        assert_eq!(GoTime(None).format(), "0001-01-01T00:00:00Z");
        let zero: GoTime = serde_json::from_str("\"0001-01-01T00:00:00Z\"").unwrap();
        assert_eq!(zero, GoTime(None));
    }

    // The exact bytes Go's MarshalIndent wrote for the same values.
    #[test]
    fn golden_user_and_registry_files() {
        let user = UserSession {
            region: "direct".into(),
            email: "a<b>&c@x.de".into(),
            session_data: Some(SessionData {
                login_result: Some(LoginResult {
                    uid: "uid1".into(),
                    email: "a@x.de".into(),
                    nickname: "Nick".into(),
                    domain: Domain {
                        mobile_mqtts_url: "m1.tuyaeu.com".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                server_host: "a1.tuyaeu.com".into(),
                region: "direct".into(),
                user_email: "a@x.de".into(),
                ..Default::default()
            }),
            last_refresh: at("2026-12-14T11:34:50.12+01:00"),
            user_key: user_key("direct", "a@x.de"),
        };
        let want = include_str!("../tests/fixtures/user_golden.json");
        assert_eq!(marshal_indent(&user).unwrap(), want.trim_end());
        let parsed: UserSession = serde_json::from_str(want).unwrap();
        assert_eq!(parsed.user_key, "direct_a_at_x_de");

        let registry = CameraRegistry {
            cameras: Some(vec![CameraInfo {
                user_key: "k".into(),
                device_id: "d".into(),
                device_name: "Erik".into(),
                category: "sp".into(),
                rtsp_path: "/Erik".into(),
                skill: r#"{"a":1}"#.into(),
                ..Default::default()
            }]),
            last_updated: at("2026-01-02T03:04:05Z"),
        };
        let want = include_str!("../tests/fixtures/registry_golden.json");
        assert_eq!(marshal_indent(&registry).unwrap(), want.trim_end());
    }

    #[test]
    fn save_and_find_round_trip() {
        let dir = std::env::temp_dir().join(format!("momcozy-bridge-rt-{}", std::process::id()));
        let sm = StorageManager::with_dir(dir.clone()).unwrap();
        sm.save_user("direct", "a@x.de", &SessionData::default())
            .unwrap();
        let cam = CameraInfo {
            user_key: "direct_a_at_x_de".into(),
            rtsp_path: "/Erik".into(),
            ..Default::default()
        };
        sm.update_cameras_for_user("direct_a_at_x_de", vec![cam.clone()])
            .unwrap();
        sm.update_cameras_for_user("direct_a_at_x_de", vec![cam.clone()])
            .unwrap();
        assert_eq!(sm.get_all_cameras().unwrap(), vec![cam]);
        let users = sm.list_users().unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].user_key, "direct_a_at_x_de");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("cameras.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(dir);
    }
}
