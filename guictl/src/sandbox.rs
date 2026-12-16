//! `guictl sandbox`: a second desktop, invisible and headless, where an agent
//! can start apps and drive them without touching the person's screen,
//! focus, keyboard, mouse, sound or files. There can be several, each with
//! a name, so that several agents can each have one.
//!
//! Each belongs to its own system user, `guictl-<name>`. That user's systemd runs a
//! headless KWin (`kwin_wayland --virtual`), and KWin starts guictl's server
//! inside that desktop, so the server and every app it launches get the
//! user's own session bus, portals, accessibility bus, PipeWire and home.
//! The person's commands reach the server through a Unix socket: `guictl
//! --sandbox=<name> <command>` sends the command there, together with any
//! file it reads, and gets back the result and any file it wrote.
//!
//! `create` and `delete` change the system (a user, linger, a unit), so they
//! need root, and are meant to be run with sudo. Everything else runs as the
//! person, who is recorded at `create` as the one account the server answers.
//!
//! The wire format is deliberately small: a frame is a big-endian u32 length
//! and a JSON header, followed by as many blobs as the header's "blobs"
//! says, each a big-endian u64 length and its bytes.

use crate::cli::{BatchArgs, ClipboardCmd, Command, SandboxCmd, ScreenshotArgs, SystemCmd};
use crate::commands;
use crate::mcp::{Worker, on_worker, spawn_worker};
use crate::output::{CmdError, CmdResult};
use crate::platform::os;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::{Duration, Instant};

/// Every sandbox's user is this and the sandbox's name, so `delete` can't
/// be pointed at a person's account.
const USER_PREFIX: &str = "guictl-";
/// User names can be 32 characters long at most.
const MAX_NAME: usize = 24;
/// Root-owned: a directory per sandbox, with the record of who may use it,
/// and its user's home and the server's socket below that.
const STATE_DIR: &str = "/var/lib/guictl-sandbox";
/// Names the sandbox a bare `--sandbox` means.
const SANDBOX_ENV: &str = "GUICTL_SANDBOX";
/// The unit's name gives the server and every app it starts this app id
/// in the portals' eyes ("app-<id>.service"), which is what the sandbox
/// pre-authorizes for remote control.
const APP_ID: &str = "org.guictl.Sandbox";
const UNIT: &str = "app-org.guictl.Sandbox.service";
/// Started by the server once the desktop is up. Portals and other session
/// services only start while `graphical-session.target` is active, and only
/// a session's own target may pull that in, the way a desktop's does.
const SESSION_TARGET: &str = "guictl-sandbox-session.target";
/// The sandbox desktop's Wayland socket, in the sandbox user's runtime dir.
const WAYLAND_SOCKET: &str = "guictl-sandbox";

/// Where the record and the socket are looked for. `GUICTL_SANDBOX_DIR`
/// moves that for testing the server without a sandbox user; root never
/// takes it, so `create` and `delete` always work on the real one.
fn state_dir() -> PathBuf {
    match std::env::var_os("GUICTL_SANDBOX_DIR") {
        Some(dir) if geteuid() != 0 => PathBuf::from(dir),
        _ => PathBuf::from(STATE_DIR),
    }
}

/// Set in the server's environment, so code that would wait for a person
/// (the portal's consent dialog) knows nobody is there.
pub const IN_SANDBOX: &str = "GUICTL_IN_SANDBOX";

/// The name is part of a user name and of paths, so it's kept to what
/// both accept everywhere.
fn check_name(name: &str) -> Result<(), CmdError> {
    let valid = (1..=MAX_NAME).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(())
    } else {
        Err(CmdError::invalid_args(format!(
            "`{name}` can't name a sandbox: use up to {MAX_NAME} lowercase letters, digits and dashes, starting with a letter"
        )))
    }
}

/// One sandbox, by a name that has been checked.
struct Sandbox {
    name: String,
}

impl Sandbox {
    fn new(name: &str) -> Result<Self, CmdError> {
        check_name(name)?;
        Ok(Self { name: name.to_string() })
    }

    fn user(&self) -> String {
        format!("{USER_PREFIX}{}", self.name)
    }

    fn dir(&self) -> PathBuf {
        state_dir().join(&self.name)
    }

    fn config_path(&self) -> PathBuf {
        self.dir().join("sandbox.json")
    }

    fn home_dir(&self) -> PathBuf {
        Path::new(STATE_DIR).join(&self.name).join("home")
    }

    /// Owned by the sandbox user, so its server can create the socket here,
    /// and open to everyone to pass through: the server itself checks who
    /// connects.
    fn run_dir(&self) -> PathBuf {
        self.dir().join("run")
    }

    fn socket_path(&self) -> PathBuf {
        self.run_dir().join("control.sock")
    }

    /// Root-owned data directory, first in the sandbox desktop's XDG_DATA_DIRS.
    fn share_dir(&self) -> PathBuf {
        self.dir().join("share")
    }

    fn read_config(&self) -> Option<Config> {
        serde_json::from_str(&std::fs::read_to_string(self.config_path()).ok()?).ok()
    }
}

/// The sandboxes that exist, by name.
fn sandbox_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(state_dir()) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| check_name(name).is_ok() && state_dir().join(name).join("sandbox.json").exists())
        .collect();
    names.sort();
    names
}

/// The sandbox a command is for: the one `--sandbox=NAME` names, else the
/// one in GUICTL_SANDBOX, else the only one there is.
fn select(selected: Option<&str>) -> Result<Sandbox, CmdError> {
    let from_env = std::env::var(SANDBOX_ENV).ok().filter(|name| !name.is_empty());
    if let Some(name) = selected.or(from_env.as_deref()) {
        return Sandbox::new(name);
    }
    match sandbox_names().as_slice() {
        [] => Err(CmdError::not_found(
            "there is no sandbox on this computer; `sudo guictl sandbox create [NAME]` sets one up",
        )),
        [one] => Sandbox::new(one),
        names => Err(CmdError::invalid_args(format!(
            "there are several sandboxes ({}); pick one with --sandbox=NAME or {SANDBOX_ENV}=NAME",
            names.join(", ")
        ))),
    }
}

/// Written by `create`, as root; read by the server and by `status`.
#[derive(Serialize, Deserialize)]
struct Config {
    /// The one account (besides root) whose commands the server runs.
    owner_uid: u32,
    uid: u32,
    width: u32,
    height: u32,
}

/// `selected` is the name given with `--sandbox=NAME`, for the commands
/// that don't take one of their own.
pub fn run(cmd: SandboxCmd, selected: Option<&str>) -> CmdResult {
    match cmd {
        SandboxCmd::Create { name, size } => create(&Sandbox::new(&name)?, &size),
        SandboxCmd::Delete { name: Some(name), .. } => delete(&Sandbox::new(&name)?),
        SandboxCmd::Delete { name: None, .. } => delete_all(),
        SandboxCmd::List => list(),
        SandboxCmd::Status { name } => status(name.as_deref().or(selected)),
        SandboxCmd::Push { file, name } => push(&select(selected)?, &file, name.as_deref()),
        SandboxCmd::Pull { path, output } => pull(&select(selected)?, &path, &output),
        SandboxCmd::Serve { name, inner: false } => serve_outer(&Sandbox::new(&name)?),
        SandboxCmd::Serve { name, inner: true } => serve_inner(&Sandbox::new(&name)?),
    }
}

// ---- small system helpers ----

unsafe extern "C" {
    safe fn geteuid() -> u32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut std::ffi::c_void, len: *mut u32) -> i32;
}

/// The uid of the process at the other end of a Unix socket.
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct UCred {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    const SOL_SOCKET: i32 = 1;
    const SO_PEERCRED: i32 = 17;
    let mut cred = UCred { pid: 0, uid: u32::MAX, gid: 0 };
    let mut len = std::mem::size_of::<UCred>() as u32;
    // SAFETY: `cred` is a valid, writable `struct ucred` and `len` its size.
    let rc = unsafe {
        getsockopt(stream.as_raw_fd(), SOL_SOCKET, SO_PEERCRED, (&raw mut cred).cast(), &mut len)
    };
    (rc == 0 && len as usize == std::mem::size_of::<UCred>()).then_some(cred.uid)
}

fn require_root(what: &str) -> Result<(), CmdError> {
    if geteuid() == 0 {
        Ok(())
    } else {
        Err(CmdError::permission_denied(format!(
            "`guictl sandbox {what}` changes the system (a user and the services it runs), so it needs root: run `sudo guictl sandbox {what}`"
        )))
    }
}

/// Finds a program on PATH, without resolving links: on NixOS the stable
/// name is a link into the store, which changes with every update.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| std::fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Runs a program and fails with its own error output if it fails.
fn run_tool(program: &str, args: &[&str]) -> Result<String, CmdError> {
    let out = Process::new(program)
        .args(args)
        .output()
        .map_err(|e| CmdError::os(format!("could not run {program}: {e}")))?;
    if !out.status.success() {
        return Err(CmdError::os(format!(
            "`{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A user's uid and home, from the system's user database.
fn passwd_entry(user: &str) -> Option<(u32, PathBuf)> {
    let out = Process::new("getent").args(["passwd", user]).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = line.trim().split(':').collect();
    Some((fields.get(2)?.parse().ok()?, PathBuf::from(fields.get(5)?)))
}

fn parse_size(size: &str) -> Result<(u32, u32), CmdError> {
    let bad = || CmdError::invalid_args(format!("--size must look like 1920x1080, not `{size}`"));
    let (w, h) = size.split_once(['x', 'X']).ok_or_else(bad)?;
    let (w, h): (u32, u32) = (w.trim().parse().map_err(|_| bad())?, h.trim().parse().map_err(|_| bad())?);
    if !(320..=8192).contains(&w) || !(240..=8192).contains(&h) {
        return Err(CmdError::invalid_args("--size must be between 320x240 and 8192x8192"));
    }
    Ok((w, h))
}

fn write_file(path: &Path, contents: &str, mode: u32) -> Result<(), CmdError> {
    std::fs::write(path, contents)
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)))
        .map_err(|e| CmdError::os(format!("could not write {}: {e}", path.display())))
}

fn make_dir(path: &Path, mode: u32) -> Result<(), CmdError> {
    std::fs::create_dir_all(path)
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)))
        .map_err(|e| CmdError::os(format!("could not create {}: {e}", path.display())))
}

/// What the unit runs: this same binary, by its stable name on PATH when
/// that is this binary (on NixOS a store path changes with every update),
/// and through the Nix wrapper when there is one, since that brings
/// tesseract and wl-clipboard along. The sandbox user must be able to run
/// it, so a build inside someone's home won't do.
fn unit_program(exe: &Path) -> Result<PathBuf, CmdError> {
    let same_package = |found: &PathBuf| found.canonicalize().ok().as_deref().and_then(Path::parent) == exe.parent();
    let program = find_in_path("guictl").filter(same_package).unwrap_or_else(|| {
        let wrapper = exe.with_file_name("guictl");
        if exe.file_name().is_some_and(|n| n == "guictl-unwrapped") && wrapper.exists() { wrapper } else { exe.to_path_buf() }
    });
    for dir in exe.ancestors().skip(1) {
        if std::fs::metadata(dir).is_ok_and(|m| m.permissions().mode() & 0o001 == 0) {
            return Err(CmdError::invalid_args(format!(
                "the sandbox user can't run {} because {} is closed to other users; install guictl somewhere shared (e.g. /usr/local/bin) and run that",
                exe.display(),
                dir.display()
            )));
        }
    }
    Ok(program)
}

/// Runs `systemctl --user` as a sandbox's user, against its own manager.
fn user_systemctl(user: &str, uid: u32, args: &[&str]) -> Result<String, CmdError> {
    let runtime = format!("XDG_RUNTIME_DIR=/run/user/{uid}");
    let bus = format!("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus");
    let mut full = vec!["-u", user, "--", "env", runtime.as_str(), bus.as_str(), "systemctl", "--user"];
    full.extend_from_slice(args);
    run_tool("runuser", &full)
}

// ---- create / delete / status ----

fn create(sandbox: &Sandbox, size: &str) -> CmdResult {
    require_root("create")?;
    let user = sandbox.user();
    let (width, height) = parse_size(size)?;
    // sudo records who ran it; that account is the one the server answers.
    let owner_uid = std::env::var("SUDO_UID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&uid| uid != 0)
        .ok_or_else(|| {
            CmdError::invalid_args(
                "run this with sudo from the account that will use the sandbox (`sudo guictl sandbox create`); that account is the only one it will take commands from",
            )
        })?;
    if find_in_path("kwin_wayland").is_none() {
        return Err(CmdError::unsupported(
            "the sandbox needs KDE Plasma 6, and kwin_wayland is not installed (GNOME isn't supported yet)",
        ));
    }
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| CmdError::os(format!("could not find guictl's own path: {e}")))?;
    let guictl = unit_program(&exe)?;

    make_dir(Path::new(STATE_DIR), 0o755)?;
    make_dir(&sandbox.dir(), 0o755)?;
    let uid = match passwd_entry(&user) {
        Some((uid, home)) if home == sandbox.home_dir() => uid,
        Some((_, home)) => {
            return Err(CmdError::invalid_args(format!(
                "a user named `{user}` already exists (home {}) and isn't this sandbox's; remove or rename it, or pick another name",
                home.display()
            )));
        }
        None => {
            let shell = find_in_path("nologin")
                .or_else(|| ["/usr/sbin/nologin", "/sbin/nologin", "/usr/bin/nologin"].iter().map(PathBuf::from).find(|p| p.exists()))
                .unwrap_or_else(|| PathBuf::from("/bin/false"));
            let home = sandbox.home_dir();
            run_tool(
                "useradd",
                &[
                    "--system",
                    "--user-group",
                    "--create-home",
                    "--home-dir",
                    &home.to_string_lossy(),
                    "--shell",
                    &shell.to_string_lossy(),
                    "--comment",
                    "guictl sandbox desktop",
                    &user,
                ],
            )?;
            passwd_entry(&user).map(|(uid, _)| uid).ok_or_else(|| CmdError::os(format!("useradd made no `{user}` user")))?
        }
    };

    let config = Config { owner_uid, uid, width, height };
    write_file(&sandbox.config_path(), &serde_json::to_string_pretty(&config).unwrap(), 0o644)?;
    make_dir(&sandbox.home_dir(), 0o700)?;
    make_dir(&sandbox.run_dir(), 0o755)?;

    // KWin lets a program take screenshots only if a .desktop entry for it
    // says so, and only believes entries in root-owned data directories.
    // This one is, and the server puts it first in the desktop's
    // XDG_DATA_DIRS.
    let applications = sandbox.share_dir().join("applications");
    make_dir(&applications, 0o755)?;
    write_file(
        &applications.join(format!("{APP_ID}.desktop")),
        &format!(
            "[Desktop Entry]\nType=Application\nName=guictl sandbox\nExec={}\nNoDisplay=true\nX-KDE-DBUS-Restricted-Interfaces={}\n",
            exe.display(),
            os::screenshot::INTERFACE,
        ),
        0o644,
    )?;

    // The unit, enabled by hand-made link so the user's manager starts it on
    // its own whenever it starts (at boot, through linger).
    let units = sandbox.home_dir().join(".config/systemd/user");
    make_dir(&units.join("default.target.wants"), 0o755)?;
    // PATH as sudo passed it, less the person's own directories: the
    // sandbox user can't (and shouldn't) run programs from their home.
    let path_env = std::env::var("PATH").unwrap_or_default();
    let path_env = std::env::split_paths(&path_env)
        .filter(|dir| {
            !dir.starts_with("/home") && !dir.starts_with("/root") && !dir.starts_with("/etc/profiles/per-user") && dir.is_dir()
        })
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    write_file(
        &units.join(SESSION_TARGET),
        "[Unit]\nDescription=guictl sandbox desktop session\nBindsTo=graphical-session.target\nWants=graphical-session-pre.target\nAfter=graphical-session-pre.target\n",
        0o644,
    )?;
    let unit = format!(
        "[Unit]\nDescription=guictl sandbox: a headless desktop for AI agents\n\n[Service]\nExecStart=\"{}\" sandbox serve --name {}\nEnvironment=\"PATH={}\"\nRestart=on-failure\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n",
        guictl.display(),
        sandbox.name,
        path_env.replace('"', ""),
    );
    write_file(&units.join(UNIT), &unit, 0o644)?;
    let link = units.join("default.target.wants").join(UNIT);
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(format!("../{UNIT}"), &link)
        .map_err(|e| CmdError::os(format!("could not enable {UNIT}: {e}")))?;
    for dir in [sandbox.home_dir(), sandbox.run_dir()] {
        run_tool("chown", &["-R", &format!("{user}:{user}"), &dir.to_string_lossy()])?;
    }

    // Linger starts the user's systemd now and at every boot, without anyone
    // logging in as it.
    run_tool("loginctl", &["enable-linger", &user])?;
    let bus = PathBuf::from(format!("/run/user/{uid}/bus"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while !bus.exists() {
        if Instant::now() > deadline {
            return Err(CmdError::timeout(format!("the `{user}` user's systemd didn't start (no {})", bus.display())));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    user_systemctl(&user, uid, &["daemon-reload"])?;
    user_systemctl(&user, uid, &["restart", UNIT])?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let pid = loop {
        if let Ok(reply) = request(sandbox, &json!({ "op": "ping" }), &[]) {
            break reply.0["pid"].as_u64();
        }
        if Instant::now() > deadline {
            return Err(CmdError::timeout(format!(
                "the sandbox's server didn't come up; see `sudo journalctl _UID={uid} -n 50`"
            )));
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    let mut out = json!({
        "ok": true,
        "name": sandbox.name,
        "user": user,
        "uid": uid,
        "width": width,
        "height": height,
        "server_pid": pid,
        "usage": format!("Run any command in the sandbox with `guictl --sandbox={0} <command>`, e.g. `guictl --sandbox={0} launch kwrite --wait-window`. `guictl --sandbox={0} sandbox push/pull` copy files in and out.", sandbox.name),
    });
    if Path::new("/etc/NIXOS").exists() {
        out["note"] = json!(
            format!("On NixOS with users.mutableUsers = false, the next rebuild removes this user; run `sudo guictl sandbox create {}` again after it.", sandbox.name)
        );
    }
    Ok(out)
}

fn delete(sandbox: &Sandbox) -> CmdResult {
    require_root("delete")?;
    let user = sandbox.user();
    let mut removed_user = false;
    if let Some((uid, home)) = passwd_entry(&user) {
        if home != sandbox.home_dir() {
            return Err(CmdError::invalid_args(format!(
                "the user `{user}` isn't the sandbox's (its home is {}), so it was left alone",
                home.display()
            )));
        }
        let _ = run_tool("loginctl", &["disable-linger", &user]);
        let _ = run_tool("loginctl", &["terminate-user", &user]);
        // Give everything it ran a moment to exit, then make sure.
        let uid_text = uid.to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        while run_tool("pgrep", &["-u", &uid_text]).is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = Process::new("pkill").args(["-KILL", "-u", &uid_text]).status();
        std::thread::sleep(Duration::from_millis(300));
        run_tool("userdel", &[&user])?;
        // Some systems keep the user's group; it's the sandbox's alone.
        let _ = Process::new("groupdel").arg(&user).output();
        removed_user = true;
    }
    let dir = sandbox.dir();
    let existed = dir.exists();
    if existed {
        std::fs::remove_dir_all(&dir).map_err(|e| CmdError::os(format!("could not remove {}: {e}", dir.display())))?;
    }
    if !removed_user && !existed {
        return Err(CmdError::not_found(format!("there is no sandbox named `{}`", sandbox.name)));
    }
    // Only succeeds once the last sandbox is gone.
    let _ = std::fs::remove_dir(STATE_DIR);
    Ok(json!({ "ok": true, "name": sandbox.name, "removed_user": removed_user, "removed_files": existed }))
}

fn delete_all() -> CmdResult {
    require_root("delete --all")?;
    let mut removed = Vec::new();
    for name in sandbox_names() {
        delete(&Sandbox::new(&name)?)?;
        removed.push(name);
    }
    Ok(json!({ "ok": true, "removed": removed }))
}

fn list() -> CmdResult {
    let sandboxes: Vec<Value> = sandbox_names()
        .iter()
        .filter_map(|name| {
            let sandbox = Sandbox::new(name).ok()?;
            let config = sandbox.read_config()?;
            let mut entry = json!({
                "name": name,
                "user": sandbox.user(),
                "width": config.width,
                "height": config.height,
                "owner_uid": config.owner_uid,
                "running": false,
            });
            match request(&sandbox, &json!({ "op": "ping" }), &[]) {
                Ok((reply, _)) => {
                    entry["running"] = json!(true);
                    entry["server_pid"] = reply["pid"].clone();
                }
                // Only a running server refuses someone else's account.
                Err(e) if e.code == "permission_denied" => entry["running"] = json!(true),
                Err(_) => {}
            }
            Some(entry)
        })
        .collect();
    Ok(json!({ "sandboxes": sandboxes }))
}

fn status(selected: Option<&str>) -> CmdResult {
    let sandbox = match select(selected) {
        Ok(sandbox) => sandbox,
        Err(e) if e.code == "not_found" => {
            return Ok(json!({ "created": false, "hint": "`sudo guictl sandbox create [NAME]` sets one up" }));
        }
        Err(e) => return Err(e),
    };
    let Some(config) = sandbox.read_config() else {
        return Ok(json!({
            "name": sandbox.name,
            "created": false,
            "hint": format!("`sudo guictl sandbox create {}` sets it up", sandbox.name),
        }));
    };
    let mut out = json!({
        "name": sandbox.name,
        "created": true,
        "user": sandbox.user(),
        "width": config.width,
        "height": config.height,
        "running": false,
    });
    match request(&sandbox, &json!({ "op": "ping" }), &[]) {
        Ok((reply, _)) => {
            out["running"] = json!(true);
            out["server_pid"] = reply["pid"].clone();
            out["display"] = reply["display"].clone();
        }
        Err(e) => out["problem"] = json!(e.message),
    }
    Ok(out)
}

// ---- framing ----

const MAX_HEADER: u32 = 16 << 20;
const MAX_BLOB: u64 = 1 << 30;

fn write_frame(w: &mut impl Write, header: &Value, blobs: &[&[u8]]) -> io::Result<()> {
    let mut header = header.clone();
    header["blobs"] = json!(blobs.len());
    let text = header.to_string();
    w.write_all(&(text.len() as u32).to_be_bytes())?;
    w.write_all(text.as_bytes())?;
    for blob in blobs {
        w.write_all(&(blob.len() as u64).to_be_bytes())?;
        w.write_all(blob)?;
    }
    w.flush()
}

/// Reads one frame; `None` when the other end closed cleanly between frames.
fn read_frame(r: &mut impl Read) -> io::Result<Option<(Value, Vec<Vec<u8>>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len);
    if len > MAX_HEADER {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "header too large"));
    }
    let mut text = vec![0u8; len as usize];
    r.read_exact(&mut text)?;
    let header: Value = serde_json::from_slice(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let count = header["blobs"].as_u64().unwrap_or(0);
    let mut blobs = Vec::new();
    for _ in 0..count {
        let mut len = [0u8; 8];
        r.read_exact(&mut len)?;
        let len = u64::from_be_bytes(len);
        if len > MAX_BLOB {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
        }
        let mut blob = vec![0u8; len as usize];
        r.read_exact(&mut blob)?;
        blobs.push(blob);
    }
    Ok(Some((header, blobs)))
}

// ---- the client ----

fn connect(sandbox: &Sandbox) -> Result<UnixStream, CmdError> {
    let name = &sandbox.name;
    UnixStream::connect(sandbox.socket_path()).map_err(|e| {
        if sandbox.read_config().is_none() {
            CmdError::not_found(format!(
                "there is no sandbox named `{name}` on this computer; `sudo guictl sandbox create {name}` sets one up, and `guictl sandbox list` shows those there are"
            ))
        } else if e.kind() == io::ErrorKind::PermissionDenied {
            CmdError::permission_denied(format!("could not reach the server of sandbox `{name}`: {e}"))
        } else {
            CmdError::os(format!(
                "the server of sandbox `{name}` isn't answering ({e}); `sudo guictl sandbox create {name}` restarts it"
            ))
        }
    })
}

/// One request and its answer, on a connection of its own.
fn request(sandbox: &Sandbox, header: &Value, blobs: &[&[u8]]) -> Result<(Value, Vec<Vec<u8>>), CmdError> {
    let mut stream = connect(sandbox)?;
    exchange(&mut stream, header, blobs)
}

fn exchange(stream: &mut UnixStream, header: &Value, blobs: &[&[u8]]) -> Result<(Value, Vec<Vec<u8>>), CmdError> {
    let lost = |e: io::Error| CmdError::os(format!("lost the connection to the sandbox's server: {e}"));
    write_frame(stream, header, blobs).map_err(lost)?;
    let (reply, blobs) = read_frame(stream)
        .map_err(lost)?
        .ok_or_else(|| CmdError::os("the sandbox's server closed the connection without answering"))?;
    if let Some(err) = reply.get("refused") {
        return Err(CmdError::permission_denied(err.as_str().unwrap_or("refused").to_string()));
    }
    Ok((reply, blobs))
}

fn upload_placeholder(i: usize) -> String {
    format!("@guictl-sandbox-upload-{i}@")
}

fn download_placeholder(i: usize) -> String {
    format!("@guictl-sandbox-download-{i}@")
}

enum Target {
    File(String),
    Stdout,
}

/// The files that go along with a request: read here and written there, or
/// written there and brought back here.
#[derive(Default)]
struct Transfers {
    uploads: Vec<(String, Vec<u8>)>,
    downloads: Vec<(String, Target)>,
}

/// Replaces the value of one of `flags` with `with`, wherever the argument
/// list gives it: `--output v`, `--output=v` or `-ov`.
fn substitute(argv: &mut [String], flags: &[&str], value: &str, with: &str) {
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--" {
            break;
        }
        for flag in flags {
            if argv[i] == *flag && argv.get(i + 1).is_some_and(|next| next == value) {
                argv[i + 1] = with.to_string();
                i += 1;
                break;
            }
            if argv[i] == format!("{flag}={value}") {
                argv[i] = format!("{flag}={with}");
                break;
            }
            if !flag.starts_with("--") && argv[i] == format!("{flag}{value}") {
                argv[i] = format!("{flag}{with}");
                break;
            }
        }
        i += 1;
    }
}

/// Points a command's file arguments at placeholders the server replaces
/// with its own paths, and notes what to send and to fetch.
fn prepare(argv: &[String], transfers: &mut Transfers, in_batch: bool) -> Result<Vec<String>, CmdError> {
    let cli = commands::parse_step(argv)?;
    let mut out = argv.to_vec();
    let extension = |path: &str| {
        Path::new(path).extension().and_then(|e| e.to_str()).filter(|e| e.len() <= 8).unwrap_or("png").to_string()
    };
    let download = |transfers: &mut Transfers, out: &mut Vec<String>, flags: &[&str], path: &str| -> Result<(), CmdError> {
        let target = if path == "-" {
            if in_batch {
                return Err(CmdError::invalid_args("a batch step can't write a screenshot to stdout; give it a file"));
            }
            Target::Stdout
        } else {
            Target::File(path.to_string())
        };
        let placeholder = download_placeholder(transfers.downloads.len());
        substitute(out, flags, path, &placeholder);
        transfers.downloads.push((extension(path), target));
        Ok(())
    };
    match &cli.command {
        Command::Screenshot(ScreenshotArgs { output: Some(path), .. }) => {
            download(transfers, &mut out, &["--output", "-o"], path)?;
        }
        Command::Clipboard(ClipboardCmd::Get { image: true, output: Some(path) }) => {
            download(transfers, &mut out, &["--output"], path)?;
        }
        Command::Clipboard(ClipboardCmd::Set { image: Some(path), .. }) => {
            let bytes = std::fs::read(path).map_err(|e| CmdError::invalid_args(format!("could not read {path}: {e}")))?;
            let name = Path::new(path).file_name().map_or("image".into(), |n| n.to_string_lossy().into_owned());
            let placeholder = upload_placeholder(transfers.uploads.len());
            substitute(&mut out, &["--image"], path, &placeholder);
            transfers.uploads.push((name, bytes));
        }
        _ => {}
    }
    Ok(out)
}

/// Puts the local paths back where the server reports its own.
fn patch_paths(value: &mut Value, server_paths: &[(String, String)]) {
    match value {
        Value::String(s) => {
            if let Some((_, local)) = server_paths.iter().find(|(server, _)| server == s) {
                *s = local.clone();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| patch_paths(v, server_paths)),
        Value::Object(map) => map.values_mut().for_each(|v| patch_paths(v, server_paths)),
        _ => {}
    }
}

/// Sends a "run" or "batch" request and lands the files it produced.
/// Returns the server's answer with local paths in it, and the bytes meant
/// for stdout, if a screenshot asked for that.
fn send(stream: &mut UnixStream, mut header: Value, transfers: Transfers) -> Result<(Value, Option<Vec<u8>>), CmdError> {
    header["uploads"] = json!(transfers.uploads.iter().map(|(name, _)| name).collect::<Vec<_>>());
    header["downloads"] = json!(transfers.downloads.iter().map(|(ext, _)| ext).collect::<Vec<_>>());
    let blobs: Vec<&[u8]> = transfers.uploads.iter().map(|(_, bytes)| bytes.as_slice()).collect();
    let (mut reply, files) = exchange(stream, &header, &blobs)?;
    let server_paths: Vec<String> = serde_json::from_value(reply["files"].take()).unwrap_or_default();
    let present: Vec<bool> = serde_json::from_value(reply["present"].take()).unwrap_or_default();
    let mut stdout_bytes = None;
    let mut mapping = Vec::new();
    for (i, ((_, target), bytes)) in transfers.downloads.iter().zip(files).enumerate() {
        if !present.get(i).copied().unwrap_or(false) {
            continue;
        }
        match target {
            Target::Stdout => stdout_bytes = Some(bytes),
            Target::File(path) => {
                std::fs::write(path, &bytes).map_err(|e| CmdError::os(format!("could not write {path}: {e}")))?;
                if let Some(server) = server_paths.get(i) {
                    mapping.push((server.clone(), path.clone()));
                }
            }
        }
    }
    let mut value = reply["value"].take();
    patch_paths(&mut value, &mapping);
    Ok((value, stdout_bytes))
}

/// Runs `steps` as a batch in the sandbox and returns the batch's answer.
fn send_batch(stream: &mut UnixStream, steps: Vec<Vec<String>>) -> Result<Value, CmdError> {
    let mut transfers = Transfers::default();
    let mut prepared = Vec::with_capacity(steps.len());
    for argv in &steps {
        // A step that doesn't parse goes as it is; the batch reports it in place.
        prepared.push(prepare(argv, &mut transfers, true).unwrap_or_else(|_| argv.clone()));
    }
    let (mut value, _) = send(stream, json!({ "op": "batch", "steps": prepared }), transfers)?;
    // Refused as a whole: one of its steps can't run in the sandbox.
    if value.get("results").is_none() {
        return Err(error_from(&value));
    }
    // Report each step as it was given, not with placeholders in it.
    if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
        for (result, argv) in results.iter_mut().zip(&steps) {
            result["args"] = json!(argv);
        }
    }
    Ok(value)
}

/// Prints an error the way `output::print_err` does, from its parts.
fn print_error(code: &str, message: &str, pretty: bool) {
    let body = json!({ "error": { "code": code, "message": message } });
    eprintln!("{}", if pretty { serde_json::to_string_pretty(&body).unwrap() } else { body.to_string() });
}

/// `guictl --sandbox[=NAME] <command>`: runs the command in the sandbox and
/// prints what it printed. Returns the process's exit code.
pub fn forward(command: Command, selected: Option<&str>, pretty: bool) -> i32 {
    match forward_inner(command, selected, pretty) {
        Ok(code) => code,
        Err(err) => {
            crate::output::print_err(&err, pretty);
            err.exit_code
        }
    }
}

/// The arguments less the `--sandbox[=NAME]` that sent them here (the first
/// one before any `--`).
pub(crate) fn without_flag(mut argv: Vec<String>) -> Vec<String> {
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    if let Some(i) = argv[..end].iter().position(|a| a == "--sandbox" || a.starts_with("--sandbox=")) {
        argv.remove(i);
    }
    argv
}

/// One command in the sandbox, for the MCP server: its result, plus the
/// picture when it is a screenshot to `--output -`.
pub(crate) fn run_one(argv: &[String], selected: Option<&str>) -> Result<(Value, Option<Vec<u8>>), CmdError> {
    let mut stream = connect(&select(selected)?)?;
    let mut transfers = Transfers::default();
    let prepared = prepare(argv, &mut transfers, false)?;
    let (mut value, bytes) = send(&mut stream, json!({ "op": "run", "argv": prepared }), transfers)?;
    if value["ok"].as_bool() == Some(true) {
        return Ok((value["result"].take(), bytes));
    }
    Err(error_from(&value))
}

/// A batch in the sandbox, for the MCP server.
pub(crate) fn run_steps(steps: Vec<Vec<String>>, selected: Option<&str>) -> CmdResult {
    send_batch(&mut connect(&select(selected)?)?, steps)
}

fn forward_inner(command: Command, selected: Option<&str>, pretty: bool) -> Result<i32, CmdError> {
    // The arguments as typed, less the flag that sent them here.
    let argv = without_flag(std::env::args().skip(1).collect());
    let mut stream = connect(&select(selected)?)?;
    if let Command::Batch(BatchArgs { file, lines, stop_on_user_input }) = command {
        if stop_on_user_input {
            return Err(CmdError::invalid_args(
                "--stop-on-user-input has nothing to watch in the sandbox: nobody uses its mouse or keyboard",
            ));
        }
        if lines {
            return forward_lines(&mut stream);
        }
        let raw = match file {
            Some(path) => std::fs::read_to_string(&path)
                .map_err(|e| CmdError::invalid_args(format!("could not read {path}: {e}")))?,
            None => {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| CmdError::invalid_args(format!("could not read stdin: {e}")))?;
                buf
            }
        };
        let steps: Vec<Vec<String>> = serde_json::from_str(&raw)
            .map_err(|e| CmdError::invalid_args(format!("batch input must be a JSON array of argv arrays: {e}")))?;
        crate::output::print_ok(send_batch(&mut stream, steps)?, pretty);
        return Ok(0);
    }

    let mut transfers = Transfers::default();
    let prepared = prepare(&argv, &mut transfers, false)?;
    let (value, stdout_bytes) = send(&mut stream, json!({ "op": "run", "argv": prepared }), transfers)?;
    if let Some(bytes) = stdout_bytes {
        io::stdout().write_all(&bytes).map_err(|e| CmdError::os(e.to_string()))?;
        return Ok(0);
    }
    if value["ok"].as_bool() == Some(true) {
        crate::output::print_ok(value["result"].clone(), pretty);
        Ok(0)
    } else {
        let code = value["error"]["code"].as_str().unwrap_or("os_error");
        print_error(code, value["error"]["message"].as_str().unwrap_or(""), pretty);
        Ok(value["exit_code"].as_i64().map_or(1, |c| c as i32))
    }
}

/// `batch --lines` in the sandbox: each line goes to the server as it
/// comes, over one connection, and each answer is printed as it returns.
fn forward_lines(stream: &mut UnixStream) -> Result<i32, CmdError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Line {
        One(Vec<String>),
        Many(Vec<Vec<String>>),
    }
    let stdout = io::stdout();
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| CmdError::os(format!("could not read stdin: {e}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Line>(&line) {
            Ok(Line::One(argv)) => {
                let mut out = send_batch(stream, vec![argv])?;
                out["results"][0]["outcome"].take()
            }
            Ok(Line::Many(steps)) => send_batch(stream, steps)?,
            Err(e) => commands::outcome_json(Err(CmdError::invalid_args(format!(
                "each line must be a JSON argument list or a list of them: {e}"
            )))),
        };
        let mut out = stdout.lock();
        writeln!(out, "{answer}").and_then(|_| out.flush()).map_err(|e| CmdError::os(e.to_string()))?;
    }
    Ok(0)
}

fn push(sandbox: &Sandbox, file: &str, name: Option<&str>) -> CmdResult {
    let bytes = std::fs::read(file).map_err(|e| CmdError::invalid_args(format!("could not read {file}: {e}")))?;
    let name = match name {
        Some(name) => name.to_string(),
        None => Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| CmdError::invalid_args(format!("{file} has no file name; give one with --name")))?,
    };
    let (reply, _) = request(sandbox, &json!({ "op": "push", "name": name }), &[&bytes])?;
    reply_value(reply)
}

fn pull(sandbox: &Sandbox, path: &str, output: &str) -> CmdResult {
    let (reply, blobs) = request(sandbox, &json!({ "op": "pull", "path": path }), &[])?;
    let value = reply_value(reply)?;
    let bytes = blobs.into_iter().next().unwrap_or_default();
    std::fs::write(output, &bytes).map_err(|e| CmdError::os(format!("could not write {output}: {e}")))?;
    Ok(json!({ "path": output, "bytes": bytes.len(), "from": value["path"] }))
}

/// The server's `{ok, result}` or `{ok: false, error}` as a result here.
fn reply_value(mut reply: Value) -> CmdResult {
    let mut value = reply["value"].take();
    if value["ok"].as_bool() == Some(true) {
        return Ok(value["result"].take());
    }
    Err(error_from(&value))
}

/// Rebuilds the error in a server's `{ok: false, error}` answer.
fn error_from(value: &Value) -> CmdError {
    let message = value["error"]["message"].as_str().unwrap_or("the sandbox's server failed").to_string();
    match value["error"]["code"].as_str() {
        Some("not_found") => CmdError::not_found(message),
        Some("invalid_args") => CmdError::invalid_args(message),
        Some("permission_denied") => CmdError::permission_denied(message),
        Some("timeout") => CmdError::timeout(message),
        Some("interrupted") => CmdError::interrupted(message),
        Some("unsupported") => CmdError::unsupported(message),
        _ => CmdError::os(message),
    }
}

// ---- the server ----

/// Started by the sandbox user's systemd: runs a headless KWin, which in
/// turn starts the real server (`serve --inner`) inside its desktop, with
/// the desktop's WAYLAND_DISPLAY and DISPLAY set, and exits when it does.
fn serve_outer(sandbox: &Sandbox) -> CmdResult {
    let config = sandbox
        .read_config()
        .ok_or_else(|| CmdError::not_found(format!("{} is missing", sandbox.config_path().display())))?;
    let kwin = find_in_path("kwin_wayland").ok_or_else(|| CmdError::unsupported("kwin_wayland is not on PATH"))?;
    let exe = std::env::current_exe().map_err(|e| CmdError::os(format!("could not find guictl's own path: {e}")))?;
    // A user started by systemd has none of what a login sets up (on NixOS
    // most of PATH, XDG_DATA_DIRS, Qt's plugin path), and apps need it, so
    // it's taken from a login shell, as a display manager would.
    let mut env = login_environment();
    let own_path = std::env::var("PATH").unwrap_or_default();
    let path = match env.get("PATH") {
        Some(login) if !login.is_empty() => format!("{login}:{own_path}"),
        _ => own_path,
    };
    env.insert("PATH".into(), path);
    let data_dirs = env
        .get("XDG_DATA_DIRS")
        .cloned()
        .or_else(|| std::env::var("XDG_DATA_DIRS").ok())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    env.insert("XDG_DATA_DIRS".into(), format!("{}:{data_dirs}", sandbox.share_dir().display()));
    // Set where accessibility is off (NixOS without its AT-SPI service); the
    // sandbox starts its own accessibility bus, and GTK apps would ignore it.
    env.remove("NO_AT_BRIDGE");
    env.remove("GTK_A11Y");
    let status = Process::new(&kwin)
        .envs(&env)
        .args(["--virtual", "--no-lockscreen", "--xwayland", "--socket", WAYLAND_SOCKET])
        .args(["--width", &config.width.to_string(), "--height", &config.height.to_string()])
        .arg("--exit-with-session")
        .arg(format!("{} sandbox serve --name {} --inner", exe.display(), sandbox.name))
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "KDE")
        .env("XDG_SESSION_DESKTOP", "KDE")
        .env("KDE_FULL_SESSION", "true")
        .env(IN_SANDBOX, "1")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .status()
        .map_err(|e| CmdError::os(format!("could not start {}: {e}", kwin.display())))?;
    Err(CmdError::os(format!("the sandbox's KWin exited ({status})")))
}

/// The environment a login shell sets up for this user, less what belongs
/// to the shell itself.
fn login_environment() -> std::collections::HashMap<String, String> {
    const SKIP: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "WAYLAND_DISPLAY", "DISPLAY"];
    let Ok(out) = Process::new("/bin/sh").args(["-lc", "env -0"]).output() else {
        return Default::default();
    };
    out.stdout
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry);
            let (name, value) = entry.split_once('=')?;
            (!SKIP.contains(&name)).then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

/// Hands the desktop's variables to the services the session bus and the
/// user's systemd start later (portals, the accessibility bus), so they
/// find this desktop instead of none.
fn publish_environment() {
    let names = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "KDE_FULL_SESSION",
        // The portals find the sandbox's .desktop entry through it.
        "XDG_DATA_DIRS",
        "PATH",
    ];
    let vars: std::collections::HashMap<String, String> = names
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok().filter(|v| !v.is_empty())?)))
        .collect();
    let Ok(conn) = crate::platform::linux::dbus::Connection::session() else {
        eprintln!("no session bus to publish the desktop's environment on");
        return;
    };
    if let Err(e) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "UpdateActivationEnvironment",
        &(&vars,),
    ) {
        eprintln!("could not update the bus's activation environment: {e}");
    }
    let assignments: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    if let Err(e) = conn.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.systemd1.Manager"),
        "SetEnvironment",
        &(&assignments,),
    ) {
        eprintln!("could not update systemd's environment: {e}");
    }
}

/// Nobody can answer the remote-control consent dialog in a desktop nobody
/// sees, so the server grants it to itself up front, in the sandbox user's
/// own permission store: the list Plasma keeps of apps allowed to control
/// input without asking (KDE's own remote desktop server is on it too).
fn authorize_remote_control() {
    let granted = crate::platform::linux::dbus::Connection::session().and_then(|conn| {
        conn.call_method(
            Some("org.freedesktop.impl.portal.PermissionStore"),
            "/org/freedesktop/impl/portal/PermissionStore",
            Some("org.freedesktop.impl.portal.PermissionStore"),
            "SetPermission",
            &("kde-authorized", true, "remote-desktop", APP_ID, vec!["yes"]),
        )
    });
    if let Err(e) = granted {
        eprintln!("could not pre-authorize remote control, so mouse and keyboard input will wait for a dialog nobody sees: {e}");
    }
}

fn start_session_target() {
    let started = crate::platform::linux::dbus::Connection::session().and_then(|conn| {
        conn.call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "StartUnit",
            &(SESSION_TARGET, "replace"),
        )
    });
    if let Err(e) = started {
        eprintln!("could not start {SESSION_TARGET}, so portals (mouse and keyboard input) won't start: {e}");
    }
    // A portal left from the last run (the server restarts, the user's
    // systemd doesn't) still has that run's environment, and without this
    // run's XDG_DATA_DIRS it can't tell who the server is.
    let restarted = crate::platform::linux::dbus::Connection::session().and_then(|conn| {
        conn.call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "TryRestartUnit",
            &("xdg-desktop-portal.service", "replace"),
        )
    });
    if let Err(e) = restarted {
        eprintln!("could not restart xdg-desktop-portal.service: {e}");
    }
}

/// `element` and `menu` need the accessibility bus. It is started before
/// any app, which would otherwise not look for it again (GTK).
fn start_accessibility_bus() {
    if let Err(e) = os::element::ensure_bus() {
        eprintln!("`element` and `menu` won't work in the sandbox: {}", e.message);
    }
}

fn serve_inner(sandbox: &Sandbox) -> CmdResult {
    let config = sandbox
        .read_config()
        .ok_or_else(|| CmdError::not_found(format!("{} is missing", sandbox.config_path().display())))?;
    publish_environment();
    start_accessibility_bus();
    authorize_remote_control();
    start_session_target();
    // Where KWin doesn't already trust guictl (the Nix package ships its own
    // entry), the sandbox user needs the same .desktop entry `setup` writes.
    if let Err(e) = os::screenshot::take(None, None, Some("0,0,1,1"), None, false, false)
        && e.code == "permission_denied"
        && let Err(e) = os::setup::authorize_screenshots()
    {
        eprintln!("screenshots won't work in the sandbox: {}", e.message);
    }

    let path = sandbox.socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| CmdError::os(format!("could not listen on {}: {e}", path.display())))?;
    // Anyone may connect; only the owner gets an answer (see `serve_connection`).
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))
        .map_err(|e| CmdError::os(format!("could not open up {}: {e}", path.display())))?;
    eprintln!(
        "guictl sandbox server on {} (pid {}), desktop {} / {}",
        path.display(),
        std::process::id(),
        std::env::var("WAYLAND_DISPLAY").unwrap_or_default(),
        std::env::var("DISPLAY").unwrap_or_default(),
    );

    let worker = spawn_worker();
    let allowed = [config.owner_uid, 0, geteuid()];
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let worker = worker.clone();
        std::thread::spawn(move || serve_connection(stream, &worker, &allowed));
    }
    unreachable!("the listener never stops yielding connections")
}

fn serve_connection(mut stream: UnixStream, worker: &Worker, allowed: &[u32]) {
    let uid = peer_uid(&stream);
    if !uid.is_some_and(|uid| allowed.contains(&uid)) {
        let _ = write_frame(
            &mut stream,
            &json!({ "refused": "this sandbox belongs to another account; only the one that ran `sudo guictl sandbox create` for it can use it" }),
            &[],
        );
        return;
    }
    let mut reader = match stream.try_clone() {
        Ok(s) => io::BufReader::new(s),
        Err(_) => return,
    };
    while let Ok(Some((header, blobs))) = read_frame(&mut reader) {
        let (reply, files) = handle(header, blobs, worker);
        let refs: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
        if write_frame(&mut stream, &reply, &refs).is_err() {
            return;
        }
    }
}

/// Commands that would reach outside the sandbox, or take its server down.
fn check_allowed(command: &Command) -> Result<(), CmdError> {
    let refuse = |what: &str| Err(CmdError::invalid_args(format!("`{what}` can't run in the sandbox")));
    match command {
        Command::Sandbox(_) => refuse("sandbox"),
        Command::Mcp(_) => refuse("mcp"),
        Command::Setup => refuse("setup"),
        Command::System(SystemCmd::Sleep) => refuse("system sleep"),
        Command::System(SystemCmd::IdleTracker) => refuse("system idle-tracker"),
        Command::Batch(_) => Err(CmdError::invalid_args("a batch step can't be a batch")),
        Command::Screenshot(ScreenshotArgs { output: Some(o), .. }) if o == "-" => {
            Err(CmdError::invalid_args("the client sends screenshots for stdout as files"))
        }
        _ => Ok(()),
    }
}

static REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn handle(header: Value, blobs: Vec<Vec<u8>>, worker: &Worker) -> (Value, Vec<Vec<u8>>) {
    let fail = |err: CmdError| {
        let exit_code = err.exit_code;
        let mut value = commands::outcome_json(Err(err));
        value["exit_code"] = json!(exit_code);
        (json!({ "value": value }), Vec::new())
    };
    match header["op"].as_str() {
        Some("ping") => (
            json!({ "pid": std::process::id(), "display": std::env::var("WAYLAND_DISPLAY").unwrap_or_default() }),
            Vec::new(),
        ),
        Some("run" | "batch") => match run_request(&header, blobs, worker) {
            Ok(answer) => answer,
            Err(err) => fail(err),
        },
        Some("push") => match push_file(&header, blobs) {
            Ok(path) => (json!({ "value": commands::outcome_json(Ok(json!({ "path": path }))) }), Vec::new()),
            Err(err) => fail(err),
        },
        Some("pull") => {
            let path = header["path"].as_str().unwrap_or("");
            match std::fs::read(path) {
                Ok(bytes) => {
                    (json!({ "value": commands::outcome_json(Ok(json!({ "path": path }))) }), vec![bytes])
                }
                Err(e) => fail(CmdError::not_found(format!("could not read {path} in the sandbox: {e}"))),
            }
        }
        _ => fail(CmdError::invalid_args("unknown request")),
    }
}

fn files_dir() -> Result<PathBuf, CmdError> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("files"))
        .ok_or_else(|| CmdError::os("the sandbox's server has no HOME to keep files in"))
}

fn push_file(header: &Value, blobs: Vec<Vec<u8>>) -> Result<String, CmdError> {
    let name = header["name"].as_str().unwrap_or("");
    let name = Path::new(name)
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| CmdError::invalid_args(format!("`{name}` isn't a usable file name")))?;
    let dir = files_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| CmdError::os(format!("could not create {}: {e}", dir.display())))?;
    let path = dir.join(name);
    std::fs::write(&path, blobs.into_iter().next().unwrap_or_default())
        .map_err(|e| CmdError::os(format!("could not write {}: {e}", path.display())))?;
    Ok(path.to_string_lossy().into_owned())
}

fn run_request(header: &Value, blobs: Vec<Vec<u8>>, worker: &Worker) -> Result<(Value, Vec<Vec<u8>>), CmdError> {
    let id = REQUESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join("guictl-sandbox-requests").join(id.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| CmdError::os(format!("could not create {}: {e}", dir.display())))?;
    let result = run_in(&dir, header, blobs, worker);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn run_in(dir: &Path, header: &Value, blobs: Vec<Vec<u8>>, worker: &Worker) -> Result<(Value, Vec<Vec<u8>>), CmdError> {
    let names: Vec<String> = serde_json::from_value(header["uploads"].clone()).unwrap_or_default();
    let extensions: Vec<String> = serde_json::from_value(header["downloads"].clone()).unwrap_or_default();
    let mut replacements = Vec::new();
    for (i, (name, bytes)) in names.iter().zip(blobs).enumerate() {
        let name = Path::new(name).file_name().map_or("file".into(), |n| n.to_string_lossy().into_owned());
        let path = dir.join(format!("u{i}-{name}"));
        std::fs::write(&path, bytes).map_err(|e| CmdError::os(format!("could not write {}: {e}", path.display())))?;
        replacements.push((upload_placeholder(i), path));
    }
    let mut outputs = Vec::new();
    for (i, ext) in extensions.iter().enumerate() {
        let ext: String = ext.chars().filter(char::is_ascii_alphanumeric).collect();
        let path = dir.join(format!("d{i}.{ext}"));
        replacements.push((download_placeholder(i), path.clone()));
        outputs.push(path);
    }
    let fill = |argv: Vec<String>| -> Vec<String> {
        argv.into_iter()
            .map(|mut arg| {
                for (placeholder, path) in &replacements {
                    arg = arg.replace(placeholder.as_str(), &path.to_string_lossy());
                }
                arg
            })
            .collect()
    };

    let value = if header["op"] == "batch" {
        let steps: Vec<Vec<String>> = serde_json::from_value(header["steps"].clone())
            .map_err(|e| CmdError::invalid_args(format!("bad batch: {e}")))?;
        let steps: Vec<Vec<String>> = steps.into_iter().map(fill).collect();
        for argv in &steps {
            if let Some(Err(e)) = commands::parse_step(argv).ok().map(|cli| check_allowed(&cli.command)) {
                return Err(e);
            }
        }
        on_worker(worker, move || commands::run_steps(steps, None))?
    } else {
        let argv: Vec<String> = serde_json::from_value(header["argv"].clone())
            .map_err(|e| CmdError::invalid_args(format!("bad request: {e}")))?;
        let cli = commands::parse_step(&fill(argv))?;
        check_allowed(&cli.command)?;
        let command = cli.command;
        let outcome = on_worker(worker, move || commands::dispatch(command))?;
        let exit_code = outcome.as_ref().err().map_or(0, |e| e.exit_code);
        let mut value = commands::outcome_json(outcome);
        value["exit_code"] = json!(exit_code);
        value
    };

    let mut present = Vec::new();
    let mut files = Vec::new();
    for path in &outputs {
        match std::fs::read(path) {
            Ok(bytes) => {
                present.push(true);
                files.push(bytes);
            }
            Err(_) => {
                present.push(false);
                files.push(Vec::new());
            }
        }
    }
    let paths: Vec<String> = outputs.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    Ok((json!({ "value": value, "files": paths, "present": present }), files))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sizes_are_parsed_and_bounded() {
        assert_eq!(parse_size("1920x1080").unwrap(), (1920, 1080));
        assert_eq!(parse_size("800X600").unwrap(), (800, 600));
        assert!(parse_size("1920").is_err());
        assert!(parse_size("10x10").is_err());
        assert!(parse_size("axb").is_err());
    }

    #[test]
    fn names_fit_a_user_name() {
        for good in ["default", "agent-1", "a", "abcdefghijklmnopqrstuvwx"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "Agent", "1agent", "-x", "a_b", "a.b", "a/b", "../x", "abcdefghijklmnopqrstuvwxy"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert_eq!(Sandbox::new("ci").unwrap().user(), "guictl-ci");
    }

    #[test]
    fn the_sandbox_flag_is_taken_out_in_either_spelling() {
        for given in [vec!["--sandbox", "window", "list"], vec!["--sandbox=ci", "window", "list"], vec!["window", "--sandbox=ci", "list"]] {
            assert_eq!(without_flag(strings(&given)), strings(&["window", "list"]));
        }
        let after_dashes = strings(&["launch", "--", "app", "--sandbox=ci"]);
        assert_eq!(without_flag(after_dashes.clone()), after_dashes);
    }

    #[test]
    fn file_arguments_are_found_in_every_spelling() {
        for (given, expected) in [
            (vec!["screenshot", "--output", "a.png"], vec!["screenshot", "--output", "P"]),
            (vec!["screenshot", "--output=a.png"], vec!["screenshot", "--output=P"]),
            (vec!["screenshot", "-oa.png"], vec!["screenshot", "-oP"]),
            (vec!["screenshot", "-o", "a.png", "--title", "a.png"], vec!["screenshot", "-o", "P", "--title", "a.png"]),
        ] {
            let mut argv = strings(&given);
            substitute(&mut argv, &["--output", "-o"], "a.png", "P");
            assert_eq!(argv, strings(&expected));
        }
    }

    #[test]
    fn prepare_sends_inputs_and_fetches_outputs() {
        let mut transfers = Transfers::default();
        let argv = prepare(&strings(&["screenshot", "-o", "shot.png", "--window", "1"]), &mut transfers, false).unwrap();
        assert_eq!(argv, strings(&["screenshot", "-o", &download_placeholder(0), "--window", "1"]));
        assert_eq!(transfers.downloads.len(), 1);
        assert!(prepare(&strings(&["screenshot", "-o", "-"]), &mut Transfers::default(), true).is_err());
        assert!(prepare(&strings(&["clipboard", "set", "--image", "/nonexistent.png"]), &mut transfers, false).is_err());
        let untouched = strings(&["window", "list"]);
        assert_eq!(prepare(&untouched, &mut transfers, false).unwrap(), untouched);
    }

    #[test]
    fn local_paths_replace_the_servers() {
        let mut value = json!({ "path": "/run/x/d0.png", "results": [{ "outcome": { "result": { "path": "/run/x/d0.png" } } }] });
        patch_paths(&mut value, &[("/run/x/d0.png".into(), "shot.png".into())]);
        assert_eq!(value["path"], "shot.png");
        assert_eq!(value["results"][0]["outcome"]["result"]["path"], "shot.png");
    }

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({ "op": "x" }), &[b"one", b""]).unwrap();
        let (header, blobs) = read_frame(&mut buf.as_slice()).unwrap().unwrap();
        assert_eq!(header["op"], "x");
        assert_eq!(blobs, vec![b"one".to_vec(), Vec::new()]);
        assert!(read_frame(&mut [].as_slice()).unwrap().is_none());
    }

    #[test]
    fn the_sandbox_refuses_what_reaches_outside_it() {
        let refused = |args: &[&str]| check_allowed(&commands::parse_step(&strings(args)).unwrap().command).is_err();
        assert!(refused(&["system", "sleep"]));
        assert!(refused(&["setup"]));
        assert!(refused(&["mcp", "status"]));
        assert!(refused(&["sandbox", "status"]));
        assert!(!refused(&["window", "list"]));
        // A step can't send itself somewhere else than its batch.
        assert!(commands::parse_step(&strings(&["--sandbox", "window", "list"])).is_err());
    }
}
