//! On-disk state: the client identity, known hosts and settings, as JSON files
//! in one data directory (XDG data dir on Linux, the app's internal storage
//! on Android).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::HostRecord;
use crate::appearance::Appearance;
use crate::settings::StreamSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredIdentity {
    pub unique_id: String,
    pub certificate_pem: String,
    pub private_key_pem: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredHosts {
    pub hosts: Vec<HostRecord>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppearanceTheme {
    Daylight,
    Midnight,
    Electric,
    FrostedGlass,
    Blue,
    DarkRainbow,
    #[default]
    #[serde(other)]
    Hearth,
}

impl AppearanceTheme {
    /// The order of the theme choices in Settings and the matching Slint palettes.
    pub const ALL: [Self; 7] = [
        Self::Hearth,
        Self::Daylight,
        Self::Midnight,
        Self::Electric,
        Self::FrostedGlass,
        Self::Blue,
        Self::DarkRainbow,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&theme| theme == self).unwrap_or(0)
    }
}

/// Settings → Debug, unlocked by tapping About seven times. Device-wide,
/// never part of a host's settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebugOptions {
    /// The Debug section shows in Settings.
    pub unlocked: bool,
    /// The app log and stream reports keep every library's Debug lines.
    pub verbose_log: bool,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        let path = self.dir.join(name);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Writes atomically and durably: temp file, flushed to disk, renamed
    /// over the old one, then the directory flushed so the rename sticks. A
    /// crash or power cut leaves the old file or the new one, never an empty
    /// or half-written one.
    fn write<T: Serialize>(&self, name: &str, value: &T) -> io::Result<()> {
        let path = self.dir.join(name);
        let tmp = self.dir.join(format!(".{name}.tmp"));
        let json = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        restrict_permissions(&tmp);
        fs::rename(&tmp, &path)?;
        // The new file is in place either way; a failed flush here only
        // means the rename might not survive a power cut.
        if let Err(e) = sync_dir(&self.dir) {
            log::warn!("could not flush {}: {e}", self.dir.display());
        }
        Ok(())
    }

    /// Moves a file that can't be read back aside as
    /// `<name>.corrupt-<unix seconds>`, kept for a bug report, so the next
    /// start doesn't trip over it again. Returns where it went.
    pub fn quarantine(&self, name: &str) -> io::Result<PathBuf> {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut aside = self.dir.join(format!("{name}.corrupt-{secs}"));
        let mut n = 1;
        while aside.exists() {
            aside = self.dir.join(format!("{name}.corrupt-{secs}-{n}"));
            n += 1;
        }
        fs::rename(self.dir.join(name), &aside)?;
        Ok(aside)
    }

    pub fn load_identity(&self) -> io::Result<Option<StoredIdentity>> {
        self.read("identity.json")
    }

    pub fn save_identity(&self, identity: &StoredIdentity) -> io::Result<()> {
        self.write("identity.json", identity)
    }

    pub fn load_hosts(&self) -> io::Result<Vec<HostRecord>> {
        Ok(self.read::<StoredHosts>("hosts.json")?.unwrap_or_default().hosts)
    }

    pub fn save_hosts(&self, hosts: &[HostRecord]) -> io::Result<()> {
        self.write("hosts.json", &StoredHosts { hosts: hosts.to_vec() })
    }

    pub fn load_settings(&self) -> io::Result<StreamSettings> {
        Ok(self.read("settings.json")?.unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &StreamSettings) -> io::Result<()> {
        self.write("settings.json", settings)
    }

    pub fn load_theme(&self) -> io::Result<AppearanceTheme> {
        Ok(self.load_appearance()?.theme)
    }

    pub fn save_theme(&self, theme: AppearanceTheme) -> io::Result<()> {
        let mut appearance = self.load_appearance()?;
        appearance.theme = theme;
        appearance.active_pack = None;
        self.save_appearance(&appearance)
    }

    pub fn load_appearance(&self) -> io::Result<Appearance> {
        Ok(self.read("appearance.json")?.unwrap_or_default())
    }

    pub fn save_appearance(&self, appearance: &Appearance) -> io::Result<()> {
        self.write("appearance.json", appearance)
    }

    pub fn load_debug_options(&self) -> io::Result<DebugOptions> {
        Ok(self.read("debug.json")?.unwrap_or_default())
    }

    pub fn save_debug_options(&self, options: &DebugOptions) -> io::Result<()> {
        self.write("debug.json", options)
    }

    pub fn load_profiles(&self) -> io::Result<Vec<crate::profiles::StreamProfile>> {
        Ok(self.read("profiles.json")?.unwrap_or_default())
    }

    /// The device-wide profiles from before each host had its own, once
    /// they're copied to the hosts: renamed to `profiles.legacy.json` (kept,
    /// and never copied again). No file: nothing to do.
    pub fn archive_legacy_profiles(&self) -> io::Result<()> {
        match fs::rename(self.dir.join("profiles.json"), self.dir.join("profiles.legacy.json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            done => done,
        }
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

/// Flushes a directory entry change (the rename) to disk.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Windows can't open a directory as a file; NTFS journals the rename.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_defaults_to_hearth_and_survives_reopening_the_store() {
        let dir = std::env::temp_dir().join(format!("hestia-appearance-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.load_theme().unwrap(), AppearanceTheme::Hearth);
        for theme in AppearanceTheme::ALL {
            store.save_theme(theme).unwrap();
            assert_eq!(Store::open(&dir).unwrap().load_theme().unwrap(), theme);
        }
        fs::write(dir.join("appearance.json"), r#"{"theme":"future-theme"}"#).unwrap();
        assert_eq!(store.load_theme().unwrap(), AppearanceTheme::Hearth);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn debug_options_default_off_and_round_trip() {
        let dir = std::env::temp_dir().join(format!("hestia-store-debug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.load_debug_options().unwrap(), DebugOptions::default());
        let on = DebugOptions {
            unlocked: true,
            verbose_log: true,
        };
        store.save_debug_options(&on).unwrap();
        assert_eq!(store.load_debug_options().unwrap(), on);
        // A file from an older build, without the newer fields.
        fs::write(dir.join("debug.json"), br#"{"unlocked": true}"#).unwrap();
        assert_eq!(
            store.load_debug_options().unwrap(),
            DebugOptions {
                unlocked: true,
                verbose_log: false
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_replaces_the_file_and_leaves_no_temp_behind() {
        let dir = std::env::temp_dir().join(format!("hestia-store-write-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store.save_hosts(&[]).unwrap();
        let on = DebugOptions {
            unlocked: true,
            verbose_log: false,
        };
        store.save_debug_options(&on).unwrap();
        store.save_debug_options(&DebugOptions::default()).unwrap();
        assert_eq!(store.load_debug_options().unwrap(), DebugOptions::default());
        assert!(store.load_hosts().unwrap().is_empty());
        assert!(!dir.join(".debug.json.tmp").exists());
        assert!(!dir.join(".hosts.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_reads_as_invalid_data_and_can_be_moved_aside() {
        let dir = std::env::temp_dir().join(format!("hestia-store-quarantine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        fs::write(dir.join("hosts.json"), b"").unwrap();
        assert_eq!(store.load_hosts().unwrap_err().kind(), io::ErrorKind::InvalidData);
        let first = store.quarantine("hosts.json").unwrap();
        assert!(
            first
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("hosts.json.corrupt-")
        );
        assert!(!dir.join("hosts.json").exists());
        assert!(store.load_hosts().unwrap().is_empty());
        // A second one in the same second doesn't overwrite the first.
        fs::write(dir.join("hosts.json"), b"{\"hosts\": [").unwrap();
        let second = store.quarantine("hosts.json").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"");
        assert_eq!(fs::read(&second).unwrap(), b"{\"hosts\": [");
        let _ = fs::remove_dir_all(&dir);
    }
}
