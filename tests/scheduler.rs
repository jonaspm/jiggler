use jiggler::config::Config;
use jiggler::hotkey::Hotkey;
use jiggler::scheduler::{JiggleScheduler, Pulse};
use std::time::{Duration, Instant};

/// Build a deterministic scheduler at a fixed instant.
fn scheduler() -> (JiggleScheduler, Instant) {
    let now = Instant::now();
    (
        JiggleScheduler::new(Config {
            interval_ms: 1_000,
            move_x: 2,
            move_y: 3,
            hotkey: Hotkey::default(),
            ..Config::default()
        }),
        now,
    )
}

/// Turning on produces the required positive pulse immediately.
#[test]
fn start_injects_positive_pulse_immediately() {
    let (mut scheduler, now) = scheduler();
    assert_eq!(scheduler.start(now), Some(Pulse { dx: 2, dy: 3 }));
    assert_eq!(
        scheduler.next_deadline(),
        Some(now + Duration::from_secs(1))
    );
}

/// Polling early does nothing, preserving the configured cadence.
#[test]
fn polling_before_deadline_does_nothing() {
    let (mut scheduler, now) = scheduler();
    scheduler.start(now);
    assert_eq!(scheduler.poll(now + Duration::from_millis(999)), None);
    assert_eq!(
        scheduler.next_deadline(),
        Some(now + Duration::from_secs(1))
    );
}

/// The second pulse is the exact inverse of the first.
#[test]
fn pulses_alternate_positive_and_negative() {
    let (mut scheduler, now) = scheduler();
    scheduler.start(now);
    assert_eq!(
        scheduler.poll(now + Duration::from_secs(1)),
        Some(Pulse { dx: -2, dy: -3 })
    );
    assert_eq!(
        scheduler.poll(now + Duration::from_secs(2)),
        Some(Pulse { dx: 2, dy: 3 })
    );
}

/// A long sleep must produce one pulse, not a catch-up burst.
#[test]
fn sleep_produces_one_pulse_and_reanchors_deadline() {
    let (mut scheduler, now) = scheduler();
    scheduler.start(now);
    let wake = now + Duration::from_secs(30);
    assert_eq!(scheduler.poll(wake), Some(Pulse { dx: -2, dy: -3 }));
    assert_eq!(
        scheduler.next_deadline(),
        Some(wake + Duration::from_secs(1))
    );
    assert_eq!(scheduler.poll(wake), None);
}

/// Stopping clears the deadline and prevents any later pulse.
#[test]
fn stop_prevents_future_pulses() {
    let (mut scheduler, now) = scheduler();
    scheduler.start(now);
    scheduler.stop();
    assert_eq!(scheduler.next_deadline(), None);
    assert_eq!(scheduler.poll(now + Duration::from_secs(10)), None);
}

/// Restarting after a pause resets direction to the required positive pulse.
#[test]
fn restart_resets_to_positive_pulse() {
    let (mut scheduler, now) = scheduler();
    scheduler.start(now);
    scheduler.poll(now + Duration::from_secs(1));
    scheduler.stop();
    let resume = now + Duration::from_secs(5);
    assert_eq!(scheduler.start(resume), Some(Pulse { dx: 2, dy: 3 }));
}

/// Updating the interval while stopped applies on the next start.
#[test]
fn reconfigures_interval_for_next_run() {
    let (mut scheduler, now) = scheduler();
    scheduler.set_config(Config {
        interval_ms: 250,
        move_x: 5,
        move_y: 0,
        hotkey: Hotkey::default(),
        ..Config::default()
    });
    assert_eq!(scheduler.start(now), Some(Pulse { dx: 5, dy: 0 }));
    assert_eq!(
        scheduler.next_deadline(),
        Some(now + Duration::from_millis(250))
    );
}
