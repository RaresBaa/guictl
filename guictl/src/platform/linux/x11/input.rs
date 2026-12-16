//! Mouse and keyboard through the XTEST extension, which makes the server
//! treat requests as if they came from the devices.

use super::{err, x, X};
use crate::output::CmdError;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, Keycode, Keysym};
use x11rb::protocol::xtest;

fn fake(x: &X, kind: u8, detail: u8, at: (i16, i16)) -> Result<(), CmdError> {
    xtest::fake_input(&x.conn, kind, detail, x11rb::CURRENT_TIME, x.root, at.0, at.1, 0).map_err(err)?;
    x.sync()
}

pub fn position() -> Result<(i32, i32), CmdError> {
    let x = x()?;
    let p = xproto::query_pointer(&x.conn, x.root).map_err(err)?.reply().map_err(err)?;
    Ok((p.root_x as i32, p.root_y as i32))
}

pub fn move_to(px: i32, py: i32) -> Result<(), CmdError> {
    let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    fake(x()?, xproto::MOTION_NOTIFY_EVENT, 0, (clamp(px), clamp(py)))
}

/// X numbers the buttons 1 left, 2 middle, 3 right; 4 to 7 are the wheel's
/// up, down, left and right.
pub fn button(number: u8, down: bool) -> Result<(), CmdError> {
    let kind = if down { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT };
    fake(x()?, kind, number, (0, 0))
}

fn key_event(x: &X, code: Keycode, down: bool) -> Result<(), CmdError> {
    let kind = if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT };
    fake(x, kind, code, (0, 0))
}

/// The server's key codes are the kernel's plus 8, under the evdev and
/// libinput drivers every current X server uses.
pub fn evdev_key(code: i32, down: bool) -> Result<(), CmdError> {
    let code = u8::try_from(code + 8).map_err(|_| CmdError::invalid_args("key code out of range"))?;
    key_event(x()?, code, down)
}

const SHIFT_L: Keysym = 0xffe1;

struct Keymap {
    min: Keycode,
    per: usize,
    syms: Vec<Keysym>,
    /// Characters the layout lacks, given a spare key each: keys the layout
    /// leaves empty, which nothing presses otherwise.
    lent: HashMap<Keysym, Keycode>,
    spares: Vec<Keycode>,
    next_spare: usize,
}

impl Keymap {
    fn load(x: &X) -> Result<Keymap, CmdError> {
        let setup = x.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let reply = xproto::get_keyboard_mapping(&x.conn, min, max - min + 1).map_err(err)?.reply().map_err(err)?;
        let per = reply.keysyms_per_keycode.max(1) as usize;
        let mut map = Keymap { min, per, syms: reply.keysyms, lent: HashMap::new(), spares: Vec::new(), next_spare: 0 };
        map.spares = (min..=max).rev().filter(|&code| map.row(code).iter().all(|&s| s == 0)).collect();
        Ok(map)
    }

    fn row(&self, code: Keycode) -> &[Keysym] {
        let start = (code - self.min) as usize * self.per;
        self.syms.get(start..start + self.per).unwrap_or(&[])
    }

    /// The key that types `sym`, and whether it takes Shift. The first two
    /// columns are the first group's plain and shifted levels.
    fn find(&self, sym: Keysym) -> Option<(Keycode, bool)> {
        let keys = || self.syms.chunks(self.per).enumerate().map(|(i, row)| (self.min + i as Keycode, row));
        keys()
            .find(|(_, row)| row.first() == Some(&sym))
            .map(|(c, _)| (c, false))
            .or_else(|| keys().find(|(_, row)| row.get(1) == Some(&sym)).map(|(c, _)| (c, true)))
    }

    /// Maps a spare key to `sym`, on both levels, so Shift doesn't matter.
    /// The apps learn of the change from the server and look the key up
    /// again; the pause gives them time to, as a key reused too soon would
    /// type the newer character in an app that hadn't caught up.
    fn lend(&mut self, x: &X, sym: Keysym) -> Result<Keycode, CmdError> {
        if let Some(&code) = self.lent.get(&sym) {
            return Ok(code);
        }
        let Some(&code) = self.spares.get(self.next_spare % self.spares.len().max(1)) else {
            return Err(CmdError::unsupported("the keyboard layout has no spare key to type this character with"));
        };
        self.next_spare += 1;
        self.lent.retain(|_, &mut c| c != code);
        let mut row = vec![0; self.per];
        row[0] = sym;
        if self.per > 1 {
            row[1] = sym;
        }
        xproto::change_keyboard_mapping(&x.conn, 1, code, self.per as u8, &row).map_err(err)?;
        x.sync()?;
        std::thread::sleep(Duration::from_millis(30));
        self.lent.insert(sym, code);
        Ok(code)
    }
}

/// Kept for the whole process, so a key held in one step of a batch is the
/// one released in a later step.
static KEYMAP: Mutex<Option<Keymap>> = Mutex::new(None);

/// Presses or releases whichever key types `sym`, with Shift round it when
/// the layout puts the character on the shifted level, or a spare key lent
/// to it when the layout doesn't have it at all.
pub fn keysym(sym: i32, down: bool) -> Result<(), CmdError> {
    let x = x()?;
    let mut guard = KEYMAP.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Keymap::load(x)?);
    }
    let map = guard.as_mut().expect("loaded above");
    let sym = sym as Keysym;
    let (code, shift) = match map.find(sym) {
        Some(found) => found,
        None => (map.lend(x, sym)?, false),
    };
    let shift_code = if shift { map.find(SHIFT_L).map(|(c, _)| c) } else { None };
    if down {
        if let Some(s) = shift_code {
            key_event(x, s, true)?;
        }
        key_event(x, code, true)
    } else {
        key_event(x, code, false)?;
        if let Some(s) = shift_code {
            key_event(x, s, false)?;
        }
        Ok(())
    }
}

/// Milliseconds since the last mouse or keyboard input, guictl's own
/// included, from the MIT-SCREEN-SAVER extension.
pub fn idle_ms() -> Result<u64, CmdError> {
    let x = x()?;
    let info = x11rb::protocol::screensaver::query_info(&x.conn, x.root).map_err(err)?.reply().map_err(err)?;
    Ok(info.ms_since_user_input as u64)
}
