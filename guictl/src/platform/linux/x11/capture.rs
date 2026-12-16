use super::window::{geometry, top_level, Rect};
use super::{err, window_err, x, X};
use crate::output::CmdError;
use image::{Rgba, RgbaImage};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::{self, ImageFormat, ImageOrder, Window};

/// Turns a ZPixmap image into RGBA, going by the masks of the visual it
/// was drawn with. Only 32 bits per pixel, which every true-color depth
/// uses on current servers.
fn convert(x: &X, reply: &xproto::GetImageReply, w: u32, h: u32) -> Result<RgbaImage, CmdError> {
    let setup = x.conn.setup();
    let format = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == reply.depth)
        .ok_or_else(|| CmdError::os(format!("the X server has no pixel format for depth {}", reply.depth)))?;
    if format.bits_per_pixel != 32 {
        return Err(CmdError::unsupported(format!(
            "screenshots need 32 bits per pixel, and this X server uses {} at depth {}",
            format.bits_per_pixel, reply.depth
        )));
    }
    let pad = format.scanline_pad.max(8) as usize;
    let stride = (w as usize * 32).div_ceil(pad) * pad / 8;
    let visuals = || setup.roots.iter().flat_map(|s| &s.allowed_depths).flat_map(|d| &d.visuals);
    let visual = visuals()
        .find(|v| v.visual_id == reply.visual)
        .or_else(|| visuals().find(|v| v.visual_id == setup.roots[0].root_visual))
        .ok_or_else(|| CmdError::os("the X server described no visual for the screenshot"))?;
    if reply.data.len() < stride * h as usize {
        return Err(CmdError::os("the X server returned a short screenshot"));
    }
    let channel = |mask: u32| {
        let shift = mask.trailing_zeros().min(31);
        let max = (mask >> shift).max(1);
        move |p: u32| (((p & mask) >> shift) * 255 / max) as u8
    };
    let (red, green, blue) = (channel(visual.red_mask), channel(visual.green_mask), channel(visual.blue_mask));
    let msb = setup.image_byte_order == ImageOrder::MSB_FIRST;
    let mut img = RgbaImage::new(w, h);
    for (y, row) in reply.data.chunks_exact(stride).take(h as usize).enumerate() {
        for (px, bytes) in row[..w as usize * 4].as_chunks::<4>().0.iter().enumerate() {
            let p = if msb { u32::from_be_bytes(*bytes) } else { u32::from_le_bytes(*bytes) };
            // Opaque even for a window with an alpha channel: what shows
            // through it isn't in the window's own picture.
            img.put_pixel(px as u32, y as u32, Rgba([red(p), green(p), blue(p), 255]));
        }
    }
    Ok(img)
}

fn not_viewable(e: ReplyError) -> CmdError {
    if let ReplyError::X11Error(ref x) = e
        && x.error_kind == x11rb::protocol::ErrorKind::Match
    {
        return CmdError::os("the window isn't on screen (minimized, or on another workspace), so there's nothing to capture");
    }
    window_err(e)
}

fn read(x: &X, drawable: Window, r: Rect) -> Result<RgbaImage, CmdError> {
    let reply = xproto::get_image(&x.conn, ImageFormat::Z_PIXMAP, drawable, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0)
        .map_err(err)?
        .reply()
        .map_err(not_viewable)?;
    convert(x, &reply, r.w as u32, r.h as u32)
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (left, top) = (a.x.max(b.x), a.y.max(b.y));
    let (right, bottom) = ((a.x + a.w).min(b.x + b.w), (a.y + a.h).min(b.y + b.h));
    (right > left && bottom > top).then_some(Rect { x: left, y: top, w: right - left, h: bottom - top })
}

/// An area of the desktop. What lies off the screen comes out black.
pub fn area(x0: i32, y0: i32, w: i32, h: i32, cursor: bool) -> Result<RgbaImage, CmdError> {
    let x = x()?;
    let root = xproto::get_geometry(&x.conn, x.root).map_err(err)?.reply().map_err(err)?;
    let wanted = Rect { x: x0, y: y0, w, h };
    let screen = Rect { x: 0, y: 0, w: root.width as i32, h: root.height as i32 };
    let mut img = RgbaImage::from_pixel(w.max(1) as u32, h.max(1) as u32, Rgba([0, 0, 0, 255]));
    if let Some(part) = intersect(wanted, screen) {
        let pixels = read(x, x.root, part)?;
        image::imageops::replace(&mut img, &pixels, (part.x - x0) as i64, (part.y - y0) as i64);
    }
    if cursor {
        draw_cursor(x, &mut img, (x0, y0));
    }
    Ok(img)
}

/// The window's visible frame, read from the frame the window manager put
/// round it. With a compositing manager running (XFCE's default) that
/// holds the window's own picture even where others cover it.
pub fn window(window: Window, cursor: bool) -> Result<RgbaImage, CmdError> {
    let x = x()?;
    let (_, frame) = geometry(x, window)?;
    let top = top_level(x, window)?;
    let (outer, _) = geometry(x, top)?;
    let inside = intersect(frame, outer).ok_or_else(|| CmdError::os("the window has no visible area"))?;
    let mut img = read(x, top, Rect { x: inside.x - outer.x, y: inside.y - outer.y, ..inside })?;
    if cursor {
        draw_cursor(x, &mut img, (inside.x, inside.y));
    }
    Ok(img)
}

/// Best effort: without XFixes the picture just has no cursor.
fn draw_cursor(x: &X, img: &mut RgbaImage, origin: (i32, i32)) {
    let Ok(Ok(_)) = xfixes::query_version(&x.conn, 4, 0).map(|c| c.reply()) else { return };
    let Ok(Ok(cursor)) = xfixes::get_cursor_image(&x.conn).map(|c| c.reply()) else { return };
    let left = cursor.x as i32 - cursor.xhot as i32 - origin.0;
    let top = cursor.y as i32 - cursor.yhot as i32 - origin.1;
    for (i, &argb) in cursor.cursor_image.iter().enumerate() {
        let (cx, cy) = ((i % cursor.width as usize) as i32, (i / cursor.width.max(1) as usize) as i32);
        let (px, py) = (left + cx, top + cy);
        if px < 0 || py < 0 || px >= img.width() as i32 || py >= img.height() as i32 {
            continue;
        }
        // Premultiplied ARGB.
        let a = argb >> 24;
        let dst = img.get_pixel_mut(px as u32, py as u32);
        for (c, shift) in [(0, 16), (1, 8), (2, 0)] {
            let src = (argb >> shift) & 0xff;
            dst[c] = (src + dst[c] as u32 * (255 - a) / 255).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersects_rectangles() {
        let a = Rect { x: 0, y: 0, w: 100, h: 100 };
        assert_eq!(intersect(a, Rect { x: 50, y: -10, w: 100, h: 30 }), Some(Rect { x: 50, y: 0, w: 50, h: 20 }));
        assert_eq!(intersect(a, Rect { x: 100, y: 0, w: 10, h: 10 }), None);
    }
}
