//! Active-window discovery for XWayland/Proton and other X11 clients.
//!
//! KWin does not export a standard foreign-toplevel/plasma window-management
//! protocol on the hosts we target, so native Wayland window metadata remains
//! unavailable.  XWayland windows, including Proton games, are visible through
//! the standard EWMH root properties (`_NET_ACTIVE_WINDOW`, `_NET_CLIENT_LIST`,
//! `_NET_WM_NAME`, `WM_CLASS`, `_NET_WM_PID`).  This module reads those through
//! the X11 protocol directly (no xprop/xdotool subprocess).

use schemars::JsonSchema;
use serde::Deserialize;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState, Window};

/// Optional assertion applied before dispatching input.  At least one field
/// must be set; every set field must match the current X11 active window.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FocusGuard {
    /// Exact window title (`_NET_WM_NAME` / `WM_NAME`).
    pub window_title: Option<String>,
    /// Case-insensitive substring of the window title.
    pub title_contains: Option<String>,
    /// Exact WM_CLASS value (either instance or class component).
    pub window_class: Option<String>,
    /// Exact `_NET_WM_PID`.
    pub pid: Option<u32>,
}

fn atom(conn: &impl Connection, name: &[u8]) -> Result<u32, String> {
    conn.intern_atom(false, name)
        .map_err(|e| format!("X11 intern_atom: {e}"))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| format!("X11 intern_atom reply: {e}"))
}

fn get_bytes(conn: &impl Connection, win: Window, property: u32, max_len: u32) -> Option<Vec<u8>> {
    let reply = conn
        .get_property(false, win, property, AtomEnum::ANY, 0, max_len)
        .ok()?
        .reply()
        .ok()?;
    if reply.format == 0 || reply.value.is_empty() {
        return None;
    }
    Some(reply.value)
}

fn get_u32_values(conn: &impl Connection, win: Window, property: u32, max_len: u32) -> Vec<u32> {
    let Some(reply) = conn.get_property(false, win, property, AtomEnum::ANY, 0, max_len).ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    if reply.format != 32 {
        return Vec::new();
    }
    reply.value32().map(|it| it.collect()).unwrap_or_default()
}

fn window_info(conn: &impl Connection, win: Window, net_wm_name: u32, utf8_string: u32, wm_name: u32, wm_class: u32, net_wm_pid: u32) -> serde_json::Value {
    let title = get_bytes(conn, win, net_wm_name, 256)
        .or_else(|| get_bytes(conn, win, utf8_string, 0))
        .or_else(|| get_bytes(conn, win, wm_name, 256))
        .map(|b| String::from_utf8_lossy(&b).trim_end_matches('\0').to_string());
    let class = get_bytes(conn, win, wm_class, 64).map(|b| {
        let parts: Vec<String> = b.split(|c| *c == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).to_string()).collect();
        match parts.len() {
            0 => String::new(),
            1 => parts[0].clone(),
            _ => format!("{},{}", parts[0], parts[1]),
        }
    });
    let class_parts: Vec<String> = class.as_deref().unwrap_or("").split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let pid = get_u32_values(conn, win, net_wm_pid, 1).first().copied();
    let mapped = conn
        .get_window_attributes(win)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|a| a.map_state == MapState::VIEWABLE)
        .unwrap_or(false);
    let geometry = conn.get_geometry(win).ok().and_then(|c| c.reply().ok()).map(|g| {
        let (x, y) = conn.translate_coordinates(win, g.root, 0, 0).ok().and_then(|c| c.reply().ok()).map(|t| (t.dst_x, t.dst_y)).unwrap_or((g.x as i16, g.y as i16));
        serde_json::json!({"x": x, "y": y, "width": g.width, "height": g.height})
    });
    serde_json::json!({
        "window_id": format!("0x{:x}", win),
        "title": title,
        "class": class_parts.first().cloned(),
        "class_instance": class_parts.first().cloned(),
        "class_class": class_parts.get(1).cloned(),
        "wm_class": class,
        "pid": pid,
        "mapped": mapped,
        "geometry": geometry,
        "source": "x11",
    })
}

struct Atoms { net_active_window: u32, net_client_list: u32, net_wm_name: u32, utf8_string: u32, wm_name: u32, wm_class: u32, net_wm_pid: u32 }

fn connect_and_atoms() -> Result<(x11rb::rust_connection::RustConnection, u32, Atoms), String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("X11 connect (DISPLAY unavailable?): {e}"))?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms {
        net_active_window: atom(&conn, b"_NET_ACTIVE_WINDOW")?,
        net_client_list: atom(&conn, b"_NET_CLIENT_LIST")?,
        net_wm_name: atom(&conn, b"_NET_WM_NAME")?,
        utf8_string: atom(&conn, b"UTF8_STRING")?,
        wm_name: AtomEnum::WM_NAME.into(),
        wm_class: AtomEnum::WM_CLASS.into(),
        net_wm_pid: atom(&conn, b"_NET_WM_PID")?,
    };
    Ok((conn, root, atoms))
}

/// Query the X11 `_NET_ACTIVE_WINDOW`.  Returns an object even when there is no
/// usable X11 active window; `available` describes whether X11 could be queried.
pub fn active_window_x11() -> serde_json::Value {
    let (conn, root, atoms) = match connect_and_atoms() {
        Ok(v) => v,
        Err(e) => return serde_json::json!({"available": false, "source": "x11", "error": e, "window_id": null}),
    };
    let active_id = get_u32_values(&conn, root, atoms.net_active_window, 1).first().copied().unwrap_or(0);
    if active_id == 0 {
        return serde_json::json!({"available": true, "source": "x11", "window_id": null, "note": "no active X11/XWayland window (_NET_ACTIVE_WINDOW is 0/missing); the active window may be native Wayland"});
    }
    let client_ids = get_u32_values(&conn, root, atoms.net_client_list, 256);
    let mut info = window_info(&conn, active_id, atoms.net_wm_name, atoms.utf8_string, atoms.wm_name, atoms.wm_class, atoms.net_wm_pid);
    let has_identity = info["title"].as_str().is_some_and(|s| !s.is_empty())
        || info["wm_class"].as_str().is_some_and(|s| !s.is_empty())
        || !info["pid"].is_null();
    let in_client_list = client_ids.contains(&active_id);
    let tiny = info["geometry"]["width"].as_u64() == Some(1) && info["geometry"]["height"].as_u64() == Some(1);
    if !info["mapped"].as_bool().unwrap_or(false) || (!in_client_list && !has_identity) || (tiny && !has_identity) {
        // KWin can leave a stale/internal X11 active-window id when a native Wayland window gets focus.
        return serde_json::json!({"available": true, "source": "x11", "window_id": null, "stale_window_id": format!("0x{:x}", active_id), "note": "stale _NET_ACTIVE_WINDOW: id is not a mapped client window with identity; active window may be native Wayland"});
    }
    info["available"] = true.into();
    info["active"] = true.into();
    info
}

/// List X11/XWayland client windows from `_NET_CLIENT_LIST`.
pub fn list_windows_x11() -> serde_json::Value {
    let (conn, root, atoms) = match connect_and_atoms() {
        Ok(v) => v,
        Err(e) => return serde_json::json!({"available": false, "source": "x11", "error": e, "windows": null}),
    };
    let ids = get_u32_values(&conn, root, atoms.net_client_list, 256);
    let active_id = get_u32_values(&conn, root, atoms.net_active_window, 1).first().copied();
    let windows: Vec<serde_json::Value> = ids
        .into_iter()
        .filter_map(|id| {
            let mut info = window_info(&conn, id, atoms.net_wm_name, atoms.utf8_string, atoms.wm_name, atoms.wm_class, atoms.net_wm_pid);
            if !info["mapped"].as_bool().unwrap_or(false) { return None; }
            info["active"] = (active_id == Some(id)).into();
            Some(info)
        })
        .collect();
    serde_json::json!({"available": true, "source": "x11", "windows": windows, "active_window_id": active_id.map(|id| format!("0x{:x}", id))})
}

/// Check an optional focus guard against the current X11 active window.
pub fn check_focus_guard(guard: &FocusGuard) -> Result<(), String> {
    if guard.window_title.is_none() && guard.title_contains.is_none() && guard.window_class.is_none() && guard.pid.is_none() {
        return Err("focus_guard requires at least one of window_title, title_contains, window_class, pid".to_string());
    }
    let active = active_window_x11();
    if active["available"].as_bool() != Some(true) {
        return Err(format!("focus_guard: X11 active-window check unavailable: {}", active["error"].as_str().unwrap_or("unknown")));
    }
    if active["window_id"].is_null() {
        return Err(format!("focus_guard: no active X11/XWayland window ({})", active["note"].as_str().unwrap_or("unknown")));
    }
    let title = active["title"].as_str().unwrap_or("");
    let wm_class = active["wm_class"].as_str().unwrap_or("");
    let class_instance = active["class_instance"].as_str().unwrap_or("");
    let class_class = active["class_class"].as_str().unwrap_or("");
    let pid = active["pid"].as_u64().map(|v| v as u32);
    if let Some(expected) = &guard.window_title {
        if title != expected { return Err(format!("focus_guard: active title is {title:?}, expected {expected:?}")); }
    }
    if let Some(needle) = &guard.title_contains {
        if !title.to_lowercase().contains(&needle.to_lowercase()) { return Err(format!("focus_guard: active title {title:?} does not contain {needle:?}")); }
    }
    if let Some(expected) = &guard.window_class {
        if wm_class != expected && class_instance != expected && class_class != expected {
            return Err(format!("focus_guard: active WM_CLASS is {wm_class:?}, expected {expected:?}"));
        }
    }
    if let Some(expected) = &guard.pid {
        if pid != Some(*expected) { return Err(format!("focus_guard: active pid is {pid:?}, expected {expected}")); }
    }
    Ok(())
}
