//! JPEG marker-stream walking, MPF index parsing, and XMP reassembly.

use std::fmt;

use crate::exif::{self, read_u16, read_u32};
use crate::reader::FileWindow;

pub const SOI: u8 = 0xD8;
pub const EOI: u8 = 0xD9;
pub const SOS: u8 = 0xDA;
pub const APP1: u8 = 0xE1;
pub const APP2: u8 = 0xE2;

pub const EXIF_ID: &[u8] = b"Exif\x00\x00";
pub const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\x00";
pub const XMP_EXT_ID: &[u8] = b"http://ns.adobe.com/xmp/extension/\x00";
pub const MPF_ID: &[u8] = b"MPF\x00";

const MP_TYPE_MASK: u32 = 0x00FF_FFFF;
const MAX_SCAN_IMAGES: usize = 8;
const MAX_EXTENDED_XMP: usize = 1 << 24;
const MAX_EXTENDED_XMP_GUIDS: usize = 8;

pub fn is_standalone(marker: u8) -> bool {
    marker == 0x01 || marker == SOI || marker == EOI || (0xD0..=0xD7).contains(&marker)
}

pub fn is_sof(marker: u8) -> bool {
    matches!(marker, 0xC0..=0xC3)
}

pub fn is_mp_non_gainmap(mp_type: u32) -> bool {
    matches!(
        mp_type,
        0x010001 | 0x010002 | 0x020001 | 0x020002 | 0x020003
    )
}

#[derive(Debug, Clone)]
pub struct JpegError(pub String);

impl fmt::Display for JpegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JpegError {}

impl From<crate::reader::FileError> for JpegError {
    fn from(err: crate::reader::FileError) -> Self {
        Self(err.0)
    }
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub marker: u8,
    pub offset: u64,
    pub payload: Vec<u8>,
}

impl Segment {
    pub fn payload_offset(&self) -> u64 {
        self.offset + 4
    }
}

#[derive(Debug, Clone)]
pub struct MpfImage {
    pub index: usize,
    pub attribute: u32,
    pub size: u32,
    pub data_offset: u32,
    pub offset: u64,
}

impl MpfImage {
    pub fn mp_type(&self) -> u32 {
        self.attribute & MP_TYPE_MASK
    }

    pub fn could_be_gain_map(&self) -> bool {
        self.index > 0 && !is_mp_non_gainmap(self.mp_type())
    }
}

#[derive(Debug, Clone)]
pub struct MpfIndex {
    pub offset: u64,
    pub big_endian: bool,
    pub count: u32,
    pub images: Vec<MpfImage>,
}

impl MpfIndex {
    pub fn gain_map_candidates(&self) -> Vec<&MpfImage> {
        self.images
            .iter()
            .filter(|i| i.could_be_gain_map())
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct XmpPacket {
    pub text: String,
    pub offset: u64,
    pub extended: bool,
}

#[derive(Debug, Clone)]
pub struct JpegImage {
    pub index: usize,
    pub offset: u64,
    pub segments: Vec<Segment>,
}

impl JpegImage {
    pub fn app_segments(&self, marker: u8, identifier: &[u8]) -> Vec<&Segment> {
        self.segments
            .iter()
            .filter(|s| s.marker == marker && s.payload.starts_with(identifier))
            .collect()
    }
}

pub fn is_jpeg(head: &[u8]) -> bool {
    head.starts_with(b"\xff\xd8\xff")
}

pub fn read_segments(win: &mut FileWindow, start: u64) -> Result<Vec<Segment>, JpegError> {
    if win.read_at(start, 2)? != b"\xff\xd8" {
        return Err(JpegError(format!("no SOI marker at offset {start}")));
    }
    let mut segments = Vec::new();
    let mut pos = start + 2;
    while pos + 1 < win.size {
        let lead = win.read_at(pos, 2)?;
        if lead.len() < 2 {
            return Err(JpegError(format!("truncated at offset {pos}")));
        }
        if lead[0] != 0xFF {
            return Err(JpegError(format!(
                "expected a marker at offset {pos}, found 0x{:02x}",
                lead[0]
            )));
        }
        let marker = lead[1];
        if marker == 0xFF {
            pos += 1;
            continue;
        }
        if is_standalone(marker) {
            segments.push(Segment {
                marker,
                offset: pos,
                payload: Vec::new(),
            });
            pos += 2;
            continue;
        }
        let raw = win.read_at(pos + 2, 2)?;
        if raw.len() < 2 {
            return Err(JpegError(format!(
                "truncated segment length at offset {pos}"
            )));
        }
        let length = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        if length < 2 {
            return Err(JpegError(format!(
                "bad segment length {length} at offset {pos}"
            )));
        }
        let payload = win.read_at(pos + 4, length - 2)?;
        segments.push(Segment {
            marker,
            offset: pos,
            payload,
        });
        if marker == SOS {
            return Ok(segments);
        }
        pos += 2 + length as u64;
    }
    Err(JpegError("marker stream ended before SOS".into()))
}

pub fn walk(win: &mut FileWindow) -> Result<Vec<JpegImage>, JpegError> {
    let primary = JpegImage {
        index: 0,
        offset: 0,
        segments: read_segments(win, 0)?,
    };
    let offsets = secondary_offsets(win, &primary)?;
    let mut images = vec![primary];
    for (idx, off) in offsets.into_iter().enumerate() {
        match read_segments(win, off) {
            Ok(segs) => images.push(JpegImage {
                index: idx + 1,
                offset: off,
                segments: segs,
            }),
            Err(_) => break,
        }
    }
    Ok(images)
}

fn secondary_offsets(win: &mut FileWindow, primary: &JpegImage) -> Result<Vec<u64>, JpegError> {
    if let Some(index) = find_mpf(primary) {
        if index.images.len() > 1 {
            return Ok(index
                .images
                .iter()
                .skip(1)
                .map(|i| i.offset)
                .filter(|&o| o > 0 && o < win.size)
                .collect());
        }
    }
    let Some(sos) = primary.segments.iter().find(|s| s.marker == SOS) else {
        return Ok(Vec::new());
    };
    let mut offsets = Vec::new();
    let mut pos = sos.offset;
    while offsets.len() < MAX_SCAN_IMAGES {
        let Some(hit) = win.find(b"\xff\xd8\xff", pos + 2, None)? else {
            break;
        };
        offsets.push(hit);
        pos = hit;
    }
    Ok(offsets)
}

pub fn find_mpf(image: &JpegImage) -> Option<MpfIndex> {
    for seg in image.app_segments(APP2, MPF_ID) {
        if let Some(parsed) = parse_mpf(&seg.payload, seg.payload_offset()) {
            return Some(parsed);
        }
    }
    None
}

pub fn parse_mpf(payload: &[u8], payload_offset: u64) -> Option<MpfIndex> {
    let body = payload.get(MPF_ID.len()..)?;
    if body.len() < 8 || (&body[..2] != b"MM" && &body[..2] != b"II") {
        return None;
    }
    let be = &body[..2] == b"MM";
    let base = payload_offset + MPF_ID.len() as u64;
    let magic = read_u16(body, 2, be)?;
    if magic != 42 {
        return None;
    }
    let ifd_offset = read_u32(body, 4, be)? as usize;
    let entry_count = read_u16(body, ifd_offset, be)? as usize;

    let mut count = 0u32;
    let mut images = Vec::new();
    for i in 0..entry_count {
        let start = ifd_offset.checked_add(2)?.checked_add(i * 12)?;
        let entry = body.get(start..start + 12)?;
        let tag = read_u16(entry, 0, be)?;
        let value_count = read_u32(entry, 4, be)?;
        let value = read_u32(entry, 8, be)?;
        if tag == 0xB001 {
            count = value;
        } else if tag == 0xB002 {
            images = parse_mp_entries(body, be, value as usize, value_count as usize, base);
        }
    }
    if count == 0 && images.is_empty() {
        return None;
    }
    Some(MpfIndex {
        offset: base,
        big_endian: be,
        count: if count != 0 {
            count
        } else {
            images.len() as u32
        },
        images,
    })
}

fn parse_mp_entries(
    body: &[u8],
    be: bool,
    offset: usize,
    byte_count: usize,
    base: u64,
) -> Vec<MpfImage> {
    let mut entries = Vec::new();
    for i in 0..(byte_count / 16) {
        let Some(start) = offset.checked_add(i * 16) else {
            break;
        };
        let Some(raw) = body.get(start..start + 16) else {
            break;
        };
        let (Some(attribute), Some(size), Some(data_offset)) = (
            read_u32(raw, 0, be),
            read_u32(raw, 4, be),
            read_u32(raw, 8, be),
        ) else {
            break;
        };
        let absolute = if data_offset == 0 {
            0
        } else {
            base + data_offset as u64
        };
        entries.push(MpfImage {
            index: i,
            attribute,
            size,
            data_offset,
            offset: absolute,
        });
    }
    entries
}

pub fn collect_xmp(image: &JpegImage) -> Vec<XmpPacket> {
    let mut packets: Vec<XmpPacket> = image
        .app_segments(APP1, XMP_ID)
        .into_iter()
        .map(|s| XmpPacket {
            text: decode_cstr(&s.payload[XMP_ID.len()..]),
            offset: s.payload_offset(),
            extended: false,
        })
        .collect();
    packets.extend(reassemble_extended(image));
    packets
}

fn reassemble_extended(image: &JpegImage) -> Vec<XmpPacket> {
    let mut items: Vec<([u8; 32], u64, Vec<u8>)> = Vec::new();
    let mut total_allocated = 0usize;
    for seg in image.app_segments(APP1, XMP_EXT_ID) {
        let rest = &seg.payload[XMP_EXT_ID.len()..];
        if rest.len() < 40 {
            continue;
        }
        let mut guid = [0u8; 32];
        guid.copy_from_slice(&rest[..32]);
        let total = u32::from_be_bytes([rest[32], rest[33], rest[34], rest[35]]) as usize;
        let offset = u32::from_be_bytes([rest[36], rest[37], rest[38], rest[39]]) as usize;
        if total == 0 || total > MAX_EXTENDED_XMP {
            continue;
        }
        let chunk = &rest[40..];
        let pos = match items.iter().position(|(g, _, _)| g == &guid) {
            Some(idx) => idx,
            None => {
                if items.len() >= MAX_EXTENDED_XMP_GUIDS {
                    continue;
                }
                let Some(next_total) = total_allocated.checked_add(total) else {
                    continue;
                };
                if next_total > MAX_EXTENDED_XMP {
                    continue;
                }
                total_allocated = next_total;
                items.push((guid, seg.payload_offset(), vec![0u8; total]));
                items.len() - 1
            }
        };
        let buf = &mut items[pos].2;
        if offset
            .checked_add(chunk.len())
            .is_some_and(|end| end <= buf.len())
        {
            buf[offset..offset + chunk.len()].copy_from_slice(chunk);
        }
    }
    items
        .into_iter()
        .map(|(_, offset, buf)| XmpPacket {
            text: decode_cstr(&buf),
            offset,
            extended: true,
        })
        .collect()
}

fn decode_cstr(raw: &[u8]) -> String {
    let head = raw.split(|&b| b == 0).next().unwrap_or(raw);
    String::from_utf8_lossy(head).into_owned()
}

pub fn image_dimensions(image: &JpegImage) -> Option<(u32, u32)> {
    for seg in &image.segments {
        if is_sof(seg.marker) && seg.payload.len() >= 5 {
            let height = u16::from_be_bytes([seg.payload[1], seg.payload[2]]) as u32;
            let width = u16::from_be_bytes([seg.payload[3], seg.payload[4]]) as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
    }
    None
}

pub fn read_exif(image: &JpegImage) -> Option<exif::ExifInfo> {
    for seg in image.app_segments(APP1, EXIF_ID) {
        if let Some(info) = exif::parse_exif(&seg.payload[EXIF_ID.len()..]) {
            return Some(info);
        }
    }
    None
}

pub fn entropy_offset(image: &JpegImage) -> Option<u64> {
    image
        .segments
        .iter()
        .rev()
        .find(|s| s.marker == SOS)
        .map(|s| s.offset + 4 + s.payload.len() as u64)
}

pub fn build_app_segment(marker: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
    let length = payload.len() + 2;
    if length > 0xFFFF {
        return Err(format!(
            "JPEG segment payload too large ({} bytes)",
            payload.len()
        ));
    }
    let mut out = Vec::with_capacity(2 + length);
    out.push(0xFF);
    out.push(marker);
    out.extend_from_slice(&(length as u16).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn build_mpf_app2(entries: &[(u32, u32, u32)], big_endian: bool) -> Result<Vec<u8>, String> {
    let push16 = |out: &mut Vec<u8>, v: u16| {
        if big_endian {
            out.extend_from_slice(&v.to_be_bytes());
        } else {
            out.extend_from_slice(&v.to_le_bytes());
        }
    };
    let push32 = |out: &mut Vec<u8>, v: u32| {
        if big_endian {
            out.extend_from_slice(&v.to_be_bytes());
        } else {
            out.extend_from_slice(&v.to_le_bytes());
        }
    };
    let mut payload = Vec::with_capacity(MPF_ID.len() + 8 + 42 + entries.len() * 16);
    payload.extend_from_slice(MPF_ID);
    payload.extend_from_slice(if big_endian { b"MM" } else { b"II" });
    push16(&mut payload, 42);
    push32(&mut payload, 8);

    let ifd_size = 2u32 + 3 * 12 + 4;
    let mp_entry_array_offset = 8 + ifd_size;

    push16(&mut payload, 3);
    push16(&mut payload, 0xB000);
    push16(&mut payload, 7);
    push32(&mut payload, 4);
    payload.extend_from_slice(b"0100");

    push16(&mut payload, 0xB001);
    push16(&mut payload, 4);
    push32(&mut payload, 1);
    push32(&mut payload, entries.len() as u32);

    push16(&mut payload, 0xB002);
    push16(&mut payload, 7);
    push32(&mut payload, (entries.len() * 16) as u32);
    push32(&mut payload, mp_entry_array_offset);

    push32(&mut payload, 0);
    for &(attribute, size, data_offset) in entries {
        push32(&mut payload, attribute);
        push32(&mut payload, size);
        push32(&mut payload, data_offset);
        push16(&mut payload, 0);
        push16(&mut payload, 0);
    }
    build_app_segment(APP2, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpf_round_trips_both_big_and_little_endian() {
        for big_endian in [true, false] {
            let seg = build_mpf_app2(&[(0x0003_0000, 1000, 0), (0, 250, 900)], big_endian).unwrap();
            let parsed = parse_mpf(&seg[4..], 10).unwrap();
            assert_eq!(parsed.big_endian, big_endian);
            assert_eq!(parsed.count, 2);
            assert_eq!(parsed.images.len(), 2);
            assert_eq!(parsed.images[1].size, 250);
            assert_eq!(parsed.images[1].offset, 14 + 900);
            assert_eq!(parsed.gain_map_candidates().len(), 1);
        }
        assert!(is_mp_non_gainmap(0x010001));
        assert!(!is_mp_non_gainmap(0));
    }

    #[test]
    fn extended_xmp_reassembles_out_of_order_and_rejects_oversized_or_oob() {
        let guid = *b"0123456789ABCDEF0123456789ABCDEF";
        let part_a = b"<x>";
        let part_b = b"</x>";
        let total = (part_a.len() + part_b.len()) as u32;

        let make_seg = |off: u32, tot: u32, body: &[u8]| {
            let mut payload = XMP_EXT_ID.to_vec();
            payload.extend_from_slice(&guid);
            payload.extend_from_slice(&tot.to_be_bytes());
            payload.extend_from_slice(&off.to_be_bytes());
            payload.extend_from_slice(body);
            Segment {
                marker: APP1,
                offset: 0,
                payload,
            }
        };

        let img = JpegImage {
            index: 0,
            offset: 0,
            segments: vec![
                make_seg(part_a.len() as u32, total, part_b),
                make_seg(0, total, part_a),
                make_seg(100, total, b"oob"),
                make_seg(0, (MAX_EXTENDED_XMP + 1) as u32, b"big"),
            ],
        };
        let pkts = collect_xmp(&img);
        assert_eq!(pkts.len(), 1);
        assert!(pkts[0].extended);
        assert_eq!(pkts[0].text, "<x></x>");

        // Aggregate extended-XMP budget prevents unbounded RAM across distinct GUIDs.
        let make_guid_seg = |tag: u8, tot: u32| {
            let mut payload = XMP_EXT_ID.to_vec();
            payload.extend_from_slice(&[tag; 32]);
            payload.extend_from_slice(&tot.to_be_bytes());
            payload.extend_from_slice(&0u32.to_be_bytes());
            payload.extend_from_slice(b"<x/>");
            Segment {
                marker: APP1,
                offset: 0,
                payload,
            }
        };
        let multi = JpegImage {
            index: 0,
            offset: 0,
            segments: vec![
                make_guid_seg(b'A', MAX_EXTENDED_XMP as u32),
                make_guid_seg(b'B', 16),
            ],
        };
        assert_eq!(collect_xmp(&multi).len(), 1);
    }

    #[test]
    fn read_segments_handles_fill_bytes_and_rejects_malformed_streams() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = [0xFF, 0xD8, 0xFF, 0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9];
        std::fs::write(tmp.path(), data).unwrap();
        let mut win = FileWindow::open(tmp.path()).unwrap();
        let segs = read_segments(&mut win, 0).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].marker, SOS);

        // Segment length < 2 rejected.
        std::fs::write(tmp.path(), [0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x01]).unwrap();
        let mut win = FileWindow::open(tmp.path()).unwrap();
        assert!(read_segments(&mut win, 0).is_err());

        // Oversized APP segment payload rejected.
        assert!(build_app_segment(APP2, &vec![0u8; 0xFFFE]).is_err());
    }
}
