//! On-disk state: the client identity, known hosts and settings, as JSON files
//! in one data directory (XDG data dir on Linux, the app's internal storage
//! on Android).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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

/// The result of an Auto codec benchmark on this device, kept so that the
/// next launches don't wait for another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecCheck {
    /// All that the result depends on. Used only for exactly the same.
    pub key: String,
    /// The codecs, best first.
    pub order: Vec<String>,
    /// What was measured, for the stream report.
    pub summary: String,
    /// Seconds since 1970.
    pub measured_at: u64,
}

impl CodecCheck {
    /// The device may have been hot or busy, which nothing in the key shows,
    /// so no result stays for good.
    pub const VALID_DAYS: u64 = 7;
    /// One per mode, host codec list and set of decoder settings in use.
    const KEPT: usize = 8;

    /// Not too old, nor from the future (the clock was wrong then or is now).
    fn is_valid(&self, now: u64) -> bool {
        now.checked_sub(self.measured_at)
            .is_some_and(|age| age < Self::VALID_DAYS * 24 * 60 * 60)
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// Reports and logs that get shared leave these out.
fn note_host_names(hosts: &[HostRecord]) {
    crate::redact::note_host_names(hosts.iter().flat_map(|h| h.known_addresses()).map(|a| a.address));
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        create_private_dir(&dir)?;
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

    /// Writes atomically (temp file + rename) so a crash never leaves a
    /// half-written host list behind. The temp file has a name of its own
    /// for each write and is created new (never an existing file or symlink),
    /// private to this user from the moment it exists, before the content
    /// (for `identity.json`, the client's private key) is written to it. It is
    /// removed again if the write or the rename fails.
    fn write<T: Serialize>(&self, name: &str, value: &T) -> io::Result<()> {
        let path = self.dir.join(name);
        let json = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
        let (tmp, mut file) = create_temp_file(&self.dir, name)?;
        let written = file.write_all(&json).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&tmp, &path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub fn load_identity(&self) -> io::Result<Option<StoredIdentity>> {
        self.read("identity.json")
    }

    pub fn save_identity(&self, identity: &StoredIdentity) -> io::Result<()> {
        self.write("identity.json", identity)
    }

    pub fn load_hosts(&self) -> io::Result<Vec<HostRecord>> {
        Ok(self.saved_hosts()?.unwrap_or_default())
    }

    /// The host list on disk, `None` before the first save.
    pub fn saved_hosts(&self) -> io::Result<Option<Vec<HostRecord>>> {
        let hosts = self.read::<StoredHosts>("hosts.json")?.map(|saved| saved.hosts);
        note_host_names(hosts.as_deref().unwrap_or_default());
        Ok(hosts)
    }

    /// Waits for another Hestia that is changing the host list. This one's
    /// turn lasts until the file is dropped.
    pub fn lock_hosts(&self) -> io::Result<fs::File> {
        // Not hosts.json: each save puts a new file in its place.
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("hosts.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn save_hosts(&self, hosts: &[HostRecord]) -> io::Result<()> {
        note_host_names(hosts);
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

    /// The kept codec benchmark for `key`, if it is still valid at `now`.
    pub fn load_codec_check(&self, key: &str, now: u64) -> io::Result<Option<CodecCheck>> {
        let checks: Vec<CodecCheck> = self.read("codec-checks.json")?.unwrap_or_default();
        Ok(checks.into_iter().find(|c| c.key == key && c.is_valid(now)))
    }

    /// Keeps `check` in place of an older one with its key. An unreadable
    /// file is replaced.
    pub fn save_codec_check(&self, check: CodecCheck) -> io::Result<()> {
        let mut checks: Vec<CodecCheck> = self.read("codec-checks.json").ok().flatten().unwrap_or_default();
        checks.retain(|c| c.key != check.key && c.is_valid(check.measured_at));
        checks.insert(0, check);
        checks.truncate(CodecCheck::KEPT);
        self.write("codec-checks.json", &checks)
    }

    /// Forgets every kept codec benchmark.
    pub fn clear_codec_checks(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join("codec-checks.json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            done => done,
        }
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

/// The data directory, readable by this user only (0700). A directory or
/// state files left open by an older build are tightened, and temp files
/// left behind by an interrupted write are removed. If the directory can't
/// be made private, the store doesn't open: the client's private key would
/// be written where others can read it.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        result => return result,
    }
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))
            .map_err(|e| io::Error::new(e.kind(), format!("could not make {} private: {e}", dir.display())))?;
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // The entry itself, never what a symlink points to.
        let meta = entry.metadata()?;
        let file_name = entry.file_name();
        let is_temp = file_name.to_str().is_some_and(is_temp_name);
        // Left by an interrupted write. A temp file another Hestia process is
        // still writing right now is younger than a minute.
        let stale = || {
            meta.modified()
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_none_or(|age| age > std::time::Duration::from_secs(60))
        };
        // A writer never creates a symlink, so a temp-named one is always removed.
        if is_temp && (meta.file_type().is_symlink() || (meta.is_file() && stale())) {
            fs::remove_file(entry.path())?;
        } else if meta.is_file() && meta.permissions().mode() & 0o077 != 0 {
            let path = entry.path();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|e| io::Error::new(e.kind(), format!("could not make {} private: {e}", path.display())))?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// `.hosts.json.tmp` (older builds) or `.hosts.json.<unique>.tmp`.
fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// A new temp file in `dir` for writing `name`, named for this write only.
/// Created new, so an existing file or symlink in its place is never
/// followed, truncated or reused: another name is tried instead.
fn create_temp_file(dir: &Path, name: &str) -> io::Result<(PathBuf, fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let unique = format!(
            "{}-{}-{nanos:08x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = dir.join(format!(".{name}.{unique}.tmp"));
        match create_private_file(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no free temp file name")))
}

/// Creates `path` new, readable by this user only (0600) from the moment it
/// exists. Fails if anything, a symlink included, is already there.
#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().write(true).create_new(true).open(path)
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
    fn codec_checks_are_kept_per_key_until_they_expire() {
        const DAY: u64 = 24 * 60 * 60;
        let dir = test_dir("codec-checks");
        let store = Store::open(&dir).unwrap();
        let check = |key: &str, measured_at| CodecCheck {
            key: key.into(),
            order: vec!["Hevc".into(), "H264".into()],
            summary: "measured".into(),
            measured_at,
        };
        let start = 100 * DAY;
        assert_eq!(store.load_codec_check("a", start).unwrap(), None);
        store.save_codec_check(check("a", start)).unwrap();
        store.save_codec_check(check("b", start + DAY)).unwrap();
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.load_codec_check("a", start).unwrap(), Some(check("a", start)));
        assert_eq!(store.load_codec_check("another driver", start).unwrap(), None);
        assert_eq!(store.load_codec_check("a", start + 7 * DAY).unwrap(), None, "too old");
        assert_eq!(store.load_codec_check("a", start - 1).unwrap(), None, "from the future");
        // A new result replaces the old one, and only so many are kept.
        store.save_codec_check(check("a", start + 2 * DAY)).unwrap();
        assert!(store.load_codec_check("a", start + 8 * DAY).unwrap().is_some());
        for n in 0..CodecCheck::KEPT {
            store.save_codec_check(check(&n.to_string(), start + 2 * DAY)).unwrap();
        }
        assert_eq!(store.load_codec_check("a", start + 2 * DAY).unwrap(), None);
        // A damaged file is an error to read, and the next result replaces it.
        fs::write(dir.join("codec-checks.json"), br#"[{"key": "0", "ord"#).unwrap();
        assert!(store.load_codec_check("0", start + 2 * DAY).is_err());
        store.save_codec_check(check("0", start + 2 * DAY)).unwrap();
        assert!(store.load_codec_check("0", start + 2 * DAY).unwrap().is_some());
        store.clear_codec_checks().unwrap();
        store.clear_codec_checks().unwrap();
        assert_eq!(store.load_codec_check("0", start + 2 * DAY).unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hestia-store-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn temp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().into_string().ok())
            .filter(|n| is_temp_name(n))
            .collect()
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn data_dir_and_files_are_private_to_the_user() {
        let dir = test_dir("modes");
        let store = Store::open(dir.join("data")).unwrap();
        assert_eq!(mode(store.dir()), 0o700);
        store.save_debug_options(&DebugOptions::default()).unwrap();
        assert_eq!(mode(&store.dir().join("debug.json")), 0o600);
        assert!(temp_files(store.dir()).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn opening_tightens_what_an_older_build_left_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_dir("migrate");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        // State files and a stale temp file written with the usual umask.
        for name in [
            "identity.json",
            "hosts.json",
            ".hosts.json.tmp",
            ".hosts.json.1-0-0.tmp",
        ] {
            fs::write(dir.join(name), b"{}").unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(dir.join(".hosts.json.tmp"))
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
        // Another process's write in progress: kept, but made private.
        let in_progress = ".hosts.json.1-0-0.tmp";
        let store = Store::open(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("identity.json")), 0o600);
        assert_eq!(mode(&dir.join("hosts.json")), 0o600);
        assert_eq!(temp_files(&dir), vec![in_progress.to_string()]);
        assert_eq!(mode(&dir.join(in_progress)), 0o600);
        assert!(store.load_hosts().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_never_written_through() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = test_dir("symlink");
        let outside = dir.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim");
        fs::write(&victim, b"untouched").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        // A planted temp-file symlink (the name older builds used) and a
        // symlink in place of a state file.
        symlink(&victim, data.join(".identity.json.tmp")).unwrap();
        symlink(&victim, data.join("hosts.json")).unwrap();

        let store = Store::open(&data).unwrap();
        // The stale temp symlink is removed, not followed.
        assert!(fs::symlink_metadata(data.join(".identity.json.tmp")).is_err());
        store.save_hosts(&[]).unwrap();
        // The state file replaced the symlink; its target is unchanged.
        assert!(fs::symlink_metadata(data.join("hosts.json")).unwrap().is_file());
        assert_eq!(mode(&data.join("hosts.json")), 0o600);
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(mode(&victim), 0o644);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writes_each_leave_a_whole_file() {
        let dir = test_dir("concurrent");
        let store = Store::open(&dir).unwrap();
        std::thread::scope(|scope| {
            for unlocked in [false, true].into_iter().cycle().take(16) {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..25 {
                        let options = DebugOptions {
                            unlocked,
                            verbose_log: !unlocked,
                        };
                        store.save_debug_options(&options).unwrap();
                    }
                });
            }
        });
        // Whichever write landed last, the file is one whole value.
        let options = store.load_debug_options().unwrap();
        assert_eq!(options.verbose_log, !options.unlocked);
        assert!(temp_files(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_removes_its_temp_file() {
        let dir = test_dir("cleanup");
        let store = Store::open(&dir).unwrap();
        // A directory where the state file goes makes the rename fail.
        fs::create_dir_all(dir.join("debug.json").join("occupied")).unwrap();
        assert!(store.save_debug_options(&DebugOptions::default()).is_err());
        assert!(temp_files(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
