//! EXIF/TIFF metadata extraction for orientation, timestamps, thumbnails, and Apple MakerNote.

use std::collections::HashMap;

pub const TAG_ORIENTATION: u16 = 0x0112;
pub const TAG_DATETIME: u16 = 0x0132;
pub const TAG_JPEG_INTERCHANGE_FORMAT: u16 = 0x0201;
pub const TAG_JPEG_INTERCHANGE_LENGTH: u16 = 0x0202;
pub const TAG_EXIF_IFD: u16 = 0x8769;
pub const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
pub const TAG_DATETIME_DIGITIZED: u16 = 0x9004;
pub const TAG_MAKERNOTE: u16 = 0x927C;

const APPLE_MAKERNOTE_PREFIX: &[u8] = b"Apple iOS\x00";
const APPLE_TAG_HDR_GAIN: u16 = 0x0021;
const APPLE_TAG_HDR_HEADROOM: u16 = 0x0030;

#[derive(Debug, Clone, Default)]
pub struct ExifInfo {
    pub orientation: Option<u32>,
    pub datetime_original: Option<String>,
    pub thumbnail: Option<Vec<u8>>,
    pub apple_hdr_gain: Option<f64>,
    pub apple_hdr_headroom: Option<f64>,
}

#[derive(Clone, Copy)]
struct IfdEntry {
    typ: u16,
    count: u32,
    raw: [u8; 4],
}

pub fn orientation_label(value: u32) -> String {
    match value {
        1 => "normal".into(),
        2 => "mirror-horizontal".into(),
        3 => "rotate-180".into(),
        4 => "mirror-vertical".into(),
        5 => "mirror-horizontal-rotate-270-cw".into(),
        6 => "rotate-90-cw".into(),
        7 => "mirror-horizontal-rotate-90-cw".into(),
        8 => "rotate-270-cw".into(),
        v => format!("unknown-{v}"),
    }
}

pub fn parse_exif(raw: &[u8]) -> Option<ExifInfo> {
    let tiff = locate_tiff(raw)?;
    if tiff.len() < 8 {
        return None;
    }
    let be = &tiff[..2] == b"MM";
    let magic = read_u16(tiff, 2, be)?;
    let ifd0_offset = read_u32(tiff, 4, be)? as usize;
    if magic != 42 || ifd0_offset < 8 || ifd0_offset >= tiff.len() {
        return None;
    }

    let (ifd0, next_ifd) = read_ifd(tiff, be, ifd0_offset);
    let mut orientation = read_int(ifd0.get(&TAG_ORIENTATION).copied(), be);
    if let Some(v) = orientation {
        if !(1..=8).contains(&v) {
            orientation = None;
        }
    }

    let dt_fallback = read_ascii(tiff, ifd0.get(&TAG_DATETIME).copied(), be);
    let mut dt_original = None;
    let mut apple_gain = None;
    let mut apple_headroom = None;

    if let Some(exif_off) = read_int(ifd0.get(&TAG_EXIF_IFD).copied(), be) {
        let exif_off = exif_off as usize;
        if (8..tiff.len()).contains(&exif_off) {
            let (exif_ifd, _) = read_ifd(tiff, be, exif_off);
            dt_original = read_ascii(tiff, exif_ifd.get(&TAG_DATETIME_ORIGINAL).copied(), be)
                .or_else(|| read_ascii(tiff, exif_ifd.get(&TAG_DATETIME_DIGITIZED).copied(), be));
            if let Some(mn) = read_bytes(tiff, exif_ifd.get(&TAG_MAKERNOTE).copied(), be) {
                let (g, h) = parse_apple_makernote(mn);
                apple_gain = g;
                apple_headroom = h;
            }
        }
    }

    let mut thumbnail = None;
    let next_ifd = next_ifd as usize;
    if (8..tiff.len()).contains(&next_ifd) {
        let (ifd1, _) = read_ifd(tiff, be, next_ifd);
        if let (Some(off), Some(len)) = (
            read_int(ifd1.get(&TAG_JPEG_INTERCHANGE_FORMAT).copied(), be),
            read_int(ifd1.get(&TAG_JPEG_INTERCHANGE_LENGTH).copied(), be),
        ) {
            let off = off as usize;
            let len = len as usize;
            if len >= 4 && off.checked_add(len).is_some_and(|end| end <= tiff.len()) {
                let cand = &tiff[off..off + len];
                if cand.starts_with(b"\xff\xd8\xff") {
                    thumbnail = Some(cand.to_vec());
                }
            }
        }
    }

    Some(ExifInfo {
        orientation,
        datetime_original: dt_original.or(dt_fallback),
        thumbnail,
        apple_hdr_gain: apple_gain,
        apple_hdr_headroom: apple_headroom,
    })
}

/// Maps Apple MakerNote tags 0x0021 (HDRGain) and 0x0030 (HDRHeadroom) to log2 stops.
pub fn apple_headroom_stops(maker33: f64, maker48: f64) -> f64 {
    let stops = if maker33 < 1.0 {
        if maker48 <= 0.01 {
            -20.0 * maker48 + 1.8
        } else {
            -0.101 * maker48 + 1.601
        }
    } else if maker48 <= 0.01 {
        -70.0 * maker48 + 2.3
    } else {
        -0.303 * maker48 + 1.603
    };
    stops.max(0.0)
}

fn locate_tiff(raw: &[u8]) -> Option<&[u8]> {
    if raw.len() >= 4 && (&raw[..4] == b"MM\x00*" || &raw[..4] == b"II*\x00") {
        return Some(raw);
    }
    if raw.len() >= 10
        && raw.starts_with(b"Exif\x00\x00")
        && (&raw[6..10] == b"MM\x00*" || &raw[6..10] == b"II*\x00")
    {
        return Some(&raw[6..]);
    }
    let window = &raw[..raw.len().min(32)];
    for sig in [b"MM\x00*", b"II*\x00"] {
        if let Some(pos) = crate::reader::find_bytes(window, sig) {
            return Some(&raw[pos..]);
        }
    }
    None
}

fn read_ifd(buf: &[u8], be: bool, offset: usize) -> (HashMap<u16, IfdEntry>, u32) {
    let Some(count) = read_u16(buf, offset, be) else {
        return (HashMap::new(), 0);
    };
    let mut entries = HashMap::new();
    let mut pos = offset + 2;
    for _ in 0..count.min(256) {
        if pos + 12 > buf.len() {
            break;
        }
        let Some(tag) = read_u16(buf, pos, be) else {
            break;
        };
        let Some(typ) = read_u16(buf, pos + 2, be) else {
            break;
        };
        let Some(cnt) = read_u32(buf, pos + 4, be) else {
            break;
        };
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&buf[pos + 8..pos + 12]);
        entries.insert(
            tag,
            IfdEntry {
                typ,
                count: cnt,
                raw,
            },
        );
        pos += 12;
    }
    let next_ifd = read_u32(buf, pos, be).unwrap_or(0);
    (entries, next_ifd)
}

fn read_int(entry: Option<IfdEntry>, be: bool) -> Option<u32> {
    let e = entry?;
    if e.count < 1 {
        return None;
    }
    match e.typ {
        3 => Some(if be {
            u16::from_be_bytes([e.raw[0], e.raw[1]]) as u32
        } else {
            u16::from_le_bytes([e.raw[0], e.raw[1]]) as u32
        }),
        4 => Some(if be {
            u32::from_be_bytes(e.raw)
        } else {
            u32::from_le_bytes(e.raw)
        }),
        _ => None,
    }
}

fn read_bytes(buf: &[u8], entry: Option<IfdEntry>, be: bool) -> Option<&[u8]> {
    let e = entry?;
    let cnt = e.count as usize;
    if cnt == 0 {
        return None;
    }
    if cnt <= 4 {
        return None; // Inline slice has no stable &'a [u8] borrow into buf; handled via caller if needed.
    }
    let off = if be {
        u32::from_be_bytes(e.raw)
    } else {
        u32::from_le_bytes(e.raw)
    } as usize;
    buf.get(off..off.checked_add(cnt)?)
}

fn read_ascii(buf: &[u8], entry: Option<IfdEntry>, be: bool) -> Option<String> {
    let e = entry?;
    let cnt = e.count as usize;
    if cnt == 0 {
        return None;
    }
    let raw = if cnt <= 4 {
        &e.raw[..cnt]
    } else {
        read_bytes(buf, Some(e), be)?
    };
    let head = raw.split(|&b| b == 0).next().unwrap_or(raw);
    let text = String::from_utf8_lossy(head).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn parse_apple_makernote(mn: &[u8]) -> (Option<f64>, Option<f64>) {
    if !mn.starts_with(APPLE_MAKERNOTE_PREFIX) || mn.len() < 16 {
        return (None, None);
    }
    let bo = &mn[12..14];
    if bo != b"MM" && bo != b"II" {
        return (None, None);
    }
    let be = bo == b"MM";
    let (entries, _) = read_ifd(mn, be, 14);
    let gain = read_srational(mn, entries.get(&APPLE_TAG_HDR_GAIN).copied(), be);
    let headroom = read_srational(mn, entries.get(&APPLE_TAG_HDR_HEADROOM).copied(), be);
    (gain, headroom)
}

fn read_srational(buf: &[u8], entry: Option<IfdEntry>, be: bool) -> Option<f64> {
    let e = entry?;
    if !matches!(e.typ, 5 | 10) || e.count < 1 {
        return None;
    }
    let off = if be {
        u32::from_be_bytes(e.raw)
    } else {
        u32::from_le_bytes(e.raw)
    } as usize;
    let slice = buf.get(off..off.checked_add(8)?)?;
    if e.typ == 10 {
        let num = if be {
            i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
        } else {
            i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
        };
        let den = if be {
            i32::from_be_bytes([slice[4], slice[5], slice[6], slice[7]])
        } else {
            i32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]])
        };
        (den != 0).then_some(num as f64 / den as f64)
    } else {
        let num = read_u32(slice, 0, be)?;
        let den = read_u32(slice, 4, be)?;
        (den != 0).then_some(num as f64 / den as f64)
    }
}

pub fn read_u16(buf: &[u8], off: usize, be: bool) -> Option<u16> {
    let s = buf.get(off..off.checked_add(2)?)?;
    Some(if be {
        u16::from_be_bytes([s[0], s[1]])
    } else {
        u16::from_le_bytes([s[0], s[1]])
    })
}

pub fn read_u32(buf: &[u8], off: usize, be: bool) -> Option<u32> {
    let s = buf.get(off..off.checked_add(4)?)?;
    Some(if be {
        u32::from_be_bytes([s[0], s[1], s[2], s[3]])
    } else {
        u32::from_le_bytes([s[0], s[1], s[2], s[3]])
    })
}

pub fn read_u64(buf: &[u8], off: usize) -> Option<u64> {
    let s = buf.get(off..off.checked_add(8)?)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_entry(buf: &mut Vec<u8>, tag: u16, typ: u16, count: u32, val: [u8; 4], be: bool) {
        buf.extend_from_slice(
            &(if be {
                tag.to_be_bytes()
            } else {
                tag.to_le_bytes()
            }),
        );
        buf.extend_from_slice(
            &(if be {
                typ.to_be_bytes()
            } else {
                typ.to_le_bytes()
            }),
        );
        buf.extend_from_slice(
            &(if be {
                count.to_be_bytes()
            } else {
                count.to_le_bytes()
            }),
        );
        buf.extend_from_slice(&val);
    }

    #[test]
    fn apple_headroom_curve_covers_all_branches_and_clamps_zero() {
        assert!((apple_headroom_stops(0.5, 0.005) - 1.7).abs() < 1e-9);
        assert!((apple_headroom_stops(0.5, 1.0) - 1.5).abs() < 1e-9);
        assert!((apple_headroom_stops(1.5, 0.005) - 1.95).abs() < 1e-9);
        assert!((apple_headroom_stops(1.5, 1.0) - 1.3).abs() < 1e-9);
        assert_eq!(apple_headroom_stops(1.5, 100.0), 0.0);
    }

    #[test]
    fn parse_exif_supports_endianness_makernote_and_ifd1_thumbnail() {
        for be in [true, false] {
            let mut tiff = Vec::new();
            tiff.extend_from_slice(if be { b"MM\x00*" } else { b"II*\x00" });
            let u32b = |v: u32| if be { v.to_be_bytes() } else { v.to_le_bytes() };
            let u16b = |v: u16| if be { v.to_be_bytes() } else { v.to_le_bytes() };
            let mut mn = APPLE_MAKERNOTE_PREFIX.to_vec();
            mn.extend_from_slice(&[0, 0]);
            mn.extend_from_slice(if be { b"MM" } else { b"II" });
            // MakerNote IFD starts at offset 14: 2 entries -> 2 + 24 + 4 = 30 bytes, data at 44.
            mn.extend_from_slice(&u16b(2));
            push_entry(&mut mn, APPLE_TAG_HDR_GAIN, 10, 1, u32b(44), be);
            push_entry(&mut mn, APPLE_TAG_HDR_HEADROOM, 10, 1, u32b(52), be);
            mn.extend_from_slice(&u32b(0));
            mn.extend_from_slice(&u32b(1)); // gain = 1/2
            mn.extend_from_slice(&u32b(2));
            mn.extend_from_slice(&u32b(1)); // headroom = 1/100
            mn.extend_from_slice(&u32b(100));

            let dt = b"2026:12:26 10:00:00\x00";
            let thumb = b"\xff\xd8\xff\xd9";

            // IFD0 at 8: 2 entries (Orientation=6, ExifIFD) -> size 2+24+4=30 -> ends at 38.
            tiff.extend_from_slice(&u32b(8));
            let exif_off = 38u32;
            let ifd1_off = exif_off + 2 + 24 + 4;
            let dt_off = ifd1_off + 2 + 24 + 4;
            let mn_off = dt_off + dt.len() as u32;
            let thumb_off = mn_off + mn.len() as u32;

            tiff.extend_from_slice(&u16b(2));
            let orient_raw = if be { [0, 6, 0, 0] } else { [6, 0, 0, 0] };
            push_entry(&mut tiff, TAG_ORIENTATION, 3, 1, orient_raw, be);
            push_entry(&mut tiff, TAG_EXIF_IFD, 4, 1, u32b(exif_off), be);
            tiff.extend_from_slice(&u32b(ifd1_off));

            tiff.extend_from_slice(&u16b(2));
            push_entry(
                &mut tiff,
                TAG_DATETIME_ORIGINAL,
                2,
                dt.len() as u32,
                u32b(dt_off),
                be,
            );
            push_entry(
                &mut tiff,
                TAG_MAKERNOTE,
                7,
                mn.len() as u32,
                u32b(mn_off),
                be,
            );
            tiff.extend_from_slice(&u32b(0));

            tiff.extend_from_slice(&u16b(2));
            push_entry(
                &mut tiff,
                TAG_JPEG_INTERCHANGE_FORMAT,
                4,
                1,
                u32b(thumb_off),
                be,
            );
            push_entry(
                &mut tiff,
                TAG_JPEG_INTERCHANGE_LENGTH,
                4,
                1,
                u32b(thumb.len() as u32),
                be,
            );
            tiff.extend_from_slice(&u32b(0));

            tiff.extend_from_slice(dt);
            tiff.extend_from_slice(&mn);
            tiff.extend_from_slice(thumb);

            let info = parse_exif(&tiff).unwrap();
            assert_eq!(info.orientation, Some(6));
            assert_eq!(
                info.datetime_original.as_deref(),
                Some("2026:12:26 10:00:00")
            );
            assert_eq!(info.thumbnail.as_deref(), Some(thumb.as_slice()));
            assert_eq!(info.apple_hdr_gain, Some(0.5));
            assert_eq!(info.apple_hdr_headroom, Some(0.01));
        }

        // Out-of-range orientation (9) is ignored.
        let mut bad = b"MM\x00*\x00\x00\x00\x08\x00\x01".to_vec();
        push_entry(&mut bad, TAG_ORIENTATION, 3, 1, [0, 9, 0, 0], true);
        bad.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(parse_exif(&bad).unwrap().orientation, None);
    }
}
