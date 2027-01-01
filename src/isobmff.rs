//! ISOBMFF box walking and metadata parsing for HEIC and AVIF.

use std::collections::{HashMap, HashSet};

use crate::exif::{self, read_u16, read_u32, read_u64};
use crate::reader::{FileError, FileWindow};

pub const MAX_PAYLOAD: usize = 1 << 20;
pub const APPLE_GAIN_MAP_AUX: &str = "urn:com:apple:photo:2020:aux:hdrgainmap";
pub const TMAP_ITEM_TYPE: &str = "tmap";
pub const IMAGE_BRANDS: &[&str] = &[
    "heic", "heix", "hevc", "hevx", "mif1", "msf1", "avif", "avis", "heim", "heis", "tmap",
];

fn is_plain_container(t: &str) -> bool {
    matches!(t, "iprp" | "ipco" | "grpl" | "dinf" | "sinf" | "ipro")
}

#[derive(Debug, Clone)]
pub struct IsoBox {
    pub box_type: String,
    pub offset: u64,
    pub size: u64,
    pub header_size: u64,
    pub payload: Vec<u8>,
    pub truncated: bool,
}

impl IsoBox {
    pub fn body_offset(&self) -> u64 {
        self.offset + self.header_size
    }
}

#[derive(Debug, Clone)]
pub struct ItemInfo {
    pub item_id: u32,
    pub item_type: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct ItemReference {
    pub ref_type: String,
    pub from_id: u32,
    pub to_ids: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct IlocExtent {
    pub index: u64,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct IlocItem {
    pub item_id: u32,
    pub construction_method: u16,
    pub data_ref_index: u16,
    pub base_offset: u64,
    pub extents: Vec<IlocExtent>,
}

#[derive(Debug, Clone)]
pub struct IlocBox {
    pub version: u8,
    pub offset_size: u8,
    pub length_size: u8,
    pub base_offset_size: u8,
    pub index_size: u8,
    pub items: Vec<IlocItem>,
}

impl IlocBox {
    pub fn get(&self, item_id: u32) -> Option<&IlocItem> {
        self.items.iter().find(|i| i.item_id == item_id)
    }
}

#[derive(Debug, Clone)]
pub struct MetaBox {
    pub offset: u64,
    pub primary_item: Option<u32>,
    pub items: Vec<ItemInfo>,
    pub references: Vec<ItemReference>,
    pub aux_types: Vec<String>,
    pub aux_type_items: HashMap<String, Vec<u32>>,
    pub item_dimensions: HashMap<u32, (u32, u32)>,
    pub item_rotations: HashMap<u32, u32>,
    pub item_mirrors: HashMap<u32, u32>,
    pub iloc: Option<IlocBox>,
    pub idat_offset: Option<u64>,
    pub idat_size: u64,
    pub ipco_types: Vec<String>,
    pub ipma_associations: HashMap<u32, Vec<u32>>,
    pub group_ids: Vec<u32>,
}

impl MetaBox {
    pub fn items_of_type(&self, item_type: &str) -> Vec<&ItemInfo> {
        self.items
            .iter()
            .filter(|i| i.item_type == item_type)
            .collect()
    }

    pub fn references_from(&self, item_id: u32, ref_type: &str) -> Vec<u32> {
        self.references
            .iter()
            .filter(|r| r.from_id == item_id && r.ref_type == ref_type)
            .flat_map(|r| r.to_ids.iter().copied())
            .collect()
    }

    pub fn references_to(&self, item_id: u32, ref_type: &str) -> Vec<u32> {
        self.references
            .iter()
            .filter(|r| r.ref_type == ref_type && r.to_ids.contains(&item_id))
            .map(|r| r.from_id)
            .collect()
    }

    pub fn items_with_aux_type(&self, aux_type: &str) -> &[u32] {
        self.aux_type_items
            .get(aux_type)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

pub fn is_ftyp(head: &[u8]) -> bool {
    head.len() >= 12 && &head[4..8] == b"ftyp"
}

pub fn has_image_brand(brands: &[String]) -> bool {
    brands.iter().any(|b| IMAGE_BRANDS.contains(&b.as_str()))
}

pub fn is_isobmff(head: &[u8]) -> bool {
    if !is_ftyp(head) {
        return false;
    }
    let raw_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let ftyp_end = if raw_size == 0 {
        head.len()
    } else if raw_size < 12 {
        return false;
    } else {
        raw_size.min(head.len())
    };
    if IMAGE_BRANDS.iter().any(|b| b.as_bytes() == &head[8..12]) {
        return true;
    }
    if ftyp_end < 16 {
        return false;
    }
    let mut pos = 16;
    while pos + 4 <= ftyp_end {
        if IMAGE_BRANDS
            .iter()
            .any(|b| b.as_bytes() == &head[pos..pos + 4])
        {
            return true;
        }
        pos += 4;
    }
    false
}

pub fn brands(win: &mut FileWindow) -> Result<Vec<String>, FileError> {
    for b in iter_boxes(win, 0, win.size)? {
        if b.box_type != "ftyp" {
            continue;
        }
        let body = &b.payload;
        let mut found = Vec::new();
        if body.len() >= 4 {
            let major = fourcc(&body[0..4]);
            if !major.is_empty() {
                found.push(major);
            }
        }
        let mut pos = 8;
        while pos + 4 <= body.len() {
            let br = fourcc(&body[pos..pos + 4]);
            if !br.is_empty() {
                found.push(br);
            }
            pos += 4;
        }
        return Ok(found);
    }
    Ok(Vec::new())
}

pub fn iter_boxes(win: &mut FileWindow, start: u64, end: u64) -> Result<Vec<IsoBox>, FileError> {
    let mut boxes = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let header = win.read_at(pos, 16)?;
        if header.len() < 8 {
            break;
        }
        let mut size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let box_type = fourcc(&header[4..8]);
        let mut header_size = 8u64;
        if size == 1 {
            if header.len() < 16 {
                break;
            }
            size = read_u64(&header, 8).unwrap_or(0);
            header_size = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header_size || pos.checked_add(size).is_none_or(|box_end| box_end > end) {
            break;
        }
        let body_length = size - header_size;
        let truncated = body_length > MAX_PAYLOAD as u64;
        let payload = if truncated {
            Vec::new()
        } else {
            win.read_at(pos + header_size, body_length as usize)?
        };
        boxes.push(IsoBox {
            box_type,
            offset: pos,
            size,
            header_size,
            payload,
            truncated,
        });
        let Some(next) = pos.checked_add(size) else {
            break;
        };
        pos = next;
    }
    Ok(boxes)
}

pub fn walk(
    win: &mut FileWindow,
    start: u64,
    end: u64,
    depth: usize,
) -> Result<Vec<IsoBox>, FileError> {
    let mut out = Vec::new();
    for b in iter_boxes(win, start, end)? {
        let child_start = children_start(win, &b)?;
        let box_end = b.offset + b.size;
        out.push(b);
        if let Some(cs) = child_start {
            if depth < 8 {
                out.extend(walk(win, cs, box_end, depth + 1)?);
            }
        }
    }
    Ok(out)
}

pub fn children_start(win: &mut FileWindow, b: &IsoBox) -> Result<Option<u64>, FileError> {
    if is_plain_container(&b.box_type) {
        return Ok(Some(b.body_offset()));
    }
    if b.box_type != "meta" {
        return Ok(None);
    }
    let box_end = b.offset + b.size;
    // Some writers emit `meta` as a plain box without version/flags bytes.
    for skip in [4u64, 0u64] {
        let start = b.body_offset() + skip;
        if looks_like_box(win, start, box_end)? {
            return Ok(Some(start));
        }
    }
    Ok(Some(b.body_offset() + 4))
}

fn looks_like_box(win: &mut FileWindow, offset: u64, end: u64) -> Result<bool, FileError> {
    let header = win.read_at(offset, 8)?;
    if header.len() < 8 {
        return Ok(false);
    }
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
    if size == 0 || size == 1 {
        return Ok(true);
    }
    Ok(size >= 8
        && offset.checked_add(size).is_some_and(|e| e <= end)
        && !fourcc(&header[4..8]).is_empty())
}

pub fn read_meta(win: &mut FileWindow) -> Result<Option<MetaBox>, FileError> {
    let top = iter_boxes(win, 0, win.size)?;
    let Some(meta) = top.into_iter().find(|b| b.box_type == "meta") else {
        return Ok(None);
    };
    let Some(start) = children_start(win, &meta)? else {
        return Ok(None);
    };
    let end = meta.offset + meta.size;

    let mut primary = None;
    let mut items = Vec::new();
    let mut references = Vec::new();
    let mut aux_types = Vec::new();
    let mut properties = Vec::new();
    let mut ipma_order: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut associations: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut iloc = None;
    let mut idat_offset = None;
    let mut idat_size = 0u64;
    let mut group_ids = Vec::new();

    for b in walk(win, start, end, 1)? {
        match b.box_type.as_str() {
            "pitm" => primary = parse_pitm(&b.payload),
            "iinf" => items = parse_iinf(&b.payload),
            "iref" => references = parse_iref(&b.payload),
            "grpl" => {
                for g in iter_boxes(win, b.body_offset(), b.offset + b.size)? {
                    if g.size.saturating_sub(g.header_size) >= 8 {
                        let hdr = win.read_at(g.body_offset(), 8)?;
                        if let Some(gid) = read_u32(&hdr, 4, true) {
                            group_ids.push(gid);
                        }
                    }
                }
            }
            "auxC" => {
                let aux = parse_auxc(&b.payload);
                if !aux.is_empty() {
                    aux_types.push(aux);
                }
            }
            "ipco" => {
                // Direct children only: ipma property_index is 1-based into this sequence.
                properties = iter_boxes(win, b.body_offset(), b.offset + b.size)?;
            }
            "ipma" => {
                for (id, indices) in parse_ipma(&b.payload) {
                    if let Some(pos) = ipma_order.iter().position(|(k, _)| *k == id) {
                        ipma_order[pos].1 = indices.clone();
                    } else {
                        ipma_order.push((id, indices.clone()));
                    }
                    associations.insert(id, indices);
                }
            }
            "iloc" => iloc = parse_iloc(&b.payload),
            "idat" => {
                idat_offset = Some(b.body_offset());
                idat_size = b.size - b.header_size;
            }
            _ => {}
        }
    }

    let (aux_type_items, item_dimensions, item_rotations, item_mirrors) =
        resolve_property_associations(&properties, &ipma_order);
    let ipco_types = properties.into_iter().map(|p| p.box_type).collect();

    Ok(Some(MetaBox {
        offset: meta.offset,
        primary_item: primary,
        items,
        references,
        aux_types,
        aux_type_items,
        item_dimensions,
        item_rotations,
        item_mirrors,
        iloc,
        idat_offset,
        idat_size,
        ipco_types,
        ipma_associations: associations,
        group_ids,
    }))
}

#[allow(clippy::type_complexity)]
fn resolve_property_associations(
    properties: &[IsoBox],
    ipma_order: &[(u32, Vec<u32>)],
) -> (
    HashMap<String, Vec<u32>>,
    HashMap<u32, (u32, u32)>,
    HashMap<u32, u32>,
    HashMap<u32, u32>,
) {
    let mut aux_result: HashMap<String, Vec<u32>> = HashMap::new();
    let mut dims = HashMap::new();
    let mut rotations = HashMap::new();
    let mut mirrors = HashMap::new();
    for (item_id, indices) in ipma_order {
        for &index in indices {
            if index == 0 || index as usize > properties.len() {
                continue;
            }
            let prop = &properties[index as usize - 1];
            match prop.box_type.as_str() {
                "auxC" => {
                    let aux = parse_auxc(&prop.payload);
                    if !aux.is_empty() {
                        aux_result.entry(aux).or_default().push(*item_id);
                    }
                }
                "ispe" if prop.payload.len() >= 12 => {
                    if let (Some(w), Some(h)) = (
                        read_u32(&prop.payload, 4, true),
                        read_u32(&prop.payload, 8, true),
                    ) {
                        if w > 0 && h > 0 {
                            dims.insert(*item_id, (w, h));
                        }
                    }
                }
                "irot" if !prop.payload.is_empty() => {
                    rotations.insert(*item_id, (prop.payload[0] & 0x03) as u32 * 90);
                }
                "imir" if !prop.payload.is_empty() => {
                    mirrors.insert(*item_id, (prop.payload[0] & 0x01) as u32);
                }
                _ => {}
            }
        }
    }
    (aux_result, dims, rotations, mirrors)
}

fn read_be_int(buf: &[u8], pos: usize, width: usize) -> Option<u64> {
    let s = buf.get(pos..pos.checked_add(width)?)?;
    let mut v = 0u64;
    for &b in s {
        v = (v << 8) | b as u64;
    }
    Some(v)
}

fn parse_ipma(payload: &[u8]) -> Vec<(u32, Vec<u32>)> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let version = payload[0];
    let flags = read_be_int(payload, 1, 3).unwrap_or(0);
    let entry_count = read_u32(payload, 4, true).unwrap_or(0) as usize;
    let id_width = if version < 1 { 2 } else { 4 };
    let index_width = if flags & 1 != 0 { 2 } else { 1 };
    let index_mask = if flags & 1 != 0 { 0x7FFFu32 } else { 0x7Fu32 };

    let mut result = Vec::new();
    let mut pos = 8;
    for _ in 0..entry_count {
        if pos + id_width + 1 > payload.len() {
            break;
        }
        let item_id = read_be_int(payload, pos, id_width).unwrap_or(0) as u32;
        pos += id_width;
        let assoc_count = payload[pos] as usize;
        pos += 1;
        let mut indices = Vec::new();
        for _ in 0..assoc_count {
            if pos + index_width > payload.len() {
                break;
            }
            let raw = read_be_int(payload, pos, index_width).unwrap_or(0) as u32;
            pos += index_width;
            indices.push(raw & index_mask);
        }
        result.push((item_id, indices));
    }
    result
}

fn parse_pitm(payload: &[u8]) -> Option<u32> {
    if payload.len() < 6 {
        return None;
    }
    let width = if payload[0] == 0 { 2 } else { 4 };
    read_be_int(payload, 4, width).map(|v| v as u32)
}

fn parse_iinf(payload: &[u8]) -> Vec<ItemInfo> {
    if payload.len() < 6 {
        return Vec::new();
    }
    let version = payload[0];
    let (count, mut pos) = if version == 0 {
        (read_u16(payload, 4, true).unwrap_or(0) as usize, 6)
    } else {
        let Some(c) = read_u32(payload, 4, true) else {
            return Vec::new();
        };
        (c as usize, 8)
    };
    let mut entries = Vec::new();
    for _ in 0..count {
        if pos + 12 > payload.len() {
            break;
        }
        let size = read_u32(payload, pos, true).unwrap_or(0) as usize;
        if fourcc(&payload[pos + 4..pos + 8]) != "infe" || size < 12 {
            break;
        }
        let end = pos.saturating_add(size).min(payload.len());
        if let Some(entry) = parse_infe(&payload[pos..end]) {
            entries.push(entry);
        }
        let Some(next) = pos.checked_add(size) else {
            break;
        };
        pos = next;
    }
    entries
}

fn parse_infe(b: &[u8]) -> Option<ItemInfo> {
    let version = *b.get(8)?;
    if version < 2 {
        return None;
    }
    let id_width = if version == 2 { 2 } else { 4 };
    let mut pos = 12;
    if pos + id_width + 6 > b.len() {
        return None;
    }
    let item_id = read_be_int(b, pos, id_width)? as u32;
    pos += id_width + 2;
    let item_type = fourcc(&b[pos..pos + 4]);
    pos += 4;
    let rest = &b[pos..];
    let name_bytes = rest.split(|&x| x == 0).next().unwrap_or(rest);
    let name = String::from_utf8_lossy(name_bytes).into_owned();
    Some(ItemInfo {
        item_id,
        item_type,
        name,
    })
}

pub fn parse_iref(payload: &[u8]) -> Vec<ItemReference> {
    if payload.len() < 4 {
        return Vec::new();
    }
    let id_width = if payload[0] == 0 { 2 } else { 4 };
    let mut pos = 4;
    let mut refs = Vec::new();
    while pos + 8 <= payload.len() {
        let size = read_u32(payload, pos, true).unwrap_or(0) as usize;
        let ref_type = fourcc(&payload[pos + 4..pos + 8]);
        if size < 8 + id_width + 2 || pos.checked_add(size).is_none_or(|e| e > payload.len()) {
            break;
        }
        let mut cursor = pos + 8;
        let from_id = read_be_int(payload, cursor, id_width).unwrap_or(0) as u32;
        cursor += id_width;
        let count = read_u16(payload, cursor, true).unwrap_or(0) as usize;
        cursor += 2;
        let mut to_ids = Vec::new();
        for _ in 0..count {
            if cursor + id_width > pos + size {
                break;
            }
            to_ids.push(read_be_int(payload, cursor, id_width).unwrap_or(0) as u32);
            cursor += id_width;
        }
        refs.push(ItemReference {
            ref_type,
            from_id,
            to_ids,
        });
        let Some(next) = pos.checked_add(size) else {
            break;
        };
        pos = next;
    }
    refs
}

pub fn parse_grpl_group_ids(payload: &[u8]) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= payload.len() {
        let mut size = read_u32(payload, pos, true).unwrap_or(0) as usize;
        let mut header_size = 8usize;
        if size == 1 {
            let Some(ext) = read_u64(payload, pos + 8) else {
                break;
            };
            let Ok(ext_sz) = usize::try_from(ext) else {
                break;
            };
            size = ext_sz;
            header_size = 16;
        } else if size == 0 {
            size = payload.len() - pos;
        }
        if size < header_size + 8 || pos.checked_add(size).is_none_or(|e| e > payload.len()) {
            break;
        }
        if let Some(gid) = read_u32(payload, pos + header_size + 4, true) {
            ids.push(gid);
        }
        pos += size;
    }
    ids
}

fn parse_auxc(payload: &[u8]) -> String {
    if payload.len() < 4 {
        return String::new();
    }
    let rest = &payload[4..];
    let head = rest.split(|&b| b == 0).next().unwrap_or(rest);
    String::from_utf8_lossy(head).into_owned()
}

pub fn scan_meta_for(win: &mut FileWindow, needle: &[u8]) -> Result<Option<u64>, FileError> {
    let top = iter_boxes(win, 0, win.size)?;
    if let Some(meta) = top.into_iter().find(|b| b.box_type == "meta") {
        win.find(needle, meta.offset, Some(meta.offset + meta.size))
    } else {
        win.find(needle, 0, Some(win.size.min(MAX_PAYLOAD as u64)))
    }
}

pub fn fourcc(raw: &[u8]) -> String {
    if raw.len() != 4 || raw.iter().any(|&b| !(0x20..=0x7E).contains(&b)) {
        return String::new();
    }
    std::str::from_utf8(raw).unwrap_or("").to_string()
}

pub fn parse_iloc(payload: &[u8]) -> Option<IlocBox> {
    if payload.len() < 8 {
        return None;
    }
    let version = payload[0];
    let offset_size = payload[4] >> 4;
    let length_size = payload[4] & 0x0F;
    let base_offset_size = payload[5] >> 4;
    let index_size = if matches!(version, 1 | 2) {
        payload[5] & 0x0F
    } else {
        0
    };
    let valid = |s: u8| matches!(s, 0 | 4 | 8);
    if !valid(offset_size) || !valid(length_size) || !valid(base_offset_size) || !valid(index_size)
    {
        return None;
    }

    let mut pos = 6;
    let id_width = if version == 2 { 4 } else { 2 };
    let count_width = if version == 2 { 4 } else { 2 };
    let item_count = read_be_int(payload, pos, count_width)? as usize;
    pos += count_width;

    let mut items = Vec::new();
    for _ in 0..item_count {
        let item_id = read_be_int(payload, pos, id_width)? as u32;
        pos += id_width;
        let mut construction_method = 0u16;
        if matches!(version, 1 | 2) {
            construction_method = (read_be_int(payload, pos, 2)? as u16) & 0x0F;
            pos += 2;
        }
        let data_ref_index = read_be_int(payload, pos, 2)? as u16;
        pos += 2;
        let base_offset = if base_offset_size > 0 {
            let v = read_be_int(payload, pos, base_offset_size as usize)?;
            pos += base_offset_size as usize;
            v
        } else {
            0
        };
        let extent_count = read_be_int(payload, pos, 2)? as usize;
        pos += 2;
        let mut extents = Vec::new();
        for _ in 0..extent_count {
            let index = if index_size > 0 {
                let v = read_be_int(payload, pos, index_size as usize)?;
                pos += index_size as usize;
                v
            } else {
                0
            };
            let offset = if offset_size > 0 {
                let v = read_be_int(payload, pos, offset_size as usize)?;
                pos += offset_size as usize;
                v
            } else {
                0
            };
            let length = if length_size > 0 {
                let v = read_be_int(payload, pos, length_size as usize)?;
                pos += length_size as usize;
                v
            } else {
                0
            };
            extents.push(IlocExtent {
                index,
                offset,
                length,
            });
        }
        items.push(IlocItem {
            item_id,
            construction_method,
            data_ref_index,
            base_offset,
            extents,
        });
    }
    Some(IlocBox {
        version,
        offset_size,
        length_size,
        base_offset_size,
        index_size,
        items,
    })
}

fn push_be_int(out: &mut Vec<u8>, value: u64, width: usize) {
    let bytes = value.to_be_bytes();
    out.extend_from_slice(&bytes[8 - width..]);
}

pub fn serialize_iloc(iloc: &IlocBox) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(((iloc.offset_size & 0x0F) << 4) | (iloc.length_size & 0x0F));
    let idx_nibble = if matches!(iloc.version, 1 | 2) {
        iloc.index_size & 0x0F
    } else {
        0
    };
    out.push(((iloc.base_offset_size & 0x0F) << 4) | idx_nibble);
    let id_width = if iloc.version == 2 { 4 } else { 2 };
    let count_width = if iloc.version == 2 { 4 } else { 2 };
    push_be_int(&mut out, iloc.items.len() as u64, count_width);
    for item in &iloc.items {
        push_be_int(&mut out, item.item_id as u64, id_width);
        if matches!(iloc.version, 1 | 2) {
            push_be_int(&mut out, (item.construction_method & 0x0F) as u64, 2);
        }
        push_be_int(&mut out, item.data_ref_index as u64, 2);
        if iloc.base_offset_size > 0 {
            push_be_int(&mut out, item.base_offset, iloc.base_offset_size as usize);
        }
        push_be_int(&mut out, item.extents.len() as u64, 2);
        for ext in &item.extents {
            if matches!(iloc.version, 1 | 2) && iloc.index_size > 0 {
                push_be_int(&mut out, ext.index, iloc.index_size as usize);
            }
            if iloc.offset_size > 0 {
                push_be_int(&mut out, ext.offset, iloc.offset_size as usize);
            }
            if iloc.length_size > 0 {
                push_be_int(&mut out, ext.length, iloc.length_size as usize);
            }
        }
    }
    pack_full_box("iloc", iloc.version, 0, &out)
}

pub fn read_item_data(
    win: &mut FileWindow,
    meta: &MetaBox,
    item_id: u32,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let iloc = meta.iloc.as_ref()?;
    let entry = iloc.get(item_id)?;
    if entry.extents.is_empty() {
        return None;
    }
    let anchor = match entry.construction_method {
        0 => 0u64,
        1 => meta.idat_offset?,
        _ => return None,
    };
    let mut out = Vec::new();
    for ext in &entry.extents {
        if ext.length == 0 {
            return None;
        }
        let len = usize::try_from(ext.length).ok()?;
        if out.len().checked_add(len).is_none_or(|t| t > max_bytes) {
            return None;
        }
        let abs_off = anchor
            .checked_add(entry.base_offset)?
            .checked_add(ext.offset)?;
        if abs_off.checked_add(ext.length).is_none_or(|e| e > win.size) {
            return None;
        }
        let chunk = win.read_at(abs_off, len).ok()?;
        if chunk.len() != len {
            return None;
        }
        out.extend_from_slice(&chunk);
    }
    Some(out)
}

pub fn read_item_exif(
    win: &mut FileWindow,
    meta: &MetaBox,
    target_item_id: u32,
) -> Option<exif::ExifInfo> {
    let exif_ids: HashSet<u32> = meta
        .items
        .iter()
        .filter(|i| i.item_type == "Exif")
        .map(|i| i.item_id)
        .collect();
    for item_id in meta.references_to(target_item_id, "cdsc") {
        if !exif_ids.contains(&item_id) {
            continue;
        }
        let Some(blob) = read_item_data(win, meta, item_id, MAX_PAYLOAD) else {
            continue;
        };
        if blob.len() < 12 {
            continue;
        }
        let tiff_offset = read_u32(&blob, 0, true).unwrap_or(0) as usize;
        if let Some(start) = tiff_offset.checked_add(4) {
            if start < blob.len() {
                if let Some(info) = exif::parse_exif(&blob[start..]) {
                    return Some(info);
                }
            }
        }
        if let Some(info) = exif::parse_exif(&blob) {
            return Some(info);
        }
    }
    None
}

pub fn pack_box(box_type: &str, payload: &[u8]) -> Vec<u8> {
    let size = 8u64 + payload.len() as u64;
    let mut out = Vec::with_capacity(if size <= 0xFFFF_FFFF {
        size as usize
    } else {
        size as usize + 8
    });
    if size <= 0xFFFF_FFFF {
        out.extend_from_slice(&(size as u32).to_be_bytes());
        out.extend_from_slice(box_type.as_bytes());
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(box_type.as_bytes());
        out.extend_from_slice(&(size + 8).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

pub fn pack_full_box(box_type: &str, version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + payload.len());
    full.push(version);
    full.push(((flags >> 16) & 0xFF) as u8);
    full.push(((flags >> 8) & 0xFF) as u8);
    full.push((flags & 0xFF) as u8);
    full.extend_from_slice(payload);
    pack_box(box_type, &full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_counts_do_not_oom_or_panic() {
        // iloc v2 with item_count = u32::MAX and empty body.
        let mut iloc_huge_items = vec![2u8, 0, 0, 0, 0x44, 0x00];
        iloc_huge_items.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_iloc(&iloc_huge_items).is_none());

        // iloc v1 with 1 item claiming extent_count = u16::MAX.
        let mut iloc_huge_ext = vec![1u8, 0, 0, 0, 0x44, 0x00];
        iloc_huge_ext.extend_from_slice(&1u16.to_be_bytes()); // item_count
        iloc_huge_ext.extend_from_slice(&1u16.to_be_bytes()); // item_id
        iloc_huge_ext.extend_from_slice(&0u16.to_be_bytes()); // construction_method
        iloc_huge_ext.extend_from_slice(&0u16.to_be_bytes()); // data_ref_index
        iloc_huge_ext.extend_from_slice(&u16::MAX.to_be_bytes()); // extent_count
        assert!(parse_iloc(&iloc_huge_ext).is_none());

        // ipma with truncated assoc_count = 255.
        let mut ipma_trunc = vec![0u8, 0, 0, 0];
        ipma_trunc.extend_from_slice(&1u32.to_be_bytes());
        ipma_trunc.extend_from_slice(&1u16.to_be_bytes());
        ipma_trunc.push(255);
        let ipma = parse_ipma(&ipma_trunc);
        assert_eq!(ipma.len(), 1);
        assert!(ipma[0].1.is_empty());

        // iref claiming count = u16::MAX inside a minimal box.
        let mut iref_trunc = vec![0u8, 0, 0, 0];
        let mut dimg = Vec::new();
        dimg.extend_from_slice(&1u16.to_be_bytes());
        dimg.extend_from_slice(&u16::MAX.to_be_bytes());
        iref_trunc.extend_from_slice(&pack_box("dimg", &dimg));
        let refs = parse_iref(&iref_trunc);
        assert_eq!(refs.len(), 1);
        assert!(refs[0].to_ids.is_empty());

        // iinf v1 claiming u32::MAX items with empty body.
        let mut iinf_trunc = vec![1u8, 0, 0, 0];
        iinf_trunc.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_iinf(&iinf_trunc).is_empty());
        assert!(parse_iinf(&[0, 0, 0]).is_empty());
    }

    #[test]
    fn iloc_v2_64bit_round_trips_and_pitm_handles_versions() {
        let iloc = IlocBox {
            version: 2,
            offset_size: 8,
            length_size: 4,
            base_offset_size: 8,
            index_size: 0,
            items: vec![
                IlocItem {
                    item_id: 70_000,
                    construction_method: 0,
                    data_ref_index: 0,
                    base_offset: 0x1_0000_0020,
                    extents: vec![IlocExtent {
                        index: 0,
                        offset: 64,
                        length: 512,
                    }],
                },
                IlocItem {
                    item_id: 70_001,
                    construction_method: 1,
                    data_ref_index: 0,
                    base_offset: 0,
                    extents: vec![IlocExtent {
                        index: 0,
                        offset: 12,
                        length: 62,
                    }],
                },
            ],
        };
        let boxed = serialize_iloc(&iloc);
        let parsed = parse_iloc(&boxed[8..]).unwrap();
        assert_eq!(parsed.version, 2);
        assert_eq!(parsed.offset_size, 8);
        assert_eq!(parsed.items[0].item_id, 70_000);
        assert_eq!(parsed.items[0].base_offset, 0x1_0000_0020);
        assert_eq!(parsed.items[1].construction_method, 1);

        assert_eq!(parse_pitm(&[0, 0, 0, 0, 0]), None);
        assert_eq!(parse_pitm(&[0, 0, 0, 0, 0, 7]), Some(7));
        assert_eq!(parse_pitm(&[1, 0, 0, 0, 0, 1, 0, 2]), Some(0x10002));
    }

    #[test]
    fn iter_boxes_stops_on_malformed_sizes_and_fourcc_rejects_non_ascii() {
        assert_eq!(fourcc(b"tmap"), "tmap");
        assert_eq!(fourcc(b"tm\xffp"), "");
        assert_eq!(fourcc(b"tm"), "");

        let tmp = tempfile::NamedTempFile::new().unwrap();
        // First box valid (12 B), second box claims size=4 (< header_size 8).
        let mut raw = pack_box("ftyp", b"avif");
        raw.extend_from_slice(&4u32.to_be_bytes());
        raw.extend_from_slice(b"meta");
        std::fs::write(tmp.path(), &raw).unwrap();
        let mut win = FileWindow::open(tmp.path()).unwrap();
        let size = win.size;
        let boxes = iter_boxes(&mut win, 0, size).unwrap();
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].box_type, "ftyp");

        // Extended size=1 header truncated to 12 bytes total.
        let mut ext_trunc = vec![0, 0, 0, 1];
        ext_trunc.extend_from_slice(b"mdat");
        ext_trunc.extend_from_slice(&[0u8; 4]);
        std::fs::write(tmp.path(), &ext_trunc).unwrap();
        let mut win = FileWindow::open(tmp.path()).unwrap();
        let size = win.size;
        assert!(iter_boxes(&mut win, 0, size).unwrap().is_empty());
    }

    #[test]
    fn is_isobmff_filters_to_still_image_brands_and_respects_ftyp_bounds() {
        let mp4 = pack_box("ftyp", b"isom\x00\x00\x02\x00isommp41");
        let mov = pack_box("ftyp", b"qt  \x00\x00\x02\x00qt  ");
        let m4a = pack_box("ftyp", b"M4A \x00\x00\x00\x00M4A mp42");
        let cr3 = pack_box("ftyp", b"crx \x00\x00\x00\x01crx isom");
        assert!(!is_isobmff(&mp4));
        assert!(!is_isobmff(&mov));
        assert!(!is_isobmff(&m4a));
        assert!(!is_isobmff(&cr3));

        // Do not read compatible brands past the end of ftyp into a following box.
        let mut mp4_then_mdat = mp4.clone();
        mp4_then_mdat.extend_from_slice(&pack_box("mdat", b"heic"));
        assert!(!is_isobmff(&mp4_then_mdat));

        let heic_major = pack_box("ftyp", b"heic\x00\x00\x00\x00");
        let compat_avif = pack_box("ftyp", b"isom\x00\x00\x00\x00avif");
        assert!(is_isobmff(&heic_major));
        assert!(is_isobmff(&compat_avif));
        assert!(!is_isobmff(b"short"));
    }

    #[test]
    fn references_from_collects_all_matching_sub_boxes_and_parses_grpl_ids() {
        let meta = MetaBox {
            offset: 0,
            primary_item: Some(1),
            items: Vec::new(),
            references: vec![
                ItemReference {
                    ref_type: "dimg".into(),
                    from_id: 10,
                    to_ids: vec![1],
                },
                ItemReference {
                    ref_type: "cdsc".into(),
                    from_id: 10,
                    to_ids: vec![99],
                },
                ItemReference {
                    ref_type: "dimg".into(),
                    from_id: 10,
                    to_ids: vec![2],
                },
            ],
            aux_types: Vec::new(),
            aux_type_items: HashMap::new(),
            item_dimensions: HashMap::new(),
            item_rotations: HashMap::new(),
            item_mirrors: HashMap::new(),
            iloc: None,
            idat_offset: None,
            idat_size: 0,
            ipco_types: Vec::new(),
            ipma_associations: HashMap::new(),
            group_ids: Vec::new(),
        };
        assert_eq!(meta.references_from(10, "dimg"), vec![1, 2]);

        let mut grpl = Vec::new();
        grpl.extend_from_slice(&pack_full_box("altr", 0, 0, &[0, 0, 0, 42, 0, 0, 0, 0]));
        grpl.extend_from_slice(&pack_full_box("ster", 0, 0, &[0, 0, 0, 77, 0, 0, 0, 0]));
        assert_eq!(parse_grpl_group_ids(&grpl), vec![42, 77]);
    }
}
