//! Reconnecting after a pre-login Hermes hands over to a logged-in session.
//!
//! A Hermes that streams the login screen can be stopped the moment somebody
//! logs in, while the Hermes of their session starts. It says so on the
//! control stream before it ends the stream
//! ([`HostHandoff`](hestia_stream::control::HostHandoff)); the client then
//! waits for the host to answer again and starts the same app. This module
//! holds the parts of that which don't need a window: how long to wait,
//! how often to ask, and which failures mean "not up yet".

use std::time::Duration;

use crate::CoreError;
use hestia_nvhttp::NvHttpError;

/// How long to keep trying when the host gives no window of its own.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(45);
/// Bounds on a window the host suggests.
pub const MIN_WINDOW: Duration = Duration::from_secs(10);
pub const MAX_WINDOW: Duration = Duration::from_secs(120);

/// The first probe: the old host has to finish leaving first.
pub const FIRST_DELAY: Duration = Duration::from_millis(250);
/// Probes never wait longer than this apart.
pub const MAX_DELAY: Duration = Duration::from_secs(2);

/// How long to keep trying, from the host's suggestion if it made one.
pub fn reconnect_window(suggested: Option<Duration>) -> Duration {
    suggested.map_or(DEFAULT_WINDOW, |window| window.clamp(MIN_WINDOW, MAX_WINDOW))
}

/// The wait before probe `attempt` (0 for the first): 250 ms, doubling up to
/// 2 s. Each probe is cheap and the session's Hermes is usually up within a
/// few seconds, so the first ones come quickly.
pub fn retry_delay(attempt: u32) -> Duration {
    FIRST_DELAY
        .checked_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
        .map_or(MAX_DELAY, |delay| delay.min(MAX_DELAY))
}

/// When to probe the host while it hands over, within a fixed window that
/// starts when the stream ended.
#[derive(Debug, Clone)]
pub struct ReconnectSchedule {
    window: Duration,
    attempts: u32,
}

impl ReconnectSchedule {
    pub fn new(window: Duration) -> Self {
        Self { window, attempts: 0 }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Probes handed out so far.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// How long to wait before the next probe, `elapsed` after the stream
    /// ended; `None` once the window is over. The last wait is cut short so
    /// the final probe still falls inside the window.
    pub fn next(&mut self, elapsed: Duration) -> Option<Duration> {
        let left = self.window.checked_sub(elapsed).filter(|left| !left.is_zero())?;
        let delay = retry_delay(self.attempts).min(left);
        self.attempts += 1;
        Some(delay)
    }
}

/// Whether a failure while reaching the host just means the session's Hermes
/// is not listening yet (refused, reset, timed out, or the old one answering
/// on its way out), as opposed to an answer that waiting won't change, such
/// as a pairing or certificate problem.
pub fn is_transient(error: &CoreError) -> bool {
    match error {
        CoreError::Host(NvHttpError::Io(_)) => true,
        CoreError::Host(NvHttpError::HttpStatus(status)) => (500..600).contains(status),
        CoreError::Host(NvHttpError::Host { code, .. }) => (500..600).contains(code),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(non_snake_case)]
    fn MS(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn window_comes_from_the_host_within_bounds() {
        assert_eq!(reconnect_window(None), DEFAULT_WINDOW);
        assert_eq!(reconnect_window(Some(Duration::from_secs(45))), Duration::from_secs(45));
        assert_eq!(reconnect_window(Some(Duration::from_secs(1))), MIN_WINDOW);
        assert_eq!(reconnect_window(Some(Duration::from_secs(3600))), MAX_WINDOW);
    }

    #[test]
    fn delays_double_from_a_quarter_second_up_to_two() {
        let delays: Vec<_> = (0..7).map(retry_delay).collect();
        assert_eq!(
            delays,
            [MS(250), MS(500), MS(1000), MS(2000), MS(2000), MS(2000), MS(2000)]
        );
        assert_eq!(retry_delay(40), MAX_DELAY);
        assert_eq!(retry_delay(u32::MAX), MAX_DELAY);
    }

    #[test]
    fn schedule_stays_inside_the_window() {
        let mut schedule = ReconnectSchedule::new(Duration::from_secs(45));
        let mut elapsed = Duration::ZERO;
        let mut waits = Vec::new();
        while let Some(delay) = schedule.next(elapsed) {
            waits.push(delay);
            // Each refused probe costs a few milliseconds on top.
            elapsed += delay + MS(5);
        }
        assert_eq!(&waits[..4], &[MS(250), MS(500), MS(1000), MS(2000)]);
        assert!(waits[4..].iter().all(|&w| w <= MAX_DELAY));
        assert!(elapsed <= Duration::from_secs(45) + MS(5), "{elapsed:?}");
        assert!(elapsed >= Duration::from_secs(44), "{elapsed:?}");
        assert_eq!(schedule.attempts() as usize, waits.len());
        // About 25 probes over 45 s: a handful in the first seconds, when the
        // session's Hermes usually comes up, then one every two seconds.
        assert!((20..30).contains(&waits.len()), "{}", waits.len());
        // Over is over.
        assert_eq!(schedule.next(Duration::from_secs(46)), None);
    }

    #[test]
    fn last_wait_is_cut_to_the_end_of_the_window() {
        let mut schedule = ReconnectSchedule::new(Duration::from_secs(10));
        for _ in 0..5 {
            schedule.next(Duration::ZERO);
        }
        assert_eq!(schedule.next(MS(9_700)), Some(MS(300)));
        assert_eq!(schedule.next(Duration::from_secs(10)), None);
    }

    #[test]
    fn only_not_listening_yet_is_worth_waiting_for() {
        let refused = || CoreError::Host(NvHttpError::Io(std::io::ErrorKind::ConnectionRefused.into()));
        assert!(is_transient(&refused()));
        assert!(is_transient(&CoreError::Host(NvHttpError::Io(
            std::io::ErrorKind::TimedOut.into()
        ))));
        assert!(is_transient(&CoreError::Host(NvHttpError::HttpStatus(503))));
        assert!(is_transient(&CoreError::Host(NvHttpError::Host {
            code: 503,
            message: "busy".into()
        })));

        assert!(!is_transient(&CoreError::Host(NvHttpError::NotPaired)));
        assert!(!is_transient(&CoreError::Host(NvHttpError::CertificateMismatch)));
        assert!(!is_transient(&CoreError::Host(NvHttpError::HttpStatus(401))));
        assert!(!is_transient(&CoreError::Invalid(
            "another app is running on this host; quit it first".into()
        )));
        assert!(!is_transient(&CoreError::UnknownHost("x".into())));
    }
}
