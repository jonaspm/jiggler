//! Named-pipe IPC server: accept loop, owner-only DACL pipe instances,
//! per-connection serving threads (split from ipc.rs; design section 2.1).
//!
//! The accept thread never touches App state: it forwards IpcJob values to
//! the UI thread via the injected UiSink/proxy wrap and waits on the reply
//! channel. Connections are capped at MAX_PIPE_INSTANCES (4).

use crate::ipc::{
    read_frame, write_frame, IpcError, IpcJob, IpcRequest, IpcResponse, IPC_SCHEMA,
    KNOWN_WIRE_COMMANDS, MAX_PIPE_INSTANCES, MAX_REQUEST_LEN, MAX_RESPONSE_LEN, PIPE_NAME,
};
use crate::json::Json;
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `PIPE_ACCESS_DUPLEX` (0x3). windows-sys 0.61 does not expose a named
/// constant for the open-mode access mask, so the documented value is used.
const PIPE_ACCESS_DUPLEX: u32 = 0x3;
/// `ERROR_PIPE_CONNECTED`: `ConnectNamedPipe` may report this when a client
/// connected between `CreateNamedPipeW` and the connect call.
const ERROR_PIPE_CONNECTED: u32 = 535;

pub(crate) fn free_security_descriptor(descriptor: *mut std::ffi::c_void) {
    if !descriptor.is_null() {
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(descriptor);
        }
    }
}

/// Set once the DACL-fallback warning has been emitted (once per process).
static DACL_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Owner-only DACL SDDL naming one explicit user SID.
///
/// `CO` (creator-owner) does not authorize pipe clients here: a pipe built
/// with `D:P(A;;GA;;;CO)` denied its own creator's `CreateFileW` with
/// ERROR_ACCESS_DENIED in isolated repro, while the explicit SID allowed it.
pub(crate) fn owner_only_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{user_sid})")
}

/// Current token user SID as a string (`S-1-5-...`), or `None` on any failure.
pub(crate) fn current_user_sid_string() -> Option<String> {
    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let copied = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if copied == 0 {
            return None;
        }
        let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
        let mut sid_string: PWSTR = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_string) == 0 || sid_string.is_null() {
            return None;
        }
        let mut units = Vec::new();
        let mut cursor = sid_string;
        while *cursor != 0 {
            units.push(*cursor);
            cursor = cursor.add(1);
        }
        LocalFree(sid_string.cast());
        String::from_utf16(&units).ok()
    }
}

/// Cached owner-only SDDL as a wide string, resolved once per process.
/// `None` (resolution failed) is also cached: retrying token/SID queries
/// per instance cannot succeed more often within one logon session, and
/// the DACL fallback warning already records the failure once.
fn cached_owner_sddl_wide() -> Option<&'static Vec<u16>> {
    static CACHED: OnceLock<Option<Vec<u16>>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            current_user_sid_string().map(|sid| crate::platform::to_wide(&owner_only_sddl(&sid)))
        })
        .as_ref()
}

/// Create one pipe instance (byte mode, remote clients rejected, ≤4).
/// Returns the raw handle as `usize` so no `HANDLE` typing leaks into tests.
/// When SDDL conversion fails the default DACL is used and the weaker
/// posture is logged exactly once via `log` (reviewer finding 5).
pub(crate) fn create_pipe_instance(log: &dyn Fn(String)) -> Result<usize, String> {
    create_named_pipe_instance(PIPE_NAME, log)
}

/// [`create_pipe_instance`] on an explicit name; tests use a unique name so
/// they never touch the tray's real pipe.
pub(crate) fn create_named_pipe_instance(
    pipe_name: &str,
    log: &dyn Fn(String),
) -> Result<usize, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    let name = crate::platform::to_wide(pipe_name);
    // Owner-only DACL via SDDL naming the current user SID explicitly (see
    // `owner_only_sddl`); otherwise default DACL (the weaker-posture fallback
    // fold: Local\ scope + PID/session check). The SID/SDDL resolution
    // (token query + SID string conversion) is cached per process: the
    // current user never changes during a tray launch, and re-resolving it
    // for every pipe instance was pure overhead. The descriptor itself is
    // still converted per instance (and LocalFree'd after creation), so
    // the security semantics are identical to resolving it every time.
    let sddl = cached_owner_sddl_wide();
    let mut descriptor: *mut std::ffi::c_void = std::ptr::null_mut();
    let converted = match &sddl {
        Some(sddl) => unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        },
        None => 0,
    };
    let (attributes, have_dacl) = if converted != 0 && !descriptor.is_null() {
        (
            SECURITY_ATTRIBUTES {
                nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
            true,
        )
    } else {
        if !DACL_FALLBACK_WARNED.swap(true, Ordering::AcqRel) {
            log("IPC owner-only DACL unavailable; using default DACL \
                 (Local\\ scope + client PID/session check still apply)"
                .to_owned());
        }
        (SECURITY_ATTRIBUTES::default(), false)
    };
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            mode,
            MAX_PIPE_INSTANCES,
            65_536,
            65_536,
            0,
            if have_dacl {
                &raw const attributes
            } else {
                std::ptr::null()
            },
        )
    };
    if have_dacl {
        free_security_descriptor(descriptor);
    }
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        let error = unsafe { GetLastError() };
        return Err(format!(
            "Could not create IPC pipe (Windows error {error}){}",
            if have_dacl {
                ""
            } else {
                "; owner-only DACL unavailable, using default DACL"
            }
        ));
    }
    Ok(handle as usize)
}

/// Cheap defense-in-depth: accept only same-session clients with a real PID.
/// Fails closed when the client's PID/session cannot be established; only
/// our own session lookup failing is permissive (and logged), since there
/// is then nothing trustworthy to compare against.
pub(crate) fn client_allowed(handle: usize, log: &dyn Fn(String)) -> bool {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut client_pid: u32 = 0;
    let ok = unsafe { GetNamedPipeClientProcessId(handle as HANDLE, &mut client_pid) };
    if ok == 0 || client_pid == 0 {
        return false;
    }
    let mut client_session: u32 = 0;
    let mut own_session: u32 = 0;
    let client_known = unsafe { ProcessIdToSessionId(client_pid, &mut client_session) } != 0;
    if !client_known {
        log(format!(
            "IPC client session lookup failed for pid {client_pid}; rejecting"
        ));
        return false;
    }
    let own_known = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session) } != 0;
    if !own_known {
        log("IPC own session lookup failed; cannot verify client session".to_owned());
        return true;
    }
    client_session == own_session
}

/// Wake a blocked accept loop with a dummy connection (best effort).
pub(crate) fn wake_accept_loop() {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};

    let name = crate::platform::to_wide(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        unsafe { CloseHandle(handle) };
    } else {
        let _ = unsafe { GetLastError() };
    }
}

/// Bounded connection-slot accounting for the accept loop.
///
/// Replaces the old `AtomicUsize` counter + 10 ms saturation poll: when
/// `MAX_PIPE_INSTANCES - 1` connections are active and one instance is
/// pending (pipe full), the accept thread now BLOCKS on a condvar until a
/// connection thread releases its slot (signalled in `release`) or the
/// server closes. Zero wakeups while saturated, identical cap semantics
/// (excess clients still get `ERROR_PIPE_BUSY` -> `ipc_busy`).
pub(crate) struct ConnSlots {
    state: Mutex<ConnSlotState>,
    freed: Condvar,
}

/// Mutable slot state: active connection count plus a close flag so
/// shutdown wakes a saturated accept thread immediately.
#[derive(Debug)]
struct ConnSlotState {
    active: usize,
    closed: bool,
}

impl ConnSlots {
    /// Start with no active connections.
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(ConnSlotState {
                active: 0,
                closed: false,
            }),
            freed: Condvar::new(),
        }
    }

    /// Lock without panicking on poisoning (poisoned slot state is still
    /// usable counts; losing IPC bookkeeping must never wedge the tray).
    fn lock(&self) -> std::sync::MutexGuard<'_, ConnSlotState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Try to take one serving slot (cap `MAX_PIPE_INSTANCES`).
    pub(crate) fn try_acquire(&self) -> bool {
        let mut state = self.lock();
        if state.active < MAX_PIPE_INSTANCES as usize {
            state.active += 1;
            true
        } else {
            false
        }
    }

    /// Return one serving slot and wake the accept thread if it is
    /// blocked waiting for capacity.
    pub(crate) fn release(&self) {
        let mut state = self.lock();
        state.active = state.active.saturating_sub(1);
        drop(state);
        self.freed.notify_one();
    }

    /// Wake any waiter permanently (shutdown path; paired with the
    /// shutdown flag check in `next_instance`).
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.freed.notify_all();
    }

    /// Block until capacity allows creating the next pending instance
    /// (`active < MAX_PIPE_INSTANCES - 1`), the slots are closed, or
    /// shutdown is set. Returns false when no instance may be created.
    pub(crate) fn wait_for_capacity(&self, shutdown: &AtomicBool) -> bool {
        let mut state = self.lock();
        loop {
            if state.closed || shutdown.load(Ordering::Acquire) {
                return false;
            }
            if state.active < (MAX_PIPE_INSTANCES - 1) as usize {
                return true;
            }
            // Poison-tolerant wait: on poisoning the guard still holds
            // usable state; continue the predicate loop with it.
            state = self
                .freed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Owner of the `jiggler-ipc` accept thread. Shutting down sets the flag,
/// wakes `ConnectNamedPipe` with a dummy client, and joins (bounded).
pub struct IpcServer {
    shutdown: Arc<AtomicBool>,
    slots: Arc<ConnSlots>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl IpcServer {
    /// Spawn the accept thread. Jobs are forwarded to the UI thread via
    /// `sink`; `busy` is the Settings-modal pre-check flag; `log` receives
    /// one coalesced diagnostic line per failure (never panics, never
    /// blocks UI).
    pub(crate) fn spawn(
        sink: Arc<dyn crate::msg_loop::UiSink>,
        busy: Arc<AtomicBool>,
        log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        // Create the first instance synchronously so a drained pipe name or
        // DACL failure is reported to the caller (which logs and continues
        // without IPC) instead of dying silently on the accept thread.
        let first = create_pipe_instance(&*log).inspect_err(|error| {
            log(error.clone());
        })?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let slots = Arc::new(ConnSlots::new());
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_slots = Arc::clone(&slots);
        let thread_log = Arc::clone(&log);
        let spawned = std::thread::Builder::new()
            .name("jiggler-ipc".to_owned())
            .spawn(move || {
                accept_loop(first, sink, busy, thread_log, thread_shutdown, thread_slots)
            });
        let worker = match spawned {
            Ok(worker) => worker,
            Err(error) => {
                // The closure owns `first` only once spawned; on failure it
                // is dropped with the builder, so close the handle here or
                // the pipe instance leaks for the life of the process.
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(
                        first as windows_sys::Win32::Foundation::HANDLE,
                    );
                }
                return Err(format!("Could not start the IPC thread: {error}"));
            }
        };
        Ok(Self {
            shutdown,
            slots,
            worker: Some(worker),
        })
    }

    /// Stop accepting, wake the blocked connect, and join with a bound.
    /// A wedged accept thread is detached rather than stalling tray exit.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Wake a saturated accept thread blocked on the slot condvar, and
        // a normally-blocked one in ConnectNamedPipe via a dummy client.
        self.slots.close();
        wake_accept_loop();
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                wake_accept_loop();
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

/// Wait until a new pending pipe instance may be created without exceeding
/// the OS instance cap. Instances in existence = active-serving + 1 pending,
/// so creation is gated at `MAX_PIPE_INSTANCES - 1` active connections:
/// with 3 active + 1 pending the pipe is full, and further clients receive
/// `ERROR_PIPE_BUSY` (→ `WaitNamedPipe` → `ipc_busy` exit 6) instead of
/// connecting to a doomed instance. Creation failures are retried forever
/// (transient resource pressure must not kill IPC until restart).
pub(crate) fn next_instance(
    log: &dyn Fn(String),
    shutdown: &AtomicBool,
    slots: &ConnSlots,
) -> Option<usize> {
    while !shutdown.load(Ordering::Acquire) {
        // Blocking wait (no polling): wakes when a connection thread
        // releases its slot or the server shuts down (see ConnSlots).
        if !slots.wait_for_capacity(shutdown) {
            return None;
        }
        match create_pipe_instance(log) {
            Ok(handle) => return Some(handle),
            Err(error) => {
                // Error-path backoff only (transient resource pressure);
                // this is not the steady-state saturation path.
                log(format!("IPC pipe creation failed, retrying: {error}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    None
}

/// Accept loop: one outstanding pipe instance at a time, each connection
/// served on its own bounded thread so a wedged client cannot starve others.
#[allow(clippy::too_many_arguments)]
pub(crate) fn accept_loop(
    first: usize,
    sink: Arc<dyn crate::msg_loop::UiSink>,
    busy: Arc<AtomicBool>,
    log: Arc<dyn Fn(String) + Send + Sync>,
    shutdown: Arc<AtomicBool>,
    slots: Arc<ConnSlots>,
) {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::Pipes::ConnectNamedPipe;

    let mut instance = first;
    loop {
        if shutdown.load(Ordering::Acquire) {
            unsafe { CloseHandle(instance as HANDLE) };
            return;
        }
        let connected = unsafe { ConnectNamedPipe(instance as HANDLE, std::ptr::null_mut()) };
        if connected == 0 {
            let error = unsafe { GetLastError() };
            // ERROR_PIPE_CONNECTED: client raced us; treat as connected.
            if error != ERROR_PIPE_CONNECTED {
                unsafe { CloseHandle(instance as HANDLE) };
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                log(format!(
                    "IPC ConnectNamedPipe failed (Windows error {error}); retrying"
                ));
                std::thread::sleep(Duration::from_millis(50));
                match next_instance(&*log, &shutdown, &slots) {
                    Some(next) => {
                        instance = next;
                        continue;
                    }
                    None => return,
                }
            }
        }
        if shutdown.load(Ordering::Acquire) {
            unsafe { CloseHandle(instance as HANDLE) };
            return;
        }
        // Bound concurrency. Excess (>cap) connections cannot normally reach
        // here — gating in `next_instance` means no pending instance exists
        // at cap, so the OS answers `ERROR_PIPE_BUSY` first — but keep the
        // slot acquisition as defense against races.
        let allowed = client_allowed(instance, &*log);
        let serve = allowed && slots.try_acquire();
        if serve {
            let conn_sink = Arc::clone(&sink);
            let conn_busy = Arc::clone(&busy);
            let conn_log = Arc::clone(&log);
            let conn_slots = Arc::clone(&slots);
            let handle = instance;
            let spawned = std::thread::Builder::new()
                .name("jiggler-ipc-conn".to_owned())
                .spawn(move || {
                    serve_connection(handle, conn_sink, conn_busy, conn_log);
                    // Release wakes a saturated accept thread immediately.
                    conn_slots.release();
                });
            if spawned.is_err() {
                slots.release();
                unsafe { CloseHandle(instance as HANDLE) };
            }
        } else {
            log("IPC connection rejected (busy or foreign client)".to_owned());
            unsafe { CloseHandle(instance as HANDLE) };
        }
        match next_instance(&*log, &shutdown, &slots) {
            Some(next) => instance = next,
            None => return,
        }
    }
}

/// Serve one connection: read one request, apply the busy pre-check, forward
/// to the UI thread, write the framed reply, then close.
pub(crate) fn serve_connection(
    handle: usize,
    sink: Arc<dyn crate::msg_loop::UiSink>,
    busy: Arc<AtomicBool>,
    log: Arc<dyn Fn(String) + Send + Sync>,
) {
    use windows_sys::Win32::Foundation::HANDLE;

    // SAFETY: the handle came from CreateNamedPipeW and is owned solely here.
    let mut file = unsafe { File::from_raw_handle(handle as HANDLE as _) };
    let payload = match read_frame(&mut file, MAX_REQUEST_LEN) {
        Ok(payload) => payload,
        Err(error) => {
            log(format!("IPC request frame rejected: {error}"));
            return;
        }
    };
    // Pure seam (unit-tested without pipes): parsing, schema/command
    // validation, the busy pre-check, and dispatch. On reply timeout the
    // seam yields a framed `ipc_timeout` response instead of a silent
    // close, so clients with budgets >30 s still see the right code.
    let dispatch = |job: IpcJob, reply_rx: mpsc::Receiver<IpcResponse>| {
        let remaining = job.deadline.saturating_duration_since(Instant::now());
        // PostMessage failure drops the job inside the sink, which drops
        // the reply channel: the recv below then reports Disconnected,
        // mapping to the same SendFailed outcome as the old proxy error.
        sink.ipc(job);
        match reply_rx.recv_timeout(remaining) {
            Ok(response) => Ok(response),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(DispatchError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DispatchError::SendFailed),
        }
    };
    if let Some(response) = process_request_payload(&payload, &busy, &dispatch) {
        let _ = write_reply(&mut file, &response);
    }
}

/// How dispatching a job to the UI thread can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    /// Event loop gone / reply channel dropped without a reply.
    SendFailed,
    /// No reply within the job budget.
    Timeout,
}

/// Pure per-request seam over raw payload bytes: UTF-8/JSON parse, schema
/// and command validation, Settings-modal busy pre-check, and dispatch via
/// the injected closure. Returns the response to frame, or `None` to close
/// silently (send failure only — timeouts produce an `ipc_timeout` reply).
/// Extracted so every branch is unit-testable without real pipes/sessions.
pub(crate) fn process_request_payload(
    payload: &[u8],
    busy: &AtomicBool,
    dispatch: &dyn Fn(IpcJob, mpsc::Receiver<IpcResponse>) -> Result<IpcResponse, DispatchError>,
) -> Option<IpcResponse> {
    let text = match std::str::from_utf8(payload) {
        Ok(text) => text,
        Err(_) => {
            return Some(IpcResponse::err(
                "",
                IpcError::new("malformed_request", "Request was not valid UTF-8."),
            ));
        }
    };
    let request: IpcRequest = match Json::parse(text)
        .ok()
        .and_then(|value| IpcRequest::from_json(&value))
    {
        Some(request) => request,
        None => {
            return Some(IpcResponse::err(
                "",
                IpcError::new("malformed_request", "Request was not valid JSON."),
            ));
        }
    };
    let id = request.id.clone();
    if request.schema != IPC_SCHEMA {
        return Some(IpcResponse::err(
            id,
            IpcError::new("protocol_mismatch", "Request schema is not jiggler.ipc.v1."),
        ));
    }
    if !KNOWN_WIRE_COMMANDS.contains(&request.command.as_str()) {
        return Some(IpcResponse::err(
            id,
            IpcError::new("unknown_command", "Unknown IPC command."),
        ));
    }
    // Settings modal pre-check: no UI hop, no queueing (§2.4).
    if busy.load(Ordering::Acquire) {
        return Some(IpcResponse::err(
            id,
            IpcError::new("busy", "Settings dialog is open.").with_details(Json::obj(vec![(
                "reason".to_owned(),
                Json::from("settings_open"),
            )])),
        ));
    }
    let budget_ms = request
        .args
        .get("timeout_ms")
        .and_then(Json::as_u64)
        .filter(|value| (100..=60_000).contains(value))
        .unwrap_or(5_000)
        .min(30_000);
    let deadline = Instant::now() + Duration::from_millis(budget_ms);
    let (reply_tx, reply_rx) = mpsc::channel::<IpcResponse>();
    let job = IpcJob {
        request,
        reply_tx,
        deadline,
    };
    match dispatch(job, reply_rx) {
        Ok(response) => Some(response),
        Err(DispatchError::Timeout) => Some(IpcResponse::err(
            id,
            IpcError::new(
                "ipc_timeout",
                "Timed out waiting for the Jiggler tray to respond.",
            ),
        )),
        Err(DispatchError::SendFailed) => None,
    }
}

/// Serialize and frame a response. An oversized payload first loses
/// `log_tail` lines (front-first, then per-line truncation) per §3.3 —
/// size is never an error for diagnostics-shaped payloads. Only a payload
/// still oversized after truncation falls back to a small error frame.
pub(crate) fn write_reply(writer: &mut impl Write, response: &IpcResponse) -> io::Result<()> {
    let payload = serialize_response_bounded(response);
    write_frame(writer, &payload)
}

/// Serialize `response`, truncating `data.log_tail` until within bounds.
pub(crate) fn serialize_response_bounded(response: &IpcResponse) -> Vec<u8> {
    // Hand-rolled encoding is infallible; the literal fallback of the
    // serde era is unreachable and therefore dropped.
    let encode = |value: &IpcResponse| -> Vec<u8> { value.to_json().encode().into_bytes() };
    let mut payload = encode(response);
    if payload.len() <= MAX_RESPONSE_LEN as usize {
        return payload;
    }
    // Work on the extracted lines vec (owned), re-inserting per encode, to
    // avoid holding a mutable borrow of `shrunk` across serialization.
    let mut shrunk = response.clone();
    let mut lines: Vec<Json> = shrunk
        .data
        .get_mut("log_tail")
        .and_then(Json::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let reencode = |shrunk: &mut IpcResponse, lines: &[Json]| -> Vec<u8> {
        shrunk.data["log_tail"] = Json::Arr(lines.to_vec());
        encode(shrunk)
    };
    while payload.len() > MAX_RESPONSE_LEN as usize && !lines.is_empty() {
        lines.remove(0);
        payload = reencode(&mut shrunk, &lines);
    }
    // Still oversized: truncate remaining lines character-wise.
    while payload.len() > MAX_RESPONSE_LEN as usize {
        let Some(last) = lines.last_mut() else { break };
        let Some(text) = last.as_str() else { break };
        if text.is_empty() {
            lines.pop();
        } else {
            let mut end = text.len() / 2;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            *last = Json::from(text[..end].to_owned());
        }
        payload = reencode(&mut shrunk, &lines);
    }
    if payload.len() > MAX_RESPONSE_LEN as usize {
        let fallback = IpcResponse::err(
            response.id.clone(),
            IpcError::new("internal_error", "Response exceeded the IPC size limit."),
        );
        payload = encode(&fallback);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saturation blocks until a release (Addendum A: condvar, no polling):
    /// filled slots keep `wait_for_capacity` blocked; one release wakes it
    /// exactly once; close wakes it with a refusal.
    #[test]
    fn slots_block_at_saturation_and_wake_on_release() {
        let slots = Arc::new(ConnSlots::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        // Fill to the creation gate (MAX-1 active + 1 pending = full pipe).
        for _ in 0..(MAX_PIPE_INSTANCES - 1) {
            assert!(slots.try_acquire());
        }
        let waiter_slots = Arc::clone(&slots);
        let waiter_shutdown = Arc::clone(&shutdown);
        let (done_tx, done_rx) = mpsc::channel::<bool>();
        let waiter = std::thread::spawn(move || {
            let _ = done_tx.send(waiter_slots.wait_for_capacity(&waiter_shutdown));
        });
        // Still blocked after a grace period (no timed wakeup returns early).
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        slots.release();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        waiter.join().unwrap();

        // Close refuses any further capacity wait.
        slots.close();
        assert!(!slots.wait_for_capacity(&shutdown));
    }
}
