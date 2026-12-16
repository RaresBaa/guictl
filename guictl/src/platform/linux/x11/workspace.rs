//! Workspaces are EWMH's desktops, which have no id but their position,
//! so that is the id. Only the last can be removed: EWMH asks for a number
//! of desktops, not for one to go.

use super::{err, x, X};
use crate::output::CmdError;
use crate::platform::linux::window::WindowHandle;
use crate::platform::linux::workspace::WorkspaceInfo;
use std::time::{Duration, Instant};
use x11rb::protocol::xproto::{self, AtomEnum, PropMode};
use x11rb::wrapper::ConnectionExt as _;

fn count(x: &X) -> u32 {
    x.prop_u32(x.root, x.atoms._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL).unwrap_or(1)
}

fn names(x: &X) -> Vec<String> {
    x.strings(x.root, x.atoms._NET_DESKTOP_NAMES, x.atoms.UTF8_STRING)
}

pub fn list() -> Result<Vec<WorkspaceInfo>, CmdError> {
    let x = x()?;
    let current = x.prop_u32(x.root, x.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL).unwrap_or(0);
    let names = names(x);
    Ok((0..count(x))
        .map(|i| WorkspaceInfo {
            id: (i + 1).to_string(),
            name: names.get(i as usize).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("Workspace {}", i + 1)),
            index: i + 1,
            current: i == current,
        })
        .collect())
}

/// The 0-based desktop number for an id.
fn find(x: &X, id: &str) -> Result<u32, CmdError> {
    id.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=count(x)).contains(n))
        .map(|n| n - 1)
        .ok_or_else(|| CmdError::not_found(format!("no workspace with id {id}")))
}

/// Polls until the window manager has acted on a request, which it does in
/// its own time.
fn wait_for(done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() && start.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn set_count(x: &X, n: u32) -> Result<(), CmdError> {
    x.request(x.root, x.atoms._NET_NUMBER_OF_DESKTOPS, [n, 0, 0, 0, 0])?;
    wait_for(|| count(x) == n);
    if count(x) != n {
        return Err(CmdError::unsupported("the window manager didn't change the number of workspaces"));
    }
    Ok(())
}

pub fn create(name: Option<&str>) -> Result<WorkspaceInfo, CmdError> {
    let x = x()?;
    let n = count(x);
    set_count(x, n + 1)?;
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        let mut names = names(x);
        names.resize(n as usize, String::new());
        for (i, existing) in names.iter_mut().enumerate() {
            if existing.is_empty() {
                *existing = format!("Workspace {}", i + 1);
            }
        }
        names.push(name.to_string());
        let mut value = Vec::new();
        for name in &names {
            value.extend_from_slice(name.as_bytes());
            value.push(0);
        }
        x.conn
            .change_property8(PropMode::REPLACE, x.root, x.atoms._NET_DESKTOP_NAMES, x.atoms.UTF8_STRING, &value)
            .map_err(err)?;
        x.sync()?;
    }
    list()?.pop().ok_or_else(|| CmdError::os("the new workspace isn't there"))
}

pub fn remove(id: &str) -> Result<(), CmdError> {
    let x = x()?;
    let n = count(x);
    let index = find(x, id)?;
    if n == 1 {
        return Err(CmdError::invalid_args("can't remove the only workspace"));
    }
    if index != n - 1 {
        return Err(CmdError::unsupported(format!(
            "on X11 only the last workspace ({n}) can be removed; move its windows elsewhere and remove that one instead"
        )));
    }
    set_count(x, n - 1)
}

pub fn switch(id: &str) -> Result<(), CmdError> {
    let x = x()?;
    let index = find(x, id)?;
    x.request(x.root, x.atoms._NET_CURRENT_DESKTOP, [index, x11rb::CURRENT_TIME, 0, 0, 0])?;
    wait_for(|| x.prop_u32(x.root, x.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL) == Some(index));
    Ok(())
}

pub fn send_window(handle: WindowHandle, id: &str) -> Result<(), CmdError> {
    let x = x()?;
    let index = find(x, id)?;
    let window = u32::try_from(handle).map_err(|_| CmdError::invalid_args("invalid window id"))?;
    // Fails for a window that's gone, rather than asking for nothing.
    xproto::get_geometry(&x.conn, window).map_err(err)?.reply().map_err(super::window_err)?;
    x.request(window, x.atoms._NET_WM_DESKTOP, [index, super::SOURCE_PAGER, 0, 0, 0])?;
    wait_for(|| x.prop_u32(window, x.atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL) == Some(index));
    Ok(())
}
