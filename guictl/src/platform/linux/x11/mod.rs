//! X11 sessions: XFCE, Cinnamon, MATE and plain window managers. X11 lets
//! any client read the screen, fake input and arrange other programs'
//! windows, so this talks to the X server directly, and to the window
//! manager through the EWMH conventions they all follow.

pub mod capture;
pub mod input;
pub mod monitor;
pub mod window;
pub mod workspace;

use crate::output::CmdError;
use std::sync::OnceLock;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{self, Atom, AtomEnum, ClientMessageEvent, EventMask, Window};
use x11rb::rust_connection::RustConnection;

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        UTF8_STRING,
        WM_STATE,
        WM_CHANGE_STATE,
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        _NET_SUPPORTED,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CLOSE_WINDOW,
        _NET_MOVERESIZE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MODAL,
        _NET_WM_STATE_ABOVE,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_FRAME_EXTENTS,
        _GTK_FRAME_EXTENTS,
        _NET_NUMBER_OF_DESKTOPS,
        _NET_CURRENT_DESKTOP,
        _NET_DESKTOP_NAMES,
    }
}

pub struct X {
    pub conn: RustConnection,
    pub root: Window,
    pub atoms: Atoms,
}

/// The connection to the session's X server, opened on first use.
pub fn x() -> Result<&'static X, CmdError> {
    static X: OnceLock<Result<X, String>> = OnceLock::new();
    X.get_or_init(|| {
        let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        Ok(X { conn, root, atoms })
    })
    .as_ref()
    .map_err(|e| {
        let display = std::env::var("DISPLAY").unwrap_or_default();
        CmdError::unsupported(format!("could not connect to the X server (DISPLAY={display}): {e}"))
    })
}

pub fn err(e: impl std::fmt::Display) -> CmdError {
    CmdError::os(format!("X server: {e}"))
}

/// A request about one window failed. A window that's gone shows up as a
/// BadWindow or BadDrawable error, which isn't the server's fault.
pub fn window_err(e: ReplyError) -> CmdError {
    if let ReplyError::X11Error(ref x) = e
        && matches!(x.error_kind, x11rb::protocol::ErrorKind::Window | x11rb::protocol::ErrorKind::Drawable)
    {
        return CmdError::not_found("no window with that id");
    }
    err(e)
}

impl X {
    fn property(&self, window: Window, property: Atom, kind: impl Into<Atom>) -> Option<xproto::GetPropertyReply> {
        xproto::get_property(&self.conn, false, window, property, kind, 0, 1 << 20).ok()?.reply().ok()
    }

    /// A property of 32-bit values (CARDINAL, ATOM, WINDOW); empty when unset.
    pub fn prop32(&self, window: Window, property: Atom, kind: impl Into<Atom>) -> Vec<u32> {
        self.property(window, property, kind)
            .and_then(|reply| reply.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    pub fn prop_u32(&self, window: Window, property: Atom, kind: impl Into<Atom>) -> Option<u32> {
        self.prop32(window, property, kind).first().copied()
    }

    /// A text property, in UTF-8 or Latin-1, whichever the owner wrote.
    pub fn text(&self, window: Window, property: Atom) -> Option<String> {
        let reply = self.property(window, property, AtomEnum::ANY)?;
        if reply.format != 8 || reply.value.is_empty() {
            return None;
        }
        Some(if reply.type_ == self.atoms.UTF8_STRING {
            String::from_utf8_lossy(&reply.value).into_owned()
        } else {
            reply.value.iter().map(|&b| b as char).collect()
        })
    }

    /// A list of strings, each ended by a NUL, as in WM_CLASS.
    pub fn strings(&self, window: Window, property: Atom, kind: impl Into<Atom>) -> Vec<String> {
        let Some(reply) = self.property(window, property, kind) else { return Vec::new() };
        let mut items: Vec<String> =
            reply.value.split(|&b| b == 0).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
        if reply.value.last() == Some(&0) {
            items.pop();
        }
        items
    }

    /// Whether the window manager says it handles this EWMH hint or request.
    pub fn supported(&self, atom: Atom) -> bool {
        self.prop32(self.root, self.atoms._NET_SUPPORTED, AtomEnum::ATOM).contains(&atom)
    }

    /// Asks the window manager for something, the EWMH way: a client
    /// message about `window`, sent to the root window.
    pub fn request(&self, window: Window, kind: Atom, data: [u32; 5]) -> Result<(), CmdError> {
        let event = ClientMessageEvent::new(32, window, kind, data);
        xproto::send_event(
            &self.conn,
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .map_err(err)?;
        self.sync()
    }

    /// Waits until the server has handled everything sent so far, so that a
    /// command's effects have happened by the time guictl exits.
    pub fn sync(&self) -> Result<(), CmdError> {
        xproto::get_input_focus(&self.conn).map_err(err)?.reply().map(|_| ()).map_err(err)
    }
}

/// EWMH's value for a request that comes from a pager or tool, which window
/// managers honor even when focus-stealing prevention would refuse an app.
pub const SOURCE_PAGER: u32 = 2;
