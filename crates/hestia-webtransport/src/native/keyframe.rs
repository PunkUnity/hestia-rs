//! Bounded keyframe feedback for native WebTransport media receivers.

use std::future::pending;
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use web_transport::Session;

use super::KEYFRAME_REQUEST_INTERVAL;
use crate::request_keyframe;

const RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Schedule a request as soon as a receiver detects a recovery window, and
/// keep a single request in flight until a keyframe arrives or the route ends.
pub struct KeyframeRequests {
    earliest: Instant,
    due: Option<Instant>,
    in_flight: JoinSet<()>,
}

impl KeyframeRequests {
    /// Claiming media has already asked the host for the first keyframe.
    pub fn after_attach() -> Self {
        Self::at_attach(Instant::now())
    }

    fn at_attach(now: Instant) -> Self {
        Self {
            earliest: now + KEYFRAME_REQUEST_INTERVAL,
            due: Some(now + RETRY_INTERVAL),
            in_flight: JoinSet::new(),
        }
    }

    pub fn set_needed(&mut self, needed: bool) {
        self.set_needed_at(needed, Instant::now());
    }

    fn set_needed_at(&mut self, needed: bool, now: Instant) {
        if needed {
            self.due.get_or_insert(now.max(self.earliest));
        } else {
            self.due = None;
        }
    }

    fn requested_at(&mut self, now: Instant) {
        self.earliest = now + KEYFRAME_REQUEST_INTERVAL;
        self.due = Some(now + RETRY_INTERVAL);
    }

    /// Reap the in-flight request or wait for and dispatch the next one.
    /// Returns true when a request starts. Media reception can keep running.
    pub async fn advance(&mut self, session: &Session) -> bool {
        if !self.in_flight.is_empty() {
            let _ = self.in_flight.join_next().await;
            return false;
        }
        let Some(due) = self.due else {
            return pending().await;
        };
        sleep_until(due).await;
        self.requested_at(Instant::now());
        let session = session.clone();
        self.in_flight.spawn(async move {
            let _ = timeout(RETRY_INTERVAL, request_keyframe(&session)).await;
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_keyframe_cancels_the_attach_retry() {
        let attach = Instant::now();
        let mut requests = KeyframeRequests::at_attach(attach);
        requests.set_needed_at(true, attach + Duration::from_millis(5));
        assert_eq!(requests.due, Some(attach + RETRY_INTERVAL));
        requests.set_needed_at(false, attach + Duration::from_millis(20));
        assert_eq!(requests.due, None);

        let gap = attach + Duration::from_millis(550);
        requests.set_needed_at(true, gap);
        assert_eq!(requests.due, Some(gap));
    }

    #[test]
    fn a_new_gap_obeys_the_host_interval_and_does_not_delay_a_pending_retry() {
        let attach = Instant::now();
        let mut requests = KeyframeRequests::at_attach(attach);
        requests.set_needed_at(false, attach);
        requests.set_needed_at(true, attach + Duration::from_millis(100));
        let first = attach + KEYFRAME_REQUEST_INTERVAL;
        assert_eq!(requests.due, Some(first));

        requests.requested_at(first);
        requests.set_needed_at(true, first + Duration::from_millis(140));
        assert_eq!(requests.due, Some(first + RETRY_INTERVAL));

        requests.set_needed_at(false, first + Duration::from_millis(150));
        requests.set_needed_at(true, first + Duration::from_millis(160));
        assert_eq!(requests.due, Some(first + KEYFRAME_REQUEST_INTERVAL));
    }
}
