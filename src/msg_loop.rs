//! Hand-rolled Win32 message loop replacing winit (design sections 2.2-2.3).
//!
//! Threading model: the hidden top-level window lives on the UI thread.
//! The wndproc NEVER touches `App`; it only enqueues [`UiEvent`]s into a
//! thread-local FIFO. The loop drains Win32 messages, applies queued events
//! to `App` in order, then polls the scheduler — matching winit's
//! user-event-before-deadline ordering (a Toggle-OFF landing exactly at a
//! deadline suppresses that pulse). Background threads (hotkey worker, IPC
//! connection threads) reach the UI thread exclusively through [`UiSink`]
//! handle implementations that `PostMessageW` to the hidden window; there
//! is no polling anywhere in this module.

use crate::hotkey_thread::HotkeyToken;
use crate::ipc::IpcJob;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::Instant;
use windows_sys::Win32::Foundation::{GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IsDialogMessageW,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    TranslateMessage, CW_USEDEFAULT, MSG, PM_REMOVE, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
    WM_QUIT, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
};

/// Posted IPC job pointer message (`lParam` = `Box<IpcJob>` raw pointer).
pub(crate) const WM_IPC_JOB: u32 = WM_APP + 1;
/// Posted hotkey message (`wParam` = gate epoch as u64).
pub(crate) const WM_HOTKEY_TOKEN: u32 = WM_APP + 2;
/// Tray icon callback message (`lParam` = mouse message). Also the
/// `NIF_MESSAGE` value registered with `Shell_NotifyIconW`.
pub(crate) const WM_TRAY_CALLBACK: u32 = WM_APP + 3;

/// Events applied to `App` on the UI thread, in FIFO order.
pub(crate) enum UiEvent {
    /// Tray context-menu selection (chosen by the wndproc's synchronous
    /// `TrackPopupMenu`; Settings may be intercepted there instead).
    Menu(crate::tray::MenuAction),
    /// Hotkey press stamped with a gate token. Dropped by `App` when the
    /// token is no longer the gate's current epoch.
    Hotkey(HotkeyToken),
    /// IPC job forwarded from a connection thread. Heap-boxed because it
    /// travels through a Win32 `lParam`; ownership rules are documented on
    /// [`HwndSink::ipc`].
    Ipc(Box<IpcJob>),
}

/// Channel from worker threads back to the UI thread. Implementations must
/// be `Send + Sync`; every call is non-blocking (fire-and-forget with the
/// documented failure semantics below).
pub(crate) trait UiSink: Send + Sync {
    /// Forward one hotkey press. Failure = drop (same as the old winit
    /// proxy error being ignored).
    fn hotkey(&self, token: HotkeyToken);
    /// Forward one IPC job. Failure drops the job, which disconnects the
    /// connection thread's reply channel (its `SendFailed` path).
    fn ipc(&self, job: IpcJob);
}

/// `UiSink` backed by the hidden window: the only production sink.
pub(crate) struct HwndSink {
    /// HWND stored as `isize` (a raw pointer is not `Send` by itself;
    /// the value is a process-lifetime window handle, never dereferenced
    /// as a pointer — only passed back to Win32).
    hwnd: isize,
    /// Shutdown gate: once closed, posts are refused (jobs dropped and
    /// reclaimed in the sink). Check-and-post happen under this lock, and
    /// `run` cleanup closes the gate BEFORE its final queue drain, so a
    /// job posted concurrently with shutdown can never slip into the
    /// Win32 queue after the drain and be OS-discarded by DestroyWindow
    /// (leaking its box). The lock is held only across the non-blocking
    /// `PostMessageW` call; posters never wait on the UI thread holding
    /// it, and the UI thread only takes it briefly in `close`, so there
    /// is no deadlock cycle.
    closed: std::sync::Mutex<bool>,
}

impl HwndSink {
    /// Create a sink posting to `hwnd`.
    pub(crate) fn new(hwnd: HWND) -> Self {
        Self {
            hwnd: hwnd as isize,
            closed: std::sync::Mutex::new(false),
        }
    }

    /// The window this sink posts to.
    fn hwnd(&self) -> HWND {
        self.hwnd as HWND
    }

    /// Lock the gate without panicking on poisoning (a poisoned gate
    /// still holds a usable bool; losing posts beats crashing).
    fn lock_closed(&self) -> std::sync::MutexGuard<'_, bool> {
        self.closed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Refuse all further posts (shutdown cleanup, UI thread).
    pub(crate) fn close(&self) {
        *self.lock_closed() = true;
    }
}

impl UiSink for HwndSink {
    fn hotkey(&self, token: HotkeyToken) {
        let closed = self.lock_closed();
        if *closed {
            return; // shutdown in progress: silent drop, as on post failure
        }
        // SAFETY: PostMessageW with scalar parameters only; no ownership
        // crosses the call (epoch travels by value in wParam).
        let posted = unsafe {
            PostMessageW(
                self.hwnd(),
                WM_HOTKEY_TOKEN,
                token.epoch() as WPARAM,
                0 as LPARAM,
            )
        };
        // Failure is a silent drop, exactly like ignoring a failed proxy
        // send: a press lost here is indistinguishable from a press the
        // gate would have dropped, and toggling stays available.
        let _posted = posted;
    }

    fn ipc(&self, job: IpcJob) {
        // Ownership: the job is boxed and its raw pointer travels in
        // lParam. Exactly one of three owners ever drops it:
        //  1. PostMessageW succeeds -> the UI thread's wndproc reclaims
        //     the box (`Box::from_raw`) and enqueues it for `App`.
        //  2. PostMessageW fails -> we reclaim the box here and drop it;
        //     dropping `IpcJob` drops `reply_tx`, so the connection thread
        //     sees a disconnected channel (its SendFailed path). No leak.
        //  3. Shutdown reclaim (`run` cleanup closes the gate, then
        //     drains the Win32 queue and drops any boxes still queued)
        //     covers messages posted before the gate closed.
        // The closed-check and the post are atomic under the gate lock:
        // a job either posts before cleanup's final drain (and is
        // reclaimed there or applied) or is dropped here — never posted
        // into a queue nobody will drain again.
        let closed = self.lock_closed();
        if *closed {
            drop(job);
            return;
        }
        let raw = Box::into_raw(Box::new(job));
        let posted = unsafe { PostMessageW(self.hwnd(), WM_IPC_JOB, 0 as WPARAM, raw as LPARAM) };
        if posted == 0 {
            // SAFETY: reclaim is sound because PostMessageW did not take
            // ownership on failure; no other pointer to the box exists.
            let _reclaimed = unsafe { Box::from_raw(raw) };
        }
    }
}

thread_local! {
    /// FIFO of events dispatched by the wndproc (UI thread only) and by
    /// the tray-icon menu callback (also the UI thread, during dispatch).
    /// Borrows are never held across `App` application: the loop pops one
    /// event, drops the borrow, then applies — applying may open the
    /// Settings dialog whose nested pump dispatches more messages that
    /// enqueue here.
    static EVENT_QUEUE: RefCell<VecDeque<UiEvent>> = const { RefCell::new(VecDeque::new()) };
    /// Set when WM_QUIT is seen by either pump (main loop or the Settings
    /// nested pump, which would otherwise swallow it — design section 2.4).
    static QUIT_REQUESTED: Cell<bool> = const { Cell::new(false) };
    /// TLS mirror of tray enabled state for the wndproc menu (label) —
    /// updated label-first by `TrayController::set_enabled` before any
    /// fallible visual call, so the menu can never show a stale action
    /// after a failed icon update.
    static TRAY_ENABLED: Cell<bool> = const { Cell::new(false) };
    /// TLS mirror of the current tray `HICON` handle value (as `usize`)
    /// for `TaskbarCreated` re-registration. The wndproc only reads the
    /// value to pass back to `Shell_NotifyIconW`; the owning
    /// `TrayController` in `App` remains solely responsible for creating
    /// and destroying handles.
    static TRAY_ICON: Cell<usize> = const { Cell::new(0) };
    /// Set when a `TaskbarCreated` re-add (`NIM_ADD`) failed: the next
    /// `TrayController::set_enabled` must bypass its same-state early
    /// return and `NIM_ADD` again instead of `NIM_MODIFY`ing an icon
    /// Explorer no longer holds (which would fail silently).
    static TRAY_NEEDS_READD: Cell<bool> = const { Cell::new(false) };
}

/// Record/read the readd-failed flag (see `TRAY_NEEDS_READD`).
pub(crate) fn set_tray_needs_readd(needed: bool) {
    TRAY_NEEDS_READD.with(|cell| cell.set(needed));
}

/// True when the last `TaskbarCreated` re-add failed (see above).
pub(crate) fn tray_needs_readd() -> bool {
    TRAY_NEEDS_READD.with(|cell| cell.get())
}

/// Update the tray enabled mirror (label step; UI thread).
pub(crate) fn set_tray_enabled(enabled: bool) {
    TRAY_ENABLED.with(|cell| cell.set(enabled));
}

/// Update the tray icon mirror (after a successful notify; UI thread).
pub(crate) fn set_tray_icon(icon_value: usize) {
    TRAY_ICON.with(|cell| cell.set(icon_value));
}

/// Publish both mirrors at tray creation (UI thread).
pub(crate) fn set_tray_mirror(enabled: bool, icon_value: usize) {
    set_tray_enabled(enabled);
    set_tray_icon(icon_value);
}

/// Read `(enabled, icon_value)` mirrors (wndproc paths).
pub(crate) fn tray_mirror() -> (bool, usize) {
    (
        TRAY_ENABLED.with(|cell| cell.get()),
        TRAY_ICON.with(|cell| cell.get()),
    )
}

/// The `TaskbarCreated` broadcast message id, registered once. Explorer
/// sends it to top-level windows after a restart (which is why the hidden
/// window is a real top-level tool window, not `HWND_MESSAGE`).
fn taskbar_created_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MESSAGE.get_or_init(|| {
        let name = crate::platform::to_wide("TaskbarCreated");
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    })
}

/// Enqueue an event for the main loop (UI thread only; see EVENT_QUEUE).
pub(crate) fn enqueue(event: UiEvent) {
    EVENT_QUEUE.with(|queue| queue.borrow_mut().push_back(event));
}

/// Pop the oldest queued event, if any (UI thread only).
fn pop_front() -> Option<UiEvent> {
    EVENT_QUEUE.with(|queue| queue.borrow_mut().pop_front())
}

/// Record that quit was requested (called by the wndproc and by the
/// Settings nested pump when it consumes WM_QUIT).
pub(crate) fn note_quit() {
    QUIT_REQUESTED.with(|flag| flag.set(true));
}

/// True once quit has been requested through either pump.
pub(crate) fn quit_requested() -> bool {
    QUIT_REQUESTED.with(|flag| flag.get())
}

/// Hidden-window procedure. Discipline (design section 2.3): never touches
/// `App` — only enqueues events and records quit. Everything unhandled
/// goes to `DefWindowProcW`.
unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_IPC_JOB => {
            // SAFETY: lParam is a `Box<IpcJob>` pointer produced by
            // `HwndSink::ipc` (the only poster of this message) and not
            // yet reclaimed. Reclaiming here transfers ownership into
            // the queue; the box is dropped when the job is applied or
            // when shutdown drains the queue (see `run`).
            let job = unsafe { Box::from_raw(lparam as *mut IpcJob) };
            enqueue(UiEvent::Ipc(job));
            0
        }
        WM_HOTKEY_TOKEN => {
            enqueue(UiEvent::Hotkey(HotkeyToken::from_epoch(wparam as u64)));
            0
        }
        WM_TRAY_CALLBACK => {
            // Right-click only (left-click/double-click were ignored by
            // the old tray-icon config too). The menu runs synchronously
            // here (TrackPopupMenu modal loop on the UI thread); a
            // Settings pick while the dialog is open is intercepted
            // synchronously (focus), everything else enqueues FIFO.
            if lparam == WM_RBUTTONUP as LPARAM || lparam == WM_CONTEXTMENU as LPARAM {
                let enabled = TRAY_ENABLED.with(|cell| cell.get());
                if let Some(action) = crate::tray::show_menu(hwnd, enabled) {
                    let intercepted = action == crate::tray::MenuAction::Settings
                        && crate::settings::intercept_menu_action(action);
                    if !intercepted {
                        enqueue(UiEvent::Menu(action));
                    }
                }
            }
            0
        }
        WM_CLOSE | WM_DESTROY => {
            // Hidden window: close/destroy means quit, as with winit's
            // CloseRequested/Destroyed handling before. PostQuitMessage
            // makes the pumps' GetMessage/PeekMessage return WM_QUIT.
            note_quit();
            PostQuitMessage(0);
            0
        }
        _ if message == taskbar_created_message() && message != 0 => {
            // Explorer restarted: re-register the tray icon from mirrors.
            crate::tray::readd_from_mirror(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

/// Create the hidden top-level owner window: `WS_EX_TOOLWINDOW`, style 0,
/// never shown. Deliberately NOT a message-only (`HWND_MESSAGE`) window:
/// message-only windows do not receive top-level broadcasts, and
/// Explorer's `TaskbarCreated` broadcast (tray re-add after an Explorer
/// restart) is delivered to top-level windows. A never-shown tool window
/// has no taskbar/Alt-Tab presence but still receives broadcasts.
pub(crate) fn create_hidden_window() -> Result<HWND, String> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

    let class_name: Vec<u16> = "JigglerMainWindow\0".encode_utf16().collect();
    let title: Vec<u16> = "Jiggler\0".encode_utf16().collect();
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    if instance.is_null() {
        return Err(format!(
            "Could not get the application module handle (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
    let window_class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        lpszClassName: class_name.as_ptr(),
        ..WNDCLASSW::default()
    };
    let atom = unsafe { RegisterClassW(&window_class) };
    if atom == 0 {
        // ERROR_CLASS_ALREADY_EXISTS (1410) is benign if this runs twice
        // in one process; anything else is fatal to startup.
        let error = unsafe { GetLastError() };
        if error != 1410 {
            return Err(format!(
                "Could not register the hidden window class (Windows error {error})"
            ));
        }
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "Could not create the hidden application window (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
    Ok(hwnd)
}

/// Destroy the hidden window. Queued `Box<IpcJob>` messages MUST be
/// reclaimed before this call (see `run` cleanup): DestroyWindow discards
/// queued messages and would leak their boxes.
pub(crate) fn destroy_window(hwnd: HWND) {
    unsafe {
        DestroyWindow(hwnd);
    }
}

/// Drain and drop any `Box<IpcJob>` still sitting in the Win32 queue.
/// Also drops jobs already moved into the TLS queue (dispatched but not
/// yet applied). Dropping a job drops its reply channel, so connection
/// threads observe the same disconnect as a failed post.
fn reclaim_queued_jobs() {
    let mut message = MSG::default();
    loop {
        let got = unsafe {
            PeekMessageW(
                &mut message,
                std::ptr::null_mut(),
                WM_IPC_JOB,
                WM_IPC_JOB,
                PM_REMOVE,
            )
        };
        if got == 0 {
            break;
        }
        if message.message == WM_IPC_JOB && message.lParam != 0 {
            // SAFETY: same ownership transfer as in the wndproc arm.
            let _job = unsafe { Box::from_raw(message.lParam as *mut IpcJob) };
            drop(_job);
        }
    }
    EVENT_QUEUE.with(|queue| queue.borrow_mut().clear());
}

/// Arm the waitable timer for `deadline` (negative relative due time in
/// 100 ns units), or cancel it when there is no deadline (scheduler OFF
/// means the loop sleeps indefinitely on input alone — zero wakeups).
fn arm_timer(timer: HANDLE, deadline: Option<Instant>) -> Result<(), String> {
    use windows_sys::Win32::System::Threading::{CancelWaitableTimer, SetWaitableTimer};
    match deadline {
        Some(deadline) => {
            let now = Instant::now();
            let due: i64 = if deadline > now {
                let ticks = (deadline - now).as_nanos() / 100;
                // Clamp into i64 range; deadlines are <=300 s by config, so
                // this never actually saturates, but overflow must be
                // impossible rather than UB-adjacent.
                -(i64::try_from(ticks).unwrap_or(i64::MAX))
            } else {
                0 // already due: signal immediately, poll() re-anchors
            };
            let ok =
                unsafe { SetWaitableTimer(timer, &raw const due, 0, None, std::ptr::null(), 0) };
            if ok == 0 {
                return Err(format!(
                    "Could not arm the scheduler timer (Windows error {})",
                    unsafe { GetLastError() }
                ));
            }
            Ok(())
        }
        None => {
            unsafe {
                CancelWaitableTimer(timer);
            }
            Ok(())
        }
    }
}

/// Run the single message loop until quit (design section 2.3):
/// arm timer → `MsgWaitForMultipleObjectsEx` → drain messages (wndproc
/// enqueues) → apply queued events FIFO → scheduler poll. Re-arming every
/// iteration from `next_deadline()` keeps one source of truth, and a late
/// timer after sleep produces exactly one pulse via scheduler re-anchor.
pub(crate) fn run(app: &mut crate::app::App, hwnd: HWND, sink: &HwndSink) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::CreateWaitableTimerW;

    // Manual-reset timer (TRUE): once signaled it stays signaled until
    // re-armed/cancelled, so a timer firing during message dispatch is
    // not lost before the post-dispatch poll.
    let timer = unsafe { CreateWaitableTimerW(std::ptr::null(), 1, std::ptr::null()) };
    // Timer-create failure routes through the SAME cleanup below (no
    // early return): queued jobs must be reclaimed, the tray icon
    // removed while its HWND is still alive, and the window destroyed.
    let result = if timer.is_null() {
        Err(format!(
            "Could not create the scheduler timer (Windows error {})",
            unsafe { GetLastError() }
        ))
    } else {
        run_loop(app, timer)
    };
    // Cleanup order (design section 2.3 + review fixes):
    //  1. Close the sink gate FIRST so no worker can post a job after
    //     the final drain (such a job would be OS-discarded on destroy
    //     and leak its box).
    //  2. Reclaim boxed jobs from BOTH queues.
    //  3. Remove the tray icon (`NIM_DELETE`) while `hwnd` is alive —
    //     dropping `TrayController` afterwards would delete against a
    //     destroyed HWND and leave a ghost icon.
    //  4. Destroy the window, close the timer.
    sink.close();
    reclaim_queued_jobs();
    app.remove_tray();
    destroy_window(hwnd);
    if !timer.is_null() {
        unsafe {
            CloseHandle(timer);
        }
    }
    result
}

/// The blocking loop proper; split from `run` so cleanup always executes.
fn run_loop(app: &mut crate::app::App, timer: HANDLE) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MsgWaitForMultipleObjectsEx, MWMO_INPUTAVAILABLE, QS_ALLINPUT,
    };

    let mut message = MSG::default();
    loop {
        arm_timer(timer, app.next_deadline())?;

        // Sleep until the timer fires or input arrives. INPUTAVAILABLE
        // reports queued input without consuming it; the PeekMessage
        // drain below owns consumption. INFINITE is correct: with no
        // deadline the timer is cancelled and only input wakes us.
        let handles: [HANDLE; 1] = [timer];
        // windows-sys argument order: (count, handles, timeout, mask, flags).
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                1,
                handles.as_ptr(),
                u32::MAX, // INFINITE
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if wait == u32::MAX {
            // WAIT_FAILED
            return Err(format!("Message wait failed (Windows error {})", unsafe {
                GetLastError()
            }));
        }

        // Drain all queued messages; the wndproc only enqueues.
        let mut quit = false;
        loop {
            let got = unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) };
            if got == 0 {
                break;
            }
            if message.message == WM_QUIT {
                note_quit();
                quit = true;
                break;
            }
            // Modeless About dialog: route its messages through the
            // dialog manager (Tab/Enter/Esc, default button) exactly
            // like the Settings nested pump does. Esc can destroy the
            // window synchronously inside the call; the TLS handle is
            // re-read per message, so `continue` stays safe.
            let about_hwnd = crate::about::active_hwnd();
            if !about_hwnd.is_null()
                && crate::about::owns(message.hwnd)
                && unsafe { IsDialogMessageW(about_hwnd, &message) } != 0
            {
                continue;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        // Quit already requested during this drain (e.g. WM_CLOSE +
        // PostQuitMessage dispatched right after a queued Settings menu
        // event): do NOT apply anything — opening Settings now would run
        // its nested pump against a quit that was already consumed from
        // the main queue, blocking forever. Queued jobs are dropped by
        // the cleanup reclaim in `run`.
        if quit || quit_requested() {
            return Ok(());
        }

        // Apply queued events FIFO (may open Settings -> nested pump may
        // enqueue more and may set the quit flag; both are re-checked).
        while let Some(event) = pop_front() {
            if app.apply_event(event) {
                quit = true;
                break;
            }
            if quit_requested() {
                // WM_QUIT was consumed by the Settings nested pump while
                // applying this event; stop applying further events.
                quit = true;
                break;
            }
        }
        if quit || quit_requested() {
            return Ok(());
        }

        // Scheduler poll after events: Toggle-OFF at the deadline
        // suppresses the pulse; Toggle-ON already pulsed inside
        // set_enabled and poll finds only the future deadline.
        app.poll_scheduler();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{IpcRequest, IpcResponse};
    use crate::json::Json;
    use std::sync::mpsc;

    /// Build one status job on a fresh reply channel.
    fn status_job() -> (IpcJob, mpsc::Receiver<IpcResponse>) {
        let (reply_tx, reply_rx) = mpsc::channel::<IpcResponse>();
        (
            IpcJob {
                request: IpcRequest {
                    schema: "jiggler.ipc.v1".to_owned(),
                    id: "t-1".to_owned(),
                    command: "status".to_owned(),
                    args: Json::obj(Vec::new()),
                },
                reply_tx,
                deadline: Instant::now() + std::time::Duration::from_secs(5),
            },
            reply_rx,
        )
    }

    /// Closed-gate reclaim (no OS window involved, hence race-free under
    /// parallel tests): after `close()`, `ipc` drops the job in-sink and
    /// the reply channel disconnects (SendFailed semantics) — deterministically,
    /// with no reliance on a destroyed HWND value that the OS could reuse
    /// for another test's window.
    #[test]
    fn ipc_after_close_reclaims_job_and_disconnects() {
        let sink = HwndSink::new(std::ptr::null_mut());
        sink.close();
        let (job, reply_rx) = status_job();
        sink.ipc(job);
        assert!(reply_rx.recv().is_err());
    }

    /// Live-window delivery: a job posted to a real hidden window is
    /// dispatched by this thread's pump into the TLS queue (wndproc
    /// reclaim), and popping+dropping it disconnects the reply channel.
    /// The window is destroyed only AFTER posting completes — no post
    /// ever targets a destroyed/reused handle value.
    #[test]
    fn ipc_to_live_window_dispatches_then_drops() {
        let hwnd = create_hidden_window().unwrap();
        let sink = HwndSink::new(hwnd);
        let (job, reply_rx) = status_job();
        sink.ipc(job);
        // Pump this thread's queue until the wndproc enqueues the job.
        let mut message = MSG::default();
        for _ in 0..100 {
            let got = unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) };
            if got == 0 {
                break;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        match pop_front() {
            Some(UiEvent::Ipc(job)) => drop(job),
            _ => panic!("expected the posted job in the TLS queue"),
        }
        assert!(reply_rx.recv().is_err());
        destroy_window(hwnd);
    }

    /// Hotkey forwarding to a null HWND is a no-op drop (no panic).
    #[test]
    fn hotkey_to_null_hwnd_is_a_silent_drop() {
        let sink = HwndSink::new(std::ptr::null_mut());
        sink.hotkey(HotkeyToken::from_epoch(7));
    }
}
