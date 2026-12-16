//! Persisted config in the OS app-data dir: the saved list of treadmills (with
//! one marked active) + display unit. Stored as devices.json; migrates the old
//! single `device_id` file automatically.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static DEVICE_ID_FILE: OnceLock<PathBuf> = OnceLock::new();
static DEVICES_FILE: OnceLock<PathBuf> = OnceLock::new();
static DB_PATH: OnceLock<PathBuf> = OnceLock::new();
static SNAPSHOT_PATH: OnceLock<PathBuf> = OnceLock::new();
static FALLBACK_RECORDER_ID: OnceLock<String> = OnceLock::new();
static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub last_seen: f64,
    #[serde(default = "new_treadmill_id")]
    pub treadmill_uid: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevicesConfig {
    pub active: Option<String>,
    pub devices: Vec<Device>,
}

/// Write `data` to `path` atomically and privately.
///
/// Writes a sibling temp file, flushes it to disk, then `rename`s it over the
/// target (atomic on the same filesystem), so a crash/power-loss can never leave
/// a half-written JSON file that a reader would treat as corrupt and silently
/// reset to defaults. Used for every config/snapshot/handshake write across the
/// engine and daemon.
///
/// On Unix the temp file is created 0600 **before** any bytes are written, so the
/// content is never briefly world-readable — this matters for `runtime.json`,
/// which carries the API token. Setting the mode after the rename (as we used to)
/// left exactly such a window. Use an exclusive file per writer so concurrent
/// saves cannot truncate each other's temporary files.
pub fn atomic_write(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    let result = (move || {
        f.write_all(data)?;
        f.sync_all()
    })()
    .and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub fn init_paths(data_dir: &std::path::Path) {
    let _ = DEVICE_ID_FILE.set(data_dir.join("device_id"));
    let _ = DEVICES_FILE.set(data_dir.join("devices.json"));
    let _ = DB_PATH.set(data_dir.join("lifespan.db"));
    let _ = SNAPSHOT_PATH.set(data_dir.join("snapshot.json"));
    let _ = SETTINGS_FILE.set(data_dir.join("settings.json"));
}

// ---- app settings (locale / unit / first-run flag) -------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default = "default_unit")]
    pub display_unit: String,
    #[serde(default)]
    pub setup_complete: bool,
    /// Human label for THIS install, used to attribute recorded sessions to a
    /// device in the multi-device step breakdown. Empty until the client sets it
    /// (it defaults to the platform, e.g. "macOS"); shown as "Unknown" if blank.
    #[serde(default)]
    pub device_name: String,
    /// Immutable installation identity. Never included in user-editable patches.
    #[serde(default = "default_recorder_id")]
    pub recorder_id: String,
    /// Frozen migration label; only used for rows without recorder_id.
    #[serde(default)]
    pub legacy_device_name: Option<String>,
    /// Fixed IANA reporting zone; travel does not silently move history.
    #[serde(default = "default_reporting_timezone")]
    pub reporting_timezone: String,
}

pub fn default_recorder_id() -> String {
    FALLBACK_RECORDER_ID
        .get_or_init(|| uuid::Uuid::new_v4().to_string())
        .clone()
}
fn default_reporting_timezone() -> String {
    jiff::tz::TimeZone::system()
        .iana_name()
        .unwrap_or("UTC")
        .to_owned()
}
pub fn recorder_id() -> String {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| load_settings().recorder_id).clone()
}
pub fn legacy_device_name() -> String {
    static LABEL: OnceLock<String> = OnceLock::new();
    LABEL
        .get_or_init(|| {
            let s = load_settings();
            s.legacy_device_name.unwrap_or(s.device_name)
        })
        .clone()
}

fn default_locale() -> String {
    "en".into()
}
fn default_unit() -> String {
    "km/h".into()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            locale: default_locale(),
            display_unit: default_unit(),
            setup_complete: false,
            device_name: String::new(),
            recorder_id: default_recorder_id(),
            legacy_device_name: Some(String::new()),
            reporting_timezone: default_reporting_timezone(),
        }
    }
}

/// Human label for this install (empty until the client sets it).
pub fn device_name() -> String {
    load_settings().device_name
}

pub fn load_settings() -> AppSettings {
    if let Some(path) = SETTINGS_FILE.get() {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(mut s) = serde_json::from_str::<AppSettings>(&text) {
                if s.legacy_device_name.is_none() {
                    s.legacy_device_name = Some(s.device_name.clone());
                }
                return s;
            }
        }
    }
    // No settings file yet: seed sensible defaults and treat *existing* users
    // (who already have a paired device) as already set up, so the wizard only
    // greets genuinely fresh installs.
    let mut s = AppSettings::default();
    if let Ok(u) = std::env::var("SC110_DISPLAY_UNIT") {
        if u.to_lowercase() == "mph" {
            s.display_unit = "mph".into();
        }
    }
    if load_devices().active.is_some() {
        s.setup_complete = true;
    }
    s
}

/// Persist new IDs before attributing any history to them. Never replace
/// malformed files with defaults or continue with an ID that failed to save.
pub(crate) fn prepare_identities(dir: &std::path::Path) -> anyhow::Result<()> {
    use serde_json::Value;
    let settings = dir.join("settings.json");
    let devices = dir.join("devices.json");
    let mut device_update = None;
    if devices.try_exists()? {
        let mut data: Value = serde_json::from_slice(&std::fs::read(&devices)?)?;
        anyhow::ensure!(
            data.is_object() && data["devices"].is_array(),
            "invalid device settings"
        );
        let cfg: DevicesConfig = serde_json::from_value(data.clone())?;
        let mut changed = false;
        for (i, device) in cfg.devices.iter().enumerate() {
            anyhow::ensure!(!device.treadmill_uid.is_empty(), "empty treadmill identity");
            let row = &mut data["devices"][i];
            anyhow::ensure!(row.is_object(), "invalid device entry");
            if row.get("treadmill_uid").is_none() {
                row["treadmill_uid"] = Value::String(device.treadmill_uid.clone());
                changed = true;
            }
        }
        if changed {
            device_update = Some(serde_json::to_vec_pretty(&data)?);
        }
    }
    let existing = settings.try_exists()?;
    let mut data: Value = if existing {
        serde_json::from_slice(&std::fs::read(&settings)?)?
    } else {
        serde_json::to_value(load_settings())?
    };
    let parsed: AppSettings = serde_json::from_value(data.clone())?;
    anyhow::ensure!(
        data.is_object() && !parsed.recorder_id.is_empty(),
        "invalid recorder settings"
    );
    if !existing
        || data.get("recorder_id").is_none()
        || data["legacy_device_name"].is_null()
        || data.get("reporting_timezone").is_none()
    {
        data["recorder_id"] = Value::String(parsed.recorder_id);
        data["legacy_device_name"] =
            Value::String(parsed.legacy_device_name.unwrap_or(parsed.device_name));
        data["reporting_timezone"] = Value::String(parsed.reporting_timezone);
        atomic_write(&settings, &serde_json::to_vec_pretty(&data)?)?;
    }
    if let Some(bytes) = device_update {
        atomic_write(&devices, &bytes)?;
    }
    Ok(())
}

pub fn save_settings(s: &AppSettings) {
    if let Some(path) = SETTINGS_FILE.get() {
        if let Ok(text) = serde_json::to_string_pretty(s) {
            let _ = atomic_write(path, text.as_bytes());
        }
    }
}

/// Wipe the paired-device store (used by the "reset to empty" testing flow so
/// the first-run wizard reappears).
pub fn clear_devices() {
    save_devices(&DevicesConfig::default());
}

pub fn db_path() -> PathBuf {
    DB_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("lifespan.db"))
}

/// Where the reset/restore snapshot of all data is parked. Persists across app
/// restarts and reinstalls (same data dir), so a "reset to empty for testing"
/// can be undone later.
pub fn snapshot_path() -> PathBuf {
    SNAPSHOT_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("snapshot.json"))
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ---- devices store ---------------------------------------------------------

fn new_treadmill_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn active_treadmill_uid() -> Option<String> {
    let id = active_device_id()?;
    Some(
        load_devices()
            .devices
            .into_iter()
            .find(|d| d.id == id)
            .map(|d| d.treadmill_uid)
            .unwrap_or_else(|| format!("{}/{id}", recorder_id())),
    )
}
pub fn load_devices() -> DevicesConfig {
    if let Some(path) = DEVICES_FILE.get() {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(cfg) = serde_json::from_str::<DevicesConfig>(&text) {
                return cfg;
            }
        }
    }
    // Migrate the legacy single device_id file, if present.
    if let Some(old) = DEVICE_ID_FILE.get() {
        if let Ok(text) = std::fs::read_to_string(old) {
            let id = text.trim().to_string();
            if !id.is_empty() {
                let cfg = DevicesConfig {
                    active: Some(id.clone()),
                    devices: vec![Device {
                        id,
                        name: "Treadmill".into(),
                        last_seen: now(),
                        treadmill_uid: new_treadmill_id(),
                    }],
                };
                save_devices(&cfg);
                return cfg;
            }
        }
    }
    DevicesConfig::default()
}

pub fn save_devices(cfg: &DevicesConfig) {
    if let Some(path) = DEVICES_FILE.get() {
        if let Ok(text) = serde_json::to_string_pretty(cfg) {
            let _ = atomic_write(path, text.as_bytes());
        }
    }
}

/// Add (or rename) a device and make it the active one. Returns the new config.
pub fn add_and_activate(id: &str, name: Option<&str>) -> DevicesConfig {
    let mut cfg = load_devices();
    match cfg.devices.iter_mut().find(|d| d.id == id) {
        Some(d) => {
            d.last_seen = now();
            if let Some(n) = name {
                if !n.is_empty() {
                    d.name = n.to_string();
                }
            }
        }
        None => cfg.devices.push(Device {
            id: id.to_string(),
            name: name
                .filter(|n| !n.is_empty())
                .unwrap_or("Treadmill")
                .to_string(),
            last_seen: now(),
            treadmill_uid: new_treadmill_id(),
        }),
    }
    cfg.active = Some(id.to_string());
    save_devices(&cfg);
    cfg
}

/// Switch the active device (only if it's a known device). Returns true on success.
pub fn set_active(id: &str) -> bool {
    let mut cfg = load_devices();
    if cfg.devices.iter().any(|d| d.id == id) {
        cfg.active = Some(id.to_string());
        save_devices(&cfg);
        true
    } else {
        false
    }
}

/// Forget a device. If it was active, the active slot is cleared (or moved to
/// the first remaining device). Returns the new active id, if any.
pub fn forget(id: &str) -> Option<String> {
    let mut cfg = load_devices();
    cfg.devices.retain(|d| d.id != id);
    if cfg.active.as_deref() == Some(id) {
        cfg.active = cfg.devices.first().map(|d| d.id.clone());
    }
    save_devices(&cfg);
    cfg.active
}

pub fn active_device_id() -> Option<String> {
    if let Ok(env) = std::env::var("SC110_DEVICE_ID") {
        let t = env.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    load_devices().active
}

pub fn display_unit() -> String {
    // Env override wins (legacy/testing); otherwise the persisted setting.
    if let Ok(u) = std::env::var("SC110_DISPLAY_UNIT") {
        return if u.to_lowercase() == "mph" {
            "mph".into()
        } else {
            "km/h".into()
        };
    }
    let u = load_settings().display_unit.to_lowercase();
    if u == "mph" {
        "mph".into()
    } else {
        "km/h".into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn migrate_partial_identities_once_and_preserve_unreadable_settings() {
        use super::*;
        let dir = std::env::temp_dir().join(format!("trot-identity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let settings = dir.join("settings.json");
        let devices = dir.join("devices.json");
        let old = br#"{"active":"a","devices":[{"id":"a","name":"A","last_seen":1,"treadmill_uid":"keep"},{"id":"b","name":"B","last_seen":2}]}"#;
        std::fs::write(&devices, old).unwrap();
        std::fs::write(&settings, b"{").unwrap();
        assert!(prepare_identities(&dir).is_err());
        assert_eq!(std::fs::read(&settings).unwrap(), b"{");
        assert_eq!(std::fs::read(&devices).unwrap(), old);
        std::fs::write(&settings, br#"{"device_name":"first","extra":17}"#).unwrap();
        prepare_identities(&dir).unwrap();
        let read = |path: &PathBuf| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap()
        };
        let original = read(&settings);
        let paired = read(&devices);
        assert!(original["recorder_id"].is_string());
        assert_eq!(original["legacy_device_name"], "first");
        assert_eq!(original["extra"], 17);
        assert_eq!(paired["devices"][0]["treadmill_uid"], "keep");
        assert!(paired["devices"][1]["treadmill_uid"].is_string());
        prepare_identities(&dir).unwrap();
        assert_eq!(read(&settings), original);
        assert_eq!(read(&devices), paired);
        std::fs::remove_dir_all(dir).unwrap();
    }
    /// `runtime.json` carries the API token, so the file must never exist in a
    /// world-readable state — not even briefly. Creating it 0600 up front (rather
    /// than chmod-ing after the rename) is what guarantees that.
    ///
    /// Unix-only: Windows has no mode bits. The import lives inside the function
    /// rather than at module scope so it doesn't become an unused-import error on
    /// Windows, where this is the only test and it compiles away.
    #[test]
    #[cfg(unix)]
    fn atomic_write_creates_private_files() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("trot-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runtime.json");

        atomic_write(&path, b"{\"token\":\"secret\"}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "written file must be owner-only, got {mode:o}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"token\":\"secret\"}");

        // Overwriting keeps both the contents and the private mode.
        atomic_write(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // An existing sibling must never receive the next token.
        let other = dir.join("other");
        std::fs::write(&other, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&other, dir.join("runtime.tmp")).unwrap();
        atomic_write(&path, b"third").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"unchanged");
        assert_eq!(std::fs::read(&path).unwrap(), b"third");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
