//! Session reports: started when an app is launched, filled while streaming
//! (negotiation, events, per-second stats), saved with every captured log
//! line when the session ends or fails, then shown on the report screen.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use hestia_core::api::MAX_CLIPBOARD_BYTES;
use hestia_core::redact::redact;
use hestia_core::report::{self, StreamReport};
use hestia_core::{DeviceInfo, LaunchedSession, StreamSettings, logcapture};
use log::warn;

use super::{Controller, Shared, spawn};
use crate::ui::Screen;
use crate::{platform, view};

pub(super) type SharedReport = Arc<Mutex<StreamReport>>;

/// The stream report of this run, or the one read from disk, and any other
/// text that covers it on the report screen: the app log, a check's result.
#[derive(Default)]
pub(super) struct Reports {
    stream: Option<LastReport>,
    other: Option<LastReport>,
}

impl Reports {
    /// What the report screen shows and exports.
    pub(super) fn shown(&self) -> Option<&LastReport> {
        self.other.as_ref().or(self.stream.as_ref())
    }
}

pub(super) struct LastReport {
    title: String,
    text: String,
    path: Option<PathBuf>,
    /// Host to send the report to (Hermes clipboard), if any.
    host_id: Option<String>,
}

#[cfg(test)]
impl LastReport {
    pub(super) fn title(&self) -> &str {
        &self.title
    }
}

/// Android share sheets carry the text through Binder; stay well under its
/// ~1 MB transaction limit.
const SHARE_MAX_BYTES: usize = 400 * 1024;
const LOG_TAIL_LINES: usize = 40;

pub(super) fn lock(report: &SharedReport) -> MutexGuard<'_, StreamReport> {
    report.lock().unwrap_or_else(|p| p.into_inner())
}

/// Starts a report for launching `title` on a host (settings and host
/// details are added once `/launch` answers, see [`launched`]).
pub(super) fn begin(title: &str, host_name: &str, device: &DeviceInfo) -> SharedReport {
    let mut r = StreamReport::new(format!("{title} on {host_name}"), logcapture::mark());
    r.field("Client", "version", view::version_text());
    if let Some(device) = platform::device_summary() {
        r.field("Client", "device", device);
    }
    r.field(
        "Client",
        "platform",
        format!(
            "{} {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH,
            device.platform
        ),
    );
    // Presets use the detected or default mode. Presentation feedback
    // describes the output actually showing the stream.
    r.field(
        "Client",
        "display mode hint (for presets)",
        format!(
            "{}x{} @ {} Hz",
            device.display_width, device.display_height, device.refresh_rate
        ),
    );
    r.field("Client", "display mode hint source", platform::display_hint_source());
    if let Some(support) = platform::minimal_processing_support() {
        r.field("Client", "minimal picture processing (asked for)", support);
    }
    let decoders: Vec<&str> = hestia_media::video_backends()
        .into_iter()
        .filter(|b| b.available)
        .map(|b| b.name)
        .collect();
    r.field("Client", "video decoders", decoders.join(", "));
    r.field(
        "Client",
        "audio output",
        if cfg!(target_os = "android") {
            "AAudio, Opus via MediaCodec"
        } else if cfg!(target_os = "linux") {
            "Opus via libopus, ALSA surround or cpal"
        } else {
            "Opus via libopus, cpal"
        },
    );
    r.event(format!("launching {title}"));
    Arc::new(Mutex::new(r))
}

/// Adds settings, host details and what `/launch` returned.
pub(super) fn launched(report: &SharedReport, l: &LaunchedSession) {
    l.add_to_report(&mut lock(report));
}

/// For failed launches: the settings that were used.
pub(super) fn settings(report: &SharedReport, settings: &StreamSettings) {
    settings.add_to_report(&mut lock(report));
}

/// The "Summary" section of a saved report, for reports read back from disk.
fn summary_from_text(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.starts_with("== Summary"))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_owned())
        .collect()
}

impl Controller {
    fn reports(&self) -> MutexGuard<'_, Reports> {
        self.reports.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Ends the report, saves it and remembers it for the report screen.
    /// Returns whether the report screen should be shown (the setting).
    /// Runs on a worker thread.
    pub(super) fn finish_report(self: &Shared, report: SharedReport, outcome: &str, host_id: Option<String>) -> bool {
        let core = self.core();
        let (title, text, path) = {
            let mut r = lock(&report);
            r.finish(outcome);
            let text = r.render();
            let path = core.as_ref().and_then(|core| {
                let dir = platform::reports_dir(core.data_dir());
                match r.save_text(&dir, &text) {
                    Ok(path) => {
                        log::info!("stream report saved to {}", path.display());
                        Some(path)
                    }
                    Err(e) => {
                        warn!("could not save the stream report: {e}");
                        None
                    }
                }
            });
            (redact(r.title()), text, path)
        };
        let hermes = host_id
            .as_ref()
            .is_some_and(|id| self.state().snapshots.get(id).is_some_and(|s| s.capabilities.is_some()));
        let last = LastReport {
            title,
            text,
            path,
            host_id: host_id.filter(|_| hermes),
        };
        self.push_report(&last, None);
        *self.reports() = Reports {
            stream: Some(last),
            other: None,
        };
        core.is_some_and(|core| core.settings().show_stream_report)
    }

    /// Where the last stream report was saved.
    pub(super) fn last_report_path(&self) -> Option<PathBuf> {
        self.reports().stream.as_ref().and_then(|last| last.path.clone())
    }

    fn push_report(self: &Shared, last: &LastReport, summary: Option<Vec<String>>) {
        let summary = summary.unwrap_or_else(|| summary_from_text(&last.text));
        let tail: Vec<String> = {
            let lines: Vec<&str> = last.text.lines().collect();
            let start = lines.len().saturating_sub(LOG_TAIL_LINES);
            lines[start..].iter().map(|l| (*l).to_owned()).collect()
        };
        let title = last.title.clone();
        let path = last.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let can_send = last.host_id.is_some();
        self.ui(move |ui| {
            ui.set_report_title(title.into());
            ui.set_report_path(path.into());
            ui.set_report_can_send(can_send);
            ui.set_report_export_label(platform::export_label().into());
            ui.set_report_summary(summary);
            ui.set_report_log_tail(tail);
        });
    }

    /// Shows any text report (e.g. Hermes' own) on the report screen, where
    /// it can be shared or opened like a stream report.
    pub(super) fn show_text_report(
        self: &Shared,
        title: String,
        text: String,
        path: Option<PathBuf>,
        summary: Vec<String>,
    ) {
        let last = LastReport {
            title: redact(&title),
            text: redact(&text),
            path,
            host_id: None,
        };
        let summary = summary.iter().map(|line| redact(line)).collect();
        self.push_report(&last, Some(summary));
        self.reports().other = Some(last);
        self.ui(|ui| ui.set_screen(Screen::Report));
    }

    /// Settings → "App log": everything logged since the app started, with
    /// the hosts' last known state, on the report screen (share / save).
    /// Both logs can be long, so it is put together on a worker thread.
    pub fn open_app_log(self: &Shared) {
        let c = self.clone();
        spawn("hestia-app-log", move || c.collect_app_log());
    }

    fn collect_app_log(self: &Shared) {
        let Some(core) = self.core() else { return };
        let now = std::time::SystemTime::now();
        let lines = logcapture::lines_since(0);
        let mut text = format!(
            "Hestia app log — {}\n{}\nThis device: {}\nThis display: {:?}\n",
            report::utc(now),
            view::version_text(),
            platform::device_summary().unwrap_or_else(|| std::env::consts::OS.to_owned()),
            platform::native_display(),
        );
        #[cfg(target_os = "android")]
        {
            text += "\nAndroid direct audio (48 kHz):\n";
            match platform::compressed_audio_summary() {
                Ok(summary) => text += &summary,
                Err(err) => text += &format!("Unavailable ({err})"),
            }
            text += "\n";
        }
        text += "\nHosts:\n";
        let snapshots = self.state().snapshots.clone();
        for host in core.hosts() {
            let state = match snapshots.get(&host.id) {
                None => "not checked yet".to_owned(),
                Some(s) if s.online => format!("online, {}", if s.paired { "paired" } else { "not paired" }),
                Some(s) => format!("offline: {}", s.error.as_deref().unwrap_or("no answer")),
            };
            text += &format!("  {} ({}) — {state}\n", host.name, host.active_address());
        }
        let (kept, left_out) = report::compact_log(&lines);
        text += &format!("\nLog ({} lines):\n", lines.len());
        text += &kept.join("\n");
        if !left_out.is_empty() {
            text += "\n\nRepeats left out of the log:\n";
            for (shape, n) in left_out.iter().take(12) {
                text += &format!("  {n:>6} × {shape}\n");
            }
        }
        // The run before this one (e.g. the app was closed while stuck).
        let dir = platform::reports_dir(core.data_dir());
        if let Some(previous) = logcapture::previous_run(&dir) {
            const KEEP: usize = 3000;
            let all: Vec<&str> = previous.lines().collect();
            let tail = &all[all.len().saturating_sub(KEEP)..];
            text += &format!(
                "\n\nPrevious run ({} of {} lines, from {}):\n",
                tail.len(),
                all.len(),
                logcapture::PREVIOUS_LOG
            );
            // Masked when it was written, with the numbers of that run.
            text += &tail.join("\n").replace("[host name ", "[earlier host name ");
        }
        let path = match report::save_named(&platform::reports_dir(core.data_dir()), "app", now, &text) {
            Ok(path) => Some(path),
            Err(e) => {
                warn!("could not save the app log: {e}");
                None
            }
        };
        let summary = vec![
            format!("App log, {}", report::utc(now)),
            format!("{} log lines since the app started", lines.len()),
        ];
        let c = self.clone();
        self.ui(move |ui| {
            if ui.screen() == Screen::Settings {
                c.show_text_report("App log".to_owned(), text, path, summary);
            }
        });
    }

    /// Settings → "Open last stream report": the one from this run, or the
    /// newest file on disk.
    pub fn open_last_report(self: &Shared) {
        self.reports().other = None;
        let has_current = self.reports().stream.is_some();
        if !has_current {
            let Some(core) = self.core() else { return };
            let dir = platform::reports_dir(core.data_dir());
            let Some(path) = report::latest(&dir) else {
                self.toast("No stream report yet. One is made each time a stream ends.");
                return;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    // Saved by a version that kept addresses, perhaps. The
                    // file too, as desktops share that one.
                    let masked = redact(&text);
                    if masked != text
                        && let Err(e) = std::fs::write(&path, &masked)
                    {
                        warn!("Could not mask addresses in {}: {e}", path.display());
                    }
                    let text = masked;
                    let title = text
                        .lines()
                        .next()
                        .and_then(|l| l.split_once(" — "))
                        .map_or_else(|| "Last stream".to_owned(), |(_, t)| t.to_owned());
                    self.reports().stream = Some(LastReport {
                        title,
                        text,
                        path: Some(path),
                        host_id: None,
                    });
                }
                Err(e) => {
                    self.toast(format!("Could not read {}: {e}", path.display()));
                    return;
                }
            }
        }
        if let Some(last) = self.reports().shown() {
            self.push_report(last, None);
        }
        self.ui(|ui| ui.set_screen(Screen::Report));
    }

    /// The offline tester exports its own snapshot without replacing the
    /// most recent stream report.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn export_controller_report(&self, text: &str) -> String {
        let subject = "Hestia controller tester";
        #[cfg(target_os = "android")]
        {
            log::info!("Controller tester report:\n{text}");
            match platform::export_report(subject, text, None) {
                Ok(()) => "Controller report sent to Android share sheet".into(),
                Err(e) => format!("Could not share: {e}"),
            }
        }
        #[cfg(target_os = "linux")]
        {
            let Some(core) = self.core() else {
                return "App data directory unavailable".into();
            };
            let dir = platform::reports_dir(core.data_dir());
            let path = match report::save_named(&dir, "controller", std::time::SystemTime::now(), text) {
                Ok(path) => path,
                Err(e) => return format!("Could not save controller report: {e}"),
            };
            match platform::export_report(subject, text, Some(&path)) {
                Ok(()) => format!("Saved {}", path.display()),
                Err(e) => format!("Saved {}. Could not open folder: {e}", path.display()),
            }
        }
    }

    /// Shares or saves the report shown (share sheet, file manager).
    pub fn report_export(self: &Shared) {
        let (subject, text, path) = {
            let guard = self.reports();
            let Some(last) = guard.shown() else { return };
            let kind = if guard.other.is_some() {
                "Hestia"
            } else {
                "Hestia stream report"
            };
            (
                format!("{kind} — {}", last.title),
                report::clip_middle(&last.text, SHARE_MAX_BYTES),
                last.path.clone(),
            )
        };
        if let Err(e) = platform::export_report(&subject, &text, path.as_deref()) {
            self.toast(e);
        }
    }

    /// Copies the report shown to its host's clipboard (Hermes).
    pub fn report_send_to_host(self: &Shared) {
        let (host_id, text) = {
            let guard = self.reports();
            let Some(last) = guard.shown() else { return };
            let Some(host_id) = last.host_id.clone() else { return };
            (host_id, report::clip_middle(&last.text, MAX_CLIPBOARD_BYTES - 1024))
        };
        self.ui(|ui| ui.set_report_busy(true));
        let c = self.clone();
        spawn("hestia-report-send", move || {
            let Some(core) = c.core() else { return };
            let message = match core.with_api(&host_id, |api| api.set_clipboard(&text)) {
                Ok(Ok(())) => "Report copied to the host's clipboard: paste it on the PC".to_owned(),
                Ok(Err(e)) => format!("Could not send the report: {e}"),
                Err(e) => format!("Could not send the report: {e}"),
            };
            c.ui(|ui| ui.set_report_busy(false));
            c.toast(message);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_summary_back() {
        let mut r = StreamReport::new("Desktop on cachy", 0);
        r.finish("disconnected");
        let text = r.render_with_logs(&[]);
        let summary = summary_from_text(&text);
        assert_eq!(summary[0], "Result: disconnected");
        assert!(summary.iter().any(|l| l.starts_with("Duration:")));
    }
}
