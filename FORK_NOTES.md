# wayland-mcp fork notes (fatterthancat/wayland-mcp)

Base: upstream `alex-oleshkevich/wayland-mcp` **v0.6.0** (commit `96131e6`).
Fork version: **0.6.1-fork.2**. Target: KDE Plasma Wayland + XWayland/Proton
desktop/game computer-use, with the existing OpenCode profile.

## What changed relative to v0.6.0

### P0 — required for the KDE/XWayland/Proton use case

1. **Portal capture fix.** In v0.6.0 the native capture error text is
   `"neither ext-image-copy-capture nor zwlr_screencopy_manager_v1 advertised; ..."`
   but `capture_any` checked for the substring `"not advertised"`, so `--portal`
   screenshots failed on KDE before consent. The fallback condition now also
   recognizes `"neither ext-image-copy-capture"`. Verified live on KWin 6.6.7.
2. **Relative mouse movement (`move_relative`).** New tool with `dx`, `dy`,
   optional `steps` (1–1000) and `interval_ms` (0–1000). Portal targets call
   `RemoteDesktop.NotifyPointerMotion`; native targets use the virtual pointer's
   relative `motion`. Verified +120/−60 logical pixels in an app and camera
   rotation in GTA V Story Mode.
3. **Physical keycodes independent of layout (`keycode`).** New tool sends raw
   Linux evdev key codes (`codes`, 1–767): `pressed:true` holds, `pressed:false`
   releases a held code, omitted `pressed` taps each code with `tap_ms` (default
   60 ms). `release_all` releases held keycodes too. Verified under both `ru`
   and `us` layouts; physical code 30 produces the layout's character (`a` in
   us, `ф` in ru) while game movement works in both layouts. `type_text` remains
   US-layout keys + clipboard `mode:"paste"` for exact text.
4. **Input watchdog and cleanup.** New `--hold-watchdog-ms` (env
   `WAYLAND_MCP_HOLD_WATCHDOG_MS`, default 30000, 0 disables): a background
   watchdog auto-releases all keys/buttons when input remains held with no new
   input tool call for that interval. Verified release at ~883 ms with an 800 ms
   watchdog. Existing graceful EOF/SIGTERM/SIGINT cleanup verified releases held
   key + button. Hard `SIGKILL` caveat: KWin portal teardown released held keys
   in testing but **not** a held pointer button; a new portal session's
   `mouse_button pressed:false` clears the residual button (verified). Do not
   rely on SIGKILL; use graceful stop or watchdog.
5. **Active-window discovery and focus guard.** New `active_window` tool reads
   EWMH `_NET_ACTIVE_WINDOW`, `_NET_WM_NAME`/`WM_NAME`, `WM_CLASS`,
   `_NET_WM_PID`, geometry and mapped state through X11 (x11rb, no xdotool).
   `desktop_info` now lists X11/XWayland client windows and fills
   `active_window`/`focused_window` when X11 metadata is available (native
   Wayland windows remain `window_id:null` when KWin's active X11 id is stale).
   Optional `focus_guard` on `click`, `mouse_button`, `key`, `key_hold`,
   `keycode`, `move_relative`, `type_text` checks the active X11 window before
   dispatch (title exact/substring, WM_CLASS, pid); fail-closed when no active
   X11 client matches. Verified GTA V `Grand Theft Auto V`/`steam_app_3240220`
   active and Alt+Tab focus-loss blocking input.
6. **Portal command latency.** Portal actor command loop poll interval reduced
   from 10 ms to 1 ms; pointer move/click delivery improved substantially
   (see measurements). Pointer absolute moves use the layout origin cached at
   device creation instead of running a new Wayland registry discovery on every
   move; `layout_then_resolve` still refreshes layout in the server.

### P1 — capture/resize/encoding/batch

- **`screenshot` options:** `width`, `height` (aspect-preserving fit box),
  `max_dimension` (existing), `format: png|jpeg|webp`, `quality: 1..100`
  (JPEG via `JpegEncoder::new_with_quality`; lossy WebP via existing system
  `libwebp.so.7` through `dlopen`, error if absent), `fresh_wait_ms` override.
  Existing logical-rect `crop` remains and was verified.
- **Portal fresh-frame wait:** `--capture-fresh-wait-ms` (env
  `WAYLAND_MCP_CAPTURE_FRESH_WAIT_MS`, default 25 ms, 0 = latest immediately).
  Returns cached latest PipeWire frame if no newer frame arrives; `metrics` and
  screenshot `timings_ms`/`frame` expose whether the frame was cached, its age,
  sequence, wait and conversion times.
- **Persistent portal/PipeWire session:** already in v0.6.0; verified reused
  across >100 screenshots (`sessions_created:1`, `pipewire_streams_created:1`)
  and now visible in `metrics`/`portal_metrics`.
- **Auto post-action screenshot:** remains opt-in via `observe` (disabled by
  default). `ObserveParams` gained `format`, `quality`, `fresh_wait_ms`; default
  remains PNG/1024 until caller opts into JPEG. Single `click` no longer sleeps
  70 ms after its final release (keeps gap only between count>1 clicks).
- **Batch exact delays:** `batch` steps gained optional `delay_ms` (capped
  60000 ms) applied before the step; includes in result metadata. Existing
  `wait` step remains. Verified hold ~111 ms for requested 100 ms in batch.
- **Screenshot timing metadata:** `timings_ms` splits capture, portal wait,
  conversion, crop, scale, encode, base64, metadata serialize and dispatch
  total; `portal_metrics` counters; `bytes`/`base64_bytes`.
- **`metrics` tool:** portal session/PipeWire stream/frame/capture/cache
  counters, process RSS/CPU, held-input summary, active config and tool count.

### P2 — profiles / compactness / diagnostics

- `--profile desktop|game` (env `WAYLAND_MCP_PROFILE`) applies a curated tool
  set when `--tools` is not given (game = 20 tools incl. new tools/telemetry;
  desktop adds a11y tools). `--tools`/`--exclude-tools` filters remain.
- `metrics` tool + per-screenshot diagnostics as above.
- No re-implementation of already-present base features (PipeWire session,
  clipboard data-control, AT-SPI, batch machinery, etc.).

## Usage

```bash
wayland-mcp --portal --portal-persist --profile game --capture-fresh-wait-ms 25 --hold-watchdog-ms 30000
wayland-mcp --portal --tools desktop_info,active_window,screenshot,move,move_relative,click,mouse_button,key,keycode,key_hold,release_all,type_text,scroll,drag,clipboard_read,clipboard_write,batch,wait,wait_screen,metrics
```

Screenshot example:

```json
{"tool":"screenshot","arguments":{"format":"jpeg","width":1280,"height":720,"quality":80,"fresh_wait_ms":25}}
```

GTA guard example:

```json
{"tool":"keycode","arguments":{"codes":[103],"tap_ms":80,"focus_guard":{"window_title":"Grand Theft Auto V"}}}
```

### P0 — opt-in KDE portal persistence (v0.6.1-fork.2, 2026-12-28)

- `--portal-persist` / `WAYLAND_MCP_PORTAL_PERSIST=1` (requires `--portal`,
  off by default): `RemoteDesktop.SelectDevices` is called with
  `PersistMode::ExplicitlyRevoked` and the stored `restore_token`.
  `ScreenCast.SelectSources` intentionally does **not** carry persistence:
  xdg-desktop-portal 1.21.1 rejects `persist_mode != 0`/`restore_token` on
  ScreenCast for a RemoteDesktop session (`"Remote desktop sessions cannot
  persist"`); KDE/portal docs confirm only `SelectDevices` is honoured.
- Token file: `$XDG_STATE_HOME/wayland-mcp/portal-restore-token` (fallback
  `$HOME/.local/state/...`), or `--portal-token-file PATH`. Written atomically
  (temp + fsync + rename) with mode **0600**; parent directory is private 0700.
  Read refuses symlinks, non-owned files, group/other bits, malformed JSON,
  non-UUID tokens, or unsupported versions. The token value is never logged or
  exposed in metrics/tool output.
- A cross-process `flock` on `.<token>.lock` serializes token read/restore/update
  around portal establishment, so concurrent MCP workers do not consume the
  single-use restore token simultaneously.
- Every successful persistent `Start` takes the portal's returned
  `restore_token` and refreshes the local file (same UUID after restore, or a
  new UUID when the old permission was revoked); if the portal returns no
  token (user unchecked restore/permission not persisted) the local token is
  cleared. On portal `Closed`/revocation or a dead session the token is
  cleared so the next connection asks the user for fresh consent. A denied
  consent clears a stale token; timeout/denial return explicit
  `portal consent was not granted ... no session was established and no
  fallback will be attempted` errors. No auto-approver, mega-auth toggle or
  bypass exists.
- Timeouts are split: default portal consent timeout **120000 ms**
  (`--portal-timeout-ms`); the OpenCode `wayland_mcp` server execution timeout
  is set to **180000 ms** in `~/.config/opencode/opencode.json` (60 s headroom).
- Graceful cleanup: `Cmd::Shutdown`/MCP EOF stops PipeWire and explicitly calls
  `Session::close()` (≤2 s); `PortalHandle::shutdown` waits up to 2.5 s for the
  actor to finish. `metrics`/`portal_metrics` expose persistence counters
  (restore attempts, token returned/saved/cleared, startup ms, per-session
  persistence flags).
- Installed KDE support checked: Plasma/KWin **6.6.7**, xdg-desktop-portal
  **1.21.1**, xdg-desktop-portal-kde **6.6.7** (ScreenCast version 4,
  RemoteDesktop version 2); KDE restore support exists and was fixed in 6.6.6,
  so no long-lived daemon is needed. Live proof is in `PORTAL_PERSISTENCE.md`
  and `.vmtest/portal_persistence.py`.
- Verification summary: initial consent was approved by the user manually;
  token stored 0600; 10/10 fresh MCP reconnects performed screenshot + input
  (startup 20–26 ms, no dialog), portal sessions 2→3→2, PipeWire capture nodes
  0→1→0; 3 concurrent MCP workers OK; revocation via PermissionStore forced a
  fresh consent dialog, returning the clear timeout error, and user re-approval
  produced a rotated token with 3/3 reconnects OK; `/mcps`-equivalent OpenCode
  API disconnect killed the MCP process and released the portal leaf session
  and PipeWire node in ~50 ms; reconnect + screenshot worked again. Raw masked
  evidence: `.vmtest/portal-evidence/`.

## Verified measurements (trv, RTX/KWin 6.6.7, 2026-12-27)

See the project report in `~/work/gta/reports/M1E.5-computer-use-mcp-stage2.md`.
Headlines from the final fork build: 1280×720 JPEG q80 p50 ≈ 74–81 ms,
p95 ≈ 87 ms, 66 KB (≤200 KB); native PNG p50 ≈ 68 ms but 732 KB; key/mouse
input delivery p50 ≈ 3–9 ms, click (move+press) p50 ≈ 7 ms after poll fix;
portal/PipeWire session count stayed 1 across 100+ captures.

## Known limitations

- Native Wayland window list/focus metadata is not exposed by KWin; only
  XWayland/X11 windows are discovered through EWMH. Native Wayland targets can
  still be controlled through the portal with active-window assumptions and
  global input.
- KDE portal keyboard `type_text` is US-layout key positions; use `keycode` for
  physical codes, or `clipboard_write` + `ctrl+v` / `type_text mode:"paste"`
  for layout-independent exact text. Portal clipboard transfers remain
  text-only.
- Hard process kill cannot run in-process cleanup; see SIGKILL caveat above.
  A separate daemon/broker or optional uinput device backend would be needed
  for kernel-guaranteed release on SIGKILL.
- `indicator` overlay is enabled by default; captures may show it if
  `fresh_wait_ms:0` is used immediately after an action before hide damage is
  processed. Use default fresh wait or `--no-indicator` for clean game captures.
- Frame size/ScreenCast stream does not follow output mode/scale changes until
  portal session restart (inherited from upstream).
