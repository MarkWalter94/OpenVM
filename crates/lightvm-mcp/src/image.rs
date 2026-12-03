//! Screenshot image for the model: the full PNG produced by the backend,
//! a half-size copy (2×2 box average) when the client asks for it to save
//! tokens, or a crop of a display region (decoded once, cropped, scaled,
//! encoded again). The session report always keeps the full PNG (the
//! service stores it); verifiers never use these copies.

use lightvm_proto::ScreenRegion;

/// Decoded 8-bit RGB image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rgb {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// `width * height * 3` bytes, rows top to bottom.
    pub(crate) px: Vec<u8>,
}

/// Decodes an 8-bit RGB/RGBA PNG to RGB.
pub(crate) fn decode(bytes: &[u8]) -> Option<Rgb> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    let px = match info.color_type {
        png::ColorType::Rgb => buf,
        png::ColorType::Rgba => buf
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect(),
        _ => return None,
    };
    Some(Rgb {
        width: info.width,
        height: info.height,
        px,
    })
}

/// Encodes an RGB image as PNG.
pub(crate) fn encode(img: &Rgb) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width, img.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().ok()?;
        wr.write_image_data(&img.px).ok()?;
    }
    Some(out)
}

/// The part of `img` inside `r` (`None` if `r` is empty or not inside).
pub(crate) fn crop(img: &Rgb, r: ScreenRegion) -> Option<Rgb> {
    let x1 = r.x.checked_add(r.width)?;
    let y1 = r.y.checked_add(r.height)?;
    if r.width == 0 || r.height == 0 || x1 > img.width || y1 > img.height {
        return None;
    }
    let (w, x, row) = (r.width as usize, r.x as usize, img.width as usize * 3);
    let mut px = Vec::with_capacity(w * r.height as usize * 3);
    for y in r.y as usize..y1 as usize {
        let start = y * row + x * 3;
        px.extend_from_slice(&img.px[start..start + w * 3]);
    }
    Some(Rgb {
        width: r.width,
        height: r.height,
        px,
    })
}

/// Half width and height (2×2 box average, at least 1×1).
pub(crate) fn halve(img: &Rgb) -> Rgb {
    let (w, h) = (img.width as usize, img.height as usize);
    let (hw, hh) = ((img.width / 2).max(1), (img.height / 2).max(1));
    let hwu = hw as usize;
    let mut px = vec![0u8; hwu * hh as usize * 3];
    for y in 0..hh as usize {
        for x in 0..hwu {
            for c in 0..3 {
                let mut sum = 0u32;
                let mut n = 0u32;
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (sx, sy) = (2 * x + dx, 2 * y + dy);
                    if sx < w && sy < h {
                        sum += u32::from(img.px[(sy * w + sx) * 3 + c]);
                        n += 1;
                    }
                }
                px[(y * hwu + x) * 3 + c] = u8::try_from(sum / n.max(1)).unwrap_or(u8::MAX);
            }
        }
    }
    Rgb {
        width: hw,
        height: hh,
        px,
    }
}

/// PNG of `bytes` cropped to `region` (if any), then halved if `half`:
/// `(width, height, png)`. `None` if the PNG cannot be decoded or the
/// region is not inside it.
pub(crate) fn render(
    bytes: &[u8],
    region: Option<ScreenRegion>,
    half: bool,
) -> Option<(u32, u32, Vec<u8>)> {
    let img = decode(bytes)?;
    let img = match region {
        Some(r) => crop(&img, r)?,
        None => img,
    };
    let img = if half { halve(&img) } else { img };
    let png = encode(&img)?;
    Some((img.width, img.height, png))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// PNG of a `w`×`h` image whose pixel (x, y) is `(x, y, x ^ y)`.
    pub(crate) fn gradient(w: u32, h: u32) -> Vec<u8> {
        let px: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8]))
            .collect();
        encode(&Rgb {
            width: w,
            height: h,
            px,
        })
        .unwrap()
    }

    #[test]
    fn half_size_round_trip() {
        let (w, h) = (8u32, 6u32);
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i % 251) as u8).collect();
        let png_bytes = encode(&Rgb {
            width: w,
            height: h,
            px: rgb,
        })
        .unwrap();
        let (hw, hh, out) = render(&png_bytes, None, true).unwrap();
        assert_eq!((hw, hh), (4, 3));
        let d = decode(&out).unwrap();
        assert_eq!((d.width, d.height, d.px.len()), (4, 3, 36));
    }

    #[test]
    fn crop_is_pixel_exact() {
        let png = gradient(40, 30);
        let r = ScreenRegion {
            x: 5,
            y: 7,
            width: 10,
            height: 4,
        };
        let (w, h, out) = render(&png, Some(r), false).unwrap();
        assert_eq!((w, h), (10, 4));
        let d = decode(&out).unwrap();
        assert_eq!((d.width, d.height), (10, 4));
        for y in 0..4u32 {
            for x in 0..10u32 {
                let i = ((y * 10 + x) * 3) as usize;
                let (sx, sy) = (x + 5, y + 7);
                assert_eq!(
                    &d.px[i..i + 3],
                    &[sx as u8, sy as u8, (sx ^ sy) as u8],
                    "pixel ({x}, {y})"
                );
            }
        }
        // The whole image and the last pixel are valid crops.
        let full = ScreenRegion {
            x: 0,
            y: 0,
            width: 40,
            height: 30,
        };
        assert_eq!(render(&png, Some(full), false).unwrap().0, 40);
        let last = ScreenRegion {
            x: 39,
            y: 29,
            width: 1,
            height: 1,
        };
        let d = decode(&render(&png, Some(last), false).unwrap().2).unwrap();
        assert_eq!(d.px, [39, 29, 39 ^ 29]);
        // Outside or empty: refused.
        for bad in [
            ScreenRegion {
                x: 31,
                y: 0,
                width: 10,
                height: 1,
            },
            ScreenRegion {
                x: 0,
                y: 0,
                width: 0,
                height: 1,
            },
            ScreenRegion {
                x: u32::MAX,
                y: 0,
                width: 2,
                height: 1,
            },
        ] {
            assert!(render(&png, Some(bad), false).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn crop_then_half() {
        let png = gradient(40, 30);
        let r = ScreenRegion {
            x: 4,
            y: 2,
            width: 6,
            height: 4,
        };
        let (w, h, out) = render(&png, Some(r), true).unwrap();
        assert_eq!((w, h), (3, 2));
        let d = decode(&out).unwrap();
        // Top-left output pixel: average of (4,2), (5,2), (4,3), (5,3).
        assert_eq!(d.px[0], 4); // (4+5+4+5)/4
        assert_eq!(d.px[1], 2); // (2+2+3+3)/4
    }
}
