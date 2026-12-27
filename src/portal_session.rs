//! Consented portal session actor: one RemoteDesktop+ScreenCast session (created
//! only when the operator opted in with --portal), PipeWire frame
//! capture, and RemoteDesktop notify input. A consent refusal/cancel from the
//! portal is terminal for the triggering request — it is never routed around
//! via uinput or any other mechanism, and never retried automatically.
use crate::wayland::TargetSpec;
use ashpd::desktop::{
    clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions},
    remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions},
    screencast::{CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType},
    PersistMode, CreateSessionOptions, ResponseError, Session,
};
use std::{collections::HashMap, os::fd::IntoRawFd, path::PathBuf, sync::{atomic::{AtomicBool, AtomicU64, Ordering}, mpsc, Arc, Mutex}, time::{Duration, Instant}};

#[derive(Clone, Debug)]
pub struct StreamInfo { pub node_id: u32, pub position: (i32, i32), pub size: (i32, i32) }
#[derive(Clone, Debug)]
pub struct PortalFrame {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Time spent waiting for a newer PipeWire frame in this capture.
    pub wait_ms: f64,
    /// Time spent converting the raw PipeWire buffer to RGBA (0 on cache hit).
    pub convert_ms: f64,
    /// True when the cached RGBA frame was reused without re-converting.
    pub cached: bool,
    pub frame_seq: u64,
    /// Age of the PipeWire frame at capture time.
    pub frame_age_ms: u64,
}

/// Diagnostic counters exposed by the `metrics` tool. They prove whether the
/// portal session and PipeWire stream are reused across screenshots.
pub static PORTAL_SESSIONS_CREATED: AtomicU64 = AtomicU64::new(0);
pub static PIPEWIRE_STREAMS_CREATED: AtomicU64 = AtomicU64::new(0);
pub static FRAMES_RECEIVED: AtomicU64 = AtomicU64::new(0);
pub static CAPTURE_REQUESTS: AtomicU64 = AtomicU64::new(0);
pub static CAPTURE_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
pub static PORTAL_RESTORE_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
pub static PORTAL_RESTORE_TOKEN_RETURNED: AtomicU64 = AtomicU64::new(0);
pub static PORTAL_TOKENS_SAVED: AtomicU64 = AtomicU64::new(0);
pub static PORTAL_TOKENS_CLEARED: AtomicU64 = AtomicU64::new(0);
pub static PORTAL_LAST_START_MS: AtomicU64 = AtomicU64::new(0);

/// Non-secret persistence diagnostics. The restore-token value is never stored
/// here or exposed in tool output/logs.
#[derive(Clone, Debug, Default)]
pub struct PersistenceInfo {
    pub enabled: bool,
    pub token_supplied: bool,
    pub token_returned: bool,
    pub token_updated: bool,
    pub startup_ms: u64,
}

pub enum Notify {
    MotionAbsolute { stream: u32, x: f64, y: f64 },
    MotionRelative { dx: f64, dy: f64 },
    Button { button: u32, pressed: bool },
    AxisDiscrete { vertical: bool, steps: i32 },
    AxisSmooth { vertical: bool, value: f64 },
    Keycode { code: u32, pressed: bool },
    Keysym { keysym: i32, pressed: bool },
    TouchDown { stream: u32, slot: u32, x: f64, y: f64 },
    TouchMotion { stream: u32, slot: u32, x: f64, y: f64 },
    TouchUp { slot: u32 },
}

pub enum Cmd {
    Capture { node_id: u32, fresh_wait_ms: Option<u64>, reply: mpsc::Sender<Result<PortalFrame, String>> },
    Notify { n: Notify, reply: mpsc::Sender<Result<(), String>> },
    ClipboardRead { reply: mpsc::Sender<Result<String, String>> },
    ClipboardWrite { text: String, reply: mpsc::Sender<Result<(), String>> },
    Shutdown,
}

#[derive(Clone)]
pub struct PortalHandle {
    tx: mpsc::Sender<Cmd>,
    pub streams: Vec<StreamInfo>,
    pub devices: String,
    /// Why the portal clipboard is unusable on this session (None = enabled). Never fatal to capture/input.
    pub clipboard_unavailable: Option<String>,
    dead: Arc<Mutex<Option<String>>>,
    pub persistence: PersistenceInfo,
    done: Arc<AtomicBool>,
}

type VFormat = pipewire::spa::param::video::VideoFormat;
#[derive(Clone)]
struct RawFrame { buf: Vec<u8>, stride: usize, w: u32, h: u32, format: VFormat }
struct Slot { seq: u64, state: Result<RawFrame, String>, cache: Option<(u64, Result<Arc<PortalFrame>, String>)>, updated_ms: u128 }
struct Peek { seq: u64, err: Option<String>, cached: Option<Result<Arc<PortalFrame>, String>>, age_ms: u64 }
/// node_id -> latest raw frame (converted lazily by Capture) or error
type Frames = Arc<Mutex<HashMap<u32, Slot>>>;

fn store_raw(map: &mut HashMap<u32, Slot>, node: u32, seq: u64, data: &[u8], stride: usize, w: u32, h: u32, format: VFormat) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    if let Some(Slot { seq: s, state: Ok(r), cache, updated_ms }) = map.get_mut(&node) {
        r.buf.clear();
        r.buf.extend_from_slice(data);
        (r.stride, r.w, r.h, r.format) = (stride, w, h, format);
        (*s, *cache, *updated_ms) = (seq, None, now);
        return;
    }
    map.insert(node, Slot { seq, state: Ok(RawFrame { buf: data.to_vec(), stride, w, h, format }), cache: None, updated_ms: now });
}
fn peek(map: &HashMap<u32, Slot>, node: u32) -> Option<Peek> {
    let s = map.get(&node)?;
    let cached = s.cache.as_ref().filter(|(cs, _)| *cs == s.seq).map(|(_, r)| r.clone());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let age_ms = if s.state.is_ok() { now.saturating_sub(s.updated_ms as u64) } else { 0 };
    Some(Peek { seq: s.seq, err: s.state.as_ref().err().cloned(), cached, age_ms })
}
fn raw_for(map: &HashMap<u32, Slot>, node: u32, seq: u64) -> Option<RawFrame> {
    map.get(&node).filter(|s| s.seq == seq).and_then(|s| s.state.as_ref().ok().cloned())
}
fn cache_put(map: &mut HashMap<u32, Slot>, node: u32, seq: u64, r: Result<Arc<PortalFrame>, String>) {
    if let Some(s) = map.get_mut(&node).filter(|s| s.seq == seq) { s.cache = Some((seq, r)); }
}
fn convert_raw(raw: &RawFrame) -> Result<Arc<PortalFrame>, String> {
    convert_frame(&raw.buf, raw.stride, raw.w, raw.h, raw.format).map(|rgba| Arc::new(PortalFrame { rgba, width: raw.w, height: raw.h, wait_ms: 0.0, convert_ms: 0.0, cached: false, frame_seq: 0, frame_age_ms: 0 }))
}
type Dead = Arc<Mutex<Option<String>>>;

pub fn portal_enabled() -> bool { crate::config::get().portal }

struct ReadyInfo {
    streams: Vec<StreamInfo>,
    devices: String,
    clipboard_unavailable: Option<String>,
    restore_token: Option<String>,
}

/// Clear-friendly, explicit classification of a portal consent failure.
pub fn is_consent_denied(err: &str) -> bool {
    let l = err.to_lowercase();
    l.contains("consent not granted") || l.contains("cancelled") || l.contains("canceled")
        || l.contains("denied") || l.contains("refused") || l.contains("declined")
}

fn consent_response_error(e: ashpd::Error) -> String {
    match &e {
        ashpd::Error::Response(ResponseError::Cancelled) =>
            "portal consent not granted: the user cancelled or denied the desktop Remote Control consent dialog; no session was established and no fallback will be attempted. Retry and approve the dialog (for persistence keep the restore-session checkbox checked).".to_string(),
        ashpd::Error::Response(ResponseError::Other) =>
            "portal consent not granted: the user denied/dismissed the consent dialog or the portal could not complete it; no session was established and no fallback will be attempted. Retry and approve the desktop Remote Control dialog.".to_string(),
        _ => format!("portal consent not granted: Start failed before approval ({e}); no session was established and no fallback will be attempted."),
    }
}

fn mark_dead(dead: &Dead, token_path: &Option<PathBuf>, reason: String) {
    let first = {
        let mut d = dead.lock().unwrap_or_else(|e| e.into_inner());
        if d.is_none() { *d = Some(reason.clone()); true } else { false }
    };
    if first {
        if let Some(p) = token_path {
            if let Ok(true) = crate::portal_token::clear_token(p) {
                PORTAL_TOKENS_CLEARED.fetch_add(1, Ordering::Relaxed);
                eprintln!("portal session ended ({reason}); cleared local restore token {} — the next connection will ask for user consent again", p.display());
            }
        }
    }
}

impl PortalHandle {
    /// Establish the consented session. Blocks until the user answers the portal
    /// dialog (this is the explicit-consent point) or it times out. With opt-in
    /// portal persistence a locally stored restore token is presented to the
    /// portal (PersistMode::ExplicitlyRevoked); KDE may then restore the grant
    /// without a new dialog. A revoked/invalid token simply results in a fresh
    /// user consent dialog — this code never auto-approves.
    pub fn start(target: &TargetSpec) -> Result<Self, String> {
        if !portal_enabled() {
            return Err("portal path not enabled: start the server with --portal (or WAYLAND_MCP_PORTAL=1) to opt into an explicitly consented RemoteDesktop/ScreenCast session. Refusing to bypass portal consent via any other mechanism.".into());
        }
        let cfg = crate::config::get();
        let persist = cfg.portal_persist;
        let token_path: Option<PathBuf> = if persist {
            Some(crate::portal_token::token_path_configured(cfg.portal_token_file.as_deref()))
        } else { None };
        // Serialize restore-token consumption/read/update across concurrent MCP
        // workers. The lock is held through the portal establishment (including
        // a possible consent dialog) and token refresh.
        let _token_lock = match &token_path {
            Some(p) => Some(crate::portal_token::TokenLock::acquire(p, Duration::from_millis(cfg.portal_timeout_ms))?),
            None => None,
        };
        let old_token = match &token_path {
            Some(p) => crate::portal_token::read_token(p)?,
            None => None,
        };
        let token_supplied = old_token.as_ref().map(|r| r.token.clone());
        if persist {
            PORTAL_RESTORE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        }
        let (tx, rx) = mpsc::channel::<Cmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<ReadyInfo, String>>();
        let session_bus = target.session_bus.clone();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let cancel_actor = cancel.clone();
        let dead: Dead = Arc::new(Mutex::new(None));
        let dead_actor = dead.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_actor = done.clone();
        let token_in = token_supplied.clone();
        let token_path_actor = token_path.clone();
        let started = Instant::now();
        std::thread::Builder::new().name(format!("portal-{}", target.id)).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => { let _ = ready_tx.send(Err(format!("portal runtime: {e}"))); done_actor.store(true, Ordering::SeqCst); return; }
            };
            // Stay inside the runtime context until the LocalSet is dropped: its
            // spawn_local tasks own zbus signal streams whose Drop needs a reactor,
            // and a panic in that destructor aborts the whole server process.
            let _enter = rt.enter();
            // LocalSet: the clipboard transfer/owner listeners are spawn_local tasks on this actor thread.
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                match establish(session_bus, rx, ready_tx, cancel_actor, dead_actor, persist, token_in, token_path_actor).await {
                    Ok(()) => {}
                    Err(e) => eprintln!("portal actor exited: {e}"),
                }
            });
            done_actor.store(true, Ordering::SeqCst);
        }).map_err(|e| format!("spawn portal actor: {e}"))?;
        let timeout_ms = cfg.portal_timeout_ms;
        let ready = match ready_rx.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.notify_one();
                PORTAL_LAST_START_MS.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                return Err(format!("portal consent was not granted: timed out after {timeout_ms} ms waiting for the user to approve the desktop Remote Control consent dialog (dialog unanswered). Cancelling the request and closing the dialog; no session was established and no fallback will be attempted. Answer the dialog with Approve and retry; for persistence keep the restore-session checkbox checked."));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("portal actor exited during setup before signalling readiness (session-bus connect/spawn or actor failure); see server stderr for the underlying error".into());
            }
        };
        let startup_ms = started.elapsed().as_millis() as u64;
        PORTAL_LAST_START_MS.store(startup_ms, Ordering::Relaxed);
        let mut persistence = PersistenceInfo {
            enabled: persist,
            token_supplied: token_supplied.is_some(),
            startup_ms,
            ..Default::default()
        };
        match ready {
            Ok(info) => {
                persistence.token_returned = info.restore_token.is_some();
                if persist {
                    if let Some(p) = &token_path {
                        match info.restore_token.as_deref() {
                            Some(tok) => {
                                if let Err(e) = crate::portal_token::save_token(p, tok) {
                                    let _ = tx.send(Cmd::Shutdown);
                                    return Err(format!("portal session established but storing the restore token in {} failed: {e}", p.display()));
                                }
                                PORTAL_TOKENS_SAVED.fetch_add(1, Ordering::Relaxed);
                                PORTAL_RESTORE_TOKEN_RETURNED.fetch_add(1, Ordering::Relaxed);
                                let changed = token_supplied.as_deref() != Some(tok);
                                persistence.token_updated = true;
                                if changed {
                                    eprintln!("portal: saved new restore token to {} (0600, PersistMode::ExplicitlyRevoked)", p.display());
                                } else {
                                    eprintln!("portal: refreshed restore token in {} after session restore (0600)", p.display());
                                }
                            }
                            None => {
                                if token_supplied.is_some() {
                                    let _ = crate::portal_token::clear_token(p);
                                    PORTAL_TOKENS_CLEARED.fetch_add(1, Ordering::Relaxed);
                                    eprintln!("portal: portal returned no restore token (restore session unchecked / consent not persisted); cleared {}", p.display());
                                }
                            }
                        }
                    }
                }
                Ok(Self { tx, streams: info.streams, devices: info.devices,
                          clipboard_unavailable: info.clipboard_unavailable, dead, persistence, done })
            }
            Err(e) => {
                if persist && token_supplied.is_some() && is_consent_denied(&e) {
                    if let Some(p) = &token_path {
                        if let Ok(true) = crate::portal_token::clear_token(p) {
                            PORTAL_TOKENS_CLEARED.fetch_add(1, Ordering::Relaxed);
                            eprintln!("portal: consent was denied while restoring a saved token; cleared {} so the next attempt asks for fresh consent", p.display());
                        }
                    }
                }
                Err(e)
            }
        }
    }

    fn call<T>(&self, cmd: impl FnOnce(mpsc::Sender<Result<T, String>>) -> Cmd) -> Result<T, String> {
        if let Some(reason) = self.dead_reason() { return Err(format!("portal session ended: {reason}")); }
        let (rtx, rrx) = mpsc::channel();
        self.tx.send(cmd(rtx)).map_err(|_| "portal actor is gone (session closed?)".to_string())?;
        rrx.recv_timeout(Duration::from_secs(15)).map_err(|e| format!("portal operation timed out: {e}"))?
    }
    /// Some(reason) once the session/stream has ended; captures/input must fail explicitly.
    pub fn dead_reason(&self) -> Option<String> { self.dead.lock().unwrap().clone() }
    pub fn capture(&self, node_id: u32) -> Result<PortalFrame, String> { self.capture_with_wait(node_id, None) }
    pub fn capture_with_wait(&self, node_id: u32, fresh_wait_ms: Option<u64>) -> Result<PortalFrame, String> {
        CAPTURE_REQUESTS.fetch_add(1, Ordering::Relaxed);
        self.call(|reply| Cmd::Capture { node_id, fresh_wait_ms, reply })
    }
    pub fn notify(&self, n: Notify) -> Result<(), String> { self.call(|reply| Cmd::Notify { n, reply }) }
    /// Read the portal clipboard text ("" = empty, a normal state).
    pub fn clipboard_read_text(&self) -> Result<String, String> {
        if let Some(why) = &self.clipboard_unavailable { return Err(format!("portal clipboard unavailable: {why}")); }
        self.call(|reply| Cmd::ClipboardRead { reply })
    }
    /// Own the portal clipboard with text; ownership is the persistent session's.
    pub fn clipboard_write_text(&self, text: String) -> Result<(), String> {
        if let Some(why) = &self.clipboard_unavailable { return Err(format!("portal clipboard unavailable: {why}")); }
        self.call(|reply| Cmd::ClipboardWrite { text, reply })
    }
    /// Ask the actor to stop, close the portal session explicitly, stop the
    /// PipeWire stream, and wait briefly for the cleanup to complete so an MCP
    /// disconnect/`/mcps` does not leave the portal/PipeWire session to die on
    /// process teardown.
    pub fn shutdown(&self) {
        let _ = self.tx.send(Cmd::Shutdown);
        let deadline = Instant::now() + Duration::from_millis(2500);
        while !self.done.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    /// Stream whose logical position/size exactly matches an output, if any.
    /// No silent fallback to another stream: a mismatch is an explicit error
    /// at the caller, which names the requested output and available streams.
    pub fn stream_for_output(&self, x: i32, y: i32, w: i32, h: i32) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.position == (x, y) && s.size == (w, h))
    }
}

async fn establish(session_bus: Option<String>, rx: mpsc::Receiver<Cmd>, ready: mpsc::Sender<Result<ReadyInfo, String>>, cancel: Arc<tokio::sync::Notify>, dead: Dead, persist: bool, restore_token_in: Option<String>, token_path: Option<PathBuf>) -> Result<(), String> {
    let conn_res: Result<zbus::Connection, String> = match &session_bus {
        Some(addr) => match addr.parse::<zbus::address::Address>() {
            Ok(address) => match zbus::connection::Builder::address(address) {
                Ok(b) => b.build().await.map_err(|e| format!("portal bus connect: {e}")),
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(format!("portal bus address: {e}")),
        },
        None => zbus::Connection::session().await.map_err(|e| format!("portal session bus: {e}")),
    };
    let conn = match conn_res {
        Ok(c) => c,
        Err(e) => { let _ = ready.send(Err(e.clone())); return Err(e); }
    };
    // Cancellation: PortalHandle::start fires `cancel` on ready-timeout. ashpd's
    // `RemoteDesktop::start(..).await` awaits the Request's Response signal
    // internally and never exposes the Request, so the only portal-side handle
    // we own is the Session: `Session::close()` ("Close" on
    // org.freedesktop.portal.Session) ends the session, which makes the portal
    // tear down the in-flight Start request and its consent dialog. Dropping
    // the pending future itself (select! branch loser) only abandons our wait;
    // it does not close anything — hence the explicit close below.
    let cancelled = cancel.notified();
    tokio::pin!(cancelled);
    let remote = RemoteDesktop::with_connection(conn.clone()).await.map_err(|e| { let e = format!("RemoteDesktop portal: {e}"); let _ = ready.send(Err(e.clone())); e })?;
    let cast = Screencast::with_connection(conn.clone()).await.map_err(|e| { let e = format!("ScreenCast portal: {e}"); let _ = ready.send(Err(e.clone())); e })?;
    let session: Session<RemoteDesktop> = tokio::select! {
        r = remote.create_session(CreateSessionOptions::default()) => match r {
            Ok(s) => s,
            Err(e) => { let e = format!("portal CreateSession: {e}"); let _ = ready.send(Err(e.clone())); return Err(e); }
        },
        _ = &mut cancelled => {
            eprintln!("portal establishment cancelled before a session existed; nothing to close");
            return Err("portal establishment cancelled".into());
        }
    };
    let clipboard_proxy = Clipboard::with_connection(conn.clone()).await;
    let rest = async {
        // RequestClipboard must precede Start. Failure only disables the clipboard (capture/input unaffected).
        let mut clip_err: Option<String> = match &clipboard_proxy {
            Ok(c) => c.request(&session, RequestClipboardOptions::default()).await.err().map(|e| format!("RequestClipboard: {e}")),
            Err(e) => Some(format!("Clipboard portal: {e}")),
        };
        // xdg-desktop-portal explicitly rejects persist_mode/restore_token on
        // ScreenCast.SelectSources when the session is a RemoteDesktop session;
        // only RemoteDesktop.SelectDevices carries persistence (xdp 1.21.1,
        // xdg-desktop-portal-kde MR !223). Desktop/pointer/Keyboard/Touchscreen
        // bitmask must stay identical for KDE restore_data matching.
        let mut devices_opts = SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer | DeviceType::Touchscreen);
        if persist {
            devices_opts = devices_opts.set_persist_mode(PersistMode::ExplicitlyRevoked);
            if let Some(tok) = restore_token_in.as_deref() {
                devices_opts = devices_opts.set_restore_token(Some(tok));
            }
        }
        remote.select_devices(&session, devices_opts)
            .await.map_err(|e| format!("portal SelectDevices: {e}"))?
            .response().map_err(|e| format!("portal SelectDevices response: {e}"))?;
        cast.select_sources(&session, SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::Embedded)
            .set_sources(Some(SourceType::Monitor.into()))
            .set_multiple(true)
            .set_persist_mode(PersistMode::DoNot))
            .await.map_err(|e| format!("portal SelectSources: {e}"))?
            .response().map_err(|e| format!("portal SelectSources response: {e}"))?;
        // This presents the consent dialog (unless KDE restores a persisted
        // grant). Cancellation/refusal is terminal and mapped to an explicit
        // no-consent error; this code never auto-approves the dialog.
        let started = remote.start(&session, None, StartOptions::default()).await
            .map_err(|e| format!("portal Start failed: {e}"))?
            .response()
            .map_err(consent_response_error)?;
        let streams: Vec<StreamInfo> = started.streams().iter().map(|s| StreamInfo {
            node_id: s.pipe_wire_node_id(),
            position: s.position().unwrap_or((0, 0)),
            size: s.size().unwrap_or((0, 0)),
        }).collect();
        if streams.is_empty() { return Err("portal session started but returned no screen streams".to_string()); }
        PORTAL_SESSIONS_CREATED.fetch_add(1, Ordering::Relaxed);
        if clip_err.is_none() && !started.is_clipboard_enabled() {
            clip_err = Some("the portal did not enable clipboard access for this session (Start response clipboard_enabled=false)".into());
        }
        let devices = format!("{:?}", started.devices());
        let restore_token = started.restore_token().map(str::to_owned);
        let fd = cast.open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default()).await
            .map_err(|e| format!("portal OpenPipeWireRemote: {e}"))?;
        Ok::<(Vec<StreamInfo>, String, std::os::fd::OwnedFd, Option<String>, Option<String>), String>((streams, devices, fd, clip_err, restore_token))
    };
    let outcome = tokio::select! {
        r = rest => Some(r),
        _ = &mut cancelled => None,
    };
    let (streams, devices, pw_fd, clip_err, restore_token) = match outcome {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            let _ = session.close().await;
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
        None => {
            match session.close().await {
                Ok(()) => eprintln!("portal establishment cancelled (timeout/shutdown): session closed, consent dialog should be dismissed"),
                Err(e) => eprintln!("portal establishment cancelled: session close failed ({e}); consent dialog may remain until answered"),
            }
            return Err("portal establishment cancelled".into());
        }
    };
    let _ = cancelled; // establishment finished; no further cancellation.
    // PipeWire capture thread.
    let frames: Frames = Arc::new(Mutex::new(HashMap::new()));
    let frame_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let pw_handle = {
        let frames = frames.clone(); let stop = stop.clone(); let dead = dead.clone(); let frame_seq = frame_seq.clone();
        let nodes: Vec<u32> = streams.iter().map(|s| s.node_id).collect();
        match std::thread::Builder::new().name("portal-pipewire".into()).spawn(move || {
            if let Err(e) = run_pipewire(pw_fd.into_raw_fd(), nodes, frames, stop, dead, frame_seq) { eprintln!("pipewire capture exited: {e}"); }
        }) {
            Ok(h) => { PIPEWIRE_STREAMS_CREATED.fetch_add(streams.len() as u64, Ordering::Relaxed); h },
            Err(e) => {
                let e = format!("spawn pipewire thread: {e}");
                let _ = session.close().await;
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
        }
    };
    // Watch for the portal ending the session (sharing revoked from the desktop
    // indicator). The signal stream borrows the session, so it cannot be moved
    // into a 'static task; poll it (non-blocking) from the command loop below.
    let mut closed_stream = match session.receive_closed().await {
        Ok(s) => Some(Box::pin(s)),
        Err(e) => { eprintln!("portal Session Closed subscribe failed: {e}"); None }
    };
    // Clipboard listeners (only when the session has clipboard access).
    let served: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let owner_mimes: OwnerState = Arc::new(Mutex::new(None));
    if clip_err.is_none() {
        spawn_clipboard_listeners(conn.clone(), served.clone(), owner_mimes.clone());
    }
    let clip = if clip_err.is_none() { clipboard_proxy.ok() } else { None };
    let _ = ready.send(Ok(ReadyInfo { streams: streams.clone(), devices, clipboard_unavailable: clip_err, restore_token }));
    // Command loop (async notify calls; capture served from the frame map).
    loop {
        if let Some(cs) = closed_stream.as_mut() {
            use futures_util::Stream as _;
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            if matches!(cs.as_mut().poll_next(&mut cx), std::task::Poll::Ready(Some(_))) {
                mark_dead(&dead, &token_path, "portal session closed by the portal (screen sharing revoked or ended)".to_string());
            }
        }
        // Poll instead of blocking recv so spawn_local clipboard listeners keep running between commands.
        let cmd = match rx.try_recv() {
            Ok(c) => c,
            Err(mpsc::TryRecvError::Empty) => { tokio::time::sleep(Duration::from_millis(1)).await; continue; }
            Err(mpsc::TryRecvError::Disconnected) => break,
        };
        match cmd {
            Cmd::ClipboardRead { reply } => {
                let r = match &clip { Some(c) => clipboard_read(c, &session, &served, &owner_mimes).await, None => Err("portal clipboard unavailable".to_string()) };
                let r = r.map_err(|e| if session_gone(&e) { mark_dead(&dead, &token_path, e.clone()); format!("portal session ended: {e}") } else { e });
                let _ = reply.send(r);
            }
            Cmd::ClipboardWrite { text, reply } => {
                let r = match &clip { Some(c) => clipboard_write(c, &session, &served, &owner_mimes, text).await, None => Err("portal clipboard unavailable".to_string()) };
                let r = r.map_err(|e| if session_gone(&e) { mark_dead(&dead, &token_path, e.clone()); format!("portal session ended: {e}") } else { e });
                let _ = reply.send(r);
            }
            Cmd::Shutdown => break,
            Cmd::Capture { node_id, fresh_wait_ms, reply } => {
                // Frames are cached by PipeWire sequence. Wait briefly (configurable,
                // default 25 ms) for a newer frame after an action, then serve the
                // latest cached frame immediately on a static screen.
                let wait_limit = fresh_wait_ms.unwrap_or(crate::config::get().capture_fresh_wait_ms);
                let started_at = Instant::now();
                let snapshot = frames.lock().unwrap().get(&node_id).map(|s| s.seq).unwrap_or(0);
                let ever_received = snapshot > 0;
                let fresh_wait = Duration::from_millis(wait_limit);
                let first_frame_wait = Duration::from_secs(3).min(fresh_wait.max(Duration::from_secs(3)));
                let result = loop {
                    if let Some(reason) = dead.lock().unwrap().clone() { break Err(format!("portal session ended: {reason}")); }
                    let got = peek(&frames.lock().unwrap(), node_id);
                    match got {
                        Some(Peek { err: Some(e), .. }) => break Err(e),
                        Some(p) if p.seq > snapshot || started_at.elapsed() >= fresh_wait => {
                            let wait_ms = started_at.elapsed().as_secs_f64() * 1000.0;
                            let was_cached = p.cached.is_some();
                            let mut convert_ms = 0.0;
                            let r = match p.cached {
                                Some(r) => r,
                                None => {
                                    let raw = raw_for(&frames.lock().unwrap(), node_id, p.seq);
                                    let Some(raw) = raw else { continue };
                                    let t_conv = Instant::now();
                                    let r = convert_raw(&raw);
                                    convert_ms = t_conv.elapsed().as_secs_f64() * 1000.0;
                                    cache_put(&mut frames.lock().unwrap(), node_id, p.seq, r.clone());
                                    r
                                }
                            };
                            if was_cached { CAPTURE_CACHE_HITS.fetch_add(1, Ordering::Relaxed); }
                            let r = r.map(|f| {
                                let mut frame = (*f).clone();
                                frame.wait_ms = wait_ms;
                                frame.convert_ms = convert_ms;
                                frame.cached = was_cached;
                                frame.frame_seq = p.seq;
                                frame.frame_age_ms = p.age_ms;
                                frame
                            });
                            break r;
                        }
                        Some(_) => tokio::time::sleep(Duration::from_millis(3)).await,
                        _ => {
                            let limit = if ever_received { fresh_wait } else { first_frame_wait };
                            if started_at.elapsed() > limit {
                                break Err(format!("no portal frame ever received for stream {node_id} (session alive but stream produced no frames)"));
                            }
                            tokio::time::sleep(Duration::from_millis(15)).await;
                        }
                    }
                };
                let _ = reply.send(result);
            }
            Cmd::Notify { n, reply } => {
                // Copy the flag out first: a guard temporary in the match scrutinee
                // would be held across the await and self-deadlock the write below.
                let already_dead = dead.lock().unwrap().clone();
                let r = match already_dead {
                    Some(reason) => Err(format!("portal session ended: {reason}")),
                    None => match tokio::time::timeout(Duration::from_secs(8), notify(&remote, &session, n)).await.unwrap_or_else(|_| Err("portal notify: no reply from the portal within 8 s (portal frontend gone or hung)".to_string())) {
                        // The portal frontend can vanish (crash/restart) without a
                        // Closed signal while the stream keeps flowing; a notify
                        // rejected as an invalid/unknown session is authoritative.
                        Err(e) if session_gone(&e) => {
                            mark_dead(&dead, &token_path, e.clone());
                            Err(format!("portal session ended: {e}"))
                        }
                        other => other,
                    },
                };
                let _ = reply.send(r);
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = pw_handle.join();
    // Explicitly close the portal session on graceful MCP shutdown / stdin EOF
    // so xdg-desktop-portal tears down the RemoteDesktop/ScreenCast session and
    // its PipeWire node immediately instead of waiting for process teardown.
    if let Err(e) = tokio::time::timeout(Duration::from_secs(2), session.close()).await {
        eprintln!("portal session close timed out: {e}");
    }
    Ok(())
}

/// Latest clipboard owner info from SelectionOwnerChanged: (MIME list, this session is the owner).
type OwnerState = Arc<Mutex<Option<(Vec<String>, bool)>>>;
/// A portal error that authoritatively says the session no longer exists (frontend crash/restart, name vanished).
fn session_gone(e: &str) -> bool {
    let l = e.to_lowercase();
    l.contains("invalid session") || l.contains("unknownobject") || l.contains("unknown object") || l.contains("serviceunknown") || l.contains("name has no owner") || l.contains("no reply from the portal")
}

const PORTAL_TEXT_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// Serve SelectionTransfer requests with the text we own, and track the current owner's MIME list.
fn spawn_clipboard_listeners(conn: zbus::Connection, served: Arc<Mutex<Option<String>>>, owner_mimes: OwnerState) {
    use futures_util::StreamExt;
    let conn2 = conn.clone();
    tokio::task::spawn_local(async move {
        let clip = match Clipboard::with_connection(conn).await { Ok(c) => c, Err(e) => { eprintln!("portal clipboard transfer listener: {e}"); return; } };
        let mut stream = match clip.receive_selection_transfer::<RemoteDesktop>().await { Ok(s) => Box::pin(s), Err(e) => { eprintln!("portal SelectionTransfer subscribe: {e}"); return; } };
        while let Some((sess, mime, serial)) = stream.next().await {
            let text = served.lock().unwrap().clone();
            let Some(text) = text.filter(|_| PORTAL_TEXT_MIMES.contains(&mime.as_str())) else {
                let _ = clip.selection_write_done(&sess, serial, false).await; continue;
            };
            let ok = async {
                let fd = clip.selection_write(&sess, serial).await.map_err(|e| e.to_string())?;
                let mut tx = tokio::net::unix::pipe::Sender::from_owned_fd(std::os::fd::OwnedFd::from(fd)).map_err(|e| e.to_string())?;
                use tokio::io::AsyncWriteExt;
                tokio::time::timeout(Duration::from_secs(5), tx.write_all(text.as_bytes())).await.map_err(|_| "write timed out".to_string())?.map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            }.await;
            if let Err(e) = &ok { eprintln!("portal clipboard serve failed: {e}"); }
            let _ = clip.selection_write_done(&sess, serial, ok.is_ok()).await;
        }
    });
    tokio::task::spawn_local(async move {
        let clip = match Clipboard::with_connection(conn2).await { Ok(c) => c, Err(_) => return };
        let mut stream = match clip.receive_selection_owner_changed::<RemoteDesktop>().await { Ok(s) => Box::pin(s), Err(_) => return };
        while let Some((_, change)) = stream.next().await { *owner_mimes.lock().unwrap() = Some((change.mime_types().to_vec(), change.session_is_owner() == Some(true))); }
    });
}

async fn clipboard_read(clip: &Clipboard, session: &Session<RemoteDesktop>, served: &Arc<Mutex<Option<String>>>, owner_mimes: &OwnerState) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    let (known_empty, we_own) = owner_mimes.lock().unwrap().as_ref().map(|(m, own)| (m.is_empty(), *own)).unwrap_or((false, false));
    if known_empty { return Ok(String::new()); }
    // mutter refuses SelectionRead of a selection owned by the same session ("Tried to read own selection"):
    // when this session owns the clipboard the text we set is the clipboard content, so answer from it.
    if we_own {
        if let Some(t) = served.lock().unwrap().clone() {
            // Probe the session: a vanished portal session (frontend restarted) must surface as an error, not a stale cached answer.
            if let Err(e) = clip.selection_read(session, PORTAL_TEXT_MIMES[0]).await { let e = format!("portal clipboard read: {e}"); if session_gone(&e) { return Err(e); } }
            return Ok(t);
        }
    }
    let mut last_err = String::new();
    for mime in PORTAL_TEXT_MIMES {
        let fd = match clip.selection_read(session, mime).await { Ok(fd) => fd, Err(e) => { last_err = format!("SelectionRead {mime}: {e}"); if last_err.contains("own selection") { if let Some(t) = served.lock().unwrap().clone() { return Ok(t); } } continue; } };
        let mut rx = tokio::net::unix::pipe::Receiver::from_owned_fd(std::os::fd::OwnedFd::from(fd)).map_err(|e| format!("portal clipboard pipe: {e}"))?;
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), rx.read_to_end(&mut buf)).await
            .map_err(|_| "portal clipboard read timed out (source app unresponsive)".to_string())?
            .map_err(|e| format!("portal clipboard read: {e}"))?;
        if buf.len() > crate::clipboard::MAX_PRESERVE_BYTES * 2 { return Err("clipboard payload exceeds safety limit".into()); }
        return String::from_utf8(buf).map_err(|_| "portal clipboard text is not valid UTF-8".to_string());
    }
    // No text flavour readable: with no known owner MIME list this is indistinguishable from an empty clipboard.
    if owner_mimes.lock().unwrap().is_none() { Ok(String::new()) } else { Err(format!("portal clipboard has no readable text flavour ({last_err})")) }
}

async fn clipboard_write(clip: &Clipboard, session: &Session<RemoteDesktop>, served: &Arc<Mutex<Option<String>>>, owner_mimes: &Arc<Mutex<Option<(Vec<String>, bool)>>>, text: String) -> Result<(), String> {
    *served.lock().unwrap() = Some(text);
    *owner_mimes.lock().unwrap() = Some((PORTAL_TEXT_MIMES.iter().map(|m| m.to_string()).collect(), true));
    clip.set_selection(session, SetSelectionOptions::default().set_mime_types(&PORTAL_TEXT_MIMES)).await.map_err(|e| { *served.lock().unwrap() = None; format!("portal SetSelection: {e}") })
}

async fn notify(remote: &RemoteDesktop, session: &Session<RemoteDesktop>, n: Notify) -> Result<(), String> {
    use ashpd::desktop::remote_desktop::*;
    let e = |e: ashpd::Error| format!("portal notify: {e}");
    match n {
        Notify::MotionAbsolute { stream, x, y } => remote.notify_pointer_motion_absolute(session, stream, x, y, NotifyPointerMotionAbsoluteOptions::default()).await.map_err(e),
        Notify::MotionRelative { dx, dy } => remote.notify_pointer_motion(session, dx, dy, NotifyPointerMotionOptions::default()).await.map_err(e),
        Notify::Button { button, pressed } => remote.notify_pointer_button(session, button as i32, if pressed { KeyState::Pressed } else { KeyState::Released }, NotifyPointerButtonOptions::default()).await.map_err(e),
        Notify::AxisDiscrete { vertical, steps } => remote.notify_pointer_axis_discrete(session, if vertical { Axis::Vertical } else { Axis::Horizontal }, steps, NotifyPointerAxisDiscreteOptions::default()).await.map_err(e),
        Notify::AxisSmooth { vertical, value } => { let (dx, dy) = if vertical { (0.0, value) } else { (value, 0.0) }; remote.notify_pointer_axis(session, dx, dy, NotifyPointerAxisOptions::default()).await.map_err(e) }
        Notify::Keycode { code, pressed } => remote.notify_keyboard_keycode(session, code as i32, if pressed { KeyState::Pressed } else { KeyState::Released }, NotifyKeyboardKeycodeOptions::default()).await.map_err(e),
        Notify::Keysym { keysym, pressed } => remote.notify_keyboard_keysym(session, keysym, if pressed { KeyState::Pressed } else { KeyState::Released }, NotifyKeyboardKeysymOptions::default()).await.map_err(e),
        Notify::TouchDown { stream, slot, x, y } => remote.notify_touch_down(session, stream, slot, x, y, NotifyTouchDownOptions::default()).await.map_err(e),
        Notify::TouchMotion { stream, slot, x, y } => remote.notify_touch_motion(session, stream, slot, x, y, NotifyTouchMotionOptions::default()).await.map_err(e),
        Notify::TouchUp { slot } => remote.notify_touch_up(session, slot, NotifyTouchUpOptions::default()).await.map_err(e),
    }
}

// ---------- PipeWire capture ----------
fn run_pipewire(fd: i32, nodes: Vec<u32>, frames: Frames, stop: Arc<AtomicBool>, dead: Dead, frame_seq: Arc<std::sync::atomic::AtomicU64>) -> Result<(), String> {
    use pipewire as pw;
    use pw::{properties::properties, spa};
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("pw mainloop: {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("pw context: {e}"))?;
    let core = context.connect_fd_rc(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }, None).map_err(|e| format!("pw connect_fd: {e}"))?;
    use std::os::fd::FromRawFd;
    let mut streams = Vec::new();
    for node in nodes {
        let frames_for_stream = frames.clone();
        let seq_for_stream = frame_seq.clone();
        let stream = pw::stream::StreamBox::new(&core, "wayland-mcp-capture", properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        }).map_err(|e| format!("pw stream: {e}"))?;
        let listener = stream.add_local_listener_with_user_data(spa::param::video::VideoInfoRaw::default())
            .state_changed({
                let dead = dead.clone(); let frames = frames.clone(); let frame_seq = frame_seq.clone();
                move |_, _, _, new| {
                    let reason = match &new {
                        pw::stream::StreamState::Error(e) => Some(format!("portal PipeWire stream {node} error: {e}")),
                        pw::stream::StreamState::Unconnected => Some(format!("portal PipeWire stream {node} ended (unconnected)")),
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        *dead.lock().unwrap() = Some(reason.clone());
                        let seq = frame_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                        frames.lock().unwrap().insert(node, Slot { seq, state: Err(reason), cache: None, updated_ms: now });
                    }
                }
            })
            .param_changed(move |_, format, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() { return; }
                let Ok((mt, mst)) = spa::param::format_utils::parse_format(param) else { return };
                if mt != spa::param::format::MediaType::Video || mst != spa::param::format::MediaSubtype::Raw { return; }
                let _ = format.parse(param);
            })
            .process({
                let frames = frames_for_stream.clone();
                let frame_seq = seq_for_stream.clone();
                move |stream, format| {
                    // Inside pipewire's extern "C" trampoline: a panic aborts the
                    // server. All indexing is bounds-checked; short chunks skipped.
                    let Some(mut buffer) = stream.dequeue_buffer() else { return };
                    let datas = buffer.datas_mut();
                    if datas.is_empty() { return; }
                    let data = &mut datas[0];
                    let chunk_size = data.chunk().size() as usize;
                    let stride = data.chunk().stride().max(0) as usize;
                    let Some(raw) = data.data() else { return };
                    let raw = &raw[..chunk_size.min(raw.len())];
                    let (w, h) = (format.size().width, format.size().height);
                    if w == 0 || h == 0 { return; }
                    if frame_needed_len(stride, w, h, format.format()).map_or(false, |need| raw.len() < need) { return; }
                    let seq = frame_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    FRAMES_RECEIVED.fetch_add(1, Ordering::Relaxed);
                    store_raw(&mut frames.lock().unwrap(), node, seq, raw, stride, w, h, format.format());
                }
            })
            .register().map_err(|e| format!("pw listener: {e}"))?;
        let obj = spa::pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
            spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
            spa::pod::property!(spa::param::format::FormatProperties::VideoFormat, Choice, Enum, Id,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::BGRA,
                spa::param::video::VideoFormat::RGBx,
                spa::param::video::VideoFormat::RGBA,
                spa::param::video::VideoFormat::RGB),
            spa::pod::property!(spa::param::format::FormatProperties::VideoSize, Choice, Range, Rectangle,
                spa::utils::Rectangle { width: 1920, height: 1080 },
                spa::utils::Rectangle { width: 1, height: 1 },
                spa::utils::Rectangle { width: 8192, height: 8192 }),
            spa::pod::property!(spa::param::format::FormatProperties::VideoFramerate, Choice, Range, Fraction,
                spa::utils::Fraction { num: 30, denom: 1 },
                spa::utils::Fraction { num: 0, denom: 1 },
                spa::utils::Fraction { num: 1000, denom: 1 }),
        );
        let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
            .map_err(|e| format!("pw pod serialize: {e:?}"))?.0.into_inner();
        let mut params = [spa::pod::Pod::from_bytes(&values).ok_or("pw pod parse")?];
        stream.connect(spa::utils::Direction::Input, Some(node), pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)
            .map_err(|e| format!("pw stream connect node {node}: {e}"))?;
        streams.push((stream, listener));
    }
    while !stop.load(Ordering::Relaxed) {
        mainloop.loop_().iterate(Duration::from_millis(60));
    }
    drop(streams);
    Ok(())
}


fn frame_bpp(format: pipewire::spa::param::video::VideoFormat) -> Option<usize> {
    use pipewire::spa::param::video::VideoFormat as F;
    match format { F::BGRx | F::BGRA | F::RGBx | F::RGBA => Some(4), F::RGB => Some(3), _ => None }
}
fn frame_needed_len(stride: usize, w: u32, h: u32, format: pipewire::spa::param::video::VideoFormat) -> Option<usize> {
    let bpp = frame_bpp(format)?;
    if h == 0 { return Some(0); }
    stride.checked_mul((h - 1) as usize)?.checked_add((w as usize).checked_mul(bpp)?)
}

fn convert_frame(raw: &[u8], stride: usize, w: u32, h: u32, format: pipewire::spa::param::video::VideoFormat) -> Result<Vec<u8>, String> {
    use pipewire::spa::param::video::VideoFormat as F;
    let need = frame_needed_len(stride, w, h, format).ok_or_else(|| format!("unsupported PipeWire frame format {format:?}"))?;
    if raw.len() < need { return Err(format!("short PipeWire frame: {} bytes, need {need} (stride {stride}, {w}x{h})", raw.len())); }
    let bpp = frame_bpp(format).unwrap();
    if stride < w as usize * bpp { return Err(format!("PipeWire stride {stride} smaller than row width for {w}")); }
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let row = raw.get(y * stride..y * stride + w as usize * bpp).ok_or("PipeWire row out of bounds")?;
        match format {
            F::BGRx | F::BGRA => {
                for x in 0..w as usize {
                    let i = x * 4;
                    out.extend_from_slice(&[row[i + 2], row[i + 1], row[i], if format == F::BGRA { row[i + 3] } else { 255 }]);
                }
            }
            F::RGBx | F::RGBA => {
                for x in 0..w as usize {
                    let i = x * 4;
                    out.extend_from_slice(&[row[i], row[i + 1], row[i + 2], if format == F::RGBA { row[i + 3] } else { 255 }]);
                }
            }
            F::RGB => {
                for x in 0..w as usize {
                    let i = x * 3;
                    out.extend_from_slice(&[row[i], row[i + 1], row[i + 2], 255]);
                }
            }
            other => return Err(format!("unsupported PipeWire frame format {other:?}")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipewire::spa::param::video::VideoFormat as F;
    #[test] fn consent_error_classification_and_messages() {
        assert!(is_consent_denied("portal consent not granted: the user cancelled or denied"));
        let msg = consent_response_error(ashpd::Error::Response(ResponseError::Cancelled));
        assert!(msg.contains("consent not granted"));
        assert!(msg.contains("no session was established"));
        assert!(msg.contains("no fallback"));
        let msg2 = consent_response_error(ashpd::Error::Response(ResponseError::Other));
        assert!(msg2.contains("consent not granted"));
        assert!(is_consent_denied(&msg2));
        assert!(!is_consent_denied("portal session ended: PipeWire stream error"));
    }

    #[test] fn short_frame_rejected_not_panicking() {
        assert!(convert_frame(&[0u8; 8], 8, 2, 2, F::BGRA).is_err());
        assert!(convert_frame(&[0u8; 0], 0, 2, 2, F::BGRA).is_err());
    }
    #[test] fn raw_buffer_is_reused_across_same_size_frames() {
        let mut m = HashMap::new();
        store_raw(&mut m, 1, 1, &[0u8; 64], 8, 2, 2, F::BGRA);
        let (cap, ptr) = { let r = m[&1].state.as_ref().unwrap(); (r.buf.capacity(), r.buf.as_ptr()) };
        store_raw(&mut m, 1, 2, &[7u8; 64], 8, 2, 2, F::BGRA);
        let r = m[&1].state.as_ref().unwrap();
        assert_eq!((r.buf.capacity(), r.buf.as_ptr(), r.buf[0], m[&1].seq), (cap, ptr, 7, 2));
    }
    #[test] fn conversion_cache_is_keyed_by_seq() {
        let mut m = HashMap::new();
        store_raw(&mut m, 1, 1, &[1u8; 16], 8, 2, 2, F::BGRA);
        assert!(peek(&m, 1).unwrap().cached.is_none());
        let first = convert_raw(&raw_for(&m, 1, 1).unwrap());
        cache_put(&mut m, 1, 1, first);
        let a = peek(&m, 1).unwrap().cached.unwrap().unwrap();
        let b = peek(&m, 1).unwrap().cached.unwrap().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let other = convert_raw(&raw_for(&m, 1, 1).unwrap());
        cache_put(&mut m, 1, 99, other);
        assert!(Arc::ptr_eq(&a, &peek(&m, 1).unwrap().cached.unwrap().unwrap()));
        store_raw(&mut m, 1, 2, &[2u8; 16], 8, 2, 2, F::BGRA);
        assert!(peek(&m, 1).unwrap().cached.is_none());
        assert!(raw_for(&m, 1, 1).is_none());
    }
    #[test] fn full_frame_converts() {
        let raw = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160];
        let out = convert_frame(&raw, 8, 2, 2, F::BGRA).unwrap();
        assert_eq!(out.len(), 16);
        assert_eq!(&out[0..4], &[30, 20, 10, 40]);
    }
}
