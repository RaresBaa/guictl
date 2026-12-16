use super::dbus;
use crate::output::CmdError;
use std::process::{Command, Stdio};

/// Starts a program that outlives guictl, without guictl's stdout: a caller
/// reading that through a pipe would otherwise wait until the program exits.
///
/// The accessibility bus is started first, if guictl can, so the program
/// exposes its elements from the start (GTK looks for the bus only then).
/// Where the system leaves accessibility off, it also says so to GTK apps in
/// these two variables, which would keep the program off the bus.
pub fn spawn(program: &str, args: &[String]) -> Result<u32, CmdError> {
    let mut command = Command::new(program);
    if super::element::ensure_bus().is_ok() {
        command.env_remove("NO_AT_BRIDGE").env_remove("GTK_A11Y");
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|child| child.id())
        .map_err(|e| CmdError::os(e.to_string()))
}

pub fn open(target: &str) -> Result<(), CmdError> {
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| CmdError::os(format!("could not run xdg-open: {e}")))
}

type ScreenSaver = (&'static str, &'static str, &'static str);

/// The screen savers to ask, by name, object and interface, until one
/// answers. GNOME's stand-in for the freedesktop one only does inhibition,
/// so lock state goes to its own; X11 desktops each have their own too,
/// and some there offer the freedesktop name for inhibition alone.
fn screensavers() -> &'static [ScreenSaver] {
    const FREEDESKTOP: ScreenSaver = ("org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver");
    match super::gnome::desktop() {
        super::gnome::Desktop::Gnome => &[("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver")],
        super::gnome::Desktop::Kde => &[FREEDESKTOP],
        super::gnome::Desktop::X11 => &[
            ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver", "org.xfce.ScreenSaver"),
            ("org.mate.ScreenSaver", "/org/mate/ScreenSaver", "org.mate.ScreenSaver"),
            ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver", "org.cinnamon.ScreenSaver"),
            FREEDESKTOP,
        ],
    }
}

/// Calls `method` on the first screen saver that has it.
fn call_screensaver(method: &str) -> Result<zbus::Message, CmdError> {
    let conn = dbus::session()?;
    let mut first_err = None;
    for (service, path, interface) in screensavers() {
        match conn.call_method(Some(*service), *path, Some(*interface), method, &()) {
            Ok(reply) => return Ok(reply),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(dbus::err(first_err.expect("at least one screen saver to ask")))
}

pub fn lock() -> Result<(), CmdError> {
    call_screensaver("Lock").map(|_| ())
}

pub fn sleep() -> Result<(), CmdError> {
    // `false`: don't prompt for authorization, just fail if it isn't allowed.
    dbus::system()?
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Suspend",
            &(false,),
        )
        .map(|_| ())
        .map_err(dbus::err)
}

/// Fails while the screen is locked: input would go to the lock screen rather
/// than the apps, and typing would land in the password box. If the state
/// can't be read, input goes ahead as it always did.
pub(super) fn check_unlocked() -> Result<(), CmdError> {
    if is_locked().unwrap_or(false) {
        return Err(CmdError::permission_denied(
            "The screen is locked, so mouse and keyboard input would go to the lock screen, not the apps. Tell the person and wait until they unlock it; `system status` shows when",
        ));
    }
    Ok(())
}

fn is_locked() -> Result<bool, CmdError> {
    call_screensaver("GetActive")?.body().deserialize().map_err(dbus::err)
}

/// Whether the screen is locked, and for how long nobody has used the mouse
/// or keyboard: from Mutter on GNOME, from the X server on X11, from
/// guictl's own tracker on Plasma (see `idle`), which knows nothing until
/// the user has touched something since it started.
pub fn status() -> Result<(bool, Option<u64>), CmdError> {
    let idle = if super::gnome::is_x11() {
        super::x11::input::idle_ms().ok()
    } else if super::gnome::is_gnome() {
        gnome_idle_ms().ok()
    } else {
        super::idle::idle_ms()
    };
    Ok((is_locked()?, idle))
}

fn gnome_idle_ms() -> Result<u64, CmdError> {
    dbus::session()?
        .call_method(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            Some("org.gnome.Mutter.IdleMonitor"),
            "GetIdletime",
            &(),
        )
        .and_then(|reply| reply.body().deserialize())
        .map_err(dbus::err)
}

/// Holds the display/system awake for `duration_ms`, then releases it. Because this is a
/// one-off process, the inhibition can only last as long as this call blocks - there
/// is no persistent session to hold it afterward.
pub fn keep_awake_for(duration_ms: u64) -> Result<(), CmdError> {
    let conn = dbus::session()?;
    // Screen-saver inhibition covers the display; PowerDevil also treats it as
    // a suspend inhibitor. Both are dropped when this connection closes, so
    // an interrupted call can't leave the machine stuck awake.
    let cookie: u32 = conn
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "Inhibit",
            &("guictl", "keep-awake requested"),
        )
        .and_then(|reply| reply.body().deserialize())
        .map_err(dbus::err)?;
    std::thread::sleep(std::time::Duration::from_millis(duration_ms));
    conn.call_method(
        Some("org.freedesktop.ScreenSaver"),
        "/ScreenSaver",
        Some("org.freedesktop.ScreenSaver"),
        "UnInhibit",
        &(cookie,),
    )
    .map(|_| ())
    .map_err(dbus::err)
}
