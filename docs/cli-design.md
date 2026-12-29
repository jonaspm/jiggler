# Design: Agent-Optimized CLI for Jiggler (`jiggler.exe` subcommands)

Status: implemented (see `src/cli.rs`, `src/ipc.rs`, IPC handling in `src/app.rs`, and `tests/cli.rs`).
Repo conventions note: this repo has no `docs/` directory today (root has `AGENTS.md`, `README.md`, `.agents/`), so this file creates `docs/` fresh, per instructions.

Grounding (read): `AGENTS.md`, `Cargo.toml`, `src/main.rs`, `src/app.rs`, `src/config.rs`, `src/platform.rs`, `src/scheduler.rs`, `src/hotkey.rs`, plus `src/lib.rs`, `src/hotkey_thread.rs`, `src/diagnostics.rs`, `src/settings.rs` (seams), `README.md`, `tests/{config,scheduler}.rs` layout.

---

## 0. Locked decisions (from user, not re-litigated)

| Decision | Value |
|---|---|
| Binary | Same `jiggler.exe`. No args = existing tray behavior, unchanged. |
| Source of truth | Running tray instance owns `enabled` / config / hotkey state. CLI never decides state from the file when tray is reachable. |
| Tray not running | Clear JSON error (`tray_not_running`, exit 3) for all commands except offline-capable `diagnostics` (§7) and meta commands (`--help`, `--version`). |
| Output | JSON-first. One JSON object per invocation. Human output only opt-in (`--human`) or for `--help`. |
| Scope v1 | Control + status, Settings read/write, Diagnostics. **No lifecycle commands** (no launch/quit/kill). |
| Mutation default | Apply by default. Optional `--dry-run` on every mutating command. |

Rejected: separate `jiggler-cli.exe` (second binary, version skew, extra release asset, mutex confusion). Rejected: launching tray from CLI (out of scope, GUI-subsystem launch semantics are hostile to agents).

---

## 1. Command grammar

All tokens after argv[0]. Parser is hand-rolled (§8). Matching is exact, case-sensitive, lowercase. **No abbreviations** (agents must be explicit; typos become `usage_error`).

### 1.1 Commands

| Invocation | Meaning | IPC? | Mutating? |
|---|---|---|---|
| `jiggler.exe` (no args) | Existing tray GUI (`jiggler::run()`) | — | — |
| `jiggler.exe status` | Current enabled state + effective config + runtime info | yes | no |
| `jiggler.exe start` | Idempotently set enabled = true | yes | yes |
| `jiggler.exe stop` | Idempotently set enabled = false | yes | yes |
| `jiggler.exe toggle` | Flip enabled; returns resulting state | yes | yes |
| `jiggler.exe settings get` | Effective config from tray | yes | no |
| `jiggler.exe settings set [patch] [--dry-run]` | Partial update merged onto tray's current config, validated whole, persisted, applied | yes | yes |
| `jiggler.exe diagnostics [--lines N] [--require-running]` | Offline file/log diagnosis merged with live tray fields when reachable | optional (§7) | no |
| `jiggler.exe --help` \| `-h` \| `help [cmd]` | Human usage text, stdout, exit 0 | no | no |
| `jiggler.exe <cmd> --help` \| `-h` | Human usage for that command, stdout, exit 0 | no | no |
| `jiggler.exe --version` \| `version` | JSON `{version}` (no IPC; works tray-down) | no | no |

No other subcommands. `quit`/`stop-tray`/`launch` etc. are unknown commands → exit 2. (In particular `stop` means stop *jiggling*, never quit the tray.)

### 1.2 Global flags (valid after any subcommand; `--help`/`-h` handled first, §8.3)

| Flag | Values | Default | Rules |
|---|---|---|---|
| `--json` | — | (JSON is default mode) | `--json` + `--human` together → `usage_error` (`conflicting_output_flags`, exit 2). |
| `--human` | — | off | Opt-in plain text (§4.4). |
| `--dry-run` | — | off | Mutating commands only (`start`/`stop`/`toggle`/`settings set`). On `status`/`settings get`/`diagnostics` → `usage_error` (`flag_not_allowed`, exit 2). |
| `--timeout-ms <n>` | integer `100..=60000` | `5000` | Overall IPC budget (§2.5). Out of range / non-numeric → exit 2. |
| `--help`, `-h` | — | — | Anywhere in a command's tokens → that command's help, exit 0, human text on stdout (documented exception to JSON-first; `--help --json` still prints human text — keep one rule). |
| `--flag=value` | — | — | `=` form accepted for every value flag. Repeated scalar flag: last wins (documented; agents shouldn't repeat). |

Unknown flag or positional → `usage_error`, exit 2, `details:{token}`. Unknown command → exit 2, `details:{command}`, plus `details:{known_commands:[...]}`.

### 1.3 `settings set` patch inputs (flags primary; JSON patch secondary)

Flags (any subset; absence = unchanged):

| Flag | Type | Validation authority |
|---|---|---|
| `--interval-ms <0..>` | integer | `Config::validate()` server-side (`src/config.rs:63`, range `100..=300000`) |
| `--move-x <int>` | integer | `Config::validate()` (`0..=100`) |
| `--move-y <int>` | integer | `Config::validate()` (`0..=100`) |
| `--hotkey <text>` | string, canonicalized | `Hotkey::parse()` (`src/hotkey.rs:275`) client-side early-fail + server re-check. `""` = disabled. |
| `--no-hotkey` | boolean | Sets `Hotkey::Disabled`. Mutually exclusive with `--hotkey` → exit 2 if both. |
| `--toast` / `--no-toast` | boolean | Sets `toast_enabled` `true`/`false` (optional). Mutually exclusive with each other → exit 2 if both. |
| `--toast-alpha <int>` | integer | `Config::validate()` server-side (`20..=255`, exit 4 `validation_error` `details.field:"toast_alpha"`). Client checks integer syntax only (`--toast-alpha` bad int → exit 2). |

JSON patch (optional, combinable):

- `--settings-json '<json>'` — inline patch object, or
- `--settings-file <path>` — read patch JSON from file, or
- `--stdin` — read patch JSON from stdin to EOF (bounded 64 KiB, §3.3).

Patch shape (partial; unknown keys → `validation_error` listing the key):

```json
{"interval_ms": 5000, "move_x": 1, "move_y": 3, "hotkey": "Ctrl+Shift+F5", "toast_enabled": true, "toast_alpha": 178}
```

Rules: (a) flags and JSON patch merge, **flags win** on conflict; (b) at least one field total, else `usage_error` (`empty_settings_patch`, exit 2) — a no-op `settings set` is a caller bug, not success; (c) types must match exactly (e.g. `"interval_ms":"5000"` → validation error, no coercion); (d) stdin is read **only** when `--stdin` is explicit — never otherwise (piped-but-unrequested stdin must not hang an agent); (e) `--hotkey` with empty string is a real value (disabled), distinct from absent; likewise optional `--toast`/`--no-toast` set `toast_enabled` `true`/`false` (`false` is a real value, distinct from absent) and `--toast-alpha` patches `toast_alpha` (range checked server-side).

### 1.4 Agent ergonomics (hard rules)

- No prompts, no confirmations, no pauses, no progress output, ever. Nothing on stdout except the single envelope (§4); nothing on stderr except the single error envelope (or `--human` error line).
- `start`/`stop` idempotent (§5.2). `toggle` is the only non-idempotent command and always returns resulting state.
- Every mutating response reports truthfully what happened: `changed`, `dry_run`, `persisted`, `hotkey_registered` (§5, §6).
- Errors never panic and never show a message box in CLI mode (§8).

---

## 2. IPC mechanism

### 2.1 Choice: named pipe, `\\.\pipe\Local\Jiggler`

One request/response per connection, length-framed JSON (§3), dedicated server thread off the UI thread, forwarded to the winit UI thread via `EventLoopProxy<UserEvent>` (§2.4). Tray is the only server; CLI processes are short-lived clients.

### 2.2 Evaluation

| Criterion | Named pipe (`Local\`, chosen) | `WM_COPYDATA` / custom window msg | File polling (request/response files) |
|---|---|---|---|
| Works when Settings modal (nested loop) is open | Server thread still accepts; pre-check returns `busy` immediately (§2.4) | **Broken**: winit delegates window proc; modal loop competes for messages; `COPYDATA` to hidden window unreliable while dialog owns pump | Works but needs watcher thread + file locking dance |
| Correlation / timeouts | Native request/response per connection + our `id` (§3) | No reply channel; needs ack window/message back — fragile | Poll loops; stale-file races |
| Not-running detection | `CreateFileW` → `ERROR_FILE_NOT_FOUND`, clean (§2.6) | `FindWindow` races + same-name windows from other processes | File existence ≠ liveness |
| Same-session/same-user scoping | `Local\` namespace = per-session (mirrors `Local\Jiggler` mutex, `src/platform.rs:52`); owner-only DACL possible (§2.3) | Any process in session can `SendMessage` to hidden window; sender auth = none | Any local process can drop files |
| Blocking risk to UI | None: pipe thread blocks, UI never does (§2.4) | `SendMessage` blocks sender until receiver pumps — deadlock-prone with modal loop | Watcher thread + debounce complexity |
| Testability | Transport trait + in-memory fake (§9) mirroring `HotkeyRegistrar` fake | Needs real HWND | Real FS in tests (already used for config, but timing-flaky) |

`WM_COPYDATA` rejected: modal-loop interaction is exactly the hard case here, and reply routing is the worst part. File polling rejected: atomicity, stale files, cleanup after crash, and two agents racing one file.

### 2.3 Security & pipe construction (server)

- Name: `\\.\pipe\Local\Jiggler` (the `Local\` prefix scopes it to the interactive session, same model as the mutex at `src/platform.rs:52`; another user's session sees a different namespace — no cross-session collision).
- Server creates pipe with: byte-mode framing (we do our own 4-byte length prefix, §3.1), `PIPE_REJECT_REMOTE_CLIENTS`, max instances `4`, in/out buffers bounded.
- DACL: owner-only. Build SD from SDDL `D:P(A;;GA;;;<current-user-SID>)` (explicit SID of the tray's token user) via `ConvertStringSecurityDescriptorToSecurityDescriptorW` + `SECURITY_ATTRIBUTES`. (Implementation finding: `CO` creator-owner does not authorize pipe clients — creator got `ERROR_ACCESS_DENIED` from its own `CreateFileW` — so the SID is spelled out.) If SD construction or `CreateNamedPipeW` fails → tray logs one `ERROR` line via `Diagnostics` (`src/diagnostics.rs:70`) and runs **without IPC** (GUI unaffected; CLI then reports `tray_not_running`); tray never fails to start because IPC failed.
- Defense in depth (recommended): after `ConnectNamedPipe`, server calls `GetNamedPipeClientProcessId` and closes connections whose client PID is 0 or belongs to another session (`ProcessIdToSessionId` mismatch). Same-user requirement is enforced by DACL; session check is belt-and-braces against a same-session different-user token edge (fast-user-switching leaves `Local\` isolated anyway, so this is cheap insurance, not load-bearing).
- Threat model: same user, same session only. No network surface (`PIPE_REJECT_REMOTE_CLIENTS`). An attacker with the user's token already owns the config file; pipe adds no privilege. Do not over-engineer beyond DACL + size bounds + timeouts.

windows-sys 0.61 features to add to `Cargo.toml` (verify exact module paths against the vendored 0.61 registry sources at implementation time — Context7 confirms feature-gating but does not enumerate these names reliably; compile errors will name the missing feature):

| Feature | Why |
|---|---|
| `Win32_System_Pipes` | `CreateNamedPipeW`, `ConnectNamedPipe`, `WaitNamedPipeW`, `GetNamedPipeClientProcessId`, `PIPE_REJECT_REMOTE_CLIENTS`, `SetNamedPipeHandleState` |
| `Win32_System_Console` | `AttachConsole`, `ATTACH_PARENT_PROCESS` (§8.1) |
| `Win32_Security_Authorization` | `ConvertStringSecurityDescriptorToSecurityDescriptorW` for the owner-only DACL (only if SDDL route taken; drop + log if unavailable — see Risk R2) |
| already present | `Win32_Foundation` (handles/errors), `Win32_Storage_FileSystem` (`CreateFileW`, `ReadFile`/`WriteFile`), `Win32_Security` (`SECURITY_ATTRIBUTES`), `Win32_System_Threading` (already used) |

### 2.4 Threading: how requests reach the UI thread (all state mutation stays there)

```
CLI process ──pipe──▶ pipe accept thread (jiggler-ipc) ──EventLoopProxy──▶ winit UI thread (App)
                      │  serve loop, per-connection threads (≤4)            │ UserEvent::Ipc(req)
                      │                                                     │ handle_ipc_request()  (§5–6)
                      └── mpsc reply channel ◀── App writes IpcResponse ────┘
```

- Server shape (new `src/ipc.rs`): a long-lived accept loop on thread `jiggler-ipc`. Each accepted connection is served on its own short thread, bounded to 4 concurrent (semaphore/`AtomicUsize` counter; excess connections are closed immediately — client sees `ipc_busy`, §2.6). Serving = read one framed request → build `IpcJob { request, reply_tx: mpsc::Sender<IpcResponse> }` → `proxy.send_event(UserEvent::Ipc(job))` → wait `reply_rx.recv_timeout(remaining_budget)` → write framed response → disconnect/close → loop to `CreateNamedPipeW` (fresh pipe instance per connection, standard pattern). Sequential single-threaded serving is acceptable, but per-connection threads are specified because one wedged client (connects, sends nothing) must not starve a second agent; per-connection thread blocked on read is abandoned-and-detached on timeout (same-user local dev tool; process exit reaps it).
- **UI-thread invariant**: `App` state (`enabled`, `config`, `scheduler`, `gate`, hotkey controller calls) is touched only inside `App::handle_ipc_request`, executed from `ApplicationHandler::user_event` (`src/app.rs:352`) on the winit thread — identical to menu/hotkey paths. Pipe threads never touch `App`.
- **Settings modal**: while the nested dialog loop runs (`App::open_settings`, `src/app.rs:201`), winit will not deliver `user_event`s. Therefore `App` owns `ipc_busy: Arc<AtomicBool>` (cloned into the pipe server at spawn). `open_settings` sets it `true` **before** `gate.suspend()` (step 0 of the existing sequence) and clears it **after** `gate.resume()` (step 4, `src/app.rs:249-252`). Pipe thread checks it before forwarding: if set → immediate `busy/settings_open` response (exit 6), no UI hop, no queueing. Applies to **all** IPC commands including `status` (uniform rule, simple for agents: retry after dialog closes; offline `diagnostics` still works, §7).
- **Stale queued jobs**: a job forwarded just before the dialog opened may sit in winit's queue and execute after the dialog closes. Each `IpcJob` carries `enqueued_at: Instant` + `deadline` (server-side budget, §2.5). At handler entry, if `Instant::now() > deadline`, drop the job (reply channel already timed out server-side; send is a no-op) — never execute a stale mutation. This mirrors the hotkey gate's "queued presses must not fire after the dialog" invariant (`src/app.rs:355-362`).

### 2.5 Timeouts & budgets

| Budget | Value | Notes |
|---|---|---|
| Client `--timeout-ms` | default `5000`, range `100..=60000` | Covers connect (incl. `WaitNamedPipe` retries) + send + read-response. |
| Server per-request budget | `min(client_timeout, 30s)` | Server waits on reply channel only this long; on expiry closes connection. |
| `HotkeyController::apply` | existing 2 s (`src/hotkey_thread.rs:25`) | Worst-case contributor inside `settings set`; fits default 5 s budget. Do not raise client default silently — agents hitting timeouts pass larger `--timeout-ms`. |
| Stale-job drop | job deadline = enqueue + server budget | §2.4. |

Client read uses a reader thread + `mpsc::recv_timeout` (synchronous pipe `ReadFile` cannot be timed out portably); on timeout the CLI exits and the blocked thread dies with the process. Server side uses the reply-channel timeout above — no overlapped I/O anywhere, keeping the Win32 surface small.

### 2.6 Tray-not-running detection & races

Client connect = `CreateFileW(\\.\pipe\Local\Jiggler, GENERIC_READ|GENERIC_WRITE, 0, OPEN_EXISTING)`:

| Outcome | Meaning | CLI result |
|---|---|---|
| `ERROR_FILE_NOT_FOUND` (2) | No pipe instance exists → tray not running (or IPC failed to start) | exit 3 `tray_not_running` |
| `ERROR_PIPE_BUSY` (231) | All 4 instances busy (tray up, agents colliding) | `WaitNamedPipeW` retry loop, 50 ms sleeps, until timeout budget exhausted → exit 6 `ipc_busy` |
| `ERROR_ACCESS_DENIED` (5) | Something owns the name but DACL rejects us (squatter / foreign logon session object) | exit 5 `ipc_access_denied` (do **not** claim "tray down" — it may be up but unreachable) |
| success | send framed request, read framed response (§3) | map response (§3.4, §4) |

Tray-starting race: pipe server is spawned in `app::run()` **after** the mutex is acquired and `App` is constructed, **before** `event_loop.run_app(...)` (`src/app.rs:112-113`). Jobs arriving before `resumed()` are queued by winit and run with valid `App` fields (`tray: None` is already handled by `refresh_tray`, `src/app.rs:281-288`; `started_at`/`config_warning` exist from construction). So "pipe exists but UI not ready" needs no special case — the stale-deadline guard (§2.4) covers pathological delays. Client-side: a tray that exits mid-request surfaces as broken pipe → exit 5 `ipc_disconnected` (response may or may not have been applied — see §12, agents re-`status` to confirm).

Server shutdown: `run()` owns an `IpcServer` handle (shutdown `AtomicBool` + join). After `run_app` returns, flag is set, a dummy client connection wakes the accept loop, thread is joined with a bounded wait, then the `InstanceGuard` drops. Pipe creation failure at startup does not abort `run()` (§2.3).

Protobuf/JSON framing note: message-mode pipes were considered and rejected — byte mode + explicit 4-byte LE length prefix gives identical guarantees with one code path for partial reads, and lets the fake transport in tests be a plain byte channel.

---

## 3. Wire protocol (pipe)

### 3.1 Framing

`[u32 LE payload_len][payload_len bytes UTF-8 JSON]` per message, one request then one response per connection, then close. `payload_len` max: request `65536`, response `262144` (256 KiB — sized for `diagnostics` log tail, §7). Oversized/incomplete frame → close connection; server logs WARN once per connection (coalesced by `Diagnostics`), never crashes. Reads loop until frame complete or EOF.

### 3.2 Request

```json
{
  "schema": "jiggler.ipc.v1",
  "id": "<client_pid>-<counter>-<nanos>",
  "command": "status | start | stop | toggle | settings_get | settings_set | diagnostics_live",
  "args": { }
}
```

| Field | Rule |
|---|---|
| `schema` | Must equal `jiggler.ipc.v1`. Mismatch → server replies `ok:false, code:"protocol_mismatch"` (exit 5 client-side). Unknown `command` → `code:"unknown_command"` (exit 5; client bug, not usage). Missing/malformed JSON → `code:"malformed_request"` (exit 5). |
| `id` | Client-generated (`std::process::id()`, monotonic counter, `Instant` nanos). Server echoes verbatim. Client validates echo; mismatch → exit 5 `malformed_response`. Correlation is per-connection (synchronous), so `id` is a sanity echo, not multiplexing. |
| `args` | Per-command, below. |

Per-command `args`:

| Command | args |
|---|---|
| `status` | `{}` |
| `start` / `stop` / `toggle` | `{"dry_run": bool}` |
| `settings_get` | `{}` |
| `settings_set` | `{"dry_run": bool, "patch": {"interval_ms"?:int,"move_x"?:int,"move_y"?:int,"hotkey"?:string,"toast_enabled"?:bool,"toast_alpha"?:int}}` — `hotkey` canonicalized-or-empty string; absence = unchanged. |
| `diagnostics_live` | `{"log_tail_lines": int}` (0..=100; client clamps) → returns live fields + tail lines read server-side from `Diagnostics::path()` (`src/diagnostics.rs:176`) |

### 3.3 Response

```json
{
  "schema": "jiggler.ipc.v1",
  "id": "<echoed>",
  "ok": true,
  "data": { },
  "error": null
}
```

Error object (both wire and CLI envelope use this shape):

```json
{"code":"validation_error","message":"Interval must be between 100 and 300000 ms.","details":{"field":"interval_ms"}}
```

- `code`: stable `snake_case` machine string (§4.3) — agents branch on this, never on `message`.
- `message`: human sentence (may quote `Config::validate()` / `Hotkey::parse()` errors verbatim — reuse, don't paraphrase).
- `details`: object (possibly `{}`); machine-usable extras e.g. `field`, `changed_fields`, `hotkey_error`, `windows_error`.

Bounds: request > 64 KiB or response would exceed 256 KiB (server truncates log tail, never errors for size) → connection closed / truncated tail respectively. Invalid UTF-8 → `malformed_request`.

### 3.4 Client-side vs server-side validation (single authority each)

| Check | Where | Authority |
|---|---|---|
| Flag syntax, unknown flags, `--timeout-ms` range, conflicting flags, `dry_run` on read-only cmd, empty patch | client | parser (§1) |
| Numeric *types* parse (e.g. `--interval-ms abc`) | client → exit 2 | `str::parse` |
| Hotkey text parse | client early-fail (`Hotkey::parse`, `src/hotkey.rs:275`) **and** server re-check | same function, both sides — no duplicated rules |
| Merged-config bounds, both-axes-zero, hotkey invariants | **server only** | `Config::validate()` (`src/config.rs:63`) — client has no base config (tray is truth), so client-side bounds checks on individual numbers are best-effort display only; server verdict is final. Client must not invent its own bound constants. |
| Patch unknown keys / wrong JSON types | server → `validation_error` with `details.key` | serde deny-unknown-fields on the patch struct (§6) |
| Persist | server | `Config::save_to` (`src/config.rs:141`, itself validates) |

Exit-code mapping is a pure function of the response `error.code` (§4.3 table lives in `src/cli.rs` as one match — unit-tested, §10).

---

## 4. CLI output contract

### 4.1 Envelope

Exactly one JSON object, compact (single line), terminated by `\n`, on **stdout** for success. Errors: the same envelope shape as a single JSON object on **stderr**, and **stdout stays empty**. Rationale: unix convention; agents that capture only stdout get clean success parses; the exit code disambiguates. `--human` replaces both with text (success→stdout, errors→stderr, same exit codes).

```json
{"ok":true,"schema":"jiggler.cli.v1","command":"status","dry_run":false,"data":{...},"error":null}
```

| Field | Rule |
|---|---|
| `ok` | bool. `false` iff `error != null` — except the documented partial-failure case (§6.3): `ok:false` with `data` populated. |
| `schema` | Always `"jiggler.cli.v1"` (CLI/output schema; distinct from wire `jiggler.ipc.v1`). Bump on breaking envelope change. |
| `command` | Canonical command name (`status`, `start`, … `settings set` → `"settings_set"`, `settings get` → `"settings_get"`, `diagnostics`, `version`, `help`). |
| `dry_run` | Echo of the flag (present on all commands; `false` for read-only/meta). |
| `data` | Command payload (§5.3, §6, §7); `null` on pure errors; populated on partial failure (§6.3). |
| `error` | `{code,message,details}` (§3.3) or `null`. |

Nothing else is ever written to stdout/stderr in CLI mode: no logging (tray logs go to the file, `Diagnostics`), no panic text (panics aborted via `panic = "abort"` release profile — parser/executor code must be panic-free on user input: no `unwrap`/`expect`/indexing on argv-derived data; add a clippy-clean discipline note in code review, §10).

### 4.2 Exit codes

| Exit | Class | `code` values (stable) |
|---|---|---|
| 0 | ok | — (`ok:true`) |
| 1 | internal / server IO | `internal_error`, `persist_failed` |
| 2 | usage (client-side parse) | `usage_error`, `unknown_command`, `unknown_flag`, `conflicting_output_flags`, `flag_not_allowed`, `empty_settings_patch`, `invalid_timeout`, `invalid_argument_encoding` |
| 3 | tray not running | `tray_not_running` |
| 4 | validation | `validation_error` |
| 5 | IPC / protocol | `ipc_error`, `ipc_timeout`, `ipc_disconnected`, `ipc_access_denied`, `protocol_mismatch`, `malformed_request`, `malformed_response`, `unknown_command` (wire-level) |
| 6 | busy / conflict | `busy` (`details.reason:"settings_open"`), `ipc_busy` |
| 7 | partial failure | `hotkey_registration_failed` (persisted + applied, hotkey not registered — §6.3) |

Agents branch on `code` first, exit code as coarse class. Mapping `code → exit` is total: unmapped codes default to 1 `internal_error` (defensive; test asserts every code in §4.2 appears in the table).

### 4.3 Machine codes inventory (exhaustive for v1)

`usage_error, unknown_command, unknown_flag, conflicting_output_flags, flag_not_allowed, empty_settings_patch, invalid_timeout, invalid_argument_encoding, tray_not_running, validation_error, ipc_error, ipc_timeout, ipc_disconnected, ipc_access_denied, ipc_busy, protocol_mismatch, malformed_request, malformed_response, busy, persist_failed, hotkey_registration_failed, internal_error`. Adding a code is additive-safe; renaming/removing is a schema break (bump `jiggler.cli.v1`).

### 4.4 `--human` rendering (minimal, cheap)

One short line per command on success; errors: `error: <message>` on stderr. Examples (exact strings are implementer's, tests pin status/start/stop):

```
enabled=true interval_ms=1000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J toast_enabled=true toast_alpha=178
started (already_on=false)
settings: interval_ms=5000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J toast_enabled=true toast_alpha=178 (saved=true)
```

`--human` never changes exit codes or semantics. `--help` text is human regardless of `--json` (§1.2).

---

## 5. State semantics (`status` / `start` / `stop` / `toggle`)

### 5.1 Status payload (`data` for `status` and live part of `diagnostics`)

```json
{
  "running": true,
  "enabled": false,
  "config": {"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178},
  "settings_open": false,
  "hotkey_thread_running": true,
  "scheduler_running": false,
  "next_deadline_ms": null,
  "uptime_ms": 123456,
  "pid": 1234,
  "version": "0.2.0",
  "config_path": "C:\\Users\\x\\AppData\\Local\\Jiggler\\config.toml",
  "log_path": "C:\\Users\\x\\AppData\\Local\\Jiggler\\jiggler.log",
  "config_warning": null
}
```

| Field | Source | Notes |
|---|---|---|
| `running` | IPC success implies true | CLI sets `false` only in offline diagnostics (§7) |
| `enabled` | `App.enabled` | |
| `config.*` | `App.config` (tray truth, not file re-read) | `hotkey` = `Hotkey::format()` canonical (`""` when disabled); `hotkey_disabled` disambiguates empty string for agents; `toast_enabled` (bool, default `true`) and `toast_alpha` (int `20..=255`, default `178`) follow `hotkey_disabled` |
| `settings_open` | `App.settings_open` — will be `false` in any successful response (busy gate, §2.4) but kept for schema completeness/future queueing | |
| `hotkey_thread_running` | `HotkeyController::is_running()` (`src/hotkey_thread.rs:245`) | `false` ⇔ registration thread died at startup (`disabled()` controller) |
| `scheduler_running` | `JiggleScheduler::is_running()` (`src/scheduler.rs:69`) | Normally `== enabled` |
| `next_deadline_ms` | `scheduler.next_deadline()` (`src/scheduler.rs:74`) minus `Instant::now()`, ms; `null` when stopped | Relative only — `Instant` is not serializable across processes |
| `uptime_ms` | `Instant::now() - App.started_at` (new field, set in `App::new`, `src/app.rs:143`) | |
| `pid` | server `std::process::id()` | Lets agents detect tray restarts |
| `version` | `env!("CARGO_PKG_VERSION")` | Tray's build version (may differ from CLI's — same exe normally, but surfaced for skew detection) |
| `config_path` | `App.config_path` | |
| `log_path` | `Diagnostics::path()` (`src/diagnostics.rs:176`) | `App.diagnostics` field |
| `config_warning` | **new** `App.config_warning: Option<String>` — stored from `loaded.warning` in `run()` (currently only logged + message-boxed, `src/app.rs:66-75`) | `null` when file loaded cleanly/missing |

### 5.2 `set_enabled` refactor (single path for tray/hotkey/CLI)

`App::toggle()` (`src/app.rs:183-198`) is refactored:

```text
fn set_enabled(&mut self, target: bool) -> bool /* changed */ {
    if self.enabled == target { return false }          // idempotent: NO pulse, NO scheduler touch, NO tray refresh, NO log
    self.enabled = target;
    if target { if let Some(p) = self.scheduler.start(now) { self.inject(p) } }  // immediate positive pulse, as today
    else { self.scheduler.stop() }
    self.refresh_tray();
    log ON/OFF;
    true
}
fn toggle(&mut self) { self.set_enabled(!self.enabled); }   // menu + hotkey call sites unchanged (app.rs:323, 360)
```

IPC mapping: `start → set_enabled(true)`, `stop → set_enabled(false)`, `toggle → set_enabled(!enabled)`. `toggle`'s current `!enabled` read must happen on the UI thread inside the handler (it does — handler runs there).

Dry-run for start/stop/toggle: server computes `target` (`toggle` → `!enabled`), returns `changed = (target != enabled)` and resulting `enabled = target`, mutates nothing (no pulse, no scheduler, no tray refresh, no log).

### 5.3 Examples

```powershell
jiggler.exe status
```
```json
{"ok":true,"schema":"jiggler.cli.v1","command":"status","dry_run":false,"data":{"running":true,"enabled":false,"config":{"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178},"settings_open":false,"hotkey_thread_running":true,"scheduler_running":false,"next_deadline_ms":null,"uptime_ms":8421,"pid":9182,"version":"0.2.0","config_path":"C:\\Users\\x\\AppData\\Local\\Jiggler\\config.toml","log_path":"C:\\Users\\x\\AppData\\Local\\Jiggler\\jiggler.log","config_warning":null},"error":null}
```

```powershell
jiggler.exe start          # tray was OFF → immediate pulse happens here
jiggler.exe start          # already ON → no second pulse
```
```json
{"ok":true,"schema":"jiggler.cli.v1","command":"start","dry_run":false,"data":{"enabled":true,"changed":true},"error":null}
{"ok":true,"schema":"jiggler.cli.v1","command":"start","dry_run":false,"data":{"enabled":true,"changed":false},"error":null}
```

`toggle` data: `{"enabled":<resulting>,"changed":true}` (toggle always changes unless dry-run reporting). `stop` mirrors `start`.

Tray down (`status`/`start`/`settings get`):
```powershell
jiggler.exe start
```
stderr, exit 3:
```json
{"ok":false,"schema":"jiggler.cli.v1","command":"start","dry_run":false,"data":null,"error":{"code":"tray_not_running","message":"Jiggler tray is not running (no IPC pipe found in this session). Start the tray app first.","details":{}}}
```

Usage error (stderr, exit 2):
```json
{"ok":false,"schema":"jiggler.cli.v1","command":"bogus","dry_run":false,"data":null,"error":{"code":"unknown_command","message":"Unknown command \"bogus\".","details":{"command":"bogus","known_commands":["status","start","stop","toggle","settings get","settings set","diagnostics","version","help"]}}}
```

---

## 6. Settings semantics

### 6.1 `settings get`

IPC `settings_get` → `data`:

```json
{"enabled":false,"config":{"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178},"config_path":"…\\config.toml","config_warning":null}
```

(Subset of §5.1 — same `config` object construction, shared helper on `App`.)

### 6.2 `settings set` server flow (UI thread, in order)

Extract the apply logic into a testable free function in `src/ipc.rs` (generic over seams, §9), called by `App::handle_ipc_request`:

```text
execute_settings_set(current: Config, patch, dry_run, persister, hotkey_applier, path)
  1. merged = current with patch fields applied        // tray's CURRENT config is the base — never re-read the file (§12)
  2. merged.validate()?          → validation_error (exit 4)   // Config::validate, src/config.rs:63
  3. if dry_run → return Ok({config:merged, changed_fields, persisted:false, applied:false, hotkey_registered:null})
  4. persister.save(&merged, path)?  → persist_failed (exit 1)  // Config::save_to BEFORE applying — mirrors Settings invariant
     // on failure: in-memory config, scheduler, registration all untouched
  5. changed_fields = fields where merged != current (names: interval_ms|move_x|move_y|hotkey|toast_enabled|toast_alpha, in that order)
  6. (caller) self.config = merged; self.scheduler.set_config(merged)
  7. hotkey_applier.apply(merged.hotkey)  → Ok: hotkey_registered=true
                                          → Err(e): partial failure, §6.3 (log WARN, NO message box)
  8. pulse rule (caller, mirrors Save resume, app.rs:267-272):
       if was_enabled { scheduler.start(now) + inject immediate pulse }
       else { scheduler.stop() }   // defensive; no pulse when OFF
```

Notes:

- **No gate suspend/resume** for CLI-driven set. Justification: `suspend()` exists for the capture dialog (suppress self-swallow while capture listens + invalidate queued presses across the nested loop, `src/app.rs:215-252`). The CLI path has no nested loop and no capture; it runs synchronously on the UI thread and `HotkeyController::apply` (≤2 s, `src/hotkey_thread.rs:255`) already serializes unregister→register on the worker. Presses queued during apply carry a still-current token and toggle afterwards — correct, same as any hotkey press during a tray toggle. Adding suspend/resume would needlessly invalidate a legitimately queued press.
- **Settings dialog open** → pipe pre-check `busy/settings_open` (§2.4) before this ever runs. No race with the dialog's draft.
- Save-before-apply (step 4 before 6) is the existing invariant (`src/app.rs:230-236`, `src/settings.rs:752`); a persist failure leaves the running app exactly as before.
- External file edits while tray runs are invisible to this flow (base = in-memory config). Documented in §11/§12; next tray restart re-reads the file via existing `load_from`.

### 6.3 Partial failure — unambiguous semantics (persisted, registration failed)

`apply_registration` unregisters the old combo before registering the new one (`src/hotkey_thread.rs:342-364`), so on failure **nothing** is registered — there is no "keep old registration" outcome to offer. Response (stderr envelope, **exit 7**, `ok:false`, `data` populated):

```json
{"ok":false,"schema":"jiggler.cli.v1","command":"settings_set","dry_run":false,
 "data":{"config":{"interval_ms":5000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+X","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178},
         "changed_fields":["interval_ms","hotkey"],"persisted":true,"applied":true,"hotkey_registered":false},
 "error":{"code":"hotkey_registration_failed","message":"The Ctrl+Alt+X shortcut is already used by another application.","details":{"hotkey_error":"The Ctrl+Alt+X shortcut is already used by another application.","config_persisted_path":"…\\config.toml"}}}
```

Truth agents can rely on: config **is** saved and **is** live in the tray (scheduler included); only the OS hotkey registration failed; tray keeps toggling via menu/CLI; no modal warning box was shown (CLI-driven failure is logged via `Diagnostics::warn` only — deliberate deviation from the GUI Save path's `report_hotkey_failure`, `src/app.rs:254-278`, whose one-warning-box rule is for interactive saves; a surprise modal from an agent command would violate §1.4). Next GUI Settings Save/Cancel re-registers and follows existing box rules unchanged.

Full-success `settings set` data: `{"config":{…},"changed_fields":[…],"persisted":true,"applied":true,"hotkey_registered":true}`. `changed_fields:[]` (patch equals current) is still a successful save (file rewritten with same values) — `persisted:true`. Dry-run data: `{"config":{…would-be…},"changed_fields":[…],"persisted":false,"applied":false,"hotkey_registered":null}` and touches nothing (no save, no registration, no pulse, no scheduler change).

Validation error example (stderr, exit 4; stdout empty):
```json
{"ok":false,"schema":"jiggler.cli.v1","command":"settings_set","dry_run":false,"data":null,"error":{"code":"validation_error","message":"Interval must be between 100 and 300000 ms.","details":{"field":"interval_ms"}}}
```
(`details.field` populated when the failing field is identifiable from the `validate()` message prefix mapping — implementer maps the four known `Config::validate` messages + hotkey parse failure to fields; unmapped → omit `field`. Messages themselves come from existing code verbatim.)

---

## 7. Diagnostics

`jiggler.exe diagnostics [--lines N] [--require-running] [--timeout-ms N]`. **Works tray-down** (bootstrap diagnosis is the point), exit 0, unless `--require-running` and tray unreachable → exit 3. `--lines` default 20, range `0..=100` (else exit 2).

Merge rule: CLI computes offline fields locally (read-only), then probes IPC `diagnostics_live` with the timeout budget. Live failure of any kind (not-running, busy, timeout) degrades `tray` to `{"running":false}` (or busy reason in `details`) — never fails the command unless `--require-running`. File-vs-live config are separate keys (they can legitimately differ, §6.2 last note).

Offline (CLI-computable, no IPC):

| Field | Source |
|---|---|
| `version` | `CARGO_PKG_VERSION` (CLI build) |
| `file.config_path`, `file.log_path` | `platform::data_directory()` (`src/platform.rs:103`) + `CONFIG_FILE_NAME` / `"jiggler.log"` |
| `file.config_exists`, `file.log_exists` | `Path::exists()` |
| `file.config`, `file.config_valid`, `file.config_warning`, `file.config_source` | `config::load_from(path)` **read-only** (`src/config.rs:87`) — never `save_to`, invalid file preserved per invariant. `config_source`: `"file"` (valid) / `"default_missing"` / `"default_invalid"` (warning present). `config_valid = warning.is_none()`. |
| `file.log_tail` | Last N lines of `jiggler.log`, read bounded: seek to `len-64KiB` tail if larger, split lines, keep last N, truncate each line to 500 chars. Missing log → `[]`. Never follows/rotates the file; ignores read errors → `[]` + `file.log_tail_error` string. CLI-side (same code path tray-down). |

Live (IPC `diagnostics_live`, §3.2 → `tray` object):

| Field | Source |
|---|---|
| `running:true`, `enabled`, `config`, `settings_open`, `hotkey_thread_running`, `scheduler_running`, `next_deadline_ms`, `uptime_ms`, `pid`, `version` (tray build) | §5.1 fields |
| `log_tail` | server reads its own `Diagnostics::path()` tail (same bounding rules) — used **instead of** offline tail when live succeeds (fresher + proves readability); offline tail remains fallback when tray-down |

Example (tray down):
```json
{"ok":true,"schema":"jiggler.cli.v1","command":"diagnostics","dry_run":false,"data":{"version":"0.2.0","tray":{"running":false},"file":{"config_path":"C:\\Users\\x\\AppData\\Local\\Jiggler\\config.toml","config_exists":true,"config":{"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178}, "config_valid":false,"config_warning":"Configuration is corrupt: …","config_source":"default_invalid","log_path":"…\\jiggler.log","log_exists":true,"log_tail":["1712… INFO Jiggler started; jiggling is OFF"]}},"error":null}
```

---

## 8. `main.rs` dispatch, console, parser

### 8.1 Console attach (the `windows_subsystem = "windows"` problem)

`src/main.rs:3` suppresses the console; a GUI-subsystem process launched from a terminal inherits std handles only if the parent console exists, and Rust's `std::io::stdout()` may cache a null/invalid handle from process start. Specified approach, CLI mode only, **before any output**:

```text
attach_console():
  unsafe AttachConsole(ATTACH_PARENT_PROCESS)     // (-1 as u32); ignore failure (already attached / parent has none)
  stdout_writer = OpenOptions::write(true).open("CONOUT$")  // fresh handle to parent console
                  .or_else fallback std::io::stdout() if that fails
  stderr_writer = OpenOptions::write(true).open("CONERR$")
                  .or_else fallback std::io::stderr()
```

All CLI output goes through `cli::write_stdout(&str)` / `write_stderr(&str)` taking `&mut dyn Write` obtained above — **never `println!`/`eprintln!` in CLI paths** (grep-auditable). Rationale for `CONOUT$` reopen over plain `AttachConsole` + `println!`: reopening bypasses any std handle cached before attach. If launched with no parent console (e.g. double-click with args — degenerate case): both opens fail, fallbacks are null handles, writes no-op, exit code still returned; document as unsupported (agents always have a console/pipe parent).

### 8.2 Dispatch & mutex

```text
main() -> ExitCode:                       // src/main.rs
  args = env::args_os().collect()
  if args.len() == 1 {                    // GUI path — byte-for-byte existing behavior
      match jiggler::run() { Ok(()) => ExitCode::SUCCESS,
                             Err(e) => { platform::show_error(...); ExitCode::from(1) } }   // was implicit 0; now 1 — noted behavior change, GUI-fatal only
  } else {                                // CLI path
      jiggler::cli::dispatch(args)        // NEVER calls platform::acquire_instance (mutex is GUI-only, app.rs:53)
                                          // NEVER show_error/show_warning, NEVER enable_dpi_awareness
  }
```

`Local\Jiggler` mutex is taken only inside `app::run()`; CLI invocations neither take it nor exit silently because of it — a CLI `status` while tray runs is the primary use case. `panic = "abort"` (release profile, `Cargo.toml:43`) stays: CLI code paths must be panic-free on untrusted argv/pipe input.

### 8.3 Parser (hand-rolled; clap rejected)

Decision: **hand-rolled parser, no clap.** Why: repo pins every dep with `=` (`Cargo.toml:17-34`) and carries zero CLI-parsing deps; clap (+ `clap_builder`/`anstream`/`anstyle`…) buys help rendering we'd override anyway (clap's errors/exit codes are human-text-shaped, fighting the JSON contract), inflates the portable binary, and its derive API is a second config surface agents of this codebase don't need. Hand-rolled grammar here is ~6 commands × 6 flags — one pure function, exhaustively unit-tested (§10).

Parser contract (`cli::parse_args(args: &[OsString]) -> Result<ParsedCommand, CliEnvelopeError>`, **pure**, no IO/console/pipe):

- Operates on `args_os`; tokens needing `&str` use `to_str()` → `invalid_argument_encoding` (exit 2) on `None`, except path-valued flags (`--settings-file`) which keep `OsString`/`PathBuf`.
- `--help`/`-h` detection: scan the command's tokens first; `--help` anywhere (even with other invalid flags?) — specified order: if first token is a known command and any later token is `--help`/`-h`, return `Help{topic}` ignoring other tokens. `jiggler --help`, `jiggler help`, `jiggler help <cmd>`, `jiggler <cmd> --help` all → help, exit 0. `jiggler help bogus` → exit 2 `unknown_command` (help for nonexistent topic is a usage error). This keeps `--help` reliable for agents probing.
- `ParsedCommand` enum: `Gui` (unreachable from parser — main handles len==1), `Help{topic:Option<String>}`, `Version{output}`, `Status{output,timeout_ms}`, `SetEnabled{action:Start|Stop|Toggle,output,dry_run,timeout_ms}`, `SettingsGet{…}`, `SettingsSet{output,patch:SettingsPatch,dry_run,source:Flags|Inline(String)|File(PathBuf)|Stdin,timeout_ms}`, `Diagnostics{output,lines,require_running,timeout_ms}`. `SettingsPatch { interval_ms:Option<u64>, move_x:Option<i32>, move_y:Option<i32>, hotkey:Option<Hotkey>, toast_enabled:Option<bool>, toast_alpha:Option<i32> }` — hotkey parsed at parse-time via `Hotkey::parse` (error → exit 4 `validation_error` immediately, `details.field:"hotkey"`; this is the one validation done client-side besides integer syntax because the rest of validation is context-free; `toast_alpha` range is validated server-side).
- `--flag=value` split on first `=`; value flags missing value (`--interval-ms` last token) → exit 2. `--hotkey=` (empty after `=`) is a present empty value.
- JSON patch sources resolved in `run_cli` (IO step), merged under flags (§1.3); malformed JSON patch → exit 4 `validation_error` (`details.source:"settings_json"|"settings_file"|"stdin"`); unreadable `--settings-file` → exit 4? No — file-not-found is caller error: exit 2 `usage_error` with `details.path`. Stdin oversize (>64 KiB) → exit 4 `validation_error` (`message_size_exceeded` in details; keep `code:"validation_error"`).

Output rendering (`cli::render(envelope, output_mode) -> String`) is pure and unit-tested (§10). `run_cli(parsed, transport_factory, stdout_writer, stderr_writer) -> ExitCode` takes injected writers + transport so tests never touch console/pipes (§10).

Dependencies added: `serde_json` pinned exact style — `serde_json = "=1.0.<latest at implementation>"`, default features (std). Justification: wire + envelope JSON; `serde`/`toml` already present but TOML is for config files, not a JSON wire codec. No other new crates.

---

## 9. File plan

| File | Action | Purpose |
|---|---|---|
| `src/ipc.rs` | **create** | Wire types (`IpcRequest`/`IpcResponse`/`SettingsPatchWire`, schema consts, size consts); framing read/write over `Read`/`Write`; `Transport` client trait + prod named-pipe client (`PipeTransport`); pipe **server** (`IpcServer::spawn(proxy, busy_flag, shutdown)`, accept loop, per-conn threads ≤4, DACL construction); pure `execute_settings_set` + `apply_patch` generic over `ConfigPersister`/`HotkeyApplier` seam traits; `#[cfg(test)]` fake transport + fake executor tests |
| `src/cli.rs` | **create** | `parse_args` (pure), `ParsedCommand`, envelope types + `code→exit` table, `render` (JSON/human), `attach_console` + writer acquisition, `run_cli` (injected transport/writers, offline diagnostics), help texts; `#[cfg(test)]` parser/renderer/exit-map tests |
| `src/app.rs` | modify | `UserEvent::Ipc(IpcJob)` variant; `App.set_enabled(target)->bool` refactor + `toggle()` delegating; new fields `started_at`, `config_warning`, `ipc_busy: Arc<AtomicBool>`; set/clear `ipc_busy` in `open_settings` around existing steps; `handle_ipc_request(req, deadline) -> IpcResponse` (stale-job drop, settings_open guard, status/config builders, `settings_set` via `ipc::execute_settings_set` with prod seams); `run()`: store `loaded.warning`, spawn `IpcServer` after `App::new` before `run_app`, join after loop |
| `src/main.rs` | modify | `main() -> ExitCode`; no-args → existing GUI+message-box path; args present → `jiggler::cli::dispatch(args_os)`; no mutex/console side effects in CLI branch |
| `src/lib.rs` | modify | `pub mod cli; pub mod ipc;` |
| `Cargo.toml` | modify | `windows-sys` += `Win32_System_Pipes`, `Win32_System_Console`, (`Win32_Security_Authorization` if SDDL path taken); += `serde_json = "=<pinned>"` |
| `Cargo.lock` | modify | regenerated by `cargo check` (release workflow requires up-to-date lockfile) |
| `README.md` | modify | New "CLI (agents and scripts)" section after Keyboard shortcut: command table, JSON-first contract, exit codes, `--dry-run`, tray-must-be-running caveat, `--human` note |
| `tests/cli.rs` | **create** | Integration tests over `parse_args`/`render`/exit mapping via public `jiggler::cli` API with fake transport (no real pipes/console) |
| `tests/ipc.rs` | **create** (or in-module; prefer in-module `ipc::tests` mirroring `hotkey_thread::tests` fakes, plus integration round-trip here) | Framing round-trip over in-memory `Cursor`/channel pair; `execute_settings_set` seam tests (fake persister/applier) |

Illustrative executor seam (inside `ipc.rs`, pseudocode):

```rust
pub trait ConfigPersister { fn save(&self, cfg: &Config, path: &Path) -> Result<(), String>; }       // prod: cfg.save_to
pub trait HotkeyApplier   { fn apply(&self, hk: Hotkey) -> Result<(), String>; }                       // prod: HotkeyController::apply
pub fn execute_settings_set(current: Config, patch: &SettingsPatch, dry_run: bool,
                            persister: &dyn ConfigPersister, applier: &dyn HotkeyApplier, path: &Path)
    -> Result<SettingsSetOutcome, IpcError>;  // validate → (dry? return) → save → apply; outcome carries changed_fields/persisted/hotkey_registered
```

`App` side supplies closures wrapping `self.config_path`/`self.hotkey`. Hotkey applier failures map to §6.3; persister failures to `persist_failed`.

---

## 10. Testing plan (AGENTS.md-compliant)

Hard constraints (from `AGENTS.md:41-42`): no test calls `RegisterHotKey`/`UnregisterHotKey`, constructs `Win32Registrar`, moves the real pointer, or touches real `%LOCALAPPDATA%` config/log paths. All new tests run under plain `cargo test` in-process, parallel-safe (unique pipe names not needed — no real pipes in tests at all).

| Test file/module | Covers |
|---|---|
| `cli::tests` (in-module) | Parser: every command/flag combo incl. `=` forms, `--json`+`--human` conflict, `--dry-run` on read-only, bad `--timeout-ms`, unknown cmd/flag, missing values, `--hotkey` empty vs `--no-hotkey` conflict, `--help` positions, non-UTF8 token → exit 2. Renderer: exact envelope JSON for success/error/partial (§4.1, §5.3, §6.3 fixtures), `--human` lines. Exit map: every §4.2 code asserts its exit; totality check. |
| `ipc::tests` (in-module, fake transport like `hotkey_thread::tests` fakes at `src/hotkey_thread.rs:493+`) | Framing: round-trip, partial reads, oversized frame rejection, invalid UTF-8. Wire JSON: schema mismatch, unknown command, malformed → error codes. `execute_settings_set` with `FakePersister`/`FakeApplier`: dry-run touches nothing (assert no save/apply calls); save-failure leaves applier uncalled; applier-failure after save → partial outcome (§6.3) with `persisted:true, hotkey_registered:false`; `changed_fields` correctness incl. no-op patch; validation failure calls neither seam. `apply_patch` merge semantics (flags-win merge happens in cli layer; wire patch here). |
| `app` unit-adjacent (in-module `#[cfg(test)]` if feasible without winit) | `set_enabled` idempotency: already-on start emits no pulse — testable only if pulse injection is behind the existing `input::inject_relative` seam… it is a direct fn call (`src/app.rs:292`), so instead test executor-level: `handle_ipc_request` decision logic (`target`, `changed`, stale-drop, busy-guard) extracted as pure fn over `(enabled, config, settings_open, now, deadline)` in `ipc.rs` and unit-tested there. Do **not** refactor injection just for tests. |
| `tests/cli.rs` (integration) | End-to-end `run_cli` with fake transport + `Vec<u8>` writers: `status` success → exit 0 + parseable stdout JSON + empty stderr; fake `tray_not_running` → exit 3 + stderr-only envelope; timeout fake → exit 5; `settings set --dry-run` with injected stdin bytes → asserts transport received `dry_run:true` and nothing applied. Offline `diagnostics` with tempdir `LOCALAPPDATA` override seam: corrupt config file → `config_valid:false`, file bytes unchanged after run (assert read-back equal). |
| existing `tests/config.rs`, `tests/scheduler.rs`, `hotkey`/`hotkey_thread`/`settings` tests | Must pass untouched — GUI behavior regression net. `cargo test --lib hotkey_thread::tests` proves no `RegisterHotKey` in tests still holds. |

Commands (repo order, `AGENTS.md:19-23`):

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --target x86_64-pc-windows-msvc
cargo test --lib cli::tests ipc::tests
cargo test --test cli
```

Manual verification (documented in PR, **warn: moves real pointer once enabled; uses real config/log**):

1. Tray **not** running: `jiggler.exe status` → exit 3 JSON stderr; `jiggler.exe diagnostics` → exit 0 with `tray.running:false` + file fields; `jiggler.exe --help`, `--version` exit 0.
2. Start tray (double-click). `status` → off, default/canonical hotkey. `start` → pointer pulses immediately; second `start` → `changed:false`, no extra pulse. `toggle` → off. `stop` → `changed:false`.
3. `settings set --interval-ms 5000 --dry-run` → would-be config, file mtime/content unchanged (verify by reading config.toml). Then without `--dry-run` → file updated, `status` reflects 5000.
4. `settings set --hotkey "Ctrl+Alt+X"` while `Ctrl+Alt+X` deliberately held by another app (or invalid-for-OS combo) → exit 7, `persisted:true`, `hotkey_registered:false`, **no message box**, tray `settings get` shows new hotkey; GUI Settings Save afterwards re-registers normally.
5. Open GUI Settings dialog, run `jiggler.exe status` → exit 6 `busy/settings_open` immediately (not after timeout); close dialog, `status` works; press queued hotkey during dialog → no toggle after close (existing gate invariant).
6. Two `status` invocations concurrently (parallel shells) → both succeed (pipe instances) or one retries-and-succeeds; none hangs past `--timeout-ms`.
7. `jiggler.exe status --human`, `settings set --stdin` with piped JSON in PowerShell (`'{"move_x":3}' | jiggler.exe settings set --stdin`).

---

## 11. Edge cases

| Case | Specified behavior |
|---|---|
| Settings modal open | All IPC → immediate `busy`/`settings_open` exit 6 (§2.4). Offline `diagnostics` still works. Stale queued job dropped by deadline. |
| Pipe name collision across sessions | `Local\` namespace isolates per session (§2.3); other session's tray invisible → `tray_not_running` is *correct* for this session. Same-session squatter with wrong DACL → `ipc_access_denied` exit 5. |
| Stale pipe (tray crashed, pipe object lingering) | Named-pipe objects die with last handle; crash ⇒ handles closed by OS ⇒ `ERROR_FILE_NOT_FOUND`. No stale-file cleanup needed (advantage over file polling). |
| Oversized request | Frame >64 KiB → server closes connection, WARN log; client sees `ipc_disconnected`/timeout exit 5. Client enforces same bound on `--stdin`/`--settings-file` reads before sending (exit 4). |
| Malformed request/response | `malformed_request`/`malformed_response` exit 5 (§3.2). Never panic. |
| Concurrent CLI invocations | ≤4 pipe instances + `WaitNamedPipe` retry (§2.6); UI serializes execution order (winit queue order = arrival). Two racing `toggle`s both apply sequentially — agents see intermediate states via `status`; documented, not prevented. |
| CLI timeout, tray wedged (UI hung) | Client exits 5 `ipc_timeout` at budget; server eventually drops the reply send; stale-job guard prevents late execution (§2.4). Tray-side wedge (e.g. hotkey worker stuck) bounded by existing 2 s `apply` timeout. |
| Config externally edited while tray runs | Tray ignores until restart (§6.2). `status` shows tray config; offline `diagnostics.file` shows edited file — labeled separately (§7) so agents aren't misled. `config_warning` reflects startup load only. |
| `--dry-run` | Validates fully (merged `validate()` server-side), returns would-be state, **touches nothing**: no persist, no pulse, no registration, no scheduler/tray/log mutation (a WARN-free path; optionally one INFO log line — choose none, to keep "touch nothing" literal). |
| `--human` | §4.4. Parse errors in `--human` mode: usage line + error to stderr, exit 2 (no JSON). |
| Tray exits between connect and response | Broken pipe on read/write → exit 5 `ipc_disconnected`. Mutation may have applied before exit — agents must `status` after restart to confirm (documented; unavoidable without transactions). |
| Hotkey thread dead (`disabled()` controller, `src/app.rs:108`) | `settings set` persist succeeds; `apply` returns "not running" error → §6.3 partial failure (exit 7) with that message. `status.hotkey_thread_running:false` warns agents ahead. No retry loop. |
| Second GUI launch while CLI runs | Unchanged: mutex → silent exit 0 (`src/app.rs:54`). CLI process unaffected. |
| `LOCALAPPDATA` unset | `platform::data_directory()` errors (`src/platform.rs:95-100`). CLI: envelope exit 1 `internal_error` with that message (diagnostics offline needs the dir; live IPC unaffected — but diagnostics still reports the error field rather than crashing). |

---

## 12. Invariants checklist (preserved verbatim from `AGENTS.md`)

- [ ] App starts OFF every launch; second GUI instance exits silently via `Local\Jiggler` mutex. **CLI mode never acquires the mutex** — dispatch branches before `run()` (§8.2), and `acquire_instance` stays called only at `src/app.rs:53`.
- [ ] `windows_subsystem = "windows"` kept; GUI fatal errors still message-box (`src/main.rs:8`); runtime diagnostics still file-only. CLI mode: no message boxes ever, console attached explicitly (§8.1).
- [ ] Immediate positive pulse on start/resume, then alternating; deadlines re-anchored, no catch-up bursts. `set_enabled` reuses `scheduler.start()` path (§5.2); `settings set` resume mirrors Save (§6.2 step 8).
- [ ] Settings modal order unchanged: stop scheduling → `gate.suspend()` → unregister → dialog → save-before-apply on Save → re-register once → `gate.resume()` → resume pulse if was ON (`src/app.rs:215-272`). CLI adds its `ipc_busy` flag set/clear *around* this sequence without altering it (§2.4).
- [ ] Save validates + atomically persists **before** applying — CLI `settings set` same order via `Config::save_to` (§6.2). Unique sibling temp + `MoveFileExW` untouched (`src/config.rs:141-249`).
- [ ] Invalid/corrupt config preserved untouched, defaults used — `load_from` unchanged; offline diagnostics reads only (§7); CLI never rewrites on load/get/status.
- [ ] Relative `MOUSEEVENTF_MOVE` only; desktop check per pulse (`src/input.rs` via `App::inject`, `src/app.rs:291`) — CLI pulses go through the same `inject()`.
- [ ] Tray label/state updates precede fallible icon/tooltip updates; no tray GUID added (`src/app.rs:281-288` unchanged).
- [ ] Global shortcut via dedicated thread, `RegisterHotKey(NULL, …, MOD_NOREPEAT)`, never winit HWND, never `WH_KEYBOARD_LL` — CLI reuses `HotkeyController::apply` (`src/hotkey_thread.rs:255`) as-is.
- [ ] `gate.suspend()` before Settings / `resume()` only after re-registration; stale tokens dropped (`src/app.rs:359`) — untouched; CLI set intentionally does not suspend (§6.2 justification).
- [ ] Registration failure: GUI paths still log once + exactly one warning box; tray menu always works (`src/app.rs:254-265`). CLI-driven set: log only, no box, partial-failure envelope instead (§6.3) — tray toggling unaffected in all paths.
- [ ] No test calls `RegisterHotKey`/`UnregisterHotKey`, constructs `Win32Registrar`, injects pointer events, or uses real config/log paths (§10).
- [ ] Verification order `fmt → clippy -D warnings → test → release build` (§10) run before merge.

---

## 13. Risks & mitigations (top 5)

| # | Risk | Mitigation |
|---|---|---|
| R1 | `AttachConsole` + Rust std handle caching leaves CLI stdout null in some launch contexts (parent pipe vs console vs `Start-Process`). | Reopen `CONOUT$`/`CONERR$` handles (bypass cached std handles) with `std::io` fallback (§8.1); manual-test matrix (§10) includes terminal, redirected-pipe, and PowerShell launches. |
| R2 | windows-sys 0.61 feature/module names for pipes/console/SDDL differ from assumed (`Win32_System_Pipes`, `Win32_Security_Authorization`). | Developer greps vendored registry sources for `CreateNamedPipeW`/`AttachConsole` before writing `ipc.rs`/`cli.rs`; if SDDL conversion unavailable, ship `Local\` + default DACL + client-PID/session check and log the weaker posture (§2.3) — never block the feature on the DACL nicety. |
| R3 | IPC job queued pre-dialog executes post-dialog with stale intent. | Per-job deadline + drop (§2.4); `ipc_busy` pre-check makes the window tiny. |
| R4 | `settings set` blocks UI thread up to ~2 s in `apply` while pulses due — GUI feels hung briefly, IPC `status` queues behind it. | Same bound as existing GUI Save path (`APPLY_TIMEOUT`, `src/hotkey_thread.rs:25`); scheduler re-anchors after (no burst, existing invariant); client default budget 5 s > 2 s. Documented, accepted. |
| R5 | Agent misreads offline `diagnostics.file.config` as live truth after external edit. | Separate `file`/`tray` keys + `config_source` (§7); README caveat. |

Open questions: none blocking. (Minor, implementer defaults in doc: `--lines` default 20; `version` values pinned to `Cargo.toml` version; GUI fatal-exit becomes 1 (§8.2).)

---

## Appendix A. Command quick reference (for README + `--help`)

```text
jiggler.exe                 start tray (GUI, starts OFF)
jiggler.exe status          show enabled state + effective config (JSON)
jiggler.exe start           turn jiggling ON (idempotent; immediate pulse)
jiggler.exe stop            turn jiggling OFF (idempotent)
jiggler.exe toggle          flip ON/OFF, returns new state
jiggler.exe settings get    show tray's effective config
jiggler.exe settings set    update config: --interval-ms N --move-x N --move-y N
                            --hotkey TEXT | --no-hotkey [--toast | --no-toast] [--toast-alpha N]
                             [--settings-json J | --settings-file P | --stdin]
jiggler.exe diagnostics     file/log diagnosis + live tray fields when running (--lines N, --require-running)
jiggler.exe --version       print version JSON (no tray needed)

Global flags: --json (default) | --human   --dry-run (mutating cmds)   --timeout-ms N (default 5000)
Exit codes: 0 ok · 1 internal · 2 usage · 3 tray-not-running · 4 validation · 5 ipc · 6 busy · 7 partial-failure
```

---

## Errata — resource untangle (2026-12)

Deliberate, PM-approved change recording: nested-object key order now follows this document's spec order (insertion order — e.g. `config` objects emit `interval_ms, move_x, move_y, hotkey, hotkey_disabled, toast_enabled, toast_alpha` — additive toast keys were appended at the end so pre-existing relative order stayed unchanged) instead of the de facto byte order produced by serde_json's BTree-sorted `Map` at HEAD (`a7333dc`). Top-level envelope field order and all wire/command fields are unchanged; JSON objects are unordered by definition, and consumers must branch on `code`/keys, never on nested byte order. No other schema, exit-code, or semantics errata: wire shapes, envelope fixtures, and partial-failure behavior remain as specified above.
