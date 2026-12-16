use super::{err, window_err, x, SOURCE_PAGER, X};
use crate::cli::WindowState;
use crate::output::CmdError;
use crate::platform::linux::monitor::MonitorInfo;
use crate::platform::linux::window::{ClientArea, Popup, RawWindow, WindowHandle, WithPopups};
use x11rb::protocol::xproto::{self, AtomEnum, ConfigureWindowAux, EventMask, MapState, Window};

pub fn format_id(window: Window) -> String {
    format!("0x{window:08x}")
}

/// Takes the hex form `window list` prints, as wmctrl and xdotool do, or
/// a plain number, as xwininfo's `-id` does.
pub fn parse_id(id: &str) -> Result<WindowHandle, CmdError> {
    let id = id.trim();
    let parsed = match id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => id.parse::<u32>(),
    };
    parsed
        .ok()
        .filter(|&w| w != 0)
        .map(WindowHandle::from)
        .ok_or_else(|| CmdError::invalid_args(format!("invalid window id: {id}")))
}

fn window_of(handle: WindowHandle) -> Result<Window, CmdError> {
    u32::try_from(handle).map_err(|_| CmdError::invalid_args("invalid window id"))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Left, right, top, bottom, as `_NET_FRAME_EXTENTS` lists them.
fn extents(values: &[u32]) -> [i32; 4] {
    match values {
        [l, r, t, b, ..] => [*l as i32, *r as i32, *t as i32, *b as i32],
        _ => [0; 4],
    }
}

/// The window's own area on the desktop, and its visible frame: that area
/// plus the title bar and borders the window manager draws around it, less
/// the shadow a window that draws its own decorations (GTK) adds round it.
pub(crate) fn geometry(x: &X, window: Window) -> Result<(Rect, Rect), CmdError> {
    let geo = xproto::get_geometry(&x.conn, window).map_err(err)?.reply().map_err(window_err)?;
    let at = xproto::translate_coordinates(&x.conn, window, x.root, 0, 0)
        .map_err(err)?
        .reply()
        .map_err(window_err)?;
    let client = Rect { x: at.dst_x as i32, y: at.dst_y as i32, w: geo.width as i32, h: geo.height as i32 };
    let [l, r, t, b] = extents(&x.prop32(window, x.atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL));
    let [gl, gr, gt, gb] = extents(&x.prop32(window, x.atoms._GTK_FRAME_EXTENTS, AtomEnum::CARDINAL));
    let frame = Rect {
        x: client.x - l + gl,
        y: client.y - t + gt,
        w: client.w + l + r - gl - gr,
        h: client.h + t + b - gt - gb,
    };
    Ok((client, frame))
}

/// The window manager's frame around the window: its ancestor that is a
/// child of the root window. It's the window itself when nothing frames it.
pub(crate) fn top_level(x: &X, mut window: Window) -> Result<Window, CmdError> {
    loop {
        let tree = xproto::query_tree(&x.conn, window).map_err(err)?.reply().map_err(window_err)?;
        if tree.parent == x.root || tree.parent == x11rb::NONE {
            return Ok(window);
        }
        window = tree.parent;
    }
}

/// The managed windows, bottom first.
fn clients(x: &X) -> Vec<Window> {
    let stacking = x.prop32(x.root, x.atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW);
    if !stacking.is_empty() {
        return stacking;
    }
    x.prop32(x.root, x.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)
}

fn active_window(x: &X) -> Option<Window> {
    x.prop_u32(x.root, x.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW).filter(|&w| w != 0)
}

fn pid(x: &X, window: Window) -> u32 {
    x.prop_u32(window, x.atoms._NET_WM_PID, AtomEnum::CARDINAL).unwrap_or(0)
}

fn title(x: &X, window: Window) -> String {
    x.text(window, x.atoms._NET_WM_NAME)
        .or_else(|| x.text(window, AtomEnum::WM_NAME.into()))
        .unwrap_or_default()
}

fn transient_for(x: &X, window: Window) -> Option<Window> {
    x.prop_u32(window, AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW).filter(|&w| w != 0 && w != x.root)
}

fn state(x: &X, window: Window) -> (&'static str, Vec<u32>) {
    let a = &x.atoms;
    let states = x.prop32(window, a._NET_WM_STATE, AtomEnum::ATOM);
    let iconic = x.prop_u32(window, a.WM_STATE, a.WM_STATE) == Some(3);
    let name = if iconic || states.contains(&a._NET_WM_STATE_HIDDEN) {
        "minimized"
    } else if states.contains(&a._NET_WM_STATE_FULLSCREEN) {
        "fullscreen"
    } else if states.contains(&a._NET_WM_STATE_MAXIMIZED_VERT) && states.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ) {
        "maximized"
    } else {
        "normal"
    };
    (name, states)
}

/// Normal windows and dialogs; a window that names no type is a normal one.
fn listed(x: &X, window: Window) -> bool {
    let types = x.prop32(window, x.atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM);
    types.is_empty()
        || types.contains(&x.atoms._NET_WM_WINDOW_TYPE_NORMAL)
        || types.contains(&x.atoms._NET_WM_WINDOW_TYPE_DIALOG)
}

fn monitor_at(monitors: &[MonitorInfo], frame: Rect) -> String {
    let (cx, cy) = (frame.x + frame.w / 2, frame.y + frame.h / 2);
    monitors
        .iter()
        .filter(|m| m.attached)
        .find(|m| cx >= m.x && cx < m.x + m.width && cy >= m.y && cy < m.y + m.height)
        .map(|m| m.id.clone())
        .unwrap_or_default()
}

fn raw(x: &X, window: Window, z: i64, active: Option<Window>, monitors: &[MonitorInfo]) -> Result<RawWindow, CmdError> {
    let (_, frame) = geometry(x, window)?;
    let (state, states) = state(x, window);
    let class = x.strings(window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING);
    Ok(RawWindow {
        id: format_id(window),
        title: title(x, window),
        // The class half of WM_CLASS ("Mousepad"); the instance half is
        // usually the program's name, which `app` gives anyway.
        class: class.get(1).or(class.first()).cloned().unwrap_or_default(),
        pid: pid(x, window) as i64,
        x: frame.x,
        y: frame.y,
        w: frame.w,
        h: frame.h,
        state: state.to_string(),
        monitor: monitor_at(monitors, frame),
        z,
        listed: listed(x, window),
        active: active == Some(window),
        owner: transient_for(x, window).map(format_id).unwrap_or_default(),
        modal: states.contains(&x.atoms._NET_WM_STATE_MODAL),
        // Window managers ping a window with _NET_WM_PING, but none of them
        // tells other programs what they found.
        unresponsive: false,
    })
}

pub fn all() -> Result<Vec<RawWindow>, CmdError> {
    let x = x()?;
    let monitors = super::monitor::list().unwrap_or_default();
    let active = active_window(x);
    let mut windows = Vec::new();
    for (z, window) in clients(x).into_iter().enumerate() {
        match raw(x, window, z as i64, active, &monitors) {
            Ok(w) => windows.push(w),
            // Closed while being listed.
            Err(e) if e.code == "not_found" => {}
            Err(e) => return Err(e),
        }
    }
    Ok(windows)
}

pub fn describe(handle: WindowHandle) -> Result<RawWindow, CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    let monitors = super::monitor::list().unwrap_or_default();
    raw(x, window, 0, active_window(x), &monitors)
}

pub fn client_area(handle: WindowHandle) -> Result<ClientArea, CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    let (client, frame) = geometry(x, window)?;
    Ok(ClientArea {
        pid: pid(x, window),
        title: title(x, window),
        x: client.x,
        y: client.y,
        w: client.w,
        h: client.h,
        frame_x: frame.x,
        frame_y: frame.y,
        frame_w: frame.w,
        frame_h: frame.h,
    })
}

/// Menus, dropdowns and tooltips are unmanaged ("override-redirect")
/// windows of their own, stacked over the window they belong to. One that
/// names its owner goes with it; one that doesn't goes with its process's
/// active window, the one a person must be using for a menu to stay open.
pub fn with_popups(handle: WindowHandle) -> Result<WithPopups, CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    let (_, frame) = geometry(x, window)?;
    let top = top_level(x, window)?;
    let owner_pid = pid(x, window);
    let is_active = active_window(x) == Some(window);
    let stack = xproto::query_tree(&x.conn, x.root).map_err(err)?.reply().map_err(err)?.children;
    let above = stack.iter().position(|&w| w == top).map_or(&stack[..0], |i| &stack[i + 1..]);
    let mut popups = Vec::new();
    for &candidate in above {
        let Ok(Ok(attrs)) = xproto::get_window_attributes(&x.conn, candidate).map(|c| c.reply()) else { continue };
        if !attrs.override_redirect || attrs.map_state != MapState::VIEWABLE {
            continue;
        }
        let mut up = Some(candidate);
        // Bounded, as nothing stops two windows naming each other.
        for _ in 0..16 {
            match up {
                Some(w) if w != window => up = transient_for(x, w),
                _ => break,
            }
        }
        let ownerless = up.is_none() && is_active && owner_pid != 0 && pid(x, candidate) == owner_pid;
        if up == Some(window) || ownerless {
            let Ok((rect, _)) = geometry(x, candidate) else { continue };
            popups.push(Popup { id: format_id(candidate), x: rect.x, y: rect.y });
        }
    }
    Ok(WithPopups { x: frame.x, y: frame.y, popups })
}

pub fn focus(handle: WindowHandle) -> Result<(), CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    // Fails for a window that's gone, rather than asking for nothing.
    geometry(x, window)?;
    x.request(window, x.atoms._NET_ACTIVE_WINDOW, [SOURCE_PAGER, x11rb::CURRENT_TIME, 0, 0, 0])
}

/// Places the visible frame at `x`,`y` and sizes it to `w`x`h`; `None`
/// keeps that part as it is. The window manager wants the size of the
/// window's own area and, with north-west gravity, the corner of its own
/// frame, which is off the visible one by the shadow of a window that
/// draws its own decorations.
pub fn move_resize(handle: WindowHandle, at: Option<(i32, i32)>, size: Option<(i32, i32)>) -> Result<(), CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    geometry(x, window)?;
    let [l, r, t, b] = extents(&x.prop32(window, x.atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL));
    let [gl, gr, gt, gb] = extents(&x.prop32(window, x.atoms._GTK_FRAME_EXTENTS, AtomEnum::CARDINAL));
    let pos = at.map(|(px, py)| (px - gl, py - gt));
    let dims = size.map(|(w, h)| ((w - l - r + gl + gr).max(1), (h - t - b + gt + gb).max(1)));
    if x.supported(x.atoms._NET_MOVERESIZE_WINDOW) {
        const NORTH_WEST: u32 = 1;
        let mut flags = NORTH_WEST | SOURCE_PAGER << 12;
        if pos.is_some() {
            flags |= 0b11 << 8;
        }
        if dims.is_some() {
            flags |= 0b1100 << 8;
        }
        let (px, py) = pos.unwrap_or_default();
        let (w, h) = dims.unwrap_or_default();
        return x.request(window, x.atoms._NET_MOVERESIZE_WINDOW, [flags, px as u32, py as u32, w as u32, h as u32]);
    }
    // The window manager gets this as a request about its client and places
    // the client's own corner, inside the frame.
    let mut aux = ConfigureWindowAux::new();
    if let Some((px, py)) = pos {
        aux = aux.x(px + l).y(py + t);
    }
    if let Some((w, h)) = dims {
        aux = aux.width(w as u32).height(h as u32);
    }
    xproto::configure_window(&x.conn, window, &aux).map_err(err)?;
    x.sync()
}

/// `_NET_WM_STATE` changes: 1 adds the states, 0 removes them.
fn change_state(x: &X, window: Window, add: bool, first: u32, second: u32) -> Result<(), CmdError> {
    x.request(window, x.atoms._NET_WM_STATE, [add as u32, first, second, SOURCE_PAGER, 0])
}

pub fn set_state(handle: WindowHandle, wanted: WindowState) -> Result<(), CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    let a = &x.atoms;
    let (current, _) = state(x, window);
    if matches!(wanted, WindowState::Minimize) {
        // ICCCM's way to ask for an icon.
        const ICONIC: u32 = 3;
        return x.request(window, a.WM_CHANGE_STATE, [ICONIC, 0, 0, 0, 0]);
    }
    if current == "minimized" {
        // Mapping an iconified window is ICCCM's way back to normal.
        xproto::map_window(&x.conn, window).map_err(err)?;
    }
    match wanted {
        WindowState::Maximize => {
            change_state(x, window, false, a._NET_WM_STATE_FULLSCREEN, 0)?;
            change_state(x, window, true, a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ)
        }
        WindowState::Restore => {
            change_state(x, window, false, a._NET_WM_STATE_FULLSCREEN, 0)?;
            change_state(x, window, false, a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ)
        }
        WindowState::Fullscreen => change_state(x, window, true, a._NET_WM_STATE_FULLSCREEN, 0),
        WindowState::Minimize => unreachable!(),
    }
}

/// Asks the window manager, which knows whether the program takes a polite
/// request; failing that, the program itself, and only failing that is
/// the window destroyed.
pub fn close(handle: WindowHandle) -> Result<(), CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    geometry(x, window)?;
    if x.supported(x.atoms._NET_CLOSE_WINDOW) {
        return x.request(window, x.atoms._NET_CLOSE_WINDOW, [x11rb::CURRENT_TIME, SOURCE_PAGER, 0, 0, 0]);
    }
    let protocols = x.prop32(window, x.atoms.WM_PROTOCOLS, AtomEnum::ATOM);
    if protocols.contains(&x.atoms.WM_DELETE_WINDOW) {
        let event = xproto::ClientMessageEvent::new(
            32,
            window,
            x.atoms.WM_PROTOCOLS,
            [x.atoms.WM_DELETE_WINDOW, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        xproto::send_event(&x.conn, false, window, EventMask::NO_EVENT, event).map_err(err)?;
    } else {
        xproto::kill_client(&x.conn, window).map_err(err)?;
    }
    x.sync()
}

pub fn pin(handle: WindowHandle, on: bool) -> Result<(), CmdError> {
    let x = x()?;
    let window = window_of(handle)?;
    geometry(x, window)?;
    change_state(x, window, on, x.atoms._NET_WM_STATE_ABOVE, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_ids_round_trip() {
        assert_eq!(format_id(0x0280_000a), "0x0280000a");
        assert_eq!(parse_id("0x0280000a").unwrap(), 0x0280_000a);
        assert_eq!(parse_id("41943050").unwrap(), 41_943_050);
        for bad in ["", "0", "0x", "zz", "0x1ffffffff", "904e1e2e-24e9-440b-b822-93fd437caadf"] {
            assert_eq!(parse_id(bad).unwrap_err().code, "invalid_args", "{bad}");
        }
    }

    #[test]
    fn extents_need_all_four_sides() {
        assert_eq!(extents(&[1, 2, 3, 4]), [1, 2, 3, 4]);
        assert_eq!(extents(&[1, 2]), [0; 4]);
    }
}
