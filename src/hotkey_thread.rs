//! Global-shortcut registration thread and race-free suppression gate.
//!
//! The shortcut is registered against the worker thread's own message queue
//! (`RegisterHotKey(NULL, ...)`), so it can never be consumed by the hidden
//! window procedure or by the Settings dialog's nested message loop.

use crate::hotkey::Hotkey;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_HOTKEY_ALREADY_REGISTERED, ERROR_INVALID_PARAMETER,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_QUIT,
};

/// Fixed hotkey id; only one shortcut is ever registered at a time.
const HOTKEY_ID: i32 = 1;
/// Thread message that asks the worker to re-register.
const WM_APPLY: u32 = WM_APP + 1;
/// Upper bound on how long `apply` may block the UI thread.
const APPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded extra wait for a spawned worker to publish its thread id.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// Poll interval while waiting for the published thread id.
const SHUTDOWN_POLL: Duration = Duration::from_millis(10);

/// Injected `PostThreadMessageW` replacement, so the request/reply protocol is
/// testable without a real Win32 message queue.
///
/// Returns `true` when the message was accepted by the target thread.
pub(crate) type PostFn = Arc<dyn Fn(u32, u32) -> bool + Send + Sync>;

/// Opaque snapshot of the gate, stamped onto every forwarded press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyToken(u64);

impl HotkeyToken {
    /// The gate epoch carried by this token (travels in a Win32 `wParam`
    /// to the UI thread; see `msg_loop::UiSink`).
    pub fn epoch(&self) -> u64 {
        self.0
    }

    /// Rebuild a token from its epoch (UI thread, after the Win32 hop).
    /// The gate remains the authority: a forged/stale epoch simply fails
    /// `HotkeyGate::is_current`, exactly like a stale real press.
    pub(crate) fn from_epoch(epoch: u64) -> Self {
        Self(epoch)
    }
}

/// Suppression and epoch, guarded by one mutex so they are always read together.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct GateState {
    /// `true` while presses must not be forwarded at all.
    suspended: bool,
    /// Monotonic counter; every transition invalidates all earlier tokens.
    epoch: u64,
}

/// Suppression + invalidation state shared by the worker thread and `App`.
///
/// One mutex guards both fields so a press cannot observe `suspended == false`
/// together with an epoch that a concurrent `suspend()` has already replaced.
#[derive(Debug, Default)]
pub struct HotkeyGate {
    state: Mutex<GateState>,
}

impl HotkeyGate {
    /// Create an enabled gate at epoch zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot for a press; `None` while suspended.
    pub fn press_token(&self) -> Option<HotkeyToken> {
        let state = lock(&self.state);
        // Both fields are read in one critical section, so the returned epoch can
        // never pair with a suspension that already replaced it.
        if state.suspended {
            None
        } else {
            Some(HotkeyToken(state.epoch))
        }
    }

    /// Stop forwarding and invalidate every token issued so far.
    pub fn suspend(&self) -> HotkeyToken {
        self.transition(true)
    }

    /// Resume forwarding and invalidate every token issued so far.
    pub fn resume(&self) -> HotkeyToken {
        self.transition(false)
    }

    /// Invalidate outstanding tokens without changing suppression.
    /// Test-only: production invalidation goes through suspend/resume.
    #[cfg(test)]
    pub fn invalidate(&self) -> HotkeyToken {
        let mut state = lock(&self.state);
        state.epoch += 1;
        HotkeyToken(state.epoch)
    }

    /// The token value `App` currently accepts.
    /// Test-only: production checks go through `is_current`.
    #[cfg(test)]
    pub fn current(&self) -> HotkeyToken {
        HotkeyToken(lock(&self.state).epoch)
    }

    /// `true` only for the token `current()` would return right now.
    pub fn is_current(&self, token: HotkeyToken) -> bool {
        token.0 == lock(&self.state).epoch
    }

    /// Apply a suppression change and bump the epoch in one critical section.
    fn transition(&self, suspended: bool) -> HotkeyToken {
        let mut state = lock(&self.state);
        state.suspended = suspended;
        state.epoch += 1;
        HotkeyToken(state.epoch)
    }
}

/// Lock a mutex without panicking on poisoning.
///
/// A poisoned gate or request slot still holds usable state, and losing the
/// shortcut must never take the tray menu down with it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reply to one `apply` request, tagged with the sequence it answers.
///
/// The tag is what lets `apply` ignore a reply produced for an older request that
/// was still queued when a timeout abandoned it.
struct Reply {
    seq: u64,
    outcome: Result<(), String>,
}

/// One pending re-registration request plus the channel that reports its result.
#[derive(Default)]
struct RequestSlot {
    /// Monotonic id of the newest request; echoed on the reply.
    seq: u64,
    requested: Option<Hotkey>,
    reply: Option<mpsc::Sender<Reply>>,
}

/// Clear a request slot, but only when it still belongs to `seq`.
///
/// A newer request must never be wiped by an older caller's cleanup.
fn clear_slot(requests: &Mutex<RequestSlot>, seq: u64) {
    let mut slot = lock(requests);
    if slot.seq == seq {
        slot.requested = None;
        slot.reply = None;
    }
}

/// Owner of the registration thread. Dropping it stops and joins the thread.
pub struct HotkeyController {
    thread_id: u32,
    worker: Option<std::thread::JoinHandle<()>>,
    requests: Arc<Mutex<RequestSlot>>,
    post: PostFn,
}

impl HotkeyController {
    /// Assemble a controller from its parts; shared by `spawn` and the tests.
    fn from_parts(
        thread_id: u32,
        worker: Option<std::thread::JoinHandle<()>>,
        requests: Arc<Mutex<RequestSlot>>,
        post: PostFn,
    ) -> Self {
        Self {
            thread_id,
            worker,
            requests,
            post,
        }
    }

    /// Spawn the worker and wait until it is pumping.
    ///
    /// Presses are forwarded through the UI-thread sink (hidden-window
    /// `PostMessageW`); the gate token travels by value. Fails only if the
    /// thread cannot be created or does not report readiness within
    /// `APPLY_TIMEOUT`.
    pub(crate) fn spawn(
        sink: Arc<dyn crate::msg_loop::UiSink>,
        gate: Arc<HotkeyGate>,
    ) -> Result<Self, String> {
        let requests = Arc::new(Mutex::new(RequestSlot::default()));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);
        // Published independently of the ready channel so a readiness timeout can
        // still address `WM_QUIT` at the worker and join it.
        let published_id = Arc::new(AtomicU32::new(0));

        let post: PostFn = Arc::new(|thread_id, message| unsafe {
            PostThreadMessageW(thread_id, message, 0, 0) != 0
        });

        let worker_requests = Arc::clone(&requests);
        let worker_id = Arc::clone(&published_id);
        let worker = std::thread::Builder::new()
            .name("jiggler-hotkey".to_owned())
            .spawn(move || worker(sink, gate, worker_requests, ready_tx, worker_id))
            .map_err(|error| format!("Could not start the shortcut thread: {error}"))?;

        match ready_rx.recv_timeout(APPLY_TIMEOUT) {
            Ok(thread_id) => Ok(Self::from_parts(thread_id, Some(worker), requests, post)),
            Err(_) => {
                // The worker may still publish its id moments later; a bounded wait
                // avoids leaking a thread blocked forever in `GetMessageW`.
                match wait_for_thread_id(&published_id, SHUTDOWN_GRACE) {
                    Some(thread_id) => {
                        if (post)(thread_id, WM_QUIT) {
                            let _ = worker.join();
                        }
                        Err("The shortcut thread did not start in time.".to_owned())
                    }
                    None => {
                        // No id was ever published, so `WM_QUIT` cannot be addressed
                        // at the worker. Detaching leaks one blocked thread; nothing
                        // is registered, so the only cost is that thread itself.
                        Err(
                            "The shortcut thread did not start in time and could not be stopped."
                                .to_owned(),
                        )
                    }
                }
            }
        }
    }

    /// A controller with no thread; every `apply` fails. Used when `spawn` fails.
    pub fn disabled() -> Self {
        Self::from_parts(
            0,
            None,
            Arc::new(Mutex::new(RequestSlot::default())),
            // A disabled controller never posts, so this is never called.
            Arc::new(|_, _| false),
        )
    }

    /// `true` while a live registration thread exists.
    ///
    /// Callers use this to avoid warning again about a failure that startup
    /// already reported once. A worker whose pump exited is treated as gone, so a
    /// dead thread cannot turn every Settings close into a new warning box.
    pub fn is_running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    /// Synchronously (un)register `hotkey` on the worker thread.
    ///
    /// Returns `Ok(())` once the OS state matches `hotkey`, or a user-presentable
    /// error. Never blocks longer than `APPLY_TIMEOUT`.
    pub fn apply(&self, hotkey: Hotkey) -> Result<(), String> {
        if !self.is_running() {
            return Err("The shortcut thread is not running.".to_owned());
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        let seq = {
            let mut slot = lock(&self.requests);
            slot.seq += 1;
            slot.requested = Some(hotkey);
            slot.reply = Some(reply_tx);
            slot.seq
        };

        // Posting happens after releasing the lock so the worker can take the
        // slot immediately without waiting for this thread.
        if !(self.post)(self.thread_id, WM_APPLY) {
            clear_slot(&self.requests, seq);
            return Err(format!(
                "Could not reach the shortcut thread (Windows error {})",
                unsafe { GetLastError() }
            ));
        }

        // Wait for the reply that answers *this* request. A stale `WM_APPLY` left
        // queued by an abandoned call can make the worker consume the current
        // slot, so its reply may carry a different sequence; discard those.
        let deadline = Instant::now() + APPLY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match reply_rx.recv_timeout(remaining) {
                Ok(reply) if reply.seq == seq => return reply.outcome,
                // A reply for another request: keep waiting within the same bound.
                Ok(_) => continue,
                Err(_) => break,
            }
        }

        // Clear the slot so a still-queued `WM_APPLY` becomes a no-op instead of
        // applying an abandoned request.
        clear_slot(&self.requests, seq);
        // A wedged worker must never hang the tray; report it instead.
        Err("The shortcut thread did not respond in time.".to_owned())
    }
}

impl Drop for HotkeyController {
    /// Post `WM_QUIT` to the worker and join it, unregistering on the way out.
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if (self.post)(self.thread_id, WM_QUIT) {
                // `GetMessageW` returns 0 for WM_QUIT, so the join cannot block on
                // a wedged pump.
                let _ = worker.join();
            }
            // A failed post means the worker can never be told to stop; joining
            // would block process exit forever, so the handle is detached instead.
        }
    }
}

/// Wait a bounded period for the worker to publish its thread id.
fn wait_for_thread_id(published: &AtomicU32, limit: Duration) -> Option<u32> {
    let deadline = Instant::now() + limit;
    loop {
        let id = published.load(Ordering::Acquire);
        if id != 0 {
            return Some(id);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(SHUTDOWN_POLL);
    }
}

/// Registration backend, separated so the state machine is unit-testable.
pub(crate) trait HotkeyRegistrar {
    /// `Err(code)` is the raw `GetLastError` value.
    fn register(&mut self, modifiers: u32, key: u16) -> Result<(), u32>;
    fn unregister(&mut self);
}

/// Pure re-registration state machine. `current` tracks what the OS holds.
pub(crate) fn apply_registration(
    registrar: &mut impl HotkeyRegistrar,
    current: &mut Option<(u32, u16)>,
    requested: Hotkey,
) -> Result<(), String> {
    // Always release first: registering the new combination while the old one is
    // still owned would fail with ERROR_HOTKEY_ALREADY_REGISTERED against itself.
    if current.is_some() {
        registrar.unregister();
        *current = None;
    }
    match requested.registration() {
        // Disabled means "nothing registered", which the unregister above already did.
        None => Ok(()),
        Some((modifiers, key)) => match registrar.register(modifiers, key) {
            Ok(()) => {
                *current = Some((modifiers, key));
                Ok(())
            }
            Err(code) => Err(registration_error_message(requested, code)),
        },
    }
}

/// Turn a raw `GetLastError` value into a message the user can act on.
fn registration_error_message(hotkey: Hotkey, code: u32) -> String {
    let text = hotkey.format();
    if code == ERROR_HOTKEY_ALREADY_REGISTERED {
        format!("The {text} shortcut is already used by another application.")
    } else if code == ERROR_INVALID_PARAMETER {
        format!("Windows refused the {text} shortcut.")
    } else {
        format!("Could not register the {text} shortcut (Windows error {code}).")
    }
}

/// Production registrar: `RegisterHotKey`/`UnregisterHotKey` against the thread queue.
pub(crate) struct Win32Registrar;

impl HotkeyRegistrar for Win32Registrar {
    fn register(&mut self, modifiers: u32, key: u16) -> Result<(), u32> {
        // Clear stale thread error state so a false return value maps to this call.
        unsafe { SetLastError(0) };
        let registered =
            unsafe { RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID, modifiers, u32::from(key)) };
        if registered == 0 {
            Err(unsafe { GetLastError() })
        } else {
            Ok(())
        }
    }

    fn unregister(&mut self) {
        // The worker owns the registration, so unregistering here is always on
        // the correct thread. A failure only means nothing was registered.
        unsafe { UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID) };
    }
}

/// Request servicing shared by the production pump and the test fake worker.
///
/// Holding this outside the pump keeps the request/reply protocol and the
/// release-on-exit behavior testable without `Win32Registrar`.
struct RequestServicer<R: HotkeyRegistrar> {
    registrar: R,
    current: Option<(u32, u16)>,
}

impl<R: HotkeyRegistrar> RequestServicer<R> {
    /// Start with nothing registered.
    fn new(registrar: R) -> Self {
        Self {
            registrar,
            current: None,
        }
    }

    /// Take the pending request (if any) and reply with its outcome.
    ///
    /// `seq_override` exists only so the protocol tests can simulate a reply that
    /// belongs to a different request.
    fn service(&mut self, requests: &Mutex<RequestSlot>, seq_override: Option<u64>) {
        let (seq, requested, reply) = {
            let mut slot = lock(requests);
            (slot.seq, slot.requested.take(), slot.reply.take())
        };
        let outcome = match requested {
            Some(hotkey) => apply_registration(&mut self.registrar, &mut self.current, hotkey),
            // An empty slot means an abandoned request was cleared on timeout.
            None => Ok(()),
        };
        if let Some(reply) = reply {
            let _ = reply.send(Reply {
                seq: seq_override.unwrap_or(seq),
                outcome,
            });
        }
    }

    /// Release whatever the OS still holds before the thread disappears.
    fn release(&mut self) {
        if self.current.is_some() {
            self.registrar.unregister();
            self.current = None;
        }
    }
}

/// Message pump for the registration thread.
fn worker(
    sink: Arc<dyn crate::msg_loop::UiSink>,
    gate: Arc<HotkeyGate>,
    requests: Arc<Mutex<RequestSlot>>,
    ready: mpsc::SyncSender<u32>,
    published_id: Arc<AtomicU32>,
) {
    let thread_id = unsafe { GetCurrentThreadId() };

    // `PeekMessageW` forces creation of this thread's message queue before the
    // id is published, so a `PostThreadMessageW` from `apply` can never be lost.
    let mut message = MSG::default();
    unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    // Publish before the channel send so a readiness timeout can still stop us.
    published_id.store(thread_id, Ordering::Release);
    let _ = ready.send(thread_id);

    let mut servicer = RequestServicer::new(Win32Registrar);

    loop {
        let result = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
        if result == 0 || result == -1 {
            break; // WM_QUIT or a fatal pump error
        }
        match message.message {
            WM_HOTKEY if message.wParam as i32 == HOTKEY_ID => {
                if let Some(token) = gate.press_token() {
                    // The gate lock is already released, so forwarding never
                    // blocks a concurrent `suspend`. Sink failure = drop,
                    // same as the old ignored proxy-send error.
                    sink.hotkey(token);
                }
            }
            WM_APPLY => servicer.service(&requests, None),
            _ => {}
        }
    }

    // Release the combination before the thread disappears.
    servicer.release();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::Hotkey;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT};

    /// Records every registrar call so the state machine can be asserted without
    /// ever touching `RegisterHotKey`, which is session-global.
    #[derive(Default)]
    struct FakeRegistrar {
        calls: Vec<String>,
        /// Raw `GetLastError` value the next `register` call should report.
        failure: Option<u32>,
    }

    impl HotkeyRegistrar for FakeRegistrar {
        fn register(&mut self, modifiers: u32, key: u16) -> Result<(), u32> {
            self.calls
                .push(format!("register({modifiers:#x},{key:#x})"));
            match self.failure {
                Some(code) => Err(code),
                None => Ok(()),
            }
        }

        fn unregister(&mut self) {
            self.calls.push("unregister".to_owned());
        }
    }

    /// Suspending stops the worker from issuing new tokens.
    #[test]
    fn suspend_blocks_new_tokens() {
        let gate = HotkeyGate::new();
        assert!(gate.press_token().is_some());

        gate.suspend();

        assert!(gate.press_token().is_none());
    }

    /// A press already queued before the dialog opened must not fire afterwards.
    #[test]
    fn suspend_invalidates_queued_token() {
        let gate = HotkeyGate::new();
        let queued = gate.press_token().unwrap();
        assert!(gate.is_current(queued));

        gate.suspend();

        assert!(!gate.is_current(queued));
    }

    /// Resuming must not resurrect anything forwarded while the dialog was open.
    #[test]
    fn resume_invalidates_tokens_from_the_dialog() {
        let gate = HotkeyGate::new();
        let before = gate.press_token().unwrap();

        gate.suspend();
        gate.resume();

        assert!(!gate.is_current(before));
        let after = gate.press_token().unwrap();
        assert!(gate.is_current(after));
    }

    /// `invalidate` bumps the epoch without changing suppression.
    #[test]
    fn invalidate_keeps_suppression_state() {
        let gate = HotkeyGate::new();
        let token = gate.press_token().unwrap();

        gate.invalidate();

        assert!(!gate.is_current(token));
        assert!(gate.press_token().is_some(), "still forwarding");

        gate.suspend();
        gate.invalidate();
        assert!(gate.press_token().is_none(), "still suspended");
    }

    /// Every transition returns a strictly larger token.
    #[test]
    fn epoch_is_monotonic() {
        let gate = HotkeyGate::new();
        let mut previous = gate.current();
        for token in [
            gate.suspend(),
            gate.resume(),
            gate.invalidate(),
            gate.resume(),
        ] {
            assert!(token.0 > previous.0, "epoch must increase");
            previous = token;
        }
    }

    /// Disabling unregisters whatever the OS holds and registers nothing.
    #[test]
    fn apply_registration_disabled_unregisters() {
        let mut registrar = FakeRegistrar::default();
        let mut current = Some((MOD_CONTROL | MOD_NOREPEAT, 0x4A));

        apply_registration(&mut registrar, &mut current, Hotkey::Disabled).unwrap();

        assert_eq!(registrar.calls, vec!["unregister".to_owned()]);
        assert_eq!(current, None);
    }

    /// A bound shortcut registers with `MOD_NOREPEAT` so holding it toggles once.
    #[test]
    fn apply_registration_registers_norepeat() {
        let mut registrar = FakeRegistrar::default();
        let mut current = None;

        apply_registration(&mut registrar, &mut current, Hotkey::default()).unwrap();

        let expected = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
        assert_eq!(
            registrar.calls,
            vec![format!("register({expected:#x},{:#x})", 0x4A)]
        );
        assert_eq!(current, Some((expected, 0x4A)));
    }

    /// Re-registration always releases the previous combination first.
    #[test]
    fn apply_registration_replaces_existing() {
        let mut registrar = FakeRegistrar::default();
        let mut current = Some((MOD_CONTROL | MOD_NOREPEAT, 0x4A));

        let replacement = Hotkey::bound(MOD_ALT, 0x4B).unwrap();
        apply_registration(&mut registrar, &mut current, replacement).unwrap();

        assert_eq!(registrar.calls.len(), 2);
        assert_eq!(registrar.calls[0], "unregister");
        assert!(registrar.calls[1].starts_with("register("));
        assert_eq!(current, Some((MOD_ALT | MOD_NOREPEAT, 0x4B)));
    }

    /// A refused registration leaves nothing registered and names the conflict.
    #[test]
    fn apply_registration_failure_leaves_nothing_registered() {
        let mut registrar = FakeRegistrar {
            failure: Some(ERROR_HOTKEY_ALREADY_REGISTERED),
            ..FakeRegistrar::default()
        };
        let mut current = Some((MOD_CONTROL | MOD_NOREPEAT, 0x4A));

        let error =
            apply_registration(&mut registrar, &mut current, Hotkey::default()).unwrap_err();

        assert!(error.contains("already used"), "unexpected error: {error}");
        assert!(error.contains("Ctrl+Alt+J"), "unexpected error: {error}");
        assert_eq!(current, None);
    }

    /// Known Windows error codes produce distinct, user-presentable messages.
    #[test]
    fn error_messages_cover_known_codes() {
        let taken = registration_error_message(Hotkey::default(), ERROR_HOTKEY_ALREADY_REGISTERED);
        let refused = registration_error_message(Hotkey::default(), ERROR_INVALID_PARAMETER);
        let other = registration_error_message(Hotkey::default(), 5);

        assert!(taken.contains("already used"), "{taken}");
        assert!(refused.contains("refused"), "{refused}");
        assert!(other.contains("error 5"), "{other}");
        assert_ne!(taken, refused);
        assert_ne!(refused, other);
    }

    /// A controller without a worker thread reports a failure instead of hanging.
    #[test]
    fn disabled_controller_apply_fails() {
        let controller = HotkeyController::disabled();
        assert!(!controller.is_running());
        let error = controller.apply(Hotkey::default()).unwrap_err();
        assert!(error.contains("not running"), "unexpected error: {error}");
    }

    /// Shared call log used by the protocol tests' fake registrar.
    type Log = Arc<Mutex<Vec<String>>>;

    /// Registrar that appends every call to a shared log.
    ///
    /// This keeps the whole request/reply protocol testable without ever
    /// constructing `Win32Registrar` or calling `RegisterHotKey`.
    #[derive(Clone)]
    struct LoggingRegistrar {
        log: Log,
    }

    impl HotkeyRegistrar for LoggingRegistrar {
        fn register(&mut self, modifiers: u32, key: u16) -> Result<(), u32> {
            lock(&self.log).push(format!("register({modifiers:#x},{key:#x})"));
            Ok(())
        }

        fn unregister(&mut self) {
            lock(&self.log).push("unregister".to_owned());
        }
    }

    /// Knobs the protocol tests flip between `apply` calls.
    #[derive(Clone)]
    struct FakeKnobs {
        /// `false` makes the injected post function report a failed post.
        post_succeeds: Arc<AtomicBool>,
        /// `false` makes the fake worker ignore `WM_APPLY` (a wedged pump).
        service_requests: Arc<AtomicBool>,
        /// `true` makes the fake worker leave a received `WM_APPLY` unserviced, so
        /// it stays pending exactly like an abandoned message on a wedged pump.
        hold_requests: Arc<AtomicBool>,
        /// Non-zero makes the fake worker reply with this sequence number.
        override_seq: Arc<AtomicU64>,
    }

    impl FakeKnobs {
        /// All knobs in the "healthy worker" position.
        fn healthy() -> Self {
            Self {
                post_succeeds: Arc::new(AtomicBool::new(true)),
                service_requests: Arc::new(AtomicBool::new(true)),
                hold_requests: Arc::new(AtomicBool::new(false)),
                override_seq: Arc::new(AtomicU64::new(0)),
            }
        }
    }

    /// Service one `WM_APPLY` the way the production pump does, honoring the knobs.
    fn service_once(
        servicer: &mut RequestServicer<LoggingRegistrar>,
        requests: &Arc<Mutex<RequestSlot>>,
        knobs: &FakeKnobs,
    ) {
        if !knobs.service_requests.load(Ordering::Acquire) {
            return;
        }
        let override_seq = knobs.override_seq.load(Ordering::Acquire);
        servicer.service(requests, (override_seq != 0).then_some(override_seq));
    }

    /// Build a controller whose worker is a fake thread reading an `mpsc` channel.
    ///
    /// No Win32 message queue and no `RegisterHotKey` are involved: the injected
    /// post function forwards to a channel, and the fake worker services the same
    /// `RequestSlot` the production pump uses.
    fn fake_controller(knobs: &FakeKnobs) -> (HotkeyController, Log, Arc<Mutex<RequestSlot>>) {
        let requests = Arc::new(Mutex::new(RequestSlot::default()));
        let (message_tx, message_rx) = mpsc::channel::<u32>();
        let log: Log = Arc::new(Mutex::new(Vec::new()));

        let worker_requests = Arc::clone(&requests);
        let worker_log = Arc::clone(&log);
        let worker_knobs = knobs.clone();
        let worker = std::thread::spawn(move || {
            let mut servicer = RequestServicer::new(LoggingRegistrar { log: worker_log });
            // `true` while a received `WM_APPLY` is deliberately left unserviced.
            let mut held = false;
            while let Ok(message) = message_rx.recv() {
                if message == WM_QUIT {
                    break;
                }
                if message != WM_APPLY {
                    continue;
                }
                if worker_knobs.hold_requests.load(Ordering::Acquire) {
                    held = true;
                    continue;
                }
                if held {
                    // Drain the stale message first, exactly as a real pump would.
                    held = false;
                    service_once(&mut servicer, &worker_requests, &worker_knobs);
                }
                service_once(&mut servicer, &worker_requests, &worker_knobs);
            }
            // Mirrors the production pump: release whatever is still held.
            servicer.release();
        });

        let post_knobs = knobs.clone();
        let post: PostFn = Arc::new(move |_thread_id, message| {
            if !post_knobs.post_succeeds.load(Ordering::Acquire) {
                return false;
            }
            message_tx.send(message).is_ok()
        });

        (
            HotkeyController::from_parts(1, Some(worker), Arc::clone(&requests), post),
            log,
            requests,
        )
    }

    /// A healthy worker replies and `apply` reports the real outcome.
    #[test]
    fn apply_returns_worker_outcome() {
        let knobs = FakeKnobs::healthy();
        let (controller, log, _requests) = fake_controller(&knobs);

        controller.apply(Hotkey::default()).unwrap();

        let expected = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
        assert_eq!(
            *lock(&log),
            vec![format!("register({expected:#x},{:#x})", 0x4A)]
        );
    }

    /// A failed post is reported and leaves no pending request behind.
    #[test]
    fn apply_reports_post_failure_and_clears_the_slot() {
        let knobs = FakeKnobs::healthy();
        knobs.post_succeeds.store(false, Ordering::Release);
        let (controller, log, requests) = fake_controller(&knobs);

        let error = controller.apply(Hotkey::default()).unwrap_err();

        assert!(
            error.contains("Could not reach"),
            "unexpected error: {error}"
        );
        let slot = lock(&requests);
        assert!(slot.requested.is_none());
        assert!(slot.reply.is_none());
        assert!(lock(&log).is_empty(), "nothing must be registered");
    }

    /// A wedged worker times out, reports it, and clears the abandoned request.
    #[test]
    fn apply_times_out_and_clears_the_slot() {
        let knobs = FakeKnobs::healthy();
        knobs.service_requests.store(false, Ordering::Release);
        let (controller, _log, requests) = fake_controller(&knobs);

        let error = controller.apply(Hotkey::default()).unwrap_err();

        assert!(
            error.contains("did not respond"),
            "unexpected error: {error}"
        );
        let slot = lock(&requests);
        assert!(slot.requested.is_none());
        assert!(slot.reply.is_none());
    }

    /// A reply tagged for another request is never mistaken for this one.
    #[test]
    fn apply_ignores_a_reply_for_another_request() {
        let knobs = FakeKnobs::healthy();
        knobs.override_seq.store(9_999, Ordering::Release);
        let (controller, log, _requests) = fake_controller(&knobs);

        let error = controller.apply(Hotkey::default()).unwrap_err();

        assert!(
            error.contains("did not respond"),
            "unexpected error: {error}"
        );
        // The worker did service the slot, proving the reply was delivered and
        // rejected on its sequence tag rather than lost.
        assert!(!lock(&log).is_empty());
    }

    /// An abandoned request must not poison the next one.
    #[test]
    fn stale_timeout_does_not_break_the_next_apply() {
        let knobs = FakeKnobs::healthy();
        knobs.service_requests.store(false, Ordering::Release);
        let (controller, log, _requests) = fake_controller(&knobs);

        assert!(controller.apply(Hotkey::default()).is_err());

        knobs.service_requests.store(true, Ordering::Release);
        let replacement = Hotkey::bound(MOD_ALT, 0x4B).unwrap();
        controller.apply(replacement).unwrap();

        let calls = lock(&log).clone();
        assert!(
            calls.contains(&format!(
                "register({:#x},{:#x})",
                MOD_ALT | MOD_NOREPEAT,
                0x4B
            )),
            "unexpected calls: {calls:?}"
        );
    }

    /// A stale `WM_APPLY` still pending after a timeout must not break the next apply.
    #[test]
    fn stale_queued_message_does_not_break_the_next_apply() {
        let knobs = FakeKnobs::healthy();
        knobs.hold_requests.store(true, Ordering::Release);
        let (controller, log, _requests) = fake_controller(&knobs);

        // The pump keeps the first message pending, so this call times out while
        // its `WM_APPLY` is still queued for the next one.
        let error = controller.apply(Hotkey::default()).unwrap_err();
        assert!(
            error.contains("did not respond"),
            "unexpected error: {error}"
        );

        knobs.hold_requests.store(false, Ordering::Release);
        let replacement = Hotkey::bound(MOD_ALT, 0x4B).unwrap();
        controller.apply(replacement).unwrap();

        let calls = lock(&log).clone();
        assert!(
            calls.contains(&format!(
                "register({:#x},{:#x})",
                MOD_ALT | MOD_NOREPEAT,
                0x4B
            )),
            "unexpected calls: {calls:?}"
        );
    }

    /// Dropping the controller posts quit and the worker releases its registration.
    #[test]
    fn drop_posts_quit_and_worker_releases_registration() {
        let knobs = FakeKnobs::healthy();
        let (controller, log, _requests) = fake_controller(&knobs);
        controller.apply(Hotkey::default()).unwrap();
        assert!(!lock(&log).is_empty());

        drop(controller);

        // `Drop` joins the worker, so the release has already happened here.
        assert!(
            lock(&log).contains(&"unregister".to_owned()),
            "worker must release on exit"
        );
    }
}
