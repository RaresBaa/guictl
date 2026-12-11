//! How long nobody has used the mouse or keyboard, on Plasma. Mutter answers
//! that over D-Bus on GNOME, but KWin only offers the Wayland idle-notify
//! protocol, which says "idle for N ms" and "active again" as they happen and
//! only counts from when a client asks. So a command that runs once can't
//! learn it. `ensure_tracker` starts a small tracker the first time guictl
//! runs in a session. It listens for those two events until the session
//! ends, and `system status` asks it over D-Bus.

use super::dbus;
use crate::output::CmdError;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{self, ExtIdleNotificationV1};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

const NAME: &str = "io.github.RaresBaa.guictl.Idle";
const PATH: &str = "/io/github/RaresBaa/guictl/Idle";
const UNIT: &str = "guictl-idle.service";

/// How long without input counts as idle. It is also the resolution: until
/// that long has passed, idle_ms reads 0. Each pause in the user's typing or
/// mousing longer than this wakes the tracker twice, which costs nothing.
const TIMEOUT_MS: u32 = 500;

/// What the tracker knows. The compositor only counts from when the tracker
/// subscribed, so whatever came before that stays unknown until the user
/// does something.
#[derive(Clone, Copy)]
enum State {
    /// No input seen since the tracker started.
    Unknown,
    /// Input within the last TIMEOUT_MS.
    Active,
    /// The last input was at this moment.
    IdleSince(Instant),
}

struct Tracker {
    started: Instant,
    state: Arc<Mutex<State>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Tracker {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for Tracker {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtIdleNotifierV1, ()> for Tracker {
    fn event(_: &mut Self, _: &ExtIdleNotifierV1, _: <ExtIdleNotifierV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtIdleNotificationV1, ()> for Tracker {
    fn event(
        tracker: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let now = Instant::now();
        let timeout = std::time::Duration::from_millis(TIMEOUT_MS.into());
        let mut state = tracker.state.lock().unwrap();
        *state = match event {
            // The timer started when the tracker subscribed. Going idle at
            // exactly that point plus the timeout means no input came after
            // that, so nobody knows when the last input was. Any later, and
            // input restarted it.
            ext_idle_notification_v1::Event::Idled => {
                if now.duration_since(tracker.started) > timeout + std::time::Duration::from_millis(100) {
                    State::IdleSince(now - timeout)
                } else {
                    State::Unknown
                }
            }
            ext_idle_notification_v1::Event::Resumed => State::Active,
            _ => *state,
        };
    }
}

struct Service(Arc<Mutex<State>>);

#[zbus::interface(name = "io.github.RaresBaa.guictl.Idle")]
impl Service {
    /// Milliseconds since the last mouse or keyboard input, or -1 when the
    /// tracker hasn't seen any yet.
    fn idle_ms(&self) -> i64 {
        match *self.0.lock().unwrap() {
            State::Unknown => -1,
            State::Active => 0,
            State::IdleSince(since) => since.elapsed().as_millis().try_into().unwrap_or(i64::MAX),
        }
    }
}

/// Runs the tracker until the Wayland session ends. Takes the D-Bus name
/// first, so a second copy started at the same moment leaves at once.
pub fn run() -> Result<(), CmdError> {
    let state = Arc::new(Mutex::new(State::Unknown));
    // zbus would otherwise let a newcomer take the name over, leaving the
    // first tracker running with nobody able to reach it.
    let _bus = super::dbus::Connection::build(
        zbus::connection::Builder::session()
            .allow_name_replacements(false)
            .replace_existing_names(false)
            .name(NAME)
            .serve_at(PATH, Service(state.clone())),
    )
    .map_err(|e| CmdError::os(format!("could not take {NAME} on the session bus: {e}")))?;

    let wayland = Connection::connect_to_env()
        .map_err(|e| CmdError::unsupported(format!("could not connect to the Wayland compositor: {e}")))?;
    let (globals, mut queue) = registry_queue_init::<Tracker>(&wayland)
        .map_err(|e| CmdError::os(format!("could not list the compositor's interfaces: {e}")))?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| CmdError::unsupported(format!("the compositor has no seat: {e}")))?;
    let notifier: ExtIdleNotifierV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| CmdError::unsupported(format!("the compositor doesn't offer ext-idle-notify: {e}")))?;
    // Version 2 counts only input. Version 1 also stays "active" while a
    // video player or anything else holds off the screen saver.
    let _notification = if notifier.version() >= 2 {
        notifier.get_input_idle_notification(TIMEOUT_MS, &seat, &qh, ())
    } else {
        notifier.get_idle_notification(TIMEOUT_MS, &seat, &qh, ())
    };
    let mut tracker = Tracker { started: Instant::now(), state };
    // Fails once the compositor is gone, which is the session ending: the
    // tracker's job is over, not failed.
    while queue.blocking_dispatch(&mut tracker).is_ok() {}
    Ok(())
}

/// Asks the tracker. None when it isn't running or hasn't seen any input.
pub fn idle_ms() -> Option<u64> {
    let ms: i64 = dbus::session()
        .ok()?
        .call_method(Some(NAME), PATH, Some(NAME), "IdleMs", &())
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    u64::try_from(ms).ok()
}

/// Starts the tracker unless it already runs. Only Plasma needs it: Mutter
/// keeps the count itself, and other desktops aren't supported. It never
/// fails a command: without it, `system status` just has no idle_ms.
pub fn ensure_tracker() {
    use std::process::{Command, Stdio};
    if super::gnome::is_gnome() || std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let Ok(session) = dbus::session() else { return };
    let running = session
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(NAME,),
        )
        .and_then(|reply| reply.body().deserialize::<bool>());
    if !matches!(running, Ok(false)) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    // A user service, so it outlives this command and whatever ran it, and
    // stops with the session. Its environment comes from the user's systemd,
    // which may not have the Wayland socket's name.
    let wayland_display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    let as_service = Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", "--unit", UNIT])
        .arg("--description=Idle time tracker, started by guictl")
        .arg(format!("--setenv=WAYLAND_DISPLAY={wayland_display}"))
        .arg(&exe)
        .args(["system", "idle-tracker"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !as_service {
        // No user systemd: a process of its own, so it outlives guictl.
        use std::os::unix::process::CommandExt;
        let _ = Command::new(&exe)
            .args(["system", "idle-tracker"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}
