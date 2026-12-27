# wayland-mcp fork roadmap (post v0.6.1-fork.1)

Status: **planning only — not implemented in v0.6.1-fork.1.** Base: upstream v0.6.0,
current fork v0.6.1-fork.1 (`e944ec5`). Keep changes small and measured; do not
re-implement capabilities already provided by upstream (portal/PipeWire session,
clipboard data-control, AT-SPI, batch machinery, etc.).

## 1. Compact tools (`help` + `dispatch`)

Goal: shrink the MCP tool-list footprint from the current 20-tool profile
(~25.5 KB schema, ~6.4 k estimated tokens) toward a compact interface while
keeping deterministic typed validation.

- Expose two MCP tools: `help` and `dispatch` (similar to the compact pattern:
  `help(action)` returns action schema; `dispatch(action, arguments)` routes to
  the existing internal tool handlers).
- Keep the existing full-tool router available behind an explicit flag
  (`--full-tools` / `--profile ...`) so current clients can migrate.
- Preserve: closed input schemas, preflight validation before dispatch, batch
  validation, focus_guard, target/frame/shot authority, error outcomes/cleanup,
  tool filtering profiles (`game`/`desktop`) and telemetry.
- Acceptance: `tools/list` for compact mode contains exactly `help`+`dispatch`
  and stays well under the current 20-tool schema size; all existing Stage 2
  live checks pass through `dispatch`; batch cannot bypass tool filters.

## 2. Bounded screenshot cache

Goal: bound process memory during long-running sessions (observed RSS growth
from ~100 MB to ~244 MB after 100+ screenshot captures due to retained shots).

- Add an explicit bounded screenshot cache policy: max entries / max bytes /
  TTL (configurable, sane defaults), eviction of oldest or least-recently-used
  shots while keeping coordinate transforms usable or returning an explicit
  `shot_evicted` error (never silently rebind an old `shot_id`).
- Do not break: stored-shot-is-returned-pixels identity, exact transforms,
  crop/OCR/diff/pixel behavior, target/layout-generation checks.
- Expose current cache stats in `metrics` (hits/evictions/bytes/entries).
- Acceptance: repeated 1280×720 JPEG captures stay under a configured RSS cap;
  old evicted `shot_id` errors are explicit and deterministic.

## 3. Memory endurance test — 5000 screenshots

Goal: prove bounded memory/GC behavior under sustained capture.

- Harness: persistent MCP process, 5000 screenshots (mixed PNG/JPEG/WebP and
  sizes; periodic input/observe) at fixed capture wait; sample `/proc/self/statm`
  RSS and CPU/system metrics every N iterations; assert bounded RSS and stable
  latency p50/p95; verify zero leaked PipeWire frames/sessions and no stuck input.
- Record results (p50/p95, RSS curve, CPU, stream/session counters, evictions)
  in benchmark evidence; fail on monotonic unbounded RSS growth.
- Acceptance: 5000 captures complete without process restart/leak; RSS plateau
  within cache bound; `sessions_created=1`, `pipewire_streams_created=1` per
  worker; no input held at end.

## 4. Recovery after abnormal termination

Goal: close the hard-crash (`SIGKILL`/panic) input-residual gap documented in
`FORK_NOTES.md` (KWin released keys but left a held pointer button until a new
portal session's release).

- Investigate/implement a recovery path:
  - optional independent watchdog/lease broker (out-of-process) or documented
    startup sanitize/release-on-connect for residual portal buttons/keys;
  - explicit `release_all`/panic-release that can clear residual state from a
    previous crashed session through a fresh portal connection;
  - optional uinput backend only if portal/kernel behavior cannot guarantee
    release, kept opt-in and permission-checked (no new privileges by default).
- Add crash-injection tests: SIGKILL while holding key/button, EOF/SIGTERM,
  watchdog timeout, portal session loss; verify next connection recovers and
  reports held-state cleanup.
- Acceptance: no stuck physical input remains in the test app after crash +
  recovery command (or documented automatic recovery); graceful paths still
  release immediately; no new system privilege granted silently.

## 5. Full OpenCode restart verification

Goal: verify end-to-end recovery when the OpenCode background service (not just
`opencode reload`) or the desktop session restarts.

- Test matrix: `opencode service restart`; new login/reboot simulation with
  service started from a tty environment; verify wrapper recovers
  `WAYLAND_DISPLAY`, `XDG_SESSION_TYPE=wayland`, DBus, `DISPLAY`, dynamic
  `XAUTHORITY` without static temp paths; verify `wayland_mcp connected`,
  existing `rea/playwright/devtools` connected, `computer_use` absent.
- Verify first MCP call after restart handles the KDE Remote Control portal
  consent dialog deterministically (approve/cancel/timeout) and captures work
  afterward; document portal consent lifecycle and any restore-token options.
- Acceptance: after full service restart and after simulated clean-session
  start, `opencode mcp list` shows the expected servers and a live
  screenshot/input works after one consent; no stale config/static XAUTHORITY.

## Ordering / status

Suggested order: (2) bounded screenshot cache → (3) endurance test → (1)
compact tools → (4) crash recovery → (5) full restart verification. All items
are **deferred** until after M1E.5B; no implementation changes in this commit.
