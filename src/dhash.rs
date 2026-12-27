//! Perceptual 64-bit dHash via EXIF thumbnail or baseline JPEG DCT-DC decoding.

use std::collections::HashMap;
use std::path::Path;

use crate::detect::{self, MediaKind};
use crate::reader::FileWindow;
use crate::{isobmff, jpeg};

const DQT: u8 = 0xDB;
const DHT: u8 = 0xC4;
const DRI: u8 = 0xDD;
const EOI: u8 = 0xD9;
const MAX_PRIMARY_DECODE_BYTES: u64 = 12 << 20;
const MAX_MCUS: usize = 200_000;

struct HuffTable {
    fast: [Option<(u8, u8)>; 256],
    by_len: [HashMap<u16, u8>; 17],
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

pub fn compute_dhash(path: &Path) -> Option<u64> {
    let (mut win, kind) = detect::open_media(path)?;
    match kind {
        MediaKind::Jpeg => dhash_jpeg_file(&mut win),
        MediaKind::Isobmff => dhash_isobmff_file(&mut win),
    }
}

fn dhash_jpeg_file(win: &mut FileWindow) -> Option<u64> {
    let images = jpeg::walk(win).ok()?;
    let primary = &images[0];
    let info = jpeg::read_exif(primary);
    let orientation = info.as_ref().and_then(|i| i.orientation).unwrap_or(1);

    if let Some(thumb) = info.as_ref().and_then(|i| i.thumbnail.as_deref()) {
        if let Some(h) = dhash_from_jpeg_bytes(thumb, orientation) {
            return Some(h);
        }
    }
    let primary_end = images.get(1).map_or(win.size, |i| i.offset);
    if primary_end > MAX_PRIMARY_DECODE_BYTES {
        return None;
    }
    let raw = win.read_at(0, primary_end as usize).ok()?;
    dhash_from_jpeg_bytes(&raw, orientation)
}

fn dhash_isobmff_file(win: &mut FileWindow) -> Option<u64> {
    let meta = isobmff::read_meta(win).ok()??;
    let pri_id = meta.primary_item?;
    let rotation = meta.item_rotations.get(&pri_id).copied().unwrap_or(0);
    let mirror = meta.item_mirrors.get(&pri_id).copied();
    let orientation = isobmff_transform_to_exif(rotation, mirror);

    let info = isobmff::read_item_exif(win, &meta, pri_id);
    if let Some(thumb) = info.as_ref().and_then(|i| i.thumbnail.as_deref()) {
        let eff = if orientation != 1 {
            orientation
        } else {
            info.as_ref().and_then(|i| i.orientation).unwrap_or(1)
        };
        if let Some(h) = dhash_from_jpeg_bytes(thumb, eff) {
            return Some(h);
        }
    }

    for thmb_id in meta.references_to(pri_id, "thmb") {
        let Some(item_info) = meta.items.iter().find(|i| i.item_id == thmb_id) else {
            continue;
        };
        if item_info.item_type != "jpeg" {
            continue;
        }
        if let Some(blob) = isobmff::read_item_data(win, &meta, thmb_id, isobmff::MAX_PAYLOAD) {
            if blob.starts_with(b"\xff\xd8\xff") {
                if let Some(h) = dhash_from_jpeg_bytes(&blob, orientation) {
                    return Some(h);
                }
            }
        }
    }
    None
}

fn isobmff_transform_to_exif(rotation_ccw: u32, mirror: Option<u32>) -> u32 {
    let rot = rotation_ccw % 360;
    match mirror {
        None => match rot {
            90 => 8,
            180 => 3,
            270 => 6,
            _ => 1,
        },
        Some(1) => match rot {
            90 => 5,
            180 => 4,
            270 => 7,
            _ => 2,
        },
        Some(_) => match rot {
            90 => 7,
            180 => 2,
            270 => 5,
            _ => 4,
        },
    }
}

pub fn dhash_from_jpeg_bytes(data: &[u8], orientation: u32) -> Option<u64> {
    let grid = decode_jpeg_dc_grid(data)?;
    let oriented = apply_orientation(grid, orientation);
    let sampled = resample_grid(&oriented, 9, 8);
    Some(hash_9x8(&sampled))
}

pub fn decode_jpeg_dc_grid(data: &[u8]) -> Option<Vec<Vec<f64>>> {
    if data.len() < 32 || !data.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut qt_dc: HashMap<u8, u16> = HashMap::new();
    let mut dc_tables: HashMap<u8, HuffTable> = HashMap::new();
    let mut ac_tables: HashMap<u8, HuffTable> = HashMap::new();
    let mut restart_interval = 0usize;
    let mut width = 0usize;
    let mut height = 0usize;
    let mut components: Vec<(u8, usize, usize, u8)> = Vec::new();
    let mut scan_comps: Vec<(u8, u8, u8)> = Vec::new();
    let mut entropy_start: Option<usize> = None;

    let mut pos = 2usize;
    let n = data.len();
    while pos + 1 < n {
        if data[pos] != 0xFF {
            return None;
        }
        while pos < n && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= n {
            return None;
        }
        let marker = data[pos];
        pos += 1;
        if jpeg::is_standalone(marker) {
            if marker == EOI {
                return None;
            }
            continue;
        }
        if pos + 2 > n {
            return None;
        }
        let length = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if length < 2 || pos + length > n {
            return None;
        }
        let payload = &data[pos + 2..pos + length];
        pos += length;

        match marker {
            DQT => parse_dqt(payload, &mut qt_dc),
            DHT => {
                if !parse_dht(payload, &mut dc_tables, &mut ac_tables) {
                    return None;
                }
            }
            DRI if payload.len() >= 2 => {
                restart_interval = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            }
            0xC0 | 0xC1 => {
                let (w, h, comps) = parse_sof(payload)?;
                width = w;
                height = h;
                components = comps;
            }
            0xC2 => return None,
            jpeg::SOS => {
                scan_comps = parse_sos(payload);
                entropy_start = Some(pos);
                break;
            }
            _ => {}
        }
    }

    let entropy_start = entropy_start?;
    if width < 8 || height < 8 || components.is_empty() || scan_comps.is_empty() {
        return None;
    }

    let comp_map: HashMap<u8, (usize, usize, u8)> = components
        .iter()
        .map(|&(cid, h, v, tq)| (cid, (h, v, tq)))
        .collect();
    if scan_comps
        .iter()
        .any(|(cid, _, _)| !comp_map.contains_key(cid))
    {
        return None;
    }

    let (luma_cid, mut luma_h, mut luma_v, luma_tq) = components[0];
    let luma_q0 = *qt_dc.get(&luma_tq).unwrap_or(&16) as f64;
    let non_interleaved = scan_comps.len() == 1;
    let (mcu_cols, mcu_rows) = if non_interleaved {
        luma_h = 1;
        luma_v = 1;
        (width.div_ceil(8), height.div_ceil(8))
    } else {
        let max_h = components.iter().map(|c| c.1).max().unwrap_or(1);
        let max_v = components.iter().map(|c| c.2).max().unwrap_or(1);
        (width.div_ceil(max_h * 8), height.div_ceil(max_v * 8))
    };
    let total_mcus = mcu_cols.checked_mul(mcu_rows)?;
    if total_mcus == 0 || total_mcus > MAX_MCUS {
        return None;
    }

    let grid_w = mcu_cols.checked_mul(luma_h)?;
    let grid_h = mcu_rows.checked_mul(luma_v)?;
    if grid_w.checked_mul(grid_h).is_none_or(|n| n > MAX_MCUS * 16) {
        return None;
    }
    let mut grid = vec![vec![0.0f64; grid_w]; grid_h];

    let mut plan = Vec::with_capacity(scan_comps.len());
    for &(cid, td, ta) in &scan_comps {
        let dc_t = dc_tables.get(&td)?;
        let ac_t = ac_tables.get(&ta)?;
        let (mut ch, mut cv, _) = comp_map[&cid];
        if non_interleaved {
            ch = 1;
            cv = 1;
        }
        plan.push((ch, cv, dc_t, ac_t, cid == luma_cid));
    }
    if !plan.iter().any(|p| p.4) {
        return None;
    }

    let segments = split_entropy_segments(data, entropy_start);
    if segments.is_empty() {
        return None;
    }
    let mut seg_idx = 0usize;
    let mut reader = BitReader::new(&segments[0]);
    let mut dc_pred = vec![0i32; plan.len()];
    let mut mcu_index = 0usize;
    let mut decoded_mcus = 0usize;

    'outer: for my in 0..mcu_rows {
        for mx in 0..mcu_cols {
            if restart_interval > 0 && mcu_index > 0 && mcu_index % restart_interval == 0 {
                seg_idx += 1;
                if seg_idx >= segments.len() {
                    break 'outer;
                }
                reader = BitReader::new(&segments[seg_idx]);
                dc_pred.fill(0);
            }
            for (ci, &(ch, cv, dc_t, ac_t, is_luma)) in plan.iter().enumerate() {
                for bv in 0..cv {
                    for bh in 0..ch {
                        let Some(cat) = reader.decode_huff(dc_t) else {
                            break 'outer;
                        };
                        if cat > 11 {
                            break 'outer;
                        }
                        if cat > 0 {
                            let Some(raw_bits) = reader.read_bits(cat) else {
                                break 'outer;
                            };
                            let mut diff = raw_bits as i32;
                            if diff < (1 << (cat - 1)) {
                                diff -= (1 << cat) - 1;
                            }
                            dc_pred[ci] += diff;
                        }
                        if is_luma {
                            let gy = my * luma_v + bv;
                            let gx = mx * luma_h + bh;
                            if gy < grid_h && gx < grid_w {
                                grid[gy][gx] = dc_pred[ci] as f64 * luma_q0;
                            }
                        }
                        if !skip_ac(&mut reader, ac_t) {
                            break 'outer;
                        }
                    }
                }
            }
            decoded_mcus += 1;
            mcu_index += 1;
        }
    }

    if decoded_mcus < (total_mcus / 2).max(1) {
        return None;
    }
    Some(grid)
}

fn parse_dqt(payload: &[u8], qt_dc: &mut HashMap<u8, u16>) {
    let mut pos = 0;
    while pos < payload.len() {
        let pq_tq = payload[pos];
        let precision = pq_tq >> 4;
        let tq = pq_tq & 0x0F;
        pos += 1;
        let step = if precision == 0 { 64 } else { 128 };
        if pos + step > payload.len() {
            break;
        }
        let val = if precision == 0 {
            payload[pos] as u16
        } else {
            u16::from_be_bytes([payload[pos], payload[pos + 1]])
        };
        qt_dc.insert(tq, val);
        pos += step;
    }
}

fn parse_dht(
    payload: &[u8],
    dc_tables: &mut HashMap<u8, HuffTable>,
    ac_tables: &mut HashMap<u8, HuffTable>,
) -> bool {
    let mut pos = 0;
    while pos + 17 <= payload.len() {
        let tc_th = payload[pos];
        let tc = tc_th >> 4;
        let th = tc_th & 0x0F;
        let counts = &payload[pos + 1..pos + 17];
        let total: usize = counts.iter().map(|&c| c as usize).sum();
        pos += 17;
        if pos + total > payload.len() {
            return false;
        }
        let symbols = &payload[pos..pos + total];
        pos += total;
        let Some(table) = build_huff_table(counts, symbols) else {
            return false;
        };
        if tc == 0 {
            dc_tables.insert(th, table);
        } else if tc == 1 {
            ac_tables.insert(th, table);
        }
    }
    pos == payload.len()
}

fn build_huff_table(counts: &[u8], symbols: &[u8]) -> Option<HuffTable> {
    let mut fast = [None; 256];
    let mut by_len: [HashMap<u16, u8>; 17] = std::array::from_fn(|_| HashMap::new());
    let mut code = 0u32;
    let mut sym_idx = 0usize;
    for length in 1..=16u8 {
        let cnt = counts[length as usize - 1] as usize;
        let limit = 1u32 << length;
        for _ in 0..cnt {
            if code >= limit || sym_idx >= symbols.len() {
                return None;
            }
            let sym = symbols[sym_idx];
            sym_idx += 1;
            if length <= 8 {
                let shift = 8 - length;
                let base = (code << shift) as usize;
                let span = 1usize << shift;
                for slot in &mut fast[base..base + span] {
                    *slot = Some((sym, length));
                }
            } else {
                by_len[length as usize].insert(code as u16, sym);
            }
            code += 1;
        }
        code <<= 1;
    }
    Some(HuffTable { fast, by_len })
}

type SofComponent = (u8, usize, usize, u8);
type SofFrame = (usize, usize, Vec<SofComponent>);

fn parse_sof(payload: &[u8]) -> Option<SofFrame> {
    if payload.len() < 6 {
        return None;
    }
    let height = u16::from_be_bytes([payload[1], payload[2]]) as usize;
    let width = u16::from_be_bytes([payload[3], payload[4]]) as usize;
    let num_comp = payload[5] as usize;
    if num_comp < 1 || payload.len() < 6 + num_comp * 3 {
        return None;
    }
    let mut comps = Vec::with_capacity(num_comp);
    for i in 0..num_comp {
        let cid = payload[6 + i * 3];
        let hv = payload[7 + i * 3];
        let tq = payload[8 + i * 3];
        let h = (hv >> 4) as usize;
        let v = (hv & 0x0F) as usize;
        if h == 0 || v == 0 || h > 4 || v > 4 {
            return None;
        }
        comps.push((cid, h, v, tq));
    }
    Some((width, height, comps))
}

fn parse_sos(payload: &[u8]) -> Vec<(u8, u8, u8)> {
    if payload.is_empty() {
        return Vec::new();
    }
    let ns = payload[0] as usize;
    if payload.len() < 1 + ns * 2 {
        return Vec::new();
    }
    (0..ns)
        .map(|i| {
            let cid = payload[1 + i * 2];
            let td_ta = payload[2 + i * 2];
            (cid, td_ta >> 4, td_ta & 0x0F)
        })
        .collect()
}

fn split_entropy_segments(data: &[u8], start: usize) -> Vec<Vec<u8>> {
    let mut segments = Vec::new();
    let mut cur = start;
    let mut pos = start;
    while pos + 1 < data.len() {
        if data[pos] == 0xFF {
            let code = data[pos + 1];
            if code == 0xFF {
                pos += 1;
                continue;
            }
            if code == 0x00 {
                pos += 2;
                continue;
            }
            if (0xD0..=0xD7).contains(&code) {
                segments.push(unstuff(&data[cur..pos]));
                pos += 2;
                cur = pos;
                continue;
            }
            segments.push(unstuff(&data[cur..pos]));
            return segments;
        }
        pos += 1;
    }
    segments.push(unstuff(&data[cur..]));
    segments
}

fn unstuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0xFF && i + 1 < raw.len() && raw[i + 1] == 0x00 {
            out.push(0xFF);
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    cnt: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            cnt: 0,
        }
    }

    fn fill(&mut self, need: u8) {
        while self.cnt < need && self.pos < self.data.len() {
            self.buf = (self.buf << 8) | self.data[self.pos] as u64;
            self.pos += 1;
            self.cnt += 8;
        }
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        if self.cnt < n {
            self.fill(n);
            if self.cnt < n {
                return None;
            }
        }
        self.cnt -= n;
        let mask = (1u64 << n) - 1;
        Some(((self.buf >> self.cnt) & mask) as u32)
    }

    fn decode_huff(&mut self, table: &HuffTable) -> Option<u8> {
        if self.cnt < 8 {
            self.fill(8);
        }
        if self.cnt >= 8 {
            let peek = ((self.buf >> (self.cnt - 8)) & 0xFF) as usize;
            if let Some((sym, len)) = table.fast[peek] {
                self.cnt -= len;
                return Some(sym);
            }
        } else if self.cnt > 0 {
            let peek = ((self.buf << (8 - self.cnt)) & 0xFF) as usize;
            if let Some((sym, len)) = table.fast[peek] {
                if len <= self.cnt {
                    self.cnt -= len;
                    return Some(sym);
                }
            }
        } else {
            return None;
        }

        if self.cnt < 16 {
            self.fill(16);
        }
        let max_len = self.cnt.min(16);
        for length in 9..=max_len {
            let mask = (1u64 << length) - 1;
            let code = ((self.buf >> (self.cnt - length)) & mask) as u16;
            if let Some(&sym) = table.by_len[length as usize].get(&code) {
                self.cnt -= length;
                return Some(sym);
            }
        }
        None
    }
}

fn skip_ac(reader: &mut BitReader<'_>, ac_table: &HuffTable) -> bool {
    let mut k = 1usize;
    while k < 64 {
        let Some(rs) = reader.decode_huff(ac_table) else {
            return false;
        };
        if rs == 0 {
            return true;
        }
        let run = (rs >> 4) as usize;
        let size = rs & 0x0F;
        k += run;
        if size > 0 && reader.read_bits(size).is_none() {
            return false;
        }
        k += 1;
    }
    true
}

fn apply_orientation(grid: Vec<Vec<f64>>, orientation: u32) -> Vec<Vec<f64>> {
    if orientation == 1 || grid.is_empty() {
        return grid;
    }
    let h = grid.len();
    let w = grid[0].len();
    match orientation {
        2 => grid
            .into_iter()
            .map(|mut r| {
                r.reverse();
                r
            })
            .collect(),
        3 => grid
            .into_iter()
            .rev()
            .map(|mut r| {
                r.reverse();
                r
            })
            .collect(),
        4 => grid.into_iter().rev().collect(),
        5 => (0..w)
            .map(|c| (0..h).map(|r| grid[r][c]).collect())
            .collect(),
        6 => (0..w)
            .map(|c| (0..h).map(|r| grid[h - 1 - r][c]).collect())
            .collect(),
        7 => (0..w)
            .map(|c| (0..h).map(|r| grid[h - 1 - r][w - 1 - c]).collect())
            .collect(),
        8 => (0..w)
            .map(|c| (0..h).map(|r| grid[r][w - 1 - c]).collect())
            .collect(),
        _ => grid,
    }
}

fn resample_grid(grid: &[Vec<f64>], out_w: usize, out_h: usize) -> Vec<Vec<f64>> {
    let in_h = grid.len();
    let in_w = grid[0].len();
    let mut result = Vec::with_capacity(out_h);
    for oy in 0..out_h {
        let y0 = oy as f64 * in_h as f64 / out_h as f64;
        let y1 = (oy + 1) as f64 * in_h as f64 / out_h as f64;
        let iy0 = y0 as usize;
        let iy1 = (y1.ceil() as usize).max(iy0 + 1).min(in_h);
        let mut row = Vec::with_capacity(out_w);
        for ox in 0..out_w {
            let x0 = ox as f64 * in_w as f64 / out_w as f64;
            let x1 = (ox + 1) as f64 * in_w as f64 / out_w as f64;
            let ix0 = x0 as usize;
            let ix1 = (x1.ceil() as usize).max(ix0 + 1).min(in_w);
            let mut acc = 0.0;
            let mut weight = 0.0;
            for (iy, src_row) in grid.iter().enumerate().take(iy1).skip(iy0) {
                let mut wy = ((iy + 1) as f64).min(y1) - (iy as f64).max(y0);
                if wy <= 0.0 {
                    wy = 1.0;
                }
                for (ix, &val) in src_row.iter().enumerate().take(ix1).skip(ix0) {
                    let mut wx = ((ix + 1) as f64).min(x1) - (ix as f64).max(x0);
                    if wx <= 0.0 {
                        wx = 1.0;
                    }
                    let w = wx * wy;
                    acc += val * w;
                    weight += w;
                }
            }
            row.push(if weight > 0.0 { acc / weight } else { 0.0 });
        }
        result.push(row);
    }
    result
}

fn hash_9x8(grid: &[Vec<f64>]) -> u64 {
    let mut bits = 0u64;
    for row in grid.iter().take(8) {
        for x in 0..8 {
            bits = (bits << 1) | u64::from(row[x] > row[x + 1]);
        }
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_entropy_handles_fill_bytes_stuffing_and_restarts() {
        let data = [
            0xAA, 0xFF, 0x00, 0xBB, 0xFF, 0xFF, 0xD0, 0xCC, 0xFF, 0xFF, 0xD9,
        ];
        let segs = split_entropy_segments(&data, 0);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0], vec![0xAA, 0xFF, 0xBB, 0xFF]);
        assert_eq!(segs[1], vec![0xCC, 0xFF]);
    }

    #[test]
    fn apply_orientation_covers_all_eight_exif_values() {
        let base = vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]];
        assert_eq!(apply_orientation(base.clone(), 1), base);
        assert_eq!(
            apply_orientation(base.clone(), 2),
            vec![vec![3.0, 2.0, 1.0], vec![6.0, 5.0, 4.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 3),
            vec![vec![6.0, 5.0, 4.0], vec![3.0, 2.0, 1.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 4),
            vec![vec![4.0, 5.0, 6.0], vec![1.0, 2.0, 3.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 5),
            vec![vec![1.0, 4.0], vec![2.0, 5.0], vec![3.0, 6.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 6),
            vec![vec![4.0, 1.0], vec![5.0, 2.0], vec![6.0, 3.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 7),
            vec![vec![6.0, 3.0], vec![5.0, 2.0], vec![4.0, 1.0]]
        );
        assert_eq!(
            apply_orientation(base.clone(), 8),
            vec![vec![3.0, 6.0], vec![2.0, 5.0], vec![1.0, 4.0]]
        );
    }

    #[test]
    fn isobmff_transform_maps_rotation_and_mirror() {
        assert_eq!(isobmff_transform_to_exif(0, None), 1);
        assert_eq!(isobmff_transform_to_exif(90, None), 8);
        assert_eq!(isobmff_transform_to_exif(180, None), 3);
        assert_eq!(isobmff_transform_to_exif(270, None), 6);
        assert_eq!(isobmff_transform_to_exif(0, Some(1)), 2);
        assert_eq!(isobmff_transform_to_exif(90, Some(1)), 5);
        assert_eq!(isobmff_transform_to_exif(180, Some(1)), 4);
        assert_eq!(isobmff_transform_to_exif(270, Some(1)), 7);
        assert_eq!(isobmff_transform_to_exif(0, Some(0)), 4);
        assert_eq!(isobmff_transform_to_exif(90, Some(0)), 7);
        assert_eq!(isobmff_transform_to_exif(180, Some(0)), 2);
        assert_eq!(isobmff_transform_to_exif(270, Some(0)), 5);
    }

    #[test]
    fn decode_jpeg_dc_grid_decodes_minimal_baseline_and_rejects_progressive() {
        // Minimal 8x8 grayscale baseline JPEG with DC=0, AC=EOB (0x00).
        let mut jpg = vec![0xFF, 0xD8];
        // DQT table 0, 8-bit, all 1s.
        jpg.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00]);
        jpg.extend_from_slice(&[16u8; 64]);
        // DHT DC 0: 1 symbol of len 1 -> 0x00.
        jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x00, 1]);
        jpg.extend_from_slice(&[0u8; 15]);
        jpg.push(0x00);
        // DHT AC 0: 1 symbol of len 1 -> 0x00 (EOB).
        jpg.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x10, 1]);
        jpg.extend_from_slice(&[0u8; 15]);
        jpg.push(0x00);
        // SOF0 8x8 1 component.
        jpg.extend_from_slice(&[0xFF, 0xC0, 0x00, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        // SOS 1 component.
        jpg.extend_from_slice(&[0xFF, 0xDA, 0x00, 8, 1, 1, 0x00, 0, 63, 0]);
        // Entropy: two 0-bits (DC cat=0, AC EOB) + padding + EOI.
        jpg.extend_from_slice(&[0x3F, 0xFF, 0xFF, 0xD9]);
        let grid = decode_jpeg_dc_grid(&jpg).unwrap();
        assert_eq!(grid.len(), 1);
        assert_eq!(grid[0], vec![0.0]);

        // Progressive SOF2 must be rejected.
        let mut prog = jpg.clone();
        let sof_pos = prog.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        prog[sof_pos + 1] = 0xC2;
        assert!(decode_jpeg_dc_grid(&prog).is_none());

        // Out-of-spec sampling factors (> 4) must be rejected to bound DC grid allocation.
        let mut bad_hv = jpg.clone();
        bad_hv[sof_pos + 11] = 0xFF;
        assert!(decode_jpeg_dc_grid(&bad_hv).is_none());
    }

    #[test]
    fn hash_9x8_encodes_left_greater_than_right() {
        let mut grid = vec![vec![0.0; 9]; 8];
        grid[0][0] = 5.0;
        grid[0][1] = 1.0;
        // 5.0 > 1.0 (bit 63) and 1.0 > 0.0 (bit 62).
        let expected = (1u64 << 63) | (1u64 << 62);
        assert_eq!(hash_9x8(&grid), expected);
        assert_eq!(hamming_distance(hash_9x8(&grid), 0), 2);
    }
}
