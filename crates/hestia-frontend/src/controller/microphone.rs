//! This device's microphone during a stream: open while the stream is shown,
//! unless the stream's menu mutes it or the app is off the screen. Then the
//! device itself is closed.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hestia_core::stream::MicrophoneSender;
#[cfg(not(test))]
use hestia_media::microphone::Microphone;

use super::notes::Kind;
#[cfg(test)]
use super::resume_tests::Microphone;
use super::{Controller, Shared, spawn};
use crate::platform;

/// The notice for a microphone the settings ask for and the stream lacks.
pub(super) const NOT_ALLOWED: &str =
    "Android does not let Hestia use the microphone. Allow it in the app's permissions.";
pub(super) const NOT_TAKEN: &str =
    "This host does not take the microphone. In Hermes, turn on \"Stream the client's microphone\".";
pub(super) const IS_ON: &str = "The host can hear your microphone. The stream's menu mutes it.";

#[derive(Default)]
pub(super) struct StreamMicrophone {
    /// None where the host does not take it.
    sender: Option<Arc<MicrophoneSender>>,
    open: Option<Microphone>,
    /// Closed while the app is off the screen; it opens again with the app.
    waiting: bool,
    /// The user knows that it is on in this stream.
    told: bool,
}

impl StreamMicrophone {
    pub(super) fn new(sender: Option<Arc<MicrophoneSender>>) -> Self {
        Self {
            sender,
            ..Self::default()
        }
    }

    /// For the stream's menu: None hides the entry.
    pub(super) fn state(&self) -> Option<bool> {
        self.sender.as_ref().map(|_| self.open.is_some() || self.waiting)
    }
}

/// Whether to ask the host to take the microphone, and what to tell the
/// user if that is not possible.
pub(super) fn wanted(setting: bool) -> (bool, Option<&'static str>) {
    match (setting, setting && platform::microphone_allowed()) {
        (true, false) => (false, Some(NOT_ALLOWED)),
        (_, ask) => (ask, None),
    }
}

impl Controller {
    /// The stream menu's Microphone entry.
    pub fn toggle_microphone(self: &Shared) {
        let (generation, open) = {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut() else { return };
            active.microphone.told = true;
            (active.generation, active.microphone.open.take())
        };
        if let Some(open) = open {
            // Closing waits for the device.
            spawn("hestia-microphone-stop", move || drop(open));
            self.show_microphone(generation);
            self.drop_untrue_notes();
        } else {
            self.open_microphone(generation);
        }
    }

    /// The app left the screen, or is back on it. Nobody can see or mute the
    /// microphone meanwhile, so it is closed. A picture-in-picture window is
    /// on the screen.
    pub fn app_visible(self: &Shared, visible: bool) {
        let (generation, open) = {
            let mut guard = self.active_stream();
            self.hidden.store(!visible, Ordering::Relaxed);
            let Some(active) = guard.as_mut() else { return };
            let microphone = &mut active.microphone;
            if visible {
                // Cleared as it opens: until then the stream has it on.
                if !microphone.waiting {
                    return;
                }
                (active.generation, None)
            } else {
                let Some(open) = microphone.open.take() else { return };
                microphone.waiting = true;
                (active.generation, Some(open))
            }
        };
        if let Some(open) = open {
            log::info!("microphone: closed while the app is off the screen");
            spawn("hestia-microphone-stop", move || drop(open));
        } else {
            self.open_microphone(generation);
        }
    }

    /// Opens the microphone for the stream if its host takes it.
    pub(super) fn open_microphone(self: &Shared, generation: u64) {
        {
            // Held until the microphone is stored: a failure waits for it.
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                return;
            };
            if let Some(sender) = active.microphone.sender.clone() {
                let c = self.clone();
                if self.hidden.load(Ordering::Relaxed) {
                    active.microphone.waiting = true;
                } else {
                    active.microphone.waiting = false;
                    let heard = move || c.microphone_heard(generation);
                    let c = self.clone();
                    match Microphone::start(sender, heard, move |e| c.microphone_failed(generation, &e)) {
                        Ok(microphone) => active.microphone.open = Some(microphone),
                        Err(e) => log::warn!("microphone: {e}"),
                    }
                }
            }
        }
        self.show_microphone(generation);
    }

    /// The first sound is on its way to the host: says so once in a stream.
    fn microphone_heard(self: &Shared, generation: u64) {
        {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                return;
            };
            if active.microphone.open.is_none() || std::mem::replace(&mut active.microphone.told, true) {
                return;
            }
        }
        // It may wait for another message, and be off by then.
        let kind = Kind::Microphone { generation };
        self.note(kind, IS_ON.into(), Duration::from_secs(4), true);
    }

    /// On, as the stream's menu says: also while the app is off the screen.
    pub(super) fn microphone_is_on(&self, generation: u64) -> bool {
        let guard = self.active_stream();
        guard
            .as_ref()
            .is_some_and(|a| a.generation == generation && a.microphone.state() == Some(true))
    }

    /// Whether the notice is still true now that its turn has come. With the
    /// app off the screen, it is for when the microphone opens again.
    pub(super) fn microphone_notice_holds(&self, generation: u64) -> bool {
        let mut guard = self.active_stream();
        let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
            return false;
        };
        let microphone = &mut active.microphone;
        if microphone.waiting {
            microphone.told = false;
        }
        microphone.open.is_some()
    }

    fn microphone_failed(self: &Shared, generation: u64, error: &str) {
        {
            let mut guard = self.active_stream();
            let Some(active) = guard.as_mut().filter(|a| a.generation == generation) else {
                return;
            };
            active.microphone.open = None;
            active.microphone.waiting = false;
        }
        self.drop_untrue_notes();
        self.toast(format!("The microphone is off: {error}"));
        self.show_microphone(generation);
    }

    /// Tells the stream's menu whether the microphone is on.
    pub(super) fn show_microphone(self: &Shared, generation: u64) {
        let c = self.clone();
        self.ui(move |ui| {
            // Read here, so that the last update to run shows the last state.
            let state = {
                let guard = c.active_stream();
                let Some(active) = guard.as_ref().filter(|a| a.generation == generation) else {
                    return;
                };
                active.microphone.state()
            };
            ui.set_stream_microphone(state);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_is_asked_only_when_the_setting_is_on() {
        assert_eq!(wanted(false), (false, None));
        // Only Android has a permission to withhold.
        #[cfg(not(target_os = "android"))]
        assert_eq!(wanted(true), (true, None));
    }

    #[test]
    fn a_host_that_takes_no_microphone_shows_no_menu_entry() {
        assert_eq!(StreamMicrophone::default().state(), None);
    }
}
