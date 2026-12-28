//! Messages at the bottom of the screen, one at a time: a toast or the
//! stream's banner waits for the one showing instead of covering it.
//!
//! Messages that must be read in full (the host's notices at stream start,
//! the stream banner) keep their whole time. An ordinary toast, quick
//! feedback for a tap, gives way to the next message after a second, and a
//! newer ordinary toast replaces an older one still waiting.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{Controller, Shared};

/// Messages kept waiting at most; the oldest waiting one goes first.
const MAX_WAITING: usize = 4;
/// How long an ordinary toast stays at least before the next message.
const MIN_SHOWN: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Kind {
    Toast,
    /// The stream's banner, for stream `generation` only.
    Banner {
        generation: u64,
    },
    /// The host hears the microphone, while it does so in stream `generation`.
    Microphone {
        generation: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Note {
    pub(super) id: u64,
    pub(super) kind: Kind,
    pub(super) text: String,
    pub(super) shown_for: Duration,
    /// Shown for all of `shown_for`, even when another message waits.
    pub(super) keep: bool,
}

/// What [`NoteQueue::push`] asks for.
#[derive(Debug, PartialEq)]
pub(super) enum Push {
    /// Nothing is showing: show this now.
    Show(Note),
    /// End the message showing (`id`) after `after`; the new one is next.
    CutShort { id: u64, after: Duration },
    /// It waits its turn, or it was already there.
    Wait,
}

#[derive(Default)]
pub(super) struct NoteQueue {
    next_id: u64,
    showing: Option<(Note, Instant)>,
    waiting: VecDeque<Note>,
}

impl NoteQueue {
    pub(super) fn push(&mut self, kind: Kind, text: String, shown_for: Duration, keep: bool) -> Push {
        self.push_at(kind, text, shown_for, keep, Instant::now())
    }

    fn push_at(&mut self, kind: Kind, text: String, shown_for: Duration, keep: bool, now: Instant) -> Push {
        // The same message again (a repeated error, say) isn't queued twice,
        // nor one that is already a line of a toast showing or waiting.
        let same = |n: &Note| n.kind == kind && (n.text == text || n.text.lines().any(|l| l == text));
        if self.showing.as_ref().is_some_and(|(n, _)| same(n)) || self.waiting.iter().any(same) {
            return Push::Wait;
        }
        self.next_id += 1;
        let note = Note {
            id: self.next_id,
            kind,
            text,
            shown_for,
            keep,
        };
        let Some((showing, since)) = &self.showing else {
            self.showing = Some((note.clone(), now));
            return Push::Show(note);
        };
        let cut = (!showing.keep).then(|| Push::CutShort {
            id: showing.id,
            after: MIN_SHOWN.saturating_sub(now.saturating_duration_since(*since)),
        });
        if !note.keep {
            // Only the newest quick feedback still matters.
            self.waiting.retain(|n| n.keep);
        }
        if self.waiting.len() == MAX_WAITING {
            self.waiting.pop_front();
        }
        self.waiting.push_back(note);
        cut.unwrap_or(Push::Wait)
    }

    /// Message `id` has had its time; returns what to clear and what shows next.
    pub(super) fn done(&mut self, id: u64) -> Option<(Note, Option<Note>)> {
        self.done_at(id, Instant::now())
    }

    fn done_at(&mut self, id: u64, now: Instant) -> Option<(Note, Option<Note>)> {
        if self.showing.as_ref().is_none_or(|(n, _)| n.id != id) {
            return None;
        }
        let (finished, _) = self.showing.take()?;
        self.showing = self.waiting.pop_front().map(|n| (n, now));
        Some((finished, self.showing.as_ref().map(|(n, _)| n.clone())))
    }

    /// Drops the banners of streams other than `live` (the running stream, if
    /// any), and microphone notices unless its microphone is on. Returns the
    /// id of such a message still showing, for the caller to end now, so
    /// toasts after a stream don't wait behind it.
    pub(super) fn drop_untrue(&mut self, live: Option<u64>, microphone_on: bool) -> Option<u64> {
        let stale = |n: &Note| match n.kind {
            Kind::Toast => false,
            Kind::Banner { generation } => Some(generation) != live,
            Kind::Microphone { generation } => Some(generation) != live || !microphone_on,
        };
        self.waiting.retain(|n| !stale(n));
        self.showing.as_ref().filter(|(n, _)| stale(n)).map(|(n, _)| n.id)
    }
}

impl Controller {
    /// Queues a message; it shows once the one before it is gone. `keep`
    /// gives it all of `shown_for` even when another message waits.
    pub(super) fn note(self: &Shared, kind: Kind, text: String, shown_for: Duration, keep: bool) {
        let push = self.notes().push(kind.clone(), text.clone(), shown_for, keep);
        match &push {
            Push::Show(_) => {}
            Push::CutShort { id, after } => log::info!("message {id} gives way in {after:?} to {kind:?} {text:?}"),
            Push::Wait => log::info!("message waits or is already there: {kind:?} {text:?}"),
        }
        match push {
            Push::Show(note) => self.show_note(note),
            Push::CutShort { id, after } => {
                let c = self.clone();
                self.ui_after(after, move |_| c.note_done(id));
            }
            Push::Wait => {}
        }
    }

    /// Clears what is no longer true once a stream has ended or its
    /// microphone is off.
    pub(super) fn drop_untrue_notes(self: &Shared) {
        let live = self.live_stream_generation();
        let microphone_on = live.is_some_and(|generation| self.microphone_is_on(generation));
        let showing = self.notes().drop_untrue(live, microphone_on);
        if let Some(id) = showing {
            log::info!("message {id} is no longer true");
            self.note_done(id);
        }
    }

    fn show_note(self: &Shared, note: Note) {
        // Dropped if it stopped being true while it waited.
        let holds = match note.kind {
            Kind::Toast => true,
            Kind::Banner { generation } => self.stream_is(generation),
            Kind::Microphone { generation } => self.microphone_notice_holds(generation),
        };
        if !holds {
            return self.note_done(note.id);
        }
        log::info!(
            "message {} shown for {:?}: {:?} {:?}",
            note.id,
            note.shown_for,
            note.kind,
            note.text
        );
        let text = note.text.clone();
        match note.kind {
            Kind::Toast | Kind::Microphone { .. } => self.ui(move |ui| ui.set_toast(text)),
            Kind::Banner { .. } => self.ui(move |ui| ui.set_stream_banner(text)),
        }
        let c = self.clone();
        let id = note.id;
        self.ui_after(note.shown_for, move |_| c.note_done(id));
    }

    fn note_done(self: &Shared, id: u64) {
        let Some((finished, next)) = self.notes().done(id) else {
            return;
        };
        log::info!("message {id} ended; next: {:?}", next.as_ref().map(|n| n.id));
        match finished.kind {
            Kind::Toast | Kind::Microphone { .. } => self.ui(|ui| ui.set_toast(String::new())),
            Kind::Banner { .. } => self.ui(|ui| ui.set_stream_banner(String::new())),
        }
        if let Some(next) = next {
            // A short gap, so the next one reads as a new message.
            let c = self.clone();
            self.ui_after(Duration::from_millis(250), move |_| c.show_note(next));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(4);

    fn shown(push: Push) -> Note {
        match push {
            Push::Show(note) => note,
            other => panic!("expected Show, got {other:?}"),
        }
    }

    #[test]
    fn kept_messages_show_one_after_the_other_in_full() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let first = shown(q.push_at(Kind::Toast, "one".into(), S, true, t));
        assert_eq!(
            q.push_at(Kind::Banner { generation: 1 }, "two".into(), S, true, t),
            Push::Wait
        );
        let (done, next) = q.done_at(first.id, t + S).unwrap();
        assert_eq!(done.text, "one");
        let next = next.unwrap();
        assert_eq!(next.text, "two");
        assert_eq!(q.done_at(next.id, t + S + S).unwrap().1, None);
    }

    #[test]
    fn a_microphone_notice_goes_when_the_microphone_is_off() {
        let kind = Kind::Microphone { generation: 1 };
        // Waiting behind another message.
        let mut q = NoteQueue::default();
        let first = shown(q.push(Kind::Toast, "one".into(), S, true));
        q.push(kind.clone(), "on".into(), S, true);
        assert_eq!(q.drop_untrue(Some(1), true), None);
        assert_eq!(q.waiting.len(), 1);
        assert_eq!(q.drop_untrue(Some(1), false), None);
        assert_eq!(q.done(first.id).unwrap().1, None);
        // Showing: the caller ends it.
        let notice = shown(q.push(kind, "on".into(), S, true));
        assert_eq!(q.drop_untrue(Some(1), true), None);
        assert_eq!(q.drop_untrue(Some(1), false), Some(notice.id));
        assert_eq!(q.drop_untrue(Some(2), true), Some(notice.id));
    }

    #[test]
    fn a_quick_toast_gives_way_after_a_second() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let first = shown(q.push_at(Kind::Toast, "Mouse capture on".into(), S, false, t));
        let cut = q.push_at(
            Kind::Toast,
            "Mouse capture off".into(),
            S,
            false,
            t + Duration::from_millis(300),
        );
        assert_eq!(
            cut,
            Push::CutShort {
                id: first.id,
                after: Duration::from_millis(700)
            }
        );
        // A third tap replaces the second while it waits.
        q.push_at(
            Kind::Toast,
            "Mouse capture on again".into(),
            S,
            false,
            t + Duration::from_millis(500),
        );
        let (_, next) = q.done_at(first.id, t + Duration::from_secs(1)).unwrap();
        assert_eq!(next.unwrap().text, "Mouse capture on again");
        assert!(q.waiting.is_empty());
    }

    #[test]
    fn a_kept_message_is_not_cut_or_replaced() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let first = shown(q.push_at(Kind::Toast, "host notice".into(), S, true, t));
        q.push_at(Kind::Banner { generation: 1 }, "banner".into(), S, true, t);
        assert_eq!(q.push_at(Kind::Toast, "tap".into(), S, false, t), Push::Wait);
        let (_, next) = q.done_at(first.id, t + S).unwrap();
        assert_eq!(next.unwrap().text, "banner");
        assert_eq!(q.waiting.len(), 1);
    }

    #[test]
    fn a_stale_timer_changes_nothing() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let first = shown(q.push_at(Kind::Toast, "one".into(), S, true, t));
        q.push_at(Kind::Toast, "two".into(), S, true, t);
        let (_, second) = q.done_at(first.id, t + S).unwrap();
        assert!(q.done_at(first.id, t + S).is_none());
        assert_eq!(second.unwrap().text, "two");
    }

    #[test]
    fn repeats_are_dropped_and_the_wait_is_bounded() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let first = shown(q.push_at(Kind::Toast, "busy".into(), S, true, t));
        assert_eq!(q.push_at(Kind::Toast, "busy".into(), S, true, t), Push::Wait);
        for i in 0..10 {
            q.push_at(Kind::Toast, format!("m{i}"), S, true, t);
        }
        assert_eq!(q.waiting.len(), MAX_WAITING);
        let (_, next) = q.done_at(first.id, t + S).unwrap();
        assert_eq!(next.unwrap().text, "m6");
    }

    #[test]
    fn a_line_already_in_the_toast_is_not_shown_again() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        shown(q.push_at(Kind::Toast, "HDR is 8-bit.\nReceiving HDR10.".into(), S, true, t));
        assert_eq!(
            q.push_at(Kind::Toast, "Receiving HDR10.".into(), S, false, t),
            Push::Wait
        );
        assert!(q.waiting.is_empty());
    }

    #[test]
    fn a_hidden_banner_does_not_hold_back_toasts_after_its_stream() {
        let t = Instant::now();
        let mut q = NoteQueue::default();
        let banner = shown(q.push_at(
            Kind::Banner { generation: 1 },
            "banner".into(),
            Duration::from_secs(8),
            true,
            t,
        ));
        assert_eq!(
            q.push_at(Kind::Banner { generation: 1 }, "later".into(), S, true, t),
            Push::Wait
        );
        assert_eq!(q.push_at(Kind::Toast, "closed".into(), S, false, t), Push::Wait);
        // While the stream runs, its banner stays.
        assert_eq!(q.drop_untrue(Some(1), false), None);
        // Once it ended, the showing banner ends now and the waiting one goes.
        assert_eq!(q.drop_untrue(None, false), Some(banner.id));
        let (finished, next) = q.done_at(banner.id, t).expect("banner was showing");
        assert_eq!(finished.id, banner.id);
        assert_eq!(next.map(|n| n.text), Some("closed".to_string()));
    }
}
