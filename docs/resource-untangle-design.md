# Resource untangle + hand-rolled Win32 loop — design

Status: design for lead-developer. No code in this doc.
Baseline commit: `a7333dc` (agent CLI over named-pipe IPC). Existing prior art: `docs/cli-design.md` (schema/exit-code spec — behavior pinned there survives unless §3 says break).

Verdict labels: **MEASURED** = observed this session in code/git/exe. **ESTIMATE** = reasoned magnitude, unverified until Step 0/1 linker MAP.

---

## 1. Current-state evidence

### 1.1 Size (MEASURED)

| Item | Value |
|---|---|
| Release exe `target\x86_64-pc-windows-msvc\release\jiggler.exe` | **1,260,032 B** |
| `src/*.rs` total | 9,406 lines / 342,848 B (14 files) |
| `cli.rs` | 2,382 lines — parser + envelope/render + transport dispatch + offline diagnostics + console attach + help + ~430 lines tests |
| `ipc.rs` | 2,015 lines — wire types + patch executor + framing + pipe client + pipe server/security + log tail + ~600 lines tests |
| `settings.rs` | 1,377 lines — native dialog, nested pump, capture subclass; only winit/muda coupling is `intercept_menu_event(&MenuEvent)` (settings.rs:214) |
| `app.rs` | 676 lines, of which winit surface is ~120 lines (imports app.rs:22-29, `run()` proxy wiring :108-186, `ApplicationHandler` impl :623-676, `parent_hwnd` via winit handle :586-597); rest is state machine worth keeping verbatim |
| `hotkey_thread.rs` | 932 lines; winit coupling = 2 generic params (`proxy: EventLoopProxy<T>` :182, :452) |
| `tray.rs` | 288 lines, but pulls muda (see below) |

Direct deps (Cargo.toml): `serde` (derive), `serde_json`, `toml` (parse+display+serde), `tray-icon 0.26.1`, `windows-sys 0.61.2`, `winit 0.30.13`. Release profile already: `strip=true, lto="thin", codegen-units=1, panic="abort"` (Cargo.toml:48-52). `.cargo/config.toml`: `target-feature=+crt-static` — preserve.

### 1.2 Dependency tree contributors (tree MEASURED; exe bytes ESTIMATE)

| Crate subtree | Why pulled in | Est. stripped exe share |
|---|---|---|
| `winit 0.30.13` + `windows-sys 0.52` (duplicate!), `cursor-icon`, `raw-window-handle`, `smol_str`, `tracing`, `unicode-segmentation`, `dpi`, `bitflags` | Hidden window + event loop only (`EventLoop::with_user_event`, `Window` hidden `skip_taskbar`, `ControlFlow::WaitUntil`) | 150–280 KB |
| `tray-icon 0.26.1` + `muda 0.21.2` + `crossbeam-channel/utils`, `dpi`, `keyboard-types`, `thiserror`, `once_cell` | `Shell_NotifyIcon` + context menu (tray.rs whole file) | 90–180 KB |
| `serde_json 1.0.157` + `zmij` (float fmt), `itoa`, `memchr` | All JSON encode/decode; floats never emitted (every number is int/bool/string) | 60–110 KB |
| `toml 1.2.2` + `toml_parser`, `toml_writer`, `toml_datetime`, `serde_spanned`, `winnow` | 4-field config file (config.rs) | 50–90 KB |
| `serde` + `serde_core` + `serde_derive` (proc-macro, compile-time only) | Derives on Config/IpcRequest/IpcResponse/IpcError/CliEnvelope; manual impls on Hotkey | 10–30 KB runtime |
| `windows-sys 0.61.2` | Bindings; only referenced APIs link. Keep. | small; grows slightly with §2 features |

Target after §3: **~700–900 KB** (ESTIMATE, −30–45%). windows-sys bindings cost disk/build time, not exe bytes beyond imported functions.

### 1.3 Thread inventory (MEASURED by reading code)

| Thread | Created | Blocks on (idle) | Idle wakeups |
|---|---|---|---|
| Main/UI | process entry | winit loop: message wait with `WaitUntil(deadline)` when ON, plain wait when OFF (app.rs:667-675) | 0 OFF; 1 per pulse when ON (by design) |
| `jiggler-hotkey` | hotkey_thread.rs:198 | `GetMessageW` (:472) | 0 |
| `jiggler-ipc` accept | ipc.rs:1066 | `ConnectNamedPipe` sync (:1166) | 0 normally. Sleeps only on error paths: 10 ms poll when 3 instances active (ipc.rs:1139), 50 ms retry after create/connect failure (:1135, :1178), 10 ms shutdown join loop (:1107) |
| `jiggler-ipc-conn` ×≤4 | ipc.rs:1212, per connection | `ReadFile` in `read_frame`, then `recv_timeout` awaiting UI reply (:1261) | transient only |
| CLI client reader (unnamed) | ipc.rs:764, per CLI request | `ReadFile`; client main thread on `recv_timeout` (:774) | transient only (CLI process exits) |
| muda / tray-icon | — | no dedicated thread found in muda-0.21.2 windows impl (menus shown/TrackPopupMenu on calling UI thread; callback is process-global fn pointer tray.rs:131-142) | 0 |
| winit extras | — | none on Windows observed | — |
| diagnostics, scheduler, input | — | no thread, no timer (mutex-guarded file; pure `poll(Instant)`) | 0 |

Steady state: **3 long-lived threads**. Idle CPU when OFF is already ~0. The redesign's CPU goal is therefore *do not regress* (no polling anywhere new), not "fix polling". Binary/RAM/startup gains come from §3.

### 1.4 Idle wakeup sources (complete list from code read)

1. Scheduler deadline when ON (app.rs:671-674 `WaitUntil`). Interval floor 100 ms (config.rs:64). By design.
2. IPC accept error/saturation sleeps (§1.3). Not idle-steady-state.
3. `wait_for_thread_id` 10 ms poll (hotkey_thread.rs:330). Startup/shutdown only.
4. Settings modal pump (settings.rs:628): `GetMessageW(NULL,…)` blocking. 0.
5. Nothing else. No `WM_TIMER`, no `PeekMessage` spin, no timed `recv_timeout` in steady state (IPC conn `recv_timeout` is bounded by request deadline, only while serving).

### 1.5 Invariant verification against current code

All AGENTS.md invariants verified present at HEAD, none found violated:

| Invariant | Evidence |
|---|---|
| Starts OFF; `Local\Jiggler` mutex before config/UI; second instance silent | app.rs:80-84 (mutex at :81, before load :96) |
| `windows_subsystem="windows"`; fatal → message box (main.rs:20-23); log `%LOCALAPPDATA%\Jiggler\jiggler.log` (app.rs:93) | ✓ |
| Immediate positive pulse on start/resume, alternating, re-anchor to `now` (no catch-up) | scheduler.rs:37-61 |
| Settings: scheduler stopped before dialog (app.rs:317); save validates+persists before apply (settings.rs:748-764 `save_draft` → `save_to` before `session.result=Some`); resume pulse only if previously ON (app.rs:360-365) | ✓ |
| Invalid config untouched, defaults used | config.rs:87-134 (never writes on load) |
| Atomic save: unique sibling temp + `MoveFileExW` REPLACE\|WRITE_THROUGH | config.rs:141-249 |
| Relative `MOUSEEVENTF_MOVE` only; input-desktop check per pulse; non-Default = skip | input.rs:25,46 (AGENTS summary; body verified by outline) |
| Tray label/state before icon/tooltip; **no GUID** | tray.rs:79-96 + comment :46-48. Note: `with_id("jiggler")` sets internal `uID`, not a GUID |
| Hotkey dedicated thread, `RegisterHotKey(NULL,…,MOD_NOREPEAT)` | hotkey_thread.rs:386; `MOD_NOREPEAT` added hotkey.rs:371. Never winit HWND, never `WH_KEYBOARD_LL` ✓ |
| Gate: suspend before Settings, resume only after re-register; stale token dropped | app.rs:307,343,641-643 |
| Registration failure: one log + one warning box, tray keeps working | app.rs:66-73,129-141 |
| No test constructs `Win32Registrar`/calls real register | hotkey_thread.rs:334-399 trait+fake seam; tests use fake/post-fn injection |

AGENTS.md staleness (fix in Step 8, not a violation): line 6 "hidden winit window", line 38-39 "winit's HWND"/`UserEvent::Hotkey`. Also AGENTS omits cli/ipc entirely.

---

## 2. Target architecture

One design. Alternatives rejected inline with reason.

### 2.1 Module split (flat files, following `hotkey.rs`/`hotkey_thread.rs` precedent)

| File | Responsibility | Public seam |
|---|---|---|
| `src/json.rs` **(new)** | JSON value + depth-capped parser + writer/escaper. Replaces `serde_json::Value` everywhere. | `Json` enum, `parse(&str)->Result<Json,String>`, `Json::to_string`, accessors (`get`,`as_str`,`as_bool`,`as_u64`,`as_i64`,`as_object_mut`,`insert`,`push_str`-array ops), builders `obj/u64/i64/s` |
| `src/msg_loop.rs` **(new)** | Hidden window class/wndproc, TLS event queue, `UiEvent`, `UiSink` trait + `HwndSink`, waitable-timer + `MsgWaitForMultipleObjectsEx` loop, tray-callback message constants | `run(hwnd_owner: &mut App) -> Result<(),String>` … see §2.3; `UiSink` used by hotkey/ipc threads |
| `src/app.rs` (rewrite shell, keep body) | `App` state + `set_enabled/toggle/inject/open_settings/handle_ipc_request/handle_settings_set/status_data/settings_get_data` unchanged in logic; `run()` = startup sequence (same order as today app.rs:79-186) then `msg_loop::run(&mut app, hwnd)` | `pub fn run() -> Result<(),String>` (lib.rs re-export unchanged) |
| `src/tray.rs` (rewrite internals) | Raw `Shell_NotifyIconW` (no GUID, `uID=1`), `CreateIconIndirect` from existing `icon_pixels()`, `TrackPopupMenu` context menu, `TaskbarCreated` re-add, `NIM_DELETE` on drop. Pure seams kept: `state_action_label/state_tooltip/icon_pixels/apply_enabled_state` + tests | `TrayIcon::new(hwnd)`, `set_enabled(bool)` (label-state first, then one `NIM_MODIFY`), `on_taskbar_created()`, `show_menu(hwnd, enabled) -> Option<MenuAction>`, `enum MenuAction{Toggle,Settings,Quit}` |
| `src/settings.rs` (surgical) | Dialog unchanged except: `intercept_menu_event(&MenuEvent)` → `intercept_menu_action(MenuAction) -> bool` (settings.rs:214); test at :975-1002 adapted. `open()` signature unchanged; nested pump unchanged (§2.4) | as today |
| `src/hotkey_thread.rs` (surgical) | Drop generic `<T>`/proxy/wrap (:181-185, :451-453). `spawn(sink: Arc<dyn UiSink>, gate)`. Worker: `sink.hotkey(token)` on `WM_HOTKEY`. Gate, `RequestServicer`, `Win32Registrar`, apply/timeout logic untouched | `HotkeyController::spawn(Arc<dyn UiSink>, Arc<HotkeyGate>)` |
| `src/ipc.rs` (split, protocol only) | Wire types on `Json`: `IpcRequest/Response/Error` (manual parse/write fns, no derives), patch executor (`execute_settings_set`, traits, `apply_patch`, `changed_fields`, `field_for_message`), framing, `read_log_tail`. ~700 lines | same names; `details: Json` |
| `src/pipe_server.rs` **(new)** | `IpcServer::spawn(sink,busy,log)`, accept loop, instance creation + owner-only SDDL + `client_allowed`, `serve_connection` + `process_request_payload` | `IpcServer` as today minus proxy generics |
| `src/pipe_client.rs` **(new)** | `PipeTransport` connect/request, `ConnectOutcome/classify_connect_error`, `TransportError` | `IpcTransport` trait unchanged |
| `src/cli.rs` (slim) | `dispatch`, `attach_console`/console writers, `run_cli`, `help_text` | as today |
| `src/cli_parse.rs` **(new)** | `ParsedCommand`, `CliError`, `parse_args` + helpers, `PatchSource`, `resolve_patch`, `build_request` | `pub(crate)` |
| `src/cli_render.rs` **(new)** | `CliEnvelope`, `render/render_human`, exit-code tables | `pub(crate)` |
| `src/config.rs` (surgical) | Hand parser/encoder (§3.3); `validate()` + atomic `save_to` bodies unchanged | `load_from`, `save_to` signatures unchanged |
| `src/hotkey.rs` (surgical) | Delete serde impls (:466-478); callers already have `format()`/`parse()`. Tests :740-769 rewritten as format/parse round-trips | as today |
| `src/lib.rs` | Module list updated; `pub use app::run` unchanged | — |
| `src/main.rs`, `scheduler.rs`, `input.rs`, `platform.rs`, `diagnostics.rs` | **untouched** | — |

### 2.2 Event flow (no polling)

```
tray right-click ─┐
hotkey thread ────┼─► PostMessage(hidden_hwnd, WM_APP+…) ─► wndproc ─► TLS queue ─► main loop applies to App
IPC conn thread ──┘        (or direct enqueue when already on UI thread: tray menu result)
scheduler deadline ─► waitable timer signal ─► main loop poll() ─► inject()
```

`UiEvent` (in msg_loop.rs):
```rust
enum UiEvent {
    Menu(MenuAction),          // Copy
    Hotkey(HotkeyToken),       // Copy; carried in wParam, zero alloc
    Ipc(Box<IpcJob>),          // heap; carried in lParam
}
trait UiSink: Send + Sync {
    fn hotkey(&self, token: HotkeyToken);
    fn ipc(&self, job: IpcJob);
}
struct HwndSink { hwnd: isize }   // HWND wrapped for Send
```

Message ids (hidden window is ours alone; no `RegisterWindowMessage` needed):
`WM_APP+1` = IPC job (`lParam` = `Box<IpcJob>` ptr), `WM_APP+2` = hotkey (`wParam` = epoch u64), `WM_APP+3` = tray callback (also `NIF_MESSAGE` value; `lParam` = mouse message).

Rules:
- `HwndSink::ipc`: `Box::into_raw`; on `PostMessageW` failure, reclaim box (`Box::from_raw`), drop it → conn thread sees channel disconnect → same `SendFailed` path as today (ipc.rs:1258-1265). No leak.
- `HwndSink::hotkey`: token in `wParam`; failure = drop (same as `proxy.send_event` err ignored today, hotkey_thread.rs:481).
- Tests use a recording fake `UiSink` (captures tokens; captures `job.request.command` string for IPC, replying via the job's own channel) — replaces today's generic-proxy capture (hotkey_thread.rs:751, ipc tests).

### 2.3 Single message loop (replaces winit entirely)

Hidden window: class `JigglerMainWindow`, `CreateWindowExW(WS_EX_TOOLWINDOW, …, style=0, 0,0,0,0, parent=null)`, **never shown**. Rejected `HWND_MESSAGE` message-only parent: message-only windows do not receive top-level broadcasts, and Explorer's `TaskbarCreated` is broadcast to top-level windows — tray re-add depends on it (tray-icon registry mod.rs:51-54 documents same). Never-shown top-level + `WS_EX_TOOLWINDOW` = no taskbar/Alt-Tab presence, receives broadcasts. This replaces winit's `with_visible(false).with_skip_taskbar(true)` (app.rs:244-248).

Wndproc discipline (the reentrancy core):
- wndproc **never touches `App`**. It only: enqueues `UiEvent` into a thread-local `RefCell<VecDeque<UiEvent>>`; handles tray callback (show menu synchronously, enqueue chosen `MenuAction` — or intercept Settings, §2.4); handles `WM_CLOSE`/`WM_DESTROY` by setting TLS quit flag + `PostQuitMessage(0)`; handles `TaskbarCreated` by calling tray re-add (tray state is behind its own `RefCell` in TLS? No — see below); everything else `DefWindowProcW`.
- Tray ownership: `TrayIcon` lives in `App`, but wndproc needs it for menu display/`TaskbarCreated`. Store `*mut TrayIcon`… cleaner: tray display state needed by wndproc is (a) current enabled label, (b) hwnd. Keep a TLS copy `TRAY_ENABLED: Cell<bool>` mirrored by `App::refresh_tray`, and `TRAY_HWND`. Menu built from TLS bool; `TaskbarCreated` re-add needs icon+tooltip: TLS mirrors `HICON` handle value (`Cell<usize>`) + bool — `NIM_ADD` from those. `TrayIcon` struct in App owns handles & performs `set_enabled`/drop cleanup on UI thread in main loop. wndproc never destroys handles.
- `App*` raw pointer in `GWLP_USERDATA` is **not needed** and not stored: wndproc→TLS queue is the only coupling. This avoids the borrowed-`&mut App` vs nested-loop reentrancy problem entirely (see §2.4).

Loop:
```rust
// msg_loop::run(app, hwnd) — called from app::run() after startup wiring
loop {
    arm_timer(app.scheduler.next_deadline());  // CreateWaitableTimer manual-reset;
                                               // deadline -> negative 100ns relative due time;
                                               // None -> CancelWaitableTimer
    MsgWaitForMultipleObjectsEx(&[timer], INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    // drain all queued messages
    while PeekMessageW(&mut msg, null, 0,0, PM_REMOVE) != 0 {
        if msg.message == WM_QUIT { quit = true; break; }
        TranslateMessage; DispatchMessageW;   // wndproc enqueues UiEvents
    }
    // apply queued events in FIFO order (may open Settings -> nested loop; may set quit)
    while let Some(ev) = TLS_QUEUE.pop_front() { app.apply(ev); if quit {break} }
    if quit || TLS_QUIT_FLAG { break; }
    if let Some(pulse) = app.scheduler.poll(Instant::now()) { app.inject(pulse); }
}
cleanup: drain-and-drop any IpcJob boxes still in Win32 queue (PeekMessage PM_REMOVE loop
         reclaiming lParam boxes) BEFORE DestroyWindow — OS discards queued msgs on destroy
         and would leak the boxes. Then tray drop (NIM_DELETE), DestroyWindow, CloseHandle(timer).
```
Notes:
- Timer-handle + `QS_ALLINPUT` in one wait: wakes on either. `MsgWait…Ex` with `MWMO_INPUTAVAILABLE` returns when input queued without consuming. Re-arm every iteration from `next_deadline()` — single source of truth, no stale timers. Sleep/resume: timer fires once late, `poll()` re-anchors (scheduler.rs:59), no burst — invariant preserved without `WM_POWERBROADCAST` handling.
- Rejected `WM_TIMER`/`SetTimer`: ~15.6 ms granularity, TIMER posts are low-priority/coalesced, and timer msgs during Settings modal would need suppression logic. Waitable timer is strictly better here: deadline-exact, no message traffic, cancellable.
- Rejected dedicated scheduler thread: extra stack/thread/wakeups for a `poll()` that is already O(1).
- Rejected `PostThreadMessageW` to UI thread as the unified channel: tray still needs an HWND; two channel styles = two drain paths. One HWND, `PostMessageW` only.
- Tray callback during modal (§2.4): wndproc shows menu (its own synchronous `TrackPopupMenu` modal sub-loop) on top of Settings dialog — same as user clicking tray while dialog open today (muda did this on UI thread too).

Event application order per iteration: messages drained → queued `UiEvent`s applied FIFO → scheduler poll. Matches winit semantics (`user_event` before `about_to_wait` poll, app.rs:634-675): a Toggle-OFF landing exactly at deadline suppresses that pulse; Toggle-ON pulses immediately inside `set_enabled` and poll finds future deadline.

### 2.4 Modal Settings on same thread (unchanged mechanism, queue replaces winit buffering)

`settings::open()` keeps its nested `GetMessageW(NULL,…)` pump (settings.rs:625-655) verbatim. Consequences handled by design:
- Hotkey presses during dialog: thread posts `WM_APP+2` → nested pump dispatches to hidden wndproc → token enqueued in TLS. Gate suspended + epoch bumped on resume (app.rs:307,343) → dropped at apply. Identical outcome to today's winit buffering.
- IPC during dialog: `ipc_busy` pre-check rejects in conn thread before posting (ipc.rs:1323-1328); defensive `settings_open` check in `handle_ipc_request` (app.rs:481) retained. Any job enqueued just before `ipc_busy=true` sits in TLS until dialog closes, then hits stale-deadline or `settings_open==false`… wait: it will execute after close if not past deadline. Today winit also queues proxy events during the `open_settings` callback — same behavior. Deadline check (app.rs:456) bounds it. Preserve exactly.
- Tray Settings click during dialog: wndproc menu path calls `settings::intercept_menu_action(MenuAction::Settings)` synchronously (TLS `SETTINGS_HWND` from settings.rs:51 — same cell, new enum) → `focus_existing()`, nothing enqueued. Replaces settings.rs:214-224 + tray.rs:136-141 forwarding. Other menu picks (Toggle/Quit) enqueue and apply after dialog closes, mirroring winit buffering today.
- `WM_QUIT` consumed by nested pump: `pump_messages` returns `Ok` on `GetMessage==0` today (settings.rs:635-637) — risk exists today too. Mitigation in this design: nested pump sets TLS quit flag when it sees `WM_QUIT`; `open_settings` epilogue (app.rs:319+) still re-registers + resumes gate, then main loop sees flag and exits without resume pulse if flag set (check flag before the was_enabled pulse at app.rs:360). One-line guard; note in code.
- `app::open_settings` step ordering (0 busy → 1 suspend → 2 unregister → stop → dialog → 3 register → 4 resume → clear busy) app.rs:303-345 is **not** restructured.

### 2.5 `app.rs::run()` sequencing (preserved)

DPI awareness → mutex (silent second-instance exit) → data dir/log → config load (+warning box) → hidden window create → tray create → hotkey controller spawn (+startup registration, one warning on failure) → IPC server spawn (failure logs, tray continues) → `msg_loop::run` → IPC shutdown → "Jiggler stopped" log → startup_error propagation. Same as app.rs:79-186 with `EventLoopProxy` replaced by `HwndSink` (created once window exists; hotkey/ipc spawns take `Arc<HwndSink>`). Startup race note (app.rs:123-124 comment about presses buffered during startup): tokens enqueued in TLS before loop starts apply on first drain; gate epoch at spawn is current — behavior preserved.

---

## 3. Dependency decisions

Target runtime deps after rewrite: **`windows-sys` only** (+ `tempfile` dev). Each row decisive.

| Dep | Verdict | Replacement / rationale | Est. exe effect |
|---|---|---|---|
| `winit 0.30.13` | **DROP** | §2.3 hand loop. windows-sys features already enabled cover every needed API except tray/timer additions below. Also drops duplicate `windows-sys 0.52` subtree. | −150–280 KB |
| `tray-icon 0.26.1` (+`muda`, `crossbeam-*`, `dpi`, `keyboard-types`, `thiserror`, `once_cell`) | **DROP** | Raw `Shell_NotifyIconW`/`TrackPopupMenu` (§2.1 tray). ~200 lines replacing tray.rs's 288. AGENTS GUID trap becomes moot: raw struct sets `uID=1`, never `NIF_GUID`/GUID — same no-GUID invariant, now by construction. Explorer-restart handling replicated explicitly (`TaskbarCreated`, tray-icon windows mod.rs:51-54 pattern). | −90–180 KB |
| `serde_json` | **DROP**, hand-roll `json.rs` | See §3.1 quantification. | −60–110 KB |
| `toml` (+winnow etc.) | **DROP**, hand parser | See §3.3. File stays named `config.toml`, becomes documented 4-key subset. | −50–90 KB |
| `serde` derive/core | **DROP** (falls out of above) | Manual/Json-driven (de)serialization in ipc/cli/config. `Hotkey` serde impls deleted. | −10–30 KB |

`windows-sys` feature additions (bindings only, zero runtime cost beyond call): `Win32_UI_Shell` (`Shell_NotifyIconW`, `NOTIFYICONDATAW`, `NIM_*`, `NIF_*`). Already enabled and sufficient: `Win32_System_Threading` (`CreateWaitableTimerW`/`SetWaitableTimer`/`CancelWaitableTimer`/`CloseHandle`), `Win32_UI_WindowsAndMessaging` (`MsgWaitForMultipleObjectsEx`, `QS_ALLINPUT`, `MWMO_INPUTAVAILABLE`, `TrackPopupMenu`, `CreatePopupMenu`, `RegisterWindowMessageW`, `GetCursorPos`), `Win32_Graphics_Gdi` (`CreateIconIndirect`, `CreateDIBSection`, `DestroyIcon`). Lead-dev verifies exact constant homes at compile time (windows-sys 0.61 feature gating has bitten before — see Cargo.toml:28-30 comment).

### 3.1 Hand-rolled JSON — quantified

Current JSON surface (MEASURED):
- Serialize: `IpcRequest` (client), `IpcResponse` (server, with bounded-truncation in ipc.rs:1367-1417), `CliEnvelope` (cli.rs:253), `Value` trees via `json!` at ~100 sites across app/cli/ipc.
- Parse: `IpcRequest` (ipc.rs:1300), `IpcResponse` (ipc.rs:804), user patch (cli.rs:1356). All other parsing is `Value` navigation.
- **No floats anywhere**: payload numbers are u64/i64/bool/string/null/arrays/objects only. `details` objects are always scalar-valued (audit: `field`, `key`, `token`, `source`, `reason`, `windows_error`, `path`, `config_path`, `hotkey_error` — all scalar).

Replacement (`src/json.rs`, est. 450–550 lines incl. tests):
```rust
enum Json { Null, Bool(bool), Int(i64), UInt(u64), Float(f64), Str(String),
             Arr(Vec<Json>), Obj(Vec<(String, Json)>) }
```
- Parser: recursive descent over bytes, depth cap 64 (inputs bounded 64 KiB request / 256 KiB response), rejects trailing garbage, string escapes incl. `\uXXXX` with surrogate pairs, lone surrogate → error, control chars in string → error. Numbers: integer-only syntax → `Int`/`UInt` (overflow → `Float`); fraction/exponent → `Float` (exists only so patch type-checks reject floats exactly as today's `as_u64/as_i64` return `None` on `Value::Number(float)`).
- Writer: compact, field order = insertion order (matches today's pinned fixtures); escapes `"`, `\`, `\n\r\t\b\f`, other `<0x20` as `\u00XX`; non-ASCII emitted raw UTF-8 (serde_json behavior — pinned tests must expect raw UTF-8, verify against tests/cli.rs fixtures).
- Accessors mirroring only what code uses: `get(&str)`, `get_mut`, `as_str/as_bool/as_u64/as_i64`, `as_object/as_object_mut`, `as_array_mut`, `insert` (replace-on-duplicate, matching serde_json Map), index-assign replaced by `insert`.
- No `json!` macro (macro re-implementation is where subtle bugs live). Builders: `Json::obj(vec![("k".into(), Json::UInt(5))])` etc. Mechanical, compiler-guided conversion of ~100 sites.
- `serialize_response_bounded` truncation logic ported 1:1 onto `Json::Arr` of `Str`.

Why not keep serde_json: est. −60–110 KB (5–9% of binary) for ~500 owned lines with heavy existing test coverage to pin against (tests/cli.rs 452 lines + inline cli/ipc tests). Risk is real but bounded and testable; user explicitly allowed schema-internal breaks. Runtime idle cost of keeping it is ~0 (pages untouched at idle) — the win is binary size + dep untangle, stated honestly.

Schema breaks allowed but **not planned**: wire shapes (`jiggler.ipc.v1`, `jiggler.cli.v1` field names/order) stay byte-identical if parser/writer preserve order and raw-UTF-8 strings. If a pinned fixture must change, that is a deliberate, noted break — prefer none.

### 3.2 Tray raw details (risk-bearing section)

- `NOTIFYICONDATAW { cbSize, hWnd, uID: 1, uFlags: NIF_MESSAGE|NIF_ICON|NIF_TIP, uCallbackMessage: WM_APP+3, hIcon, szTip }` — **no GUID field set** (`guid` zeroed, `NIF_GUID` absent). NIM_ADD at create, NIM_MODIFY on toggle (icon+tip single call), NIM_DELETE at drop. uID=1 constant (tray-icon used internal id similarly).
- Icon: reuse `icon_pixels()` RGBA (tray.rs:166-200, tests stay). Convert: `CreateDIBSection` 32×32 32bpp top-down (`biHeight=-32`), write BGRA (swap R/B), mask = `CreateBitmap` 32×32 1bpp all-zero (`CreateIconIndirect` ICONINFO). Alpha in color DIB carries soft edge on Win10/11 (same visual path tray-icon's `Icon::from_rgba` uses internally via `CreateIconIndirect`). Shell copies icon on NIM_ADD/MODIFY → destroy previous `HICON` after successful modify, destroy current after NIM_DELETE. **PM visual check mandatory** (soft edge + glyph legibility at 16/20/32px).
- Menu: built per right-click (label from TLS enabled mirror), `AppendMenuW` ids 1001 toggle / 1002 settings / 1003 quit + separator before settings (today tray.rs:39-44), `GetCursorPos`, `SetForegroundWindow(hwnd)` (required or menu won't dismiss), `TrackPopupMenu(TPM_RIGHTBUTTON|TPM_RETURNCMD|TPM_NONOTIFY)`, `DestroyMenu`. Left-click: ignored (today `menu_on_left_click(false)`, tray.rs:54). Double-click: ignored (today also).
- `apply_enabled_state` pure seam (tray.rs:103-125) kept verbatim: label-state (TLS mirror + internal bool) updated **before** icon/tooltip calls; both visual ops attempted; errors combined. Invariant holds structurally.
- `TaskbarCreated`: `RegisterWindowMessageW("TaskbarCreated")` cached in `OnceLock<u32>`; wndproc case → `NIM_ADD` re-register with current icon/tip.

### 3.3 Config hand parser (drop toml)

Format emitted (unchanged bytes for valid configs — `config.toml`):
```toml
interval_ms = 1000
move_x = 2
move_y = 2
hotkey = "Ctrl+Alt+J"
```
(field order today: config.rs:23-38 derive order; `toml::to_string` output. Encoder = four `format!` lines — byte-identical.)

Parser rules (subset, deliberately strict):
- Lines: blank, `# comment`, or `key = value`. Keys: only the 4 known; **unknown key → parse error** (today toml+serde silently ignores unknown keys — this is a behavior change: a config with a typo'd extra key today loads, after rewrite warns+defaults. Acceptable & safer; call it out in commit. Alternative ignore-unknown is 3 lines — lead-dev may keep ignore if PM prefers compat; design default = error, matching duplicate-key TOML error behavior.)
- Values: `interval_ms` unsigned decimal (reject sign/float/quoted); `move_x/move_y` signed decimal; `hotkey` double-quoted string with `\"`/`\\` escapes only (hotkey canonical text never contains either; single-quoted TOML literal strings — support `'...'` literal, 4 lines, for compat) passed through `Hotkey::parse`.
- Duplicate key → error. Missing keys → defaults field-wise (today's `#[serde(default)]` semantics, config.rs:24). Missing file → defaults, no warning. Non-UTF-8 → warning (today config.rs:104-112). Any error → `LoadedConfig{default, Some(warning)}`, file untouched (config.rs:87-134 flow unchanged; warning prefix strings `"Configuration is corrupt: "` / `"is invalid: "` kept so tests/config.rs messages survive where possible).
- Inline comments after values (`key = 5 # note`): support by stripping ` #…` outside quotes for ints; for hotkey string the closing quote ends value, trailing comment allowed. Keep simple.

### 3.4 serde removal order

`serde` runtime stays until both json.rs swap and toml drop land (toml needs serde_core). Final step removes all three crates at once from Cargo.toml; tree must show only windows-sys (+windows-link).

---

## 4. Release profile tuning

Current: `strip=true, lto="thin", codegen-units=1, panic="abort"` (MEASURED, Cargo.toml:48-52).

| Knob | Decision | Basis |
|---|---|---|
| `lto="fat"` | **Try in Step 1; keep if ≥1% smaller, else revert** | Fat LTO typically −1–3% over thin at this size, link time grows notably. MEASURED decision gate in Step 1. |
| `opt-level="z"` | **Try in Step 1; keep if size win ≥3% and startup measure (§6) not worse** | App is idle-bound; JSON parse of ≤256 KiB tail is the hottest real work and 2× slower is still ≪ms. `z` commonly −5–15%. MEASURED gate. |
| `codegen-units=1` | Keep | Size-optimal, already set. |
| `panic="abort"` | Keep | Already set; also drops unwind tables. |
| `strip=true` | Keep | Already set (symbols). |
| `incremental=false` | Set explicitly | No size effect in release (default off); explicitness only. Harmless. |
| `overflow-checks` | Leave default (`false` in release), **do not enable** | Arithmetic sites are bounded (scheduler re-anchors, icon math fixed-range); enabling adds size for no measured benefit. Note: debug/test builds keep checks → tests still catch overflow paths. |
| `debug=false` | Default; strip covers | — |
| `target-cpu=native` / `x86-64-v2` | **REJECTED** | Release exe must run any Win10/11 x64 (portable artifact, checksums published). Native (CI machine) breaks that; v2 gain ~0–1% for this workload not worth excluding pre-v2 CPUs. Baseline x86-64 default stays. |
| `-C target-feature=+crt-static` (.cargo/config.toml) | **Untouched** | Static CRT = portable binary (AGENTS.md). |

Separate in Step 1 measurements: (a) fat-vs-thin at opt 3, (b) opt-z-vs-3 at chosen LTO. Record all four exe sizes; profile-only step merges before rewrite so later size deltas attribute correctly.

---

## 5. Implementation plan (lead-developer)

Verification shorthand per step: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo build --release --target x86_64-pc-windows-msvc` (AGENTS.md order). Runtime GUI checks are PM's (mutex: only one instance; this session never launched the app either).

**Step 0 — Baseline capture (no code changes).**
Files: none (`target/` artifacts only). Capture per §6 for HEAD: exe size, linker MAP per-crate bytes (MSVC: `RUSTFLAGS="-C link-arg=/MAP:<path>.map"` … exact spelling per lead-dev check; alternative `cargo bloat` if present), PM runtime baseline (idle PrivateBytes/WS, CPU 30 s OFF+ON, thread count, startup-to-IPC-ready). Risk: none. Gate: numbers recorded in PR description.

**Step 1 — Release profile matrix.**
Files: `Cargo.toml` only. Measure 4 combos (§4), pick winner, set it. Verify shorthand. Risk: low (link time). Revert arm = restore `lto="thin"`.

**Step 2 — Pure module splits (no behavior change).**
Files: `src/cli.rs`→`cli.rs`+`cli_parse.rs`+`cli_render.rs`; `src/ipc.rs`→`ipc.rs`+`pipe_server.rs`+`pipe_client.rs`; `src/lib.rs`. Move items verbatim, adjust `use`/visibility (`pub(crate)`), keep all tests compiling in place. Verify shorthand + `git diff -w` shows moves only. Risk: low.

**Step 3 — `json.rs` + swap serde_json/serde (ipc/cli/app).**
Files: create `src/json.rs` (+unit tests: escapes incl. `\u`/surrogates, depth cap, float rejection, duplicate-key replace, round-trip fixtures from current pinned outputs); `ipc.rs/pipe_*.rs`, `cli*.rs`, `app.rs` (`Value`→`Json`, `json!`→builders, derive (de)ser → manual fns `parse_request/write_response` etc.); `tests/cli.rs` assertions use `json::parse`. `config.rs`/`hotkey.rs` serde still present (toml not yet dropped). Verify shorthand; cli/ipc fixture tests byte-identical expected. Risk: **medium** (parser/parser-adjacent bugs; mitigated by fixture equality).

**Step 4 — Config hand parser, drop toml+serde.**
Files: `src/config.rs` (parse/encode fns; validate/save unchanged), `src/hotkey.rs` (delete serde impls :466-478, rewrite tests :740-769), `Cargo.toml` (remove `toml`, `serde`). Verify shorthand; `tests/config.rs` green (message-string adjustments allowed, list them). Round-trip property: every `Config` → encode → parse = identity, test it. Risk: medium-low.

**Step 5 — msg_loop + UiSink, drop winit.**
Files: create `src/msg_loop.rs`; rewrite `src/app.rs` shell (`run()`, drop `ApplicationHandler`, `window: Option<Window>`→ stored `hwnd: isize` + TLS mirrors owned by msg_loop; `handle_menu_event(action)`, `parent_hwnd()` returns stored hwnd); `hotkey_thread.rs` spawn signature; `pipe_server.rs` spawn signature; `tray.rs` **still tray-icon** (its hidden window works under raw pump — verify Step 5 PM smoke: tray appears, menu works, Explorer restart re-adds). `settings.rs` intercept still `MenuEvent` at this step. Cargo.toml: remove `winit`. Verify shorthand + PM smoke (toggle via tray+hotkey+CLI, settings save/cancel, quit, sleep/resume no burst, second instance silent exit). Risk: **highest** (reentrancy semantics §2.3/2.4).

**Step 6 — Raw tray, drop tray-icon/muda.**
Files: rewrite `src/tray.rs` (§3.2); `settings.rs` intercept → `MenuAction`; `app.rs` menu handling → `MenuAction`; `msg_loop.rs` tray callback + TaskbarCreated wiring; Cargo.toml remove `tray-icon`. Keep `apply_enabled_state`+labels+`icon_pixels` tests verbatim. Verify shorthand + PM visual/protocol smoke (icon states, tooltip updates, menu order, Explorer restart, tray during Settings → focus). Risk: medium-high (icon alpha, menu dismissal quirks).

**Step 7 — Docs + final audit.**
Files: `AGENTS.md` (lines 6, 38-39 + cli/ipc/tray/json notes), `README.md` config-format note if present (4-key subset), `docs/cli-design.md` errata note if any fixture changed. Audit: `cargo tree` = windows-sys only (+dev tempfile); grep `winit|tray_icon|muda|serde` in src = 0 hits (except comments explaining absence); re-run §6 after-numbers vs Step 0. Risk: none.

### DO-NOT-TOUCH invariants (checklist for every step)

- [ ] Starts OFF; `Local\Jiggler` mutex before config load/UI; 2nd instance exits silently (app.rs:80-84 order).
- [ ] `windows_subsystem="windows"` (main.rs:8); fatal startup → message box (main.rs:20-23); log at `%LOCALAPPDATA%\Jiggler\jiggler.log`, single shared `Diagnostics` Arc also used by IPC log closure.
- [ ] Immediate positive pulse on start/resume; alternating; re-anchor to `now`, one pulse max per poll (scheduler.rs untouched).
- [ ] Settings: `ipc_busy` set → `gate.suspend()` → unregister → `scheduler.stop()` → dialog → re-register exactly once → `gate.resume()` → clear busy → resume pulse only if was_enabled (app.rs:303-365 order verbatim).
- [ ] Save: validate + atomic persist (unique sibling temp, sync, `MoveFileExW` REPLACE|WRITE_THROUGH) strictly before apply (settings.rs:752-764; config.rs:173-249 bodies untouched).
- [ ] Invalid/corrupt config: file bytes untouched, defaults for the launch, warning shown once (config.rs flow; parser swap must not write on load).
- [ ] Injection: relative `MOUSEEVENTF_MOVE` only via `input::inject_relative`; desktop check per pulse; non-Default/access-denied = skip (input.rs untouched).
- [ ] Tray ordering: enabled-state/label updated before icon+tooltip; both visual updates attempted, errors combined (tray.rs:103-125 seam preserved).
- [ ] **No tray GUID**: `NIF_GUID` never set, `guid` field unused, `uID=1`.
- [ ] Hotkey: registration only on dedicated thread via `RegisterHotKey(NULL, id, mods|MOD_NOREPEAT, key)`; never an HWND, never `WH_KEYBOARD_LL` (hotkey_thread.rs:381-399, hotkey.rs:366-371 untouched in substance).
- [ ] Token gate: press forwarded with `gate.press_token()`; App drops `!gate.is_current(token)` (app.rs:641-643 → msg_loop apply path).
- [ ] Registration failure per attempt: exactly one `diagnostics.warn` + one warning box; tray keeps toggling; startup-spawn-failure path warns once only (app.rs:66-73,134-141).
- [ ] IPC: mutations only on UI thread; stale-deadline jobs dropped unexecuted; busy/settings_open fail-closed; owner-only DACL + same-session client check; framing bounds (64 KiB/256 KiB/4 instances) unchanged.
- [ ] CLI: no mutex, no message boxes, exit-code table + envelope field order byte-stable (§3.1).
- [ ] No test calls `RegisterHotKey`/`UnregisterHotKey` or constructs `Win32Registrar`; fakes only.
- [ ] `.cargo/config.toml` crt-static untouched; target stays `x86_64-pc-windows-msvc`.

---

## 6. Measurement plan

Baseline obtained (MEASURED, this session): exe **1,260,032 B**; dep tree (§1.2); src line/size table (§1.1). No GUI process was started (PM owns runtime measurement; a running instance would also hold the mutex).

Per-step (Steps 1, 7) and final protocol — same machine, release exe, tray launched once per scenario:

| Metric | Method (no new deps) |
|---|---|
| Exe size | `(Get-Item target\…\jiggler.exe).Length`; per-crate via linker `/MAP` summary or `cargo bloat` if available |
| Idle memory ON/OFF | After launch + 5 s settle, sample 30 s at 1 Hz: `(Get-Process jiggler).PrivateMemorySize64`, `WorkingSet64` — record mean/max. OFF scenario and ON scenario (interval default 1000 ms) separately |
| Idle CPU | `(Get-Process jiggler).TotalProcessorTime` delta over same 30 s ÷ 30 s ÷ logical cores → % of one core; report raw CPU-seconds too |
| Thread count | `(Get-Process jiggler).Threads.Count` at sample end (expect 3 steady-state) |
| Startup time | Launch timestamp (Process.StartTime) → first successful `jiggler.exe status` response (IPC ready ⇒ loop+threads up); 5 launches, median. This measures to IPC-ready, the honest "usable tray" proxy without UI automation |
| Pulse cadence sanity (ON) | `status` `next_deadline_ms` drift spot-check; no burst after manual sleep (PM) |

Pass criteria for the rewrite as a whole: exe smaller per §1.2 estimate band (else explain via MAP), idle PrivateBytes not worse, idle CPU-seconds/30 s not worse (expect ~0.00–0.05), thread count = 3, startup median not worse. Profile step (Step 1) judged on size + startup only.

PowerShell sketch (PM runs; not executed here):
```powershell
$p = Start-Process .\target\x86_64-pc-windows-msvc\release\jiggler.exe -PassThru
Start-Sleep 5
$cpu0 = (Get-Process -Id $p.Id).TotalProcessorTime
1..30 | % { $q = Get-Process -Id $p.Id; [pscustomobject]@{MB=[math]::Round($q.PrivateMemorySize64/1MB,2); WS=[math]::Round($q.WorkingSet64/1MB,2)}; Start-Sleep 1 } | Measure-Object MB,WS -Average -Maximum
(Get-Process -Id $p.Id).TotalProcessorTime - $cpu0   # CPU over window
```

---

## 7. Open risks / unknowns

1. **Raw tray icon alpha** (§3.2): `CreateIconIndirect` with 32bpp color DIB + 1bpp mask — soft edge may render differently vs tray-icon's internal path. Mitigation: PM visual check Step 6; fallback = embed pre-rendered `.ico` via `include_bytes!` + `LookupIconIdFromDirectoryEx`… (no rc compiler needed) keeping same APIs.
2. **TaskbarCreated to hidden top-level window**: assumed delivered (top-level broadcast). If PM's Explorer-restart test fails, fallback = message-only window + periodic `NIM_ADD` retry is *rejected* (polling); instead investigate `SetParent`… real fallback: hidden top-level is already the design; verify early in Step 6 with a `taskbar_created` log line.
3. **`MsgWaitForMultipleObjectsEx` wake semantics**: `QS_ALLINPUT` includes `WM_TIMER`/paint noise for other windows on same thread (Settings controls during modal use the *other* pump, fine). During main loop the only windows are hidden main + muda-free menus (transient). Risk low; if spurious wakes appear in CPU measure, narrow mask to `QS_POSTMESSAGE|QS_SENDMESSAGE`.
4. **`WM_QUIT` swallowed by Settings nested pump** (§2.4): pre-existing risk, design adds TLS flag mitigation. PM test: close tray via Task Manager "End task" with Settings open → process must exit, not hang.
5. **Unknown-config-key behavior change** (§3.3): configs with extra keys that load today will warn+default after rewrite. Flagged deliberate; PM confirms acceptability (or flips to ignore-unknown).
6. **Linker MAP syntax** for per-crate bytes (Step 0): MSVC `/MAP` via rustc link-arg needs exact form; `cargo bloat` may not be installed. Fallback attribution: `cargo build` with each dep removed in scratch branches — expensive; estimates in §1.2 stand until measured.
7. **opt-level `z` + IPC latency**: 256 KiB log-tail JSON under `z` on CLI invocation — bounded, irrelevant vs 5 s budgets; retained as measured gate in Step 1 anyway.

### Rejected alternatives (summary)

Keep-winit-only-for-window (goal is removal); `HWND_MESSAGE` (misses `TaskbarCreated`); `WM_TIMER` scheduling (granularity/coalescing); scheduler thread (extra thread+wakeups); `PostThreadMessageW` unified channel (tray needs HWND anyway); keep tray-icon/muda (dep weight, GUID-era API); keep serde_json (size); keep toml (size); `target-cpu=native/v2` (portability); custom `RegisterWindowMessage` ids (unnecessary — window is process-private).
