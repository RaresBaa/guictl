use super::{err, x};
use crate::output::CmdError;
use crate::platform::linux::monitor::MonitorInfo;
use std::process::Command;
use x11rb::protocol::dpms;
use x11rb::protocol::randr::{self, Connection as Link};

/// Every connected output, from RandR. One that's switched off has no CRTC,
/// so no place or size. With no primary output set, the first attached one
/// counts, as it does for the apps.
pub fn list() -> Result<Vec<MonitorInfo>, CmdError> {
    let x = x()?;
    let res = randr::get_screen_resources_current(&x.conn, x.root).map_err(err)?.reply().map_err(err)?;
    let primary = randr::get_output_primary(&x.conn, x.root).map_err(err)?.reply().map_err(err)?.output;
    let mut monitors = Vec::new();
    for &output in &res.outputs {
        let info = randr::get_output_info(&x.conn, output, res.config_timestamp).map_err(err)?.reply().map_err(err)?;
        if info.connection != Link::CONNECTED {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name).into_owned();
        let crtc = if info.crtc == 0 {
            None
        } else {
            randr::get_crtc_info(&x.conn, info.crtc, res.config_timestamp).map_err(err)?.reply().ok()
        };
        let refresh = crtc
            .as_ref()
            .and_then(|c| res.modes.iter().find(|m| m.id == c.mode))
            .filter(|m| m.htotal > 0 && m.vtotal > 0)
            .map(|m| (m.dot_clock as f64 / (m.htotal as f64 * m.vtotal as f64)).round() as u32)
            .unwrap_or(0);
        let attached = crtc.as_ref().is_some_and(|c| c.mode != 0);
        let c = crtc.as_ref().filter(|_| attached);
        monitors.push(MonitorInfo {
            id: name.clone(),
            name,
            x: c.map_or(0, |c| c.x as i32),
            y: c.map_or(0, |c| c.y as i32),
            width: c.map_or(0, |c| c.width as i32),
            height: c.map_or(0, |c| c.height as i32),
            primary: output == primary,
            refresh_rate: refresh,
            attached,
        });
    }
    if !monitors.iter().any(|m| m.primary)
        && let Some(first) = monitors.iter_mut().find(|m| m.attached)
    {
        first.primary = true;
    }
    Ok(monitors)
}

/// Through `xrandr`, which knows how to fit a new layout into the screen.
#[allow(clippy::too_many_arguments)]
pub fn set(
    id: &str,
    resolution: Option<&str>,
    refresh_rate: Option<u32>,
    rotation: Option<u32>,
    position: Option<(i32, i32)>,
    make_primary: bool,
    enabled: Option<bool>,
) -> Result<(), CmdError> {
    let monitor = list()?
        .into_iter()
        .find(|m| m.id == id)
        .ok_or_else(|| CmdError::not_found(format!("no monitor with id {id}")))?;
    let mut args: Vec<String> = vec!["--output".into(), id.into()];
    if enabled == Some(false) {
        args.push("--off".into());
    } else {
        let mode = match resolution {
            Some(r) => Some(r.to_lowercase()),
            // A new rate alone keeps the current size, which xrandr needs
            // named.
            None if refresh_rate.is_some() => Some(format!("{}x{}", monitor.width, monitor.height)),
            None => None,
        };
        match mode {
            Some(mode) => args.extend(["--mode".into(), mode]),
            None if enabled == Some(true) => args.push("--auto".into()),
            None => {}
        }
        if let Some(rate) = refresh_rate {
            args.extend(["--rate".into(), rate.to_string()]);
        }
        if let Some(rotation) = rotation {
            // 90 puts the top of the picture on the panel's left edge, as on
            // Windows; xrandr calls that "left".
            let name = match rotation {
                0 => "normal",
                90 => "left",
                180 => "inverted",
                270 => "right",
                _ => return Err(CmdError::invalid_args("--rotation must be 0, 90, 180 or 270")),
            };
            args.extend(["--rotate".into(), name.into()]);
        }
        if let Some((px, py)) = position {
            if px < 0 || py < 0 {
                return Err(CmdError::invalid_args(
                    "--position can't be negative: X keeps the desktop's top-left corner at 0,0, so place this monitor at 0,0 and move the others instead",
                ));
            }
            args.extend(["--pos".into(), format!("{px}x{py}")]);
        }
        if make_primary {
            args.push("--primary".into());
        }
    }
    if args.len() == 2 {
        return Err(CmdError::invalid_args("nothing to change: pass at least one setting"));
    }
    let output = Command::new("xrandr")
        .args(&args)
        .output()
        .map_err(|e| CmdError::unsupported(format!("could not run xrandr: {e}")))?;
    if !output.status.success() {
        return Err(CmdError::os(format!("xrandr failed: {}", String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(())
}

/// DPMS switches every monitor at once, so with more than one attached
/// this refuses rather than blank them all.
pub fn power(id: &str, on: bool) -> Result<(), CmdError> {
    let monitors = list()?;
    if !monitors.iter().any(|m| m.id == id) {
        return Err(CmdError::not_found(format!("no monitor with id {id}")));
    }
    if monitors.iter().any(|m| m.id != id && m.attached) {
        return Err(CmdError::unsupported(
            "X switches all monitors off or on together, so monitor power works only while a single monitor is attached",
        ));
    }
    let x = x()?;
    dpms::enable(&x.conn).map_err(err)?;
    let level = if on { dpms::DPMSMode::ON } else { dpms::DPMSMode::OFF };
    dpms::force_level(&x.conn, level).map_err(err)?;
    x.sync()
}
