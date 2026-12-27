# KDE portal persistence — verification (v0.6.1-fork.2, 2026-12-28)

Status: implemented and verified live on trv (KDE Plasma/KWin 6.6.7,
xdg-desktop-portal 1.21.1, xdg-desktop-portal-kde 6.6.7). Opt-in only
(`--portal-persist` / `WAYLAND_MCP_PORTAL_PERSIST=1`), requires `--portal`;
default remains non-persistent. No auto-approver: the user approved the initial
consent dialog and the re-consent dialog after revocation manually.

## KDE support check

- Installed portal versions: frontend `xdg-desktop-portal 1.21.1+ds-1ubuntu3.2`,
  backend `xdg-desktop-portal-kde 6.6.7-0ubuntu0.1`, Plasma/KWin 6.6.7.
  D-Bus properties: ScreenCast `version=4`, RemoteDesktop `version=2`.
- KDE supports persistence of RemoteDesktop sessions; KDE bug 517454
  ("persist_mode ignored / restore checkbox") was fixed in KDE 6.6.6, so the
  installed 6.6.7 includes the fix. No long-lived local MCP daemon was needed.
- xdg-desktop-portal 1.21.1 rejects `persist_mode != 0` or `restore_token` on
  `ScreenCast.SelectSources` when the session is a RemoteDesktop session
  (`"Remote desktop sessions cannot persist"`). Therefore persistence is sent
  only on `RemoteDesktop.SelectDevices` (`PersistMode::ExplicitlyRevoked` +
  `restore_token`); `ScreenCast.SelectSources` keeps no persistence and the
  device/source masks stay identical so KDE `restore_data` validation matches.

## Implementation

- `src/portal_token.rs`: local token store JSON (`version`, UUID `token`,
  `updated_at_unix`) with atomic temp+fsync+rename, mode **0600**, private
  0700 parent, owner/symlink/mode/format validation, `flock` cross-process
  lock; unit tests cover 0600 roundtrip, insecure permissions, malformed JSON,
  symlink refusal, lock exclusion.
- `src/portal_session.rs`: opt-in persistence in `PortalHandle::start`;
  every successful `Start` reads the returned `restore_token` and refreshes the
  file (same UUID after restore, new UUID after revocation); missing token
  clears the local file; token-lock held across establishment/update; portal
  `Closed`/dead session clears token and evicts; explicit `session.close()` and
  bounded `PortalHandle::shutdown()` wait for actor/PipeWire cleanup; clear
  no-consent errors (`portal consent was not granted ... no fallback`); new
  metrics counters and per-session persistence diagnostics (never the token).
- `src/config.rs` / `src/main.rs`: `--portal-persist`,
  `--portal-token-file`, default portal timeout **120000 ms**; OpenCode config
  updated separately with `execution: 180000 ms` (backup in
  `~/.config/opencode/opencode.json.bak-20261228-before-portal-persist`).
- `tests` / `.vmtest/portal_persistence.py`: live battery; unit tests in
  `src/portal_token.rs` and `src/portal_session.rs`; `cargo test` 73 passed
  (68 unit + 5 CLI), 4 ignored live tests.

## Live results

Raw masked evidence (no token values): `.vmtest/portal-evidence/`.

- **Initial consent**: user clicked Approve (restore checkbox kept on). Token
  file created mode 0600 (89 B); startup took 6555 ms including user click;
  `restore_attempts=1`, `restore_tokens_returned=1`, `tokens_saved=1`.
- **10 MCP reconnects** (`.vmtest/portal-evidence/10-reconnects.json`): 10/10
  OK. Each fresh MCP process did screenshot + portal click/key input into a
  test xterm; startup 20–26 ms with no consent dialog; token file refreshed
  (mode 0600); portal leaf sessions baseline 2 → active 3 → after close 2;
  PipeWire capture nodes `wayland-mcp-capture` 0 → 1 → 0; input echo grew 3 B
  per session.
- **Multiple workers** (`.vmtest/portal-evidence/3-workers.json`): 3 concurrent
  MCP processes with overlapping portal establishment all did screenshot+input
  successfully (startup 22–27 ms; lock serializes token use). OpenCode itself
  reconnected 4 workspace MCP connections (gta, local-agent-stack, chesscomp,
  fun) to the new binary after `opencode reload`; the live gta MCP tool call
  captured a screenshot with `last_start_ms=21`, one session/stream, restored
  token.
- **No consent error**: a random UUID token absent from KDE plus
  `--portal-timeout-ms 2000` produced the explicit error `portal consent was
  not granted: timed out ... no session was established and no fallback will be
  attempted`; dialog was closed by session cancellation
  (`.vmtest/portal-evidence/no-consent-timeout.json`).
- **Revocation**: KDE permission-store entry was deleted (as a permission
  revocation). A 3 s attempt then showed the Remote Control dialog again and
  timed out with the same clear no-consent error; the user manually approved
  the fresh dialog, producing a **new restore token** (UUID rotated), saved
  0600; 3/3 reconnects after rotation succeeded (21–23 ms)
  (`.vmtest/portal-evidence/revocation-opencode-kde.json`,
  `reconnects-after-rotation.json`).
- **`/mcps` disconnect and cleanup**: using the OpenCode runtime endpoint behind
  `/mcps` (`POST /api/experimental/mcp/wayland_mcp/disconnect?location[directory]=/home/kln/work/gta`)
  removed the MCP tools immediately: MCP process exited, portal leaf sessions
  3→2, PipeWire capture nodes 1→0 within 50 ms. Reconnect
  (`.../connect?...`) restored the connection; screenshot worked with
  `last_start_ms=24` and no dialog
  (`.vmtest/portal-evidence/revocation-opencode-kde.json`).
  The standalone graceful-release harness also measured shutdown 0.063 s with
  baseline/active/after sessions 2/3/2 and PipeWire nodes 0/1/0
  (`.vmtest/portal-evidence/graceful-release.json`).
- Revocation remains available: removing the KDE permission entry or stopping
  the session through the desktop indicator clears/ignores the token and
  forces a fresh user consent; local token removal also forces consent.
