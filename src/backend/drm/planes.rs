//! More than the primary plane: direct scan-out of a client's buffer and the
//! cursor plane. Both are off unless asked for (`--drm-direct-scanout`,
//! `--drm-cursor-plane`) until they are proven on a display
//! (`docs/drm.md`).
//!
//! - **Direct scan-out.** When one surface covers the whole output with
//!   nothing drawn over it (the cursor aside, when the cursor plane takes
//!   it), is opaque (a format without alpha, or the client's opaque region
//!   over all of it), drawn at opacity 1 without a clip, glass or scaling,
//!   in the output's orientation, and is a dmabuf the primary plane takes
//!   (format and modifier in `IN_FORMATS`; a format with alpha is shown as
//!   its X variant), its buffer becomes the primary plane's framebuffer and
//!   the frame is not composed at all. [`direct_scanout`] decides from what
//!   the frame shows; a `TEST_ONLY` commit of the request has the last
//!   word, and any refusal composes the frame as usual, at once. The buffer
//!   is held (not released to the client) until a later frame is on the
//!   screen. While the output is captured, nothing is scanned out
//!   directly: captures read the composed frame.
//! - **The cursor plane.** Where the CRTC has a cursor plane that takes
//!   `ARGB8888` and the cursor image fits the driver's cursor size
//!   (`DRM_CAP_CURSOR_WIDTH`/`HEIGHT`; 256x256 on NVIDIA's proprietary
//!   driver, 64x64 on many others), the cursor is drawn there instead of as
//!   the frame's last quad, and a pointer that only moves commits the
//!   plane's position without drawing a frame. The plane blends the
//!   premultiplied, sRGB-encoded image in the display engine; the composed
//!   cursor blends in linear light, so the antialiased edge of the arrow
//!   differs by a few levels (stated in `docs/performance.md`).
//!
//! Everything here is pure: decisions from descriptions, requests from a
//! [`PropTable`], tested against made-up tables.

use super::{
    atomic::{AtomicRequest, MissingProperty, ObjectId, Pipe, PlaneFrame, PropTable},
    formats::{MOD_INVALID, PlaneFormats},
};

/// One quad of the frame, as direct scan-out sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanoutQuad {
    /// x, y, width, height in the frame's pixels (the mode's size, upright).
    pub dst: [f32; 4],
    /// The cursor (drawn last).
    pub cursor: bool,
    /// The client's dmabuf, if the surface shows one: fourcc, modifier,
    /// size in pixels.
    pub dmabuf: Option<(u32, u64, (u32, u32))>,
    /// Fully opaque: a format without alpha, or the opaque region over all
    /// of it.
    pub opaque: bool,
    pub opacity: f32,
    pub clipped: bool,
    /// It has glass regions.
    pub glass: bool,
    /// Its whole buffer, unscaled, not turned, not flipped.
    pub plain: bool,
}

/// Why a frame is composed after all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Captured,
    Turned,
    NothingCovers,
    DrawnOver,
    NotDmabuf,
    Translucent,
    Transformed,
    Format,
}

/// What the primary plane shows instead of a composed frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectScanout {
    /// The quad scanned out.
    pub quad: usize,
    /// The framebuffer's format (the X variant of a format with alpha).
    pub fourcc: u32,
    pub modifier: u64,
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

/// A format's variant without alpha, the same layout: what an opaque
/// surface's buffer is shown as.
pub fn opaque_variant(code: u32) -> u32 {
    const PAIRS: [(&[u8; 4], &[u8; 4]); 6] = [
        (b"AR24", b"XR24"),
        (b"AB24", b"XB24"),
        (b"RA24", b"RX24"),
        (b"BA24", b"BX24"),
        (b"AR30", b"XR30"),
        (b"AB30", b"XB30"),
    ];
    PAIRS
        .iter()
        .find(|(a, _)| fourcc(a) == code)
        .map_or(code, |(_, x)| fourcc(x))
}

/// Whether the plane takes `code` with `modifier`.
fn plane_takes(plane: &PlaneFormats, code: u32, modifier: u64) -> bool {
    plane
        .formats
        .get(&code)
        .is_some_and(|m| m.contains(&modifier) || (modifier == MOD_INVALID && !m.is_empty()))
}

/// Decides whether the frame of `quads` (back to front, in the frame's
/// pixels; cursors last) on an output of `size` can show one client buffer
/// as it is. `cursor_on_plane`: the cursor quads are drawn by the cursor
/// plane, not composed.
pub fn direct_scanout(
    quads: &[ScanoutQuad],
    size: (u32, u32),
    turned: bool,
    captured: bool,
    cursor_on_plane: bool,
    plane: &PlaneFormats,
) -> Result<DirectScanout, Refusal> {
    if captured {
        return Err(Refusal::Captured);
    }
    if turned {
        return Err(Refusal::Turned);
    }
    let whole = [0.0, 0.0, size.0 as f32, size.1 as f32];
    let covers = |q: &ScanoutQuad| {
        q.dst[0] <= whole[0]
            && q.dst[1] <= whole[1]
            && q.dst[0] + q.dst[2] >= whole[2]
            && q.dst[1] + q.dst[3] >= whole[3]
    };
    let index = quads
        .iter()
        .rposition(|q| !q.cursor && covers(q))
        .ok_or(Refusal::NothingCovers)?;
    let onscreen = |q: &ScanoutQuad| {
        q.dst[2] > 0.0
            && q.dst[3] > 0.0
            && q.dst[0] < whole[2]
            && q.dst[1] < whole[3]
            && q.dst[0] + q.dst[2] > 0.0
            && q.dst[1] + q.dst[3] > 0.0
    };
    if quads[index + 1..]
        .iter()
        .any(|q| onscreen(q) && !(q.cursor && cursor_on_plane))
    {
        return Err(Refusal::DrawnOver);
    }
    let q = &quads[index];
    let Some((code, modifier, buffer)) = q.dmabuf else {
        return Err(Refusal::NotDmabuf);
    };
    if !q.opaque || q.opacity < 1.0 || q.clipped {
        return Err(Refusal::Translucent);
    }
    // Exactly the mode: no scaling, no offset.
    if !q.plain || q.dst != whole || buffer != size {
        return Err(Refusal::Transformed);
    }
    let shown = opaque_variant(code);
    if !plane_takes(plane, shown, modifier) {
        return Err(Refusal::Format);
    }
    let _ = q.glass; // under an opaque surface, its own glass is hidden
    Ok(DirectScanout {
        quad: index,
        fourcc: shown,
        modifier,
    })
}

/// The cursor plane's picture for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorFrame {
    pub fb: u32,
    /// The image's size (the plane's whole buffer).
    pub size: (u32, u32),
    /// Where its top-left corner goes on the CRTC; may be off its edges.
    pub position: (i32, i32),
}

/// The cursor plane's two images: which one is shown and what it holds,
/// and a picture being drawn into the other one that the GPU has not
/// finished yet (the loop used to wait for the GPU at every
/// change of the cursor's picture, a frame at 240 Hz). While a drawing is
/// in flight the plane goes on showing the current image (at the new
/// position) and nothing more is drawn; once the GPU is done the other
/// image is shown, and a picture that changed meanwhile is drawn then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImages<P> {
    /// The image shown (or to be shown with the next commit).
    pub current: usize,
    /// What the current image holds.
    pub drawn: Option<P>,
    /// What the other image is being drawn with.
    in_flight: Option<P>,
}

impl<P> Default for CursorImages<P> {
    fn default() -> Self {
        Self {
            current: 0,
            drawn: None,
            in_flight: None,
        }
    }
}

impl<P: PartialEq> CursorImages<P> {
    /// The image to draw into.
    pub fn next(&self) -> usize {
        1 - self.current
    }

    /// Whether `picture` is to be drawn now: not while a drawing is in
    /// flight, nor when the current image holds it.
    pub fn needs_draw(&self, picture: &P) -> bool {
        self.in_flight.is_none() && self.drawn.as_ref() != Some(picture)
    }

    /// `picture` was drawn into [`Self::next`] and submitted.
    pub fn drawing(&mut self, picture: P) {
        self.in_flight = Some(picture);
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// The GPU finished the drawing in flight: that image is shown from
    /// the next commit on. False if none was in flight.
    pub fn finished(&mut self) -> bool {
        let Some(picture) = self.in_flight.take() else {
            return false;
        };
        self.current = self.next();
        self.drawn = Some(picture);
        true
    }
}

/// Where the cursor image goes: its hotspot at `pointer` (frame pixels).
pub fn cursor_position(pointer: [f64; 2], hotspot: (i32, i32)) -> (i32, i32) {
    (
        pointer[0].floor() as i32 - hotspot.0,
        pointer[1].floor() as i32 - hotspot.1,
    )
}

/// Whether a cursor image of `image` pixels fits a plane of the driver's
/// cursor size `cap` (`DRM_CAP_CURSOR_WIDTH`/`HEIGHT`; drivers that do not
/// say take 64x64).
pub fn cursor_fits(image: (u32, u32), cap: Option<(u64, u64)>) -> bool {
    let (w, h) = cap.unwrap_or((64, 64));
    image.0 > 0 && image.1 > 0 && u64::from(image.0) <= w && u64::from(image.1) <= h
}

/// The cursor plane of a CRTC: a cursor plane that can serve it, takes
/// `ARGB8888` linear (or with the implicit modifier) and is not one of
/// `taken`. `planes`: (id, is a cursor plane, its CRTCs, its formats).
pub fn cursor_plane(
    planes: &[(ObjectId, bool, Vec<ObjectId>, PlaneFormats)],
    crtc: ObjectId,
    taken: &[ObjectId],
) -> Option<ObjectId> {
    let argb = fourcc(b"AR24");
    planes
        .iter()
        .filter(|(id, cursor, crtcs, formats)| {
            *cursor
                && crtcs.contains(&crtc)
                && !taken.contains(id)
                && (plane_takes(formats, argb, super::formats::MOD_LINEAR)
                    || plane_takes(formats, argb, MOD_INVALID))
        })
        .min_by_key(|(_, _, crtcs, _)| crtcs.len())
        .map(|(id, ..)| *id)
}

/// Adds what the cursor plane `plane` shows (`None`: nothing) to a
/// request.
pub fn set_cursor(
    request: &mut AtomicRequest,
    table: &PropTable,
    pipe: Pipe,
    plane: ObjectId,
    frame: Option<CursorFrame>,
) -> Result<(), MissingProperty> {
    match frame {
        Some(c) => {
            request.set(table, plane, "FB_ID", u64::from(c.fb))?;
            request.set(table, plane, "CRTC_ID", u64::from(pipe.crtc))?;
            request.set(table, plane, "SRC_X", 0)?;
            request.set(table, plane, "SRC_Y", 0)?;
            request.set(table, plane, "SRC_W", u64::from(c.size.0) << 16)?;
            request.set(table, plane, "SRC_H", u64::from(c.size.1) << 16)?;
            request.set(table, plane, "CRTC_X", c.position.0 as u32 as u64)?;
            request.set(table, plane, "CRTC_Y", c.position.1 as u32 as u64)?;
            request.set(table, plane, "CRTC_W", u64::from(c.size.0))?;
            request.set(table, plane, "CRTC_H", u64::from(c.size.1))?;
        }
        None => {
            if table.value(plane, "FB_ID").unwrap_or(0) != 0
                || table.value(plane, "CRTC_ID").unwrap_or(0) != 0
            {
                request.set(table, plane, "FB_ID", 0)?;
                request.set(table, plane, "CRTC_ID", 0)?;
            }
        }
    }
    Ok(())
}

/// A flip that may also move, change or hide the cursor plane: `cursor`
/// is the plane and what it shows (`None`: nothing). With `primary` set to
/// `None` only the cursor plane changes (a pointer that moved over an
/// unchanged frame).
pub fn build_frame(
    table: &PropTable,
    pipe: Pipe,
    primary: Option<&PlaneFrame>,
    cursor: Option<(ObjectId, Option<CursorFrame>)>,
    vrr: Option<bool>,
) -> Result<AtomicRequest, MissingProperty> {
    let mut request = match primary {
        Some(frame) => super::atomic::build_flip(table, pipe, frame, vrr)?,
        None => AtomicRequest::default(),
    };
    if let Some((plane, frame)) = cursor {
        set_cursor(&mut request, table, pipe, plane, frame)?;
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new cursor picture never waits for the GPU on the loop; the
    /// plane keeps the old image until the drawing is done, and a picture
    /// that changed meanwhile is drawn after.
    #[test]
    fn a_cursor_picture_is_swapped_in_once_the_gpu_drew_it() {
        let mut images = CursorImages::default();
        assert!(images.needs_draw(&"arrow"));
        images.drawing("arrow");
        assert!(images.in_flight());
        assert_eq!(images.current, 0, "shown before it is drawn");
        assert!(!images.needs_draw(&"arrow"));
        assert!(!images.needs_draw(&"busy"), "drawn into while in flight");
        assert!(images.finished());
        assert_eq!((images.current, images.drawn), (1, Some("arrow")));
        assert!(!images.finished());
        assert!(!images.needs_draw(&"arrow"));
        // The picture changed while the arrow was drawn: drawn now, into
        // the image no longer shown.
        assert!(images.needs_draw(&"busy"));
        assert_eq!(images.next(), 0);
        images.drawing("busy");
        assert!(images.finished());
        assert_eq!((images.current, images.drawn), (0, Some("busy")));
    }

    const SIZE: (u32, u32) = (2560, 1440);
    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    const NV_BLOCK: u64 = 0x0300_0000_0060_6014;

    fn quad(dst: [f32; 4]) -> ScanoutQuad {
        ScanoutQuad {
            dst,
            cursor: false,
            dmabuf: None,
            opaque: true,
            opacity: 1.0,
            clipped: false,
            glass: false,
            plain: true,
        }
    }

    fn fullscreen(code: u32, modifier: u64) -> ScanoutQuad {
        ScanoutQuad {
            dmabuf: Some((code, modifier, SIZE)),
            ..quad([0.0, 0.0, SIZE.0 as f32, SIZE.1 as f32])
        }
    }

    fn plane() -> PlaneFormats {
        let mut p = PlaneFormats::default();
        p.formats.insert(XR24, vec![0, NV_BLOCK]);
        p.formats.insert(AR24, vec![0, NV_BLOCK]);
        p
    }

    fn cursor() -> ScanoutQuad {
        ScanoutQuad {
            cursor: true,
            opaque: false,
            ..quad([100.0, 100.0, 24.0, 24.0])
        }
    }

    #[test]
    fn an_opaque_full_screen_dmabuf_is_scanned_out() {
        let quads = vec![quad([0.0, 0.0, 2560.0, 1440.0]), fullscreen(XR24, NV_BLOCK)];
        let d = direct_scanout(&quads, SIZE, false, false, false, &plane()).unwrap();
        assert_eq!(d.quad, 1);
        assert_eq!((d.fourcc, d.modifier), (XR24, NV_BLOCK));
        // A format with alpha, opaque by its region: shown as its X variant.
        let mut argb = fullscreen(AR24, NV_BLOCK);
        argb.opaque = true;
        let d = direct_scanout(&[argb], SIZE, false, false, false, &plane()).unwrap();
        assert_eq!(d.fourcc, XR24);
    }

    #[test]
    fn anything_else_is_composed() {
        let p = plane();
        let check = |quads: &[ScanoutQuad], expected: Refusal| {
            assert_eq!(
                direct_scanout(quads, SIZE, false, false, false, &p),
                Err(expected),
                "{quads:?}"
            );
        };
        let full = fullscreen(XR24, NV_BLOCK);
        check(&[quad([0.0, 0.0, 100.0, 100.0])], Refusal::NothingCovers);
        // A popup over the video.
        check(
            &[full.clone(), quad([10.0, 10.0, 200.0, 100.0])],
            Refusal::DrawnOver,
        );
        // The cursor composed over it.
        check(&[full.clone(), cursor()], Refusal::DrawnOver);
        check(
            &[ScanoutQuad {
                dmabuf: None,
                ..full.clone()
            }],
            Refusal::NotDmabuf,
        );
        check(
            &[ScanoutQuad {
                opacity: 0.99,
                ..full.clone()
            }],
            Refusal::Translucent,
        );
        check(
            &[ScanoutQuad {
                opaque: false,
                ..full.clone()
            }],
            Refusal::Translucent,
        );
        check(
            &[ScanoutQuad {
                clipped: true,
                ..full.clone()
            }],
            Refusal::Translucent,
        );
        // Scaled up from a smaller buffer, or cropped, or turned.
        check(
            &[ScanoutQuad {
                dmabuf: Some((XR24, NV_BLOCK, (1920, 1080))),
                ..full.clone()
            }],
            Refusal::Transformed,
        );
        check(
            &[ScanoutQuad {
                plain: false,
                ..full.clone()
            }],
            Refusal::Transformed,
        );
        // A modifier the plane does not take.
        check(&[fullscreen(XR24, 0x0100_0000_0000_0001)], Refusal::Format);
        assert_eq!(
            direct_scanout(std::slice::from_ref(&full), SIZE, false, true, false, &p),
            Err(Refusal::Captured)
        );
        assert_eq!(
            direct_scanout(&[full], SIZE, true, false, false, &p),
            Err(Refusal::Turned)
        );
    }

    #[test]
    fn the_cursor_on_its_plane_does_not_count() {
        let quads = vec![fullscreen(XR24, NV_BLOCK), cursor()];
        assert!(direct_scanout(&quads, SIZE, false, false, true, &plane()).is_ok());
        // A cursor off the output does not either.
        let mut off = cursor();
        off.dst = [3000.0, 100.0, 24.0, 24.0];
        let quads = vec![fullscreen(XR24, NV_BLOCK), off];
        assert!(direct_scanout(&quads, SIZE, false, false, false, &plane()).is_ok());
    }

    #[test]
    fn opaque_variants() {
        assert_eq!(opaque_variant(AR24), XR24);
        assert_eq!(opaque_variant(XR24), XR24);
        assert_eq!(
            opaque_variant(u32::from_le_bytes(*b"AB30")),
            u32::from_le_bytes(*b"XB30")
        );
    }

    #[test]
    fn cursor_planes_and_sizes() {
        let mut linear = PlaneFormats::default();
        linear.formats.insert(AR24, vec![0]);
        let mut other = PlaneFormats::default();
        other.formats.insert(XR24, vec![0]);
        let planes = vec![
            (10, false, vec![1, 2], linear.clone()),
            (11, true, vec![1, 2], linear.clone()),
            (12, true, vec![2], linear.clone()),
            (13, true, vec![1], other),
        ];
        // The cursor plane that serves the fewest CRTCs and takes ARGB.
        assert_eq!(cursor_plane(&planes, 2, &[]), Some(12));
        assert_eq!(cursor_plane(&planes, 1, &[]), Some(11));
        assert_eq!(cursor_plane(&planes, 2, &[12]), Some(11));
        assert_eq!(cursor_plane(&planes, 3, &[]), None);
        assert!(cursor_fits((48, 48), Some((256, 256))));
        assert!(!cursor_fits((96, 96), None));
        assert!(cursor_fits((64, 64), None));
        assert_eq!(cursor_position([100.7, 20.2], (4, 2)), (96, 18));
        assert_eq!(cursor_position([1.0, 0.0], (4, 2)), (-3, -2));
    }

    fn table() -> (PropTable, Pipe, ObjectId) {
        let mut t = PropTable::default();
        let mut id = 1;
        let pipe = Pipe {
            connector: 100,
            crtc: 200,
            plane: 300,
        };
        let cursor = 301;
        for plane in [pipe.plane, cursor] {
            for name in [
                "FB_ID",
                "CRTC_ID",
                "SRC_X",
                "SRC_Y",
                "SRC_W",
                "SRC_H",
                "CRTC_X",
                "CRTC_Y",
                "CRTC_W",
                "CRTC_H",
                "IN_FENCE_FD",
            ] {
                t.insert(plane, name, id, 0);
                id += 1;
            }
        }
        t.insert(pipe.crtc, "VRR_ENABLED", id, 0);
        (t, pipe, cursor)
    }

    #[test]
    fn frames_set_the_cursor_plane() {
        let (t, pipe, cursor) = table();
        let primary = PlaneFrame::full(7, SIZE);
        let c = CursorFrame {
            fb: 9,
            size: (256, 256),
            position: (-3, 40),
        };
        let r = build_frame(&t, pipe, Some(&primary), Some((cursor, Some(c))), None).unwrap();
        assert_eq!(r.get(pipe.plane, "FB_ID"), Some(7));
        assert_eq!(r.get(cursor, "FB_ID"), Some(9));
        assert_eq!(r.get(cursor, "CRTC_ID"), Some(200));
        assert_eq!(r.get(cursor, "CRTC_X"), Some(u64::from((-3i32) as u32)));
        assert_eq!(r.get(cursor, "SRC_W"), Some(256 << 16));
        // Only the cursor: nothing of the primary plane.
        let r = build_frame(&t, pipe, None, Some((cursor, Some(c))), None).unwrap();
        assert_eq!(r.get(pipe.plane, "FB_ID"), None);
        assert_eq!(r.len(), 10);
        // Hiding a cursor plane that shows nothing changes nothing.
        let r = build_frame(&t, pipe, Some(&primary), Some((cursor, None)), None).unwrap();
        assert_eq!(r.get(cursor, "FB_ID"), None);
        let mut shown = t.clone();
        shown.apply(&build_frame(&t, pipe, None, Some((cursor, Some(c))), None).unwrap());
        let r = build_frame(&shown, pipe, None, Some((cursor, None)), None).unwrap();
        assert_eq!(r.get(cursor, "FB_ID"), Some(0));
        assert_eq!(r.get(cursor, "CRTC_ID"), Some(0));
    }

    #[test]
    fn a_client_buffer_takes_the_primary_plane() {
        let (t, pipe, _) = table();
        // The client's framebuffer, with no fence: its commit was held
        // until the buffer was ready.
        let frame = PlaneFrame::full(42, SIZE);
        let r = build_frame(&t, pipe, Some(&frame), None, None).unwrap();
        assert_eq!(r.get(pipe.plane, "FB_ID"), Some(42));
        assert_eq!(r.get(pipe.plane, "SRC_W"), Some(2560 << 16));
        assert_eq!(r.get(pipe.plane, "CRTC_H"), Some(1440));
        assert_eq!(r.get(pipe.plane, "IN_FENCE_FD"), None);
    }
}
