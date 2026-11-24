//! Monotonic, burst-free scheduling for relative pointer pulses.

use crate::config::Config;
use std::time::{Duration, Instant};

/// One relative mouse movement produced by the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pulse {
    /// Signed horizontal delta in pixels.
    pub dx: i32,
    /// Signed vertical delta in pixels.
    pub dy: i32,
}

/// Stateful scheduler whose clock is supplied by the caller.
///
/// Supplying `Instant` values keeps timing deterministic in tests. Deadlines are
/// re-anchored to the current instant after each pulse, so waking from sleep can
/// never emit a burst of missed movements.
#[derive(Debug, Clone)]
pub struct JiggleScheduler {
    config: Config,
    next_deadline: Option<Instant>,
    positive: bool,
}

impl JiggleScheduler {
    /// Create a stopped scheduler with the supplied movement settings.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            next_deadline: None,
            positive: true,
        }
    }

    /// Start a run and return the required immediate positive pulse.
    pub fn start(&mut self, now: Instant) -> Option<Pulse> {
        self.positive = true;
        self.next_deadline = Some(now + Duration::from_millis(self.config.interval_ms));
        let pulse = self.current_pulse();
        // The immediate pulse is always positive; arm the inverse for the next tick.
        self.positive = false;
        Some(pulse)
    }

    /// Return the next pulse if its monotonic deadline has arrived.
    ///
    /// At most one pulse is emitted per call. The following deadline is based on
    /// `now`, not the expired deadline, which discards catch-up work after sleep.
    pub fn poll(&mut self, now: Instant) -> Option<Pulse> {
        let deadline = self.next_deadline?;
        if now < deadline {
            return None;
        }

        let pulse = self.current_pulse();
        self.positive = !self.positive;
        self.next_deadline = Some(now + Duration::from_millis(self.config.interval_ms));
        Some(pulse)
    }

    /// Stop scheduling while retaining settings for a later start.
    pub fn stop(&mut self) {
        self.next_deadline = None;
    }

    /// Report whether a run currently has a deadline.
    pub fn is_running(&self) -> bool {
        self.next_deadline.is_some()
    }

    /// Expose the deadline so the GUI event loop can sleep efficiently.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.next_deadline
    }

    /// Replace settings for the next run.
    ///
    /// The application restarts the scheduler after Save, so changing an active
    /// interval in place would only make pause/resume behavior less predictable.
    pub fn set_config(&mut self, config: Config) {
        self.config = config;
    }

    /// Build a pulse from the current direction without advancing state.
    fn current_pulse(&self) -> Pulse {
        let sign = if self.positive { 1 } else { -1 };
        Pulse {
            dx: self.config.move_x * sign,
            dy: self.config.move_y * sign,
        }
    }
}
