//! Adds a running AppImage to the desktop's app menu, so that only its first
//! start needs the file itself. Other packages bring their own desktop file.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const PACKAGED: &str = include_str!("../../../packaging/linux/hestia-rs.desktop");
const ICON: &[u8] = include_bytes!("../android/res/mipmap-xxxhdpi/ic_launcher.png");
const FILE: &str = "hestia-rs.desktop";
/// Marks an entry as written, or adopted, by this module.
const MARKER: &str = "X-Hestia-AppImage";
/// In Hestia's data directory once the entry was added: a user who deletes
/// the entry doesn't get it back.
const ADDED: &str = "app-menu-added";
const EXTRACT: &str = "--appimage-extract-and-run";

/// Adds or updates the entry in the background; failures are only logged.
pub(crate) fn register(data_dir: PathBuf) {
    let spawned = std::thread::Builder::new().name("app-menu".into()).spawn(move || {
        let start = Start {
            var: &|name| std::env::var_os(name),
            exe: &std::env::current_exe().unwrap_or_default(),
            temporary: &["/tmp", "/var/tmp"],
            data_dir: &data_dir,
        };
        match start.update_entry() {
            Ok(true) => log::info!("Hestia's app menu entry now starts this AppImage"),
            Ok(false) => {}
            Err(e) => log::warn!("could not add Hestia to the app menu: {e}"),
        }
    });
    if let Err(e) = spawned {
        log::warn!("could not add Hestia to the app menu: {e}");
    }
}

/// How this process was started.
struct Start<'a> {
    var: &'a dyn Fn(&str) -> Option<OsString>,
    exe: &'a Path,
    temporary: &'a [&'a str],
    data_dir: &'a Path,
}

impl Start<'_> {
    /// An absolute path from the environment.
    fn path(&self, name: &str) -> Option<PathBuf> {
        (self.var)(name).map(PathBuf::from).filter(|p| p.is_absolute())
    }

    /// The AppImage this process runs from, and whether its runtime unpacked
    /// it instead of mounting it. The type-2 runtime sets APPIMAGE and APPDIR
    /// both ways; children inherit them, so our executable must be in APPDIR.
    fn appimage(&self) -> Option<(PathBuf, bool)> {
        let appimage = self.path("APPIMAGE").filter(|p| p.is_file())?;
        let appdir = self.path("APPDIR")?;
        let ours = self.exe.starts_with(fs::canonicalize(&appdir).ok()?);
        let extracted = appdir
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("appimage_extracted_"));
        ours.then_some((appimage, extracted))
    }

    fn is_temporary(&self, path: &Path) -> bool {
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let places = self.temporary.iter().map(PathBuf::from);
        places
            .chain(self.path("XDG_RUNTIME_DIR"))
            .chain(self.path("TMPDIR"))
            .any(|dir| path.starts_with(&dir) || fs::canonicalize(dir).is_ok_and(|dir| real.starts_with(dir)))
    }

    /// Whether a distribution package already brings the entry.
    fn installed_system_wide(&self, data_home: &Path) -> bool {
        let dirs = (self.var)("XDG_DATA_DIRS")
            .filter(|dirs| !dirs.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        let home = fs::canonicalize(data_home).ok();
        std::env::split_paths(&dirs)
            // Some systems list the user's own directory here too.
            .filter(|dir| dir.is_absolute() && (home.is_none() || fs::canonicalize(dir).ok() != home))
            .any(|dir| dir.join("applications").join(FILE).exists())
    }

    /// True if the entry was written.
    fn update_entry(&self) -> io::Result<bool> {
        let Some((appimage, extracted)) = self.appimage() else {
            return Ok(false);
        };
        if self.is_temporary(&appimage) {
            log::info!("Hestia runs from a temporary folder and stays out of the app menu");
            return Ok(false);
        }
        let Some(data_home) = self
            .path("XDG_DATA_HOME")
            .or_else(|| Some(self.path("HOME")?.join(".local/share")))
        else {
            return Ok(false);
        };
        // sudo can keep the user's HOME; root's files don't belong there.
        let existing = data_home.ancestors().find_map(|dir| fs::metadata(dir).ok());
        // SAFETY: geteuid has no preconditions.
        if existing.is_none_or(|dir| dir.uid() != unsafe { libc::geteuid() }) {
            return Ok(false);
        }
        let applications = data_home.join("applications");
        if self.installed_system_wide(&data_home) || started_elsewhere(&applications, &appimage) {
            return Ok(false);
        }
        let entry = applications.join(FILE);
        let added = self.data_dir.join(ADDED);
        let old = match fs::symlink_metadata(&entry) {
            Ok(meta) if meta.is_file() => Some(fs::read_to_string(&entry)?),
            // A link is managed by whoever made it.
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if old.as_deref().map_or_else(|| added.exists(), |old| !is_ours(old)) {
            return Ok(false);
        }

        let icon = data_home.join("icons/hicolor/192x192/apps/hestia-rs.png");
        let (Some(path), Some(icon_path)) = (appimage.to_str(), icon.to_str()) else {
            return Err(io::Error::other("its path is not valid UTF-8"));
        };
        let new = entry_text(old.as_deref().unwrap_or(PACKAGED), path, extracted, icon_path);
        if !icon.is_symlink() && fs::read(&icon).ok().as_deref() != Some(ICON) {
            write_atomic(&icon, ICON)?;
        }
        let changed = old.as_ref() != Some(&new);
        if changed {
            write_atomic(&entry, new.as_bytes())?;
        }
        if !added.exists() {
            create_dir(self.data_dir)?;
            fs::write(&added, "")?;
        }
        Ok(changed)
    }
}

/// Whether another entry, such as AppImageLauncher's or Gear Lever's, starts
/// `appimage`.
fn started_elsewhere(applications: &Path, appimage: &Path) -> bool {
    let real = fs::canonicalize(appimage).ok();
    fs::read_dir(applications).into_iter().flatten().flatten().any(|file| {
        let path = file.path();
        path.extension().is_some_and(|e| e == "desktop")
            && file.file_name() != FILE
            && fs::read_to_string(path).is_ok_and(|text| {
                exec_words(value(&text, "Exec").unwrap_or_default())
                    .iter()
                    .map(Path::new)
                    .any(|word| word == appimage || (word.is_absolute() && fs::canonicalize(word).ok() == real))
            })
    })
}

/// Written by this module, or by hand for one Hestia AppImage as the README
/// used to need.
fn is_ours(entry: &str) -> bool {
    value(entry, MARKER) == Some("true")
        || match exec_words(value(entry, "Exec").unwrap_or_default()).as_slice() {
            [path] => is_hestia(path),
            [path, flag] => is_hestia(path) && flag == EXTRACT,
            _ => false,
        }
}

fn is_hestia(path: &str) -> bool {
    let name = Path::new(path).file_name().unwrap_or_default().to_string_lossy();
    path.starts_with('/') && name.starts_with("Hestia") && name.ends_with(".AppImage")
}

/// `entry` starting `appimage`, with every other line that works as it was.
fn entry_text(entry: &str, appimage: &str, extracted: bool, icon: &str) -> String {
    let mut lines: Vec<String> = entry.lines().map(str::to_owned).collect();
    let old = exec_words(value(entry, "Exec").unwrap_or_default());
    // A command with additions of the user's (env, a wrapper) stays while it
    // still starts this file.
    let customised = old.iter().any(|word| word == appimage) && !old[1..].iter().all(|word| word == EXTRACT);
    if !customised {
        let flag = if extracted {
            format!(" {EXTRACT}")
        } else {
            String::new()
        };
        set(&mut lines, "Exec", &format!("{}{flag}", escape(&quote(appimage))));
    }
    set(&mut lines, "TryExec", &escape(appimage));
    // Plasma shows a new themed icon only after a restart, a path at once.
    set(&mut lines, "Icon", &escape(icon));
    set(&mut lines, MARKER, "true");
    if value(entry, "Name") == Some("Hestia RS") {
        set(&mut lines, "Name", "Hestia");
    }
    // Desktops start nothing in a working directory that is gone, such as the
    // folder the AppImage moved from.
    if value(entry, "Path").is_some_and(|dir| dir.starts_with('/') && !Path::new(dir).is_dir()) {
        let mut group = group(&lines);
        if let Some(i) = group.find(|&i| key_value(&lines[i]).is_some_and(|(k, _)| k == "Path")) {
            lines.remove(i);
        }
    }
    lines.join("\n") + "\n"
}

/// The lines of the `[Desktop Entry]` group, without its header.
fn group<S: AsRef<str>>(lines: &[S]) -> std::ops::Range<usize> {
    let header = lines.iter().position(|l| l.as_ref().trim() == "[Desktop Entry]");
    let start = header.map_or(lines.len(), |i| i + 1);
    let len = lines[start..].iter().position(|l| l.as_ref().starts_with('['));
    start..len.map_or(lines.len(), |len| start + len)
}

fn key_value(line: &str) -> Option<(&str, &str)> {
    line.split_once('=').map(|(key, value)| (key.trim(), value.trim()))
}

fn value<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    let lines: Vec<&str> = entry.lines().collect();
    lines[group(&lines)]
        .iter()
        .find_map(|line| key_value(line).filter(|(k, _)| *k == key))
        .map(|(_, value)| value)
}

fn set(lines: &mut Vec<String>, key: &str, value: &str) {
    let group = group(lines);
    let line = format!("{key}={value}");
    match group
        .clone()
        .find(|&i| key_value(&lines[i]).is_some_and(|(k, _)| k == key))
    {
        Some(i) => lines[i] = line,
        None => {
            let last = group.clone().rev().find(|&i| !lines[i].trim().is_empty());
            lines.insert(last.map_or(group.start, |i| i + 1), line);
        }
    }
}

/// One argument of an Exec line, before the escaping every value gets.
fn quote(arg: &str) -> String {
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted + "\""
}

/// The escapes of any string value in a desktop file.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// The arguments of an Exec value.
fn exec_words(value: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match (c, if c == '\\' { chars.next() } else { None }) {
            ('\\', Some('s')) => plain.push(' '),
            ('\\', Some('n')) => plain.push('\n'),
            ('\\', Some('t')) => plain.push('\t'),
            ('\\', Some('r')) => plain.push('\r'),
            ('\\', Some('\\')) => plain.push('\\'),
            (c, next) => plain.extend([Some(c), next].into_iter().flatten()),
        }
    }
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = plain.chars().peekable();
    while let Some(c) = chars.next() {
        if quote.is_none() && c.is_whitespace() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_default();
        match c {
            '"' | '\'' if quote.is_none() => quote = Some(c),
            c if quote == Some(c) => quote = None,
            '\\' if quote != Some('\'') => word.extend(chars.next()),
            '%' => {
                word.push('%');
                chars.next_if_eq(&'%');
            }
            c => word.push(c),
        }
    }
    words.extend(word);
    words
}

fn create_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Replaces `path` in one step, so a menu never reads half a file.
fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_dir(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    // Left by the same process: the software renderer's restart keeps the id.
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut file = fs::File::create_new(&tmp)?;
        if let Ok(old) = fs::metadata(path) {
            file.set_permissions(old.permissions())?;
        }
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A home of its own with `apps/Hestia-x86_64.AppImage`, "running".
    struct Home {
        dir: PathBuf,
        vars: HashMap<&'static str, OsString>,
        exe: PathBuf,
    }

    impl Home {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "hestia-app-menu-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let dir = fs::canonicalize(std::env::temp_dir()).unwrap().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("system/applications")).unwrap();
            let mut home = Self {
                vars: HashMap::from([
                    ("HOME", dir.clone().into()),
                    ("XDG_DATA_DIRS", dir.join("system").into()),
                ]),
                exe: PathBuf::new(),
                dir,
            };
            home.mount(".mount_Hestia");
            home.appimage("apps/Hestia-x86_64.AppImage");
            home
        }

        fn mount(&mut self, name: &str) {
            let appdir = self.dir.join(name);
            fs::create_dir_all(appdir.join("usr/bin")).unwrap();
            self.exe = appdir.join("usr/bin/hestia-app");
            self.vars.insert("APPDIR", appdir.into());
        }

        /// Makes `name` the AppImage that runs.
        fn appimage(&mut self, name: &str) -> String {
            let path = self.write(name, "");
            self.vars.insert("APPIMAGE", path.clone().into());
            path.to_str().unwrap().to_owned()
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn start(&self) -> bool {
            self.start_with_temporary(&[])
        }

        fn start_with_temporary(&self, temporary: &[&str]) -> bool {
            let start = Start {
                var: &|name| self.vars.get(name).cloned(),
                exe: &self.exe,
                temporary,
                data_dir: &self.dir.join("data"),
            };
            start.update_entry().unwrap()
        }

        fn entry(&self) -> PathBuf {
            self.dir.join(".local/share/applications").join(FILE)
        }

        fn text(&self) -> String {
            fs::read_to_string(self.entry()).unwrap()
        }

        fn write_entry(&self, text: &str) {
            self.write(".local/share/applications/hestia-rs.desktop", text);
        }

        /// A start that must leave no trace.
        fn assert_skipped(&self) {
            assert!(!self.start());
            assert!(!self.dir.join(".local").exists());
            assert!(!self.dir.join("data").exists());
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn first_start_adds_the_entry_and_the_next_changes_nothing() {
        let home = Home::new();
        assert!(home.start());
        let dir = home.dir.to_str().unwrap();
        let icon = format!("{dir}/.local/share/icons/hicolor/192x192/apps/hestia-rs.png");
        assert_eq!(
            home.text(),
            format!(
                "[Desktop Entry]\nType=Application\nName=Hestia\nComment=Stream games from a Hermes host\n\
                 Exec=\"{dir}/apps/Hestia-x86_64.AppImage\"\nIcon={icon}\nCategories=Game;\nTerminal=false\n\
                 StartupWMClass=hestia-rs\nTryExec={dir}/apps/Hestia-x86_64.AppImage\nX-Hestia-AppImage=true\n"
            )
        );
        assert_eq!(fs::read(&icon).unwrap(), ICON);
        let inode = fs::metadata(home.entry()).unwrap().ino();
        assert!(!home.start());
        assert_eq!(fs::metadata(home.entry()).unwrap().ino(), inode);
        // No temporary files stay behind.
        assert_eq!(fs::read_dir(home.entry().parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn only_hestia_running_from_its_own_appimage_counts() {
        let mut home = Home::new();
        let own = home.exe.clone();
        // A launcher's AppImage started another Hestia.
        home.exe = home.dir.join("tarball/hestia-app");
        home.assert_skipped();
        home.exe = own;
        for value in ["", "apps/Hestia-x86_64.AppImage", "/nonexistent/Hestia.AppImage", "/"] {
            home.vars.insert("APPIMAGE", value.into());
            home.assert_skipped();
        }
        home.vars.remove("APPIMAGE");
        home.assert_skipped();
        home.appimage("apps/Hestia-x86_64.AppImage");
        home.vars.remove("APPDIR");
        home.assert_skipped();
    }

    #[test]
    fn temporary_places_are_not_registered() {
        let mut home = Home::new();
        let apps = home.dir.join("apps");
        assert!(!home.start_with_temporary(&[apps.to_str().unwrap()]));
        // Through a link, too.
        let link = home.dir.join("link");
        symlink(&apps, &link).unwrap();
        for name in ["XDG_RUNTIME_DIR", "TMPDIR"] {
            for dir in [&apps, &link] {
                home.vars.insert(name, dir.into());
                home.assert_skipped();
            }
            home.vars.remove(name);
        }
        assert!(home.start());
    }

    #[test]
    fn the_data_home_follows_the_base_directory_rules() {
        let mut home = Home::new();
        home.vars.insert("XDG_DATA_HOME", "relative".into());
        assert!(home.start());
        assert!(home.entry().exists());

        let mut home = Home::new();
        home.vars.insert("XDG_DATA_HOME", home.dir.join("xdg").into());
        assert!(home.start());
        assert!(home.dir.join("xdg/applications/hestia-rs.desktop").exists());
        assert!(!home.dir.join(".local").exists());

        let mut home = Home::new();
        home.vars.remove("HOME");
        home.assert_skipped();
    }

    #[test]
    fn the_entry_follows_the_appimage_and_keeps_the_users_lines() {
        let mut home = Home::new();
        assert!(home.start());
        let edited = home
            .text()
            .replace("Name=Hestia", "Name=Games\nName[de]=Spiele\n# mine")
            .replace("Categories=Game;", "Categories=Network;\nNoDisplay=true")
            + "\n[Desktop Action x]\nName=X\nExec=true\n";
        home.write_entry(&edited);
        fs::set_permissions(home.entry(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!home.start());
        home.appimage("new/Hestia-x86_64.AppImage");
        assert!(home.start());
        assert_eq!(home.text(), edited.replace("/apps/Hestia-", "/new/Hestia-"));
        assert_eq!(fs::metadata(home.entry()).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn a_working_directory_stays_while_it_exists() {
        let home = Home::new();
        assert!(home.start());
        let text = home.text();
        let dir = home.dir.join("apps");
        home.write_entry(&format!("{text}Path={}\n", dir.display()));
        assert!(!home.start());
        home.write_entry(&format!("{text}Path={}/gone\n", dir.display()));
        assert!(home.start());
        assert_eq!(home.text(), text);
    }

    #[test]
    fn a_wrapped_command_stays_while_it_starts_this_file() {
        let mut home = Home::new();
        let path = home.dir.join("apps/Hestia-x86_64.AppImage");
        let wrapped = format!("Exec=env A=1 \"{}\"", path.display());
        assert!(home.start());
        home.write_entry(&home.text().replace("Exec=\"", "Exec=env A=1 \""));
        assert!(home.text().contains(&wrapped));
        assert!(!home.start());
        let new = home.appimage("new/Hestia-x86_64.AppImage");
        assert!(home.start());
        assert_eq!(value(&home.text(), "Exec"), Some(format!("\"{new}\"").as_str()));
    }

    #[test]
    fn an_unpacked_start_gives_an_entry_that_unpacks() {
        let mut home = Home::new();
        home.mount("appimage_extracted_bd2b");
        assert!(home.start());
        assert!(home.text().contains(".AppImage\" --appimage-extract-and-run\n"));
        assert!(!home.start());
        home.mount(".mount_Hestia");
        assert!(home.start());
        assert!(!home.text().contains(EXTRACT));
    }

    #[test]
    fn a_handmade_entry_for_the_appimage_is_adopted() {
        for exec in [
            "/home/x/hestia-nightly/Hestia-RS-x86_64.AppImage",
            "\"/home/x/my games/Hestia-x86_64.AppImage\"",
            "/home/x/Hestia-RS-x86_64.AppImage --appimage-extract-and-run",
        ] {
            let home = Home::new();
            home.write_entry(&format!(
                "[Desktop Entry]\nType=Application\nName=Hestia RS\nExec={exec}\nIcon=hestia-rs\nCategories=Game;"
            ));
            assert!(home.start(), "{exec}");
            let text = home.text();
            assert_eq!(value(&text, "Name"), Some("Hestia"));
            assert_eq!(value(&text, MARKER), Some("true"));
            assert!(value(&text, "Exec").unwrap().contains("/apps/Hestia-x86_64.AppImage"));
            assert!(value(&text, "Icon").unwrap().starts_with('/'));
            assert!(!home.start());
        }
    }

    #[test]
    fn other_entries_are_left_alone() {
        for exec in [
            "Exec=hestia-app",
            "Exec=/opt/hestia/hestia-app",
            "Exec=Hestia-x86_64.AppImage",
            "Exec=env A=1 /home/x/Hestia-x86_64.AppImage",
            "Exec=/home/x/Other.AppImage",
            "Hidden=true",
        ] {
            let home = Home::new();
            let text = format!("[Desktop Entry]\nName=Hestia RS\n{exec}\n");
            home.write_entry(&text);
            assert!(!home.start(), "{exec}");
            assert_eq!(home.text(), text);
            assert!(!home.dir.join("data").exists());
        }
    }

    #[test]
    fn links_are_left_alone() {
        let home = Home::new();
        let managed = home.write("dotfiles/hestia.desktop", "[Desktop Entry]\nX-Hestia-AppImage=true\n");
        fs::create_dir_all(home.entry().parent().unwrap()).unwrap();
        for target in [managed.as_path(), Path::new("/nonexistent")] {
            symlink(target, home.entry()).unwrap();
            assert!(!home.start());
            assert_eq!(fs::read_link(home.entry()).unwrap(), target);
            fs::remove_file(home.entry()).unwrap();
        }
        assert_eq!(
            fs::read_to_string(managed).unwrap(),
            "[Desktop Entry]\nX-Hestia-AppImage=true\n"
        );
    }

    #[test]
    fn an_entry_from_a_package_or_an_appimage_manager_is_enough() {
        let mut home = Home::new();
        let package = home.write("system/applications/hestia-rs.desktop", PACKAGED);
        home.assert_skipped();
        fs::remove_file(package).unwrap();

        let path = home.appimage("apps/My Hestia.AppImage");
        let other = home.write(
            ".local/share/applications/appimagekit_1-Hestia.desktop",
            &format!("[Desktop Entry]\nExec=\"{path}\" %U\n"),
        );
        assert!(!home.start());
        assert!(!home.entry().exists());
        fs::remove_file(other).unwrap();

        // The user's own directory among the system's is not a package.
        home.vars.insert("XDG_DATA_DIRS", home.dir.join(".local/share").into());
        assert!(home.start());
        home.appimage("new/Hestia.AppImage");
        assert!(home.start());
    }

    #[test]
    fn a_removed_entry_does_not_come_back() {
        let home = Home::new();
        assert!(home.start());
        fs::remove_file(home.entry()).unwrap();
        assert!(!home.start());
        assert!(!home.entry().exists());
    }

    #[test]
    fn someone_elses_home_is_left_alone() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return; // Only root can make such a directory.
        }
        let home = Home::new();
        std::os::unix::fs::chown(&home.dir, Some(1000), None).unwrap();
        home.assert_skipped();
    }

    #[test]
    fn special_characters_in_the_path_are_escaped() {
        assert_eq!(escape(&quote("/a b")), r#""/a b""#);
        assert_eq!(escape(&quote(r#"/"`$\%"#)), r#""/\\"\\`\\$\\\\%%""#);
        assert_eq!(escape("/a\\b\nc"), r"/a\\b\nc");

        let mut home = Home::new();
        let path = home.appimage("apps/It's \"my\" $HOME `x` 100% \\ a=b;/Hestia ü.AppImage");
        assert!(home.start());
        assert_eq!(exec_words(value(&home.text(), "Exec").unwrap()), [path]);
        assert!(!home.start());
    }
}
