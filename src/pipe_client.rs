//! Named-pipe IPC client transport (split from ipc.rs; design section 2.1).
//!
//! Synchronous connect/send/receive on a short-lived CLI process only;
//! the tray-side server lives in pipe_server.rs.

use crate::ipc::{
    read_frame, write_frame, FrameError, IpcRequest, IpcResponse, IPC_SCHEMA, MAX_REQUEST_LEN,
    MAX_RESPONSE_LEN, PIPE_NAME,
};
use crate::json::Json;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Client-side transport failure with a stable machine code.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportError {
    /// Stable code from §4.3 (e.g. `tray_not_running`, `ipc_timeout`).
    pub code: String,
    /// Human message.
    pub message: String,
    /// Machine-usable extras (e.g. `windows_error`).
    pub details: Json,
}

impl TransportError {
    /// Build a transport error with empty details.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Json::obj(Vec::new()),
        }
    }

    /// Attach a Windows error code detail.
    pub fn with_windows_error(mut self, code: u32) -> Self {
        self.details["windows_error"] = Json::from(code);
        self
    }
}

/// One synchronous request/response round trip. Implemented by the real
/// named-pipe client and by in-memory fakes in tests (mirrors the
/// `HotkeyRegistrar` fake pattern).
pub trait IpcTransport: Send + Sync {
    /// Send `request` and await its response within `timeout` overall.
    fn request(
        &self,
        request: &IpcRequest,
        timeout: Duration,
    ) -> Result<IpcResponse, TransportError>;
}

/// Production client over `\\.\pipe\Local\Jiggler`.
#[derive(Debug, Clone)]
pub struct PipeTransport {
    /// Pipe path; injectable only so tests can reason about classification.
    pub pipe_name: String,
}

impl Default for PipeTransport {
    /// Default transport aimed at the session pipe.
    fn default() -> Self {
        Self {
            pipe_name: PIPE_NAME.to_owned(),
        }
    }
}

/// Pure classification of a `CreateFileW`/`WaitNamedPipeW` failure code,
/// extracted so the connect retry policy is unit-testable without pipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectOutcome {
    /// `ERROR_FILE_NOT_FOUND` (2): no instance → tray not running.
    NotRunning,
    /// `ERROR_ACCESS_DENIED` (5): foreign object owns the name.
    AccessDenied,
    /// `ERROR_PIPE_BUSY` (231): all instances taken; wait and retry.
    BusyRetry,
    /// Anything else: fatal `ipc_error`.
    Fatal,
}

/// Map a Windows error code from pipe connect to its handling (§2.6).
pub fn classify_connect_error(error: u32) -> ConnectOutcome {
    match error {
        2 => ConnectOutcome::NotRunning,
        5 => ConnectOutcome::AccessDenied,
        231 => ConnectOutcome::BusyRetry,
        _ => ConnectOutcome::Fatal,
    }
}

impl PipeTransport {
    /// Connect with busy-retry until the deadline; returns the client file.
    fn connect(&self, deadline: Instant) -> Result<File, TransportError> {
        use windows_sys::Win32::Foundation::{GetLastError, GENERIC_READ, GENERIC_WRITE};
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

        let name = crate::platform::to_wide(&self.pipe_name);
        loop {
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
                // SAFETY: CreateFileW returned a valid owned handle.
                return Ok(unsafe { File::from_raw_handle(handle as _) });
            }
            let error = unsafe { GetLastError() };
            match classify_connect_error(error) {
                // ERROR_FILE_NOT_FOUND: no instance → tray is not running.
                ConnectOutcome::NotRunning => {
                    return Err(TransportError::new(
                        "tray_not_running",
                        "Jiggler tray is not running (no IPC pipe found in this session). \
                         Start the tray app first.",
                    ));
                }
                // ERROR_ACCESS_DENIED: a foreign object owns the name.
                ConnectOutcome::AccessDenied => {
                    return Err(TransportError::new(
                        "ipc_access_denied",
                        "Access to the Jiggler IPC pipe was denied.",
                    )
                    .with_windows_error(error));
                }
                // ERROR_PIPE_BUSY: all instances taken; wait and retry.
                ConnectOutcome::BusyRetry => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(TransportError::new(
                            "ipc_busy",
                            "All Jiggler IPC pipe instances are busy.",
                        ));
                    }
                    let wait_ms = u32::try_from(
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(50))
                            .as_millis(),
                    )
                    .unwrap_or(50);
                    let waited = unsafe { WaitNamedPipeW(name.as_ptr(), wait_ms) };
                    if waited == 0 {
                        let wait_error = unsafe { GetLastError() };
                        if classify_connect_error(wait_error) == ConnectOutcome::NotRunning {
                            return Err(TransportError::new(
                                "tray_not_running",
                                "Jiggler tray is not running (no IPC pipe found in this session). \
                                 Start the tray app first.",
                            ));
                        }
                        if classify_connect_error(wait_error) != ConnectOutcome::BusyRetry
                            && Instant::now() >= deadline
                        {
                            return Err(TransportError::new(
                                "ipc_busy",
                                "All Jiggler IPC pipe instances are busy.",
                            )
                            .with_windows_error(wait_error));
                        }
                    }
                }
                ConnectOutcome::Fatal => {
                    return Err(TransportError::new(
                        "ipc_error",
                        format!(
                            "Could not connect to the Jiggler IPC pipe (Windows error {error})."
                        ),
                    )
                    .with_windows_error(error));
                }
            }
        }
    }
}

impl IpcTransport for PipeTransport {
    /// One request/response per connection. The synchronous read runs on a
    /// reader thread behind `recv_timeout` because `ReadFile` itself cannot
    /// be timed out portably; on timeout this process exits and the blocked
    /// thread dies with it.
    fn request(
        &self,
        request: &IpcRequest,
        timeout: Duration,
    ) -> Result<IpcResponse, TransportError> {
        let deadline = Instant::now() + timeout;
        // Hand-rolled encoding is infallible (no float/error paths).
        let payload = request.to_json().encode().into_bytes();
        if payload.len() > MAX_REQUEST_LEN as usize {
            return Err(TransportError::new(
                "ipc_error",
                "Request exceeds the 64 KiB IPC limit.",
            ));
        }
        let mut writer = self.connect(deadline)?;
        let mut reader = writer.try_clone().map_err(|error| {
            TransportError::new(
                "ipc_disconnected",
                format!("IPC pipe disconnected: {error}"),
            )
        })?;
        let (result_tx, result_rx) = mpsc::channel::<Result<Vec<u8>, FrameError>>();
        std::thread::spawn(move || {
            let _ = result_tx.send(read_frame(&mut reader, MAX_RESPONSE_LEN));
        });
        write_frame(&mut writer, &payload).map_err(|error| {
            TransportError::new(
                "ipc_disconnected",
                format!("IPC pipe disconnected: {error}"),
            )
        })?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let bytes = match result_rx.recv_timeout(remaining) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(FrameError::Oversized { .. })) => {
                return Err(TransportError::new(
                    "malformed_response",
                    "Jiggler tray sent an oversized IPC response.",
                ));
            }
            Ok(Err(_)) => {
                return Err(TransportError::new(
                    "ipc_disconnected",
                    "Jiggler tray closed the IPC connection without a response.",
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(TransportError::new(
                    "ipc_timeout",
                    "Timed out waiting for the Jiggler tray to respond.",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(TransportError::new(
                    "ipc_disconnected",
                    "Jiggler tray closed the IPC connection without a response.",
                ));
            }
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            TransportError::new("malformed_response", "Jiggler tray sent invalid UTF-8.")
        })?;
        let response = Json::parse(text)
            .ok()
            .and_then(|value| IpcResponse::from_json(&value))
            .ok_or_else(|| {
                TransportError::new(
                    "malformed_response",
                    "Jiggler tray sent a malformed response.",
                )
            })?;
        if response.schema != IPC_SCHEMA {
            return Err(TransportError::new(
                "protocol_mismatch",
                "Jiggler tray spoke an unknown IPC protocol version.",
            ));
        }
        if response.id != request.id {
            return Err(TransportError::new(
                "malformed_response",
                "Jiggler tray response id did not match the request.",
            ));
        }
        Ok(response)
    }
}
