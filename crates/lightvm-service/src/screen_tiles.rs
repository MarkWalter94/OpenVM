//! Tile fingerprints of agent screen observations (item 18).
//!
//! A capture is decoded once and split into [`SCREEN_TILE_PX`] square tiles
//! (the last row and column may be partial); every tile gets a 64-bit hash of
//! its pixels normalised to 8-bit RGBA, so the same image always gives the
//! same fingerprint whatever its PNG encoding (palette, grey, RGB, 16 bits).
//! Two fingerprints of the same geometry are compared tile by tile: the
//! bounding box of the differing tiles is the changed region.
//!
//! The work is bounded by the display limits ([`DisplayGeometry::MAX_SIDE`]):
//! larger images are not decoded. Non-interlaced images (QEMU's screendump)
//! are hashed row by row without holding the decoded image.

use lightvm_proto::{DisplayGeometry, OperationId, SCREEN_TILE_PX, ScreenChange, ScreenRegion};

/// Tile hashes of one decoded capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    width: u32,
    height: u32,
    /// Tiles per row.
    cols: u32,
    /// Tile hashes, row-major.
    tiles: Vec<u64>,
}

impl Fingerprint {
    /// Geometry of the fingerprinted image.
    #[cfg(test)]
    pub(crate) fn geometry(&self) -> DisplayGeometry {
        DisplayGeometry {
            width: self.width,
            height: self.height,
        }
    }

    /// Number of tiles.
    #[cfg(test)]
    pub(crate) fn tile_count(&self) -> usize {
        self.tiles.len()
    }
}

/// Multiplier of the per-chunk mixing step (odd: the step is a bijection of
/// the state for a fixed chunk, so a single differing chunk always changes
/// the hash).
const K: u64 = 0x517c_c1b7_2722_0a95;
const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline]
fn mix(h: u64, chunk: u64) -> u64 {
    (h.rotate_left(5) ^ chunk).wrapping_mul(K)
}

/// Final avalanche (splitmix64).
fn finish(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Builder fed with the rows of an image in 8-bit RGBA, top to bottom.
struct TileHasher {
    width: u32,
    height: u32,
    cols: u32,
    tiles: Vec<u64>,
    /// Hash state of the tiles of the current tile row.
    row_state: Vec<u64>,
    y: u32,
}

impl TileHasher {
    fn new(width: u32, height: u32) -> Self {
        let cols = width.div_ceil(SCREEN_TILE_PX);
        let rows = height.div_ceil(SCREEN_TILE_PX);
        Self {
            width,
            height,
            cols,
            tiles: Vec::with_capacity(cols as usize * rows as usize),
            row_state: vec![SEED; cols as usize],
            y: 0,
        }
    }

    /// One pixel row of `4 * width` bytes.
    fn row(&mut self, rgba: &[u8]) {
        debug_assert_eq!(rgba.len(), self.width as usize * 4);
        let tile_bytes = SCREEN_TILE_PX as usize * 4;
        for (state, segment) in self.row_state.iter_mut().zip(rgba.chunks(tile_bytes)) {
            let (chunks, rest) = segment.as_chunks::<8>();
            let mut h = *state;
            for c in chunks {
                h = mix(h, u64::from_le_bytes(*c));
            }
            if !rest.is_empty() {
                let mut last = [0u8; 8];
                last[..rest.len()].copy_from_slice(rest);
                h = mix(h, u64::from_le_bytes(last));
            }
            *state = h;
        }
        self.y += 1;
        if self.y.is_multiple_of(SCREEN_TILE_PX) || self.y == self.height {
            self.tiles.extend(self.row_state.iter().map(|h| finish(*h)));
            self.row_state.fill(SEED);
        }
    }

    fn finish(self) -> Option<Fingerprint> {
        (self.y == self.height).then_some(Fingerprint {
            width: self.width,
            height: self.height,
            cols: self.cols,
            tiles: self.tiles,
        })
    }
}

/// Fingerprint of an image given as 8-bit RGBA rows (`4 * width * height`
/// bytes); `None` outside the display limits or with a wrong length.
#[cfg(test)]
pub(crate) fn fingerprint_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Fingerprint> {
    DisplayGeometry { width, height }.validate().ok()?;
    if rgba.len() != width as usize * height as usize * 4 {
        return None;
    }
    let mut t = TileHasher::new(width, height);
    for row in rgba.chunks(width as usize * 4) {
        t.row(row);
    }
    t.finish()
}

/// Converts one decoded row (8-bit, any colour type) to RGBA in `out`.
fn to_rgba(color: png::ColorType, row: &[u8], out: &mut Vec<u8>) -> Option<()> {
    out.clear();
    match color {
        png::ColorType::Rgba => out.extend_from_slice(row),
        png::ColorType::Rgb => {
            for p in row.as_chunks::<3>().0 {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for g in row {
                out.extend_from_slice(&[*g, *g, *g, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for p in row.as_chunks::<2>().0 {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    Some(())
}

/// Fingerprint of a PNG capture; `None` if it cannot be decoded or exceeds
/// the display limits.
pub(crate) fn fingerprint_png(bytes: &[u8]) -> Option<Fingerprint> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height, interlaced) = {
        let info = reader.info();
        (info.width, info.height, info.interlaced)
    };
    DisplayGeometry { width, height }.validate().ok()?;
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return None;
    }
    let mut t = TileHasher::new(width, height);
    let mut rgba = Vec::with_capacity(width as usize * 4);
    if interlaced {
        // Rows come in passes: decode the whole frame (bounded by the
        // decoder's default memory limit), then hash its rows.
        let mut buf = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buf).ok()?;
        for row in buf.chunks(info.line_size).take(height as usize) {
            to_rgba(color, row, &mut rgba)?;
            if rgba.len() != width as usize * 4 {
                return None;
            }
            t.row(&rgba);
        }
    } else {
        while let Some(row) = reader.next_row().ok()? {
            to_rgba(color, row.data(), &mut rgba)?;
            if rgba.len() != width as usize * 4 {
                return None;
            }
            t.row(&rgba);
        }
    }
    t.finish()
}

/// Compares `new` with the earlier fingerprint `old` of observation
/// `reference`; `None` when the geometries differ.
pub(crate) fn compare(
    old: &Fingerprint,
    new: &Fingerprint,
    reference: OperationId,
) -> Option<ScreenChange> {
    if old.width != new.width || old.height != new.height || old.tiles.len() != new.tiles.len() {
        return None;
    }
    let mut changed_tiles = 0u32;
    // Bounding box in tile coordinates: (min col, min row, max col, max row).
    let mut bbox: Option<(u32, u32, u32, u32)> = None;
    for (i, (a, b)) in old.tiles.iter().zip(&new.tiles).enumerate() {
        if a == b {
            continue;
        }
        changed_tiles += 1;
        let i = u32::try_from(i).ok()?;
        let (c, r) = (i % new.cols, i / new.cols);
        bbox = Some(match bbox {
            None => (c, r, c, r),
            Some((c0, r0, c1, r1)) => (c0.min(c), r0.min(r), c1.max(c), r1.max(r)),
        });
    }
    let region = bbox.map(|(c0, r0, c1, r1)| {
        let x = c0 * SCREEN_TILE_PX;
        let y = r0 * SCREEN_TILE_PX;
        ScreenRegion {
            x,
            y,
            width: ((c1 + 1) * SCREEN_TILE_PX).min(new.width) - x,
            height: ((r1 + 1) * SCREEN_TILE_PX).min(new.height) - y,
        }
    });
    Some(ScreenChange {
        reference,
        changed: changed_tiles > 0,
        region,
        changed_tiles,
        total_tiles: u32::try_from(new.tiles.len()).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&f(x, y));
            }
        }
        v
    }

    fn encode(w: u32, h: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(data).unwrap();
        out
    }

    fn op() -> OperationId {
        OperationId::new_v7()
    }

    #[test]
    fn partial_edge_tiles_are_counted_and_hashed() {
        // 40 x 20: 3 columns (16, 16, 8) and 2 rows (16, 4).
        let img = rgba(40, 20, |_, _| [10, 20, 30, 255]);
        let f = fingerprint_rgba(40, 20, &img).unwrap();
        assert_eq!(f.tile_count(), 6);
        // A pixel in the bottom-right partial tile.
        let img2 = rgba(40, 20, |x, y| {
            if (x, y) == (39, 19) {
                [0, 0, 0, 255]
            } else {
                [10, 20, 30, 255]
            }
        });
        let g = fingerprint_rgba(40, 20, &img2).unwrap();
        let c = compare(&f, &g, op()).unwrap();
        assert!(c.changed);
        assert_eq!(c.changed_tiles, 1);
        assert_eq!(c.total_tiles, 6);
        // Tile-aligned and clipped to the display.
        assert_eq!(
            c.region,
            Some(ScreenRegion {
                x: 32,
                y: 16,
                width: 8,
                height: 4
            })
        );
    }

    #[test]
    fn region_is_the_bounding_box_of_the_changed_tiles() {
        let base = rgba(100, 70, |x, y| [x as u8, y as u8, 0, 255]);
        let f = fingerprint_rgba(100, 70, &base).unwrap();
        // Changes at (17, 5) -> tile (1, 0) and at (70, 50) -> tile (4, 3).
        let changed = rgba(100, 70, |x, y| {
            if (x, y) == (17, 5) || (x, y) == (70, 50) {
                [255, 255, 255, 255]
            } else {
                [x as u8, y as u8, 0, 255]
            }
        });
        let g = fingerprint_rgba(100, 70, &changed).unwrap();
        let r = op();
        let c = compare(&f, &g, r).unwrap();
        assert_eq!(c.reference, r);
        assert_eq!(c.changed_tiles, 2);
        assert_eq!(c.total_tiles, 7 * 5);
        assert_eq!(
            c.region,
            Some(ScreenRegion {
                x: 16,
                y: 0,
                width: 80 - 16,
                height: 64
            })
        );
        // A change in the last column/row reaches the display edge exactly.
        let edge = rgba(100, 70, |x, y| {
            if (x, y) == (99, 69) {
                [1, 1, 1, 1]
            } else {
                [x as u8, y as u8, 0, 255]
            }
        });
        let e = fingerprint_rgba(100, 70, &edge).unwrap();
        let c = compare(&g, &e, r).unwrap();
        let region = c.region.unwrap();
        assert_eq!(region.x + region.width, 100);
        assert_eq!(region.y + region.height, 70);
        assert_eq!((region.x, region.y), (16, 0));
    }

    #[test]
    fn identical_images_do_not_change_and_geometry_must_match() {
        let img = rgba(33, 17, |x, y| [(x * 7) as u8, (y * 3) as u8, 9, 255]);
        let f = fingerprint_rgba(33, 17, &img).unwrap();
        let g = fingerprint_rgba(33, 17, &img).unwrap();
        assert_eq!(f, g);
        let c = compare(&f, &g, op()).unwrap();
        assert!(!c.changed);
        assert_eq!(c.region, None);
        assert_eq!(c.changed_tiles, 0);
        assert_eq!(c.total_tiles, 3 * 2);
        let other = fingerprint_rgba(17, 33, &img).unwrap();
        assert_eq!(compare(&f, &other, op()), None);
    }

    #[test]
    fn the_png_encoding_does_not_change_the_fingerprint() {
        let (w, h) = (37u32, 21u32);
        let grey = |x: u32, y: u32| ((x * 5 + y * 11) % 256) as u8;
        let rgb: Vec<u8> = rgba(w, h, |x, y| [grey(x, y), grey(x, y), grey(x, y), 255])
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        let g: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).map(move |x| grey(x, y)))
            .collect();
        let as_rgba = rgba(w, h, |x, y| [grey(x, y), grey(x, y), grey(x, y), 255]);
        let a = fingerprint_png(&encode(w, h, png::ColorType::Rgb, &rgb)).unwrap();
        let b = fingerprint_png(&encode(w, h, png::ColorType::Grayscale, &g)).unwrap();
        let c = fingerprint_png(&encode(w, h, png::ColorType::Rgba, &as_rgba)).unwrap();
        let d = fingerprint_rgba(w, h, &as_rgba).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);
        assert_eq!(
            a.geometry(),
            DisplayGeometry {
                width: w,
                height: h
            }
        );
    }

    #[test]
    fn invalid_input_gives_no_fingerprint() {
        assert_eq!(fingerprint_png(b"not a png"), None);
        assert_eq!(fingerprint_rgba(0, 10, &[]), None);
        assert_eq!(fingerprint_rgba(2, 2, &[0; 15]), None);
        // Over the display limits: refused before decoding the pixels.
        let big = encode(8193, 1, png::ColorType::Grayscale, &vec![0; 8193]);
        assert_eq!(fingerprint_png(&big), None);
    }

    /// Rough cost of decoding and hashing a 1920x1080 capture (reported by
    /// `cargo test -- --nocapture`).
    #[test]
    fn full_hd_capture_cost() {
        let (w, h) = (1920u32, 1080u32);
        let rgb: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x % 251) as u8, (y % 241) as u8, 77]))
            .collect();
        let bytes = encode(w, h, png::ColorType::Rgb, &rgb);
        let t0 = std::time::Instant::now();
        let f = fingerprint_png(&bytes).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(f.tile_count(), 120 * 68);
        let t1 = std::time::Instant::now();
        let g = f.clone();
        assert!(!compare(&f, &g, op()).unwrap().changed);
        let cmp = t1.elapsed();
        eprintln!(
            "screen_tiles: 1920x1080 RGB PNG ({} bytes) decoded and hashed in {elapsed:?}, compared in {cmp:?}",
            bytes.len()
        );
    }
}
