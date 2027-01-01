//! Lossless Apple/Ultra HDR to ISO/IEC 21496-1 container metadata bridge.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::detect::{self, path_posix, FileReport};
use crate::reader::{FileWindow, CHUNK};
use crate::{exif, isobmff, jpeg, xmp};

const DEFAULT_APPLE_HEADROOM_STOPS: f64 = 2.0;
const MAX_DENOMINATOR: i128 = 1_000_000;

static RDF_LI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<rdf:li[^>]*>(.*?)</rdf:li>").unwrap());

#[derive(Debug, Clone)]
pub struct GraftError(pub String);

impl fmt::Display for GraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GraftError {}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IsoGainMapChannel {
    pub gain_map_min: f64,
    pub gain_map_max: f64,
    pub gamma: f64,
    pub base_offset: f64,
    pub alternate_offset: f64,
}

impl Default for IsoGainMapChannel {
    fn default() -> Self {
        Self {
            gain_map_min: 0.0,
            gain_map_max: DEFAULT_APPLE_HEADROOM_STOPS,
            gamma: 1.0,
            base_offset: 0.0,
            alternate_offset: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IsoGainMapMetadata {
    pub minimum_version: u16,
    pub writer_version: u16,
    pub use_base_colour_space: bool,
    pub base_hdr_headroom: f64,
    pub alternate_hdr_headroom: f64,
    pub channels: Vec<IsoGainMapChannel>,
}

impl Default for IsoGainMapMetadata {
    fn default() -> Self {
        Self {
            minimum_version: 0,
            writer_version: 0,
            use_base_colour_space: true,
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: DEFAULT_APPLE_HEADROOM_STOPS,
            channels: vec![IsoGainMapChannel::default()],
        }
    }
}

impl IsoGainMapMetadata {
    pub fn is_multichannel(&self) -> bool {
        self.channels.len() == 3
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        if self.channels.len() != 1 && self.channels.len() != 3 {
            return Err("ISO 21496-1 requires 1 or 3 gain map channels".into());
        }
        let flags = (if self.is_multichannel() { 0x80 } else { 0 })
            | (if self.use_base_colour_space { 0x40 } else { 0 });
        let (base_n, base_d) = to_unsigned_rational(self.base_hdr_headroom);
        let (alt_n, alt_d) = to_unsigned_rational(self.alternate_hdr_headroom);
        let mut out = Vec::with_capacity(21 + self.channels.len() * 40);
        out.extend_from_slice(&self.minimum_version.to_be_bytes());
        out.extend_from_slice(&self.writer_version.to_be_bytes());
        out.push(flags);
        out.extend_from_slice(&base_n.to_be_bytes());
        out.extend_from_slice(&base_d.to_be_bytes());
        out.extend_from_slice(&alt_n.to_be_bytes());
        out.extend_from_slice(&alt_d.to_be_bytes());
        for ch in &self.channels {
            let (gmin_n, gmin_d) = to_signed_rational(ch.gain_map_min);
            let (gmax_n, gmax_d) = to_signed_rational(ch.gain_map_max);
            let (gam_n, gam_d) = to_unsigned_rational(ch.gamma.max(1e-6));
            let (boff_n, boff_d) = to_signed_rational(ch.base_offset);
            let (aoff_n, aoff_d) = to_signed_rational(ch.alternate_offset);
            out.extend_from_slice(&gmin_n.to_be_bytes());
            out.extend_from_slice(&gmin_d.to_be_bytes());
            out.extend_from_slice(&gmax_n.to_be_bytes());
            out.extend_from_slice(&gmax_d.to_be_bytes());
            out.extend_from_slice(&gam_n.to_be_bytes());
            out.extend_from_slice(&gam_d.to_be_bytes());
            out.extend_from_slice(&boff_n.to_be_bytes());
            out.extend_from_slice(&boff_d.to_be_bytes());
            out.extend_from_slice(&aoff_n.to_be_bytes());
            out.extend_from_slice(&aoff_d.to_be_bytes());
        }
        Ok(out)
    }

    pub fn encode_tmap_payload(&self) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8];
        out.extend_from_slice(&self.encode()?);
        Ok(out)
    }

    pub fn decode(data: &[u8]) -> Result<Self, String> {
        if data.len() < 21 {
            return Err("ISO 21496-1 metadata too short".into());
        }
        let min_ver = exif::read_u16(data, 0, true).unwrap();
        let writer_ver = exif::read_u16(data, 2, true).unwrap();
        let flags = data[4];
        let base_n = exif::read_u32(data, 5, true).unwrap();
        let base_d = exif::read_u32(data, 9, true).unwrap();
        let alt_n = exif::read_u32(data, 13, true).unwrap();
        let alt_d = exif::read_u32(data, 17, true).unwrap();
        if base_d == 0 || alt_d == 0 {
            return Err("ISO 21496-1 headroom denominator is zero".into());
        }
        let multichannel = flags & 0x80 != 0;
        let use_base_cs = flags & 0x40 != 0;
        let chan_count = if multichannel { 3 } else { 1 };
        let expected = 21 + chan_count * 40;
        if data.len() < expected {
            return Err(format!(
                "ISO 21496-1 metadata truncated: need {expected} bytes, got {}",
                data.len()
            ));
        }
        let mut channels = Vec::with_capacity(chan_count);
        let mut pos = 21;
        for _ in 0..chan_count {
            let gmin_n = i32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
            let gmin_d = exif::read_u32(data, pos + 4, true).unwrap();
            let gmax_n = i32::from_be_bytes(data[pos + 8..pos + 12].try_into().unwrap());
            let gmax_d = exif::read_u32(data, pos + 12, true).unwrap();
            let gam_n = exif::read_u32(data, pos + 16, true).unwrap();
            let gam_d = exif::read_u32(data, pos + 20, true).unwrap();
            let boff_n = i32::from_be_bytes(data[pos + 24..pos + 28].try_into().unwrap());
            let boff_d = exif::read_u32(data, pos + 28, true).unwrap();
            let aoff_n = i32::from_be_bytes(data[pos + 32..pos + 36].try_into().unwrap());
            let aoff_d = exif::read_u32(data, pos + 36, true).unwrap();
            pos += 40;
            if [gmin_d, gmax_d, gam_d, boff_d, aoff_d].contains(&0) {
                return Err("ISO 21496-1 channel denominator is zero".into());
            }
            channels.push(IsoGainMapChannel {
                gain_map_min: gmin_n as f64 / gmin_d as f64,
                gain_map_max: gmax_n as f64 / gmax_d as f64,
                gamma: gam_n as f64 / gam_d as f64,
                base_offset: boff_n as f64 / boff_d as f64,
                alternate_offset: aoff_n as f64 / aoff_d as f64,
            });
        }
        Ok(Self {
            minimum_version: min_ver,
            writer_version: writer_ver,
            use_base_colour_space: use_base_cs,
            base_hdr_headroom: base_n as f64 / base_d as f64,
            alternate_hdr_headroom: alt_n as f64 / alt_d as f64,
            channels,
        })
    }

    pub fn decode_tmap_payload(data: &[u8]) -> Result<Self, String> {
        if data.len() < 22 || data[0] != 0 {
            return Err("unsupported or truncated tmap derived item payload".into());
        }
        Self::decode(&data[1..])
    }

    pub fn from_apple_headroom(stops: f64) -> Self {
        let clamped = stops.max(0.0);
        Self {
            base_hdr_headroom: 0.0,
            alternate_hdr_headroom: clamped,
            channels: vec![IsoGainMapChannel {
                gain_map_min: 0.0,
                gain_map_max: clamped,
                gamma: 1.0,
                base_offset: 0.0,
                alternate_offset: 0.0,
            }],
            ..Self::default()
        }
    }

    pub fn from_hdrgm_xmp(packets: &[xmp::Xmp]) -> Option<Self> {
        let props = [
            "GainMapMin",
            "GainMapMax",
            "Gamma",
            "OffsetSDR",
            "OffsetHDR",
            "HDRCapacityMin",
            "HDRCapacityMax",
            "BaseRenditionIsHDR",
        ];
        let mut merged: HashMap<&str, String> = HashMap::new();
        for pkt in packets {
            if !pkt.declares(xmp::HDRGM_NS) && !pkt.has(xmp::HDRGM_NS, "Version") {
                continue;
            }
            for &name in &props {
                if !merged.contains_key(name) {
                    if let Some(val) = pkt.get(xmp::HDRGM_NS, name) {
                        merged.insert(name, val);
                    }
                }
            }
        }
        if !merged.contains_key("GainMapMax") {
            return None;
        }
        let gmin_v = parse_xmp_floats(merged.get("GainMapMin").map(String::as_str), 0.0);
        let gmax_v = parse_xmp_floats(merged.get("GainMapMax").map(String::as_str), 1.0);
        let gamma_v = parse_xmp_floats(merged.get("Gamma").map(String::as_str), 1.0);
        let off_sdr_v = parse_xmp_floats(merged.get("OffsetSDR").map(String::as_str), 1.0 / 64.0);
        let off_hdr_v = parse_xmp_floats(merged.get("OffsetHDR").map(String::as_str), 1.0 / 64.0);
        let cap_min = parse_xmp_scalar(merged.get("HDRCapacityMin").map(String::as_str), 0.0);
        let max_gmax = gmax_v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let cap_max = parse_xmp_scalar(merged.get("HDRCapacityMax").map(String::as_str), max_gmax);
        let base_is_hdr = merged
            .get("BaseRenditionIsHDR")
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));

        let is_multi = [&gmin_v, &gmax_v, &gamma_v, &off_sdr_v, &off_hdr_v]
            .iter()
            .any(|v| v.len() == 3);
        let count = if is_multi { 3 } else { 1 };
        let gmin_c = broadcast(&gmin_v, count);
        let gmax_c = broadcast(&gmax_v, count);
        let gamma_c = broadcast(&gamma_v, count);
        let off_sdr_c = broadcast(&off_sdr_v, count);
        let off_hdr_c = broadcast(&off_hdr_v, count);

        let base_headroom = if base_is_hdr { cap_max } else { cap_min };
        let alt_headroom = if base_is_hdr { cap_min } else { cap_max };
        let channels = (0..count)
            .map(|i| IsoGainMapChannel {
                gain_map_min: gmin_c[i],
                gain_map_max: gmax_c[i],
                gamma: gamma_c[i].max(1e-6),
                base_offset: if base_is_hdr {
                    off_hdr_c[i]
                } else {
                    off_sdr_c[i]
                },
                alternate_offset: if base_is_hdr {
                    off_sdr_c[i]
                } else {
                    off_hdr_c[i]
                },
            })
            .collect();

        Some(Self {
            base_hdr_headroom: base_headroom.max(0.0),
            alternate_hdr_headroom: alt_headroom.max(0.0),
            channels,
            ..Self::default()
        })
    }
}

#[derive(Debug, Clone)]
pub struct GraftResult {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub container: String,
    pub before_state: String,
    pub after_state: String,
    pub after_rules_fired: Vec<String>,
    pub primary_sha256: String,
    pub gainmap_sha256: Option<String>,
    pub mdat_sha256: Option<String>,
    pub invariance_verified: bool,
    pub metadata_source: String,
    pub headroom_stops: f64,
    pub orientation_warning: Option<String>,
}

#[derive(Serialize)]
pub struct GraftResultJson<'a> {
    pub input: String,
    pub output: String,
    pub container: &'a str,
    pub before_state: &'a str,
    pub after_state: &'a str,
    pub after_rules_fired: &'a [String],
    pub primary_sha256: &'a str,
    pub invariance_verified: bool,
    pub metadata_source: &'a str,
    pub headroom_stops: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gainmap_sha256: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mdat_sha256: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation_warning: Option<&'a str>,
}

pub(crate) fn round_stops(value: f64) -> f64 {
    format!("{value:.6}").parse::<f64>().unwrap_or(value)
}

impl GraftResult {
    pub fn as_json(&self) -> GraftResultJson<'_> {
        let rounded = round_stops(self.headroom_stops);
        GraftResultJson {
            input: path_posix(&self.input_path),
            output: path_posix(&self.output_path),
            container: &self.container,
            before_state: &self.before_state,
            after_state: &self.after_state,
            after_rules_fired: &self.after_rules_fired,
            primary_sha256: &self.primary_sha256,
            invariance_verified: self.invariance_verified,
            metadata_source: &self.metadata_source,
            headroom_stops: rounded,
            gainmap_sha256: self.gainmap_sha256.as_deref(),
            mdat_sha256: self.mdat_sha256.as_deref(),
            orientation_warning: self.orientation_warning.as_deref(),
        }
    }
}

pub fn is_same_file(left: &Path, right: &Path) -> bool {
    if left.exists() && right.exists() {
        if let Ok(same) = same_file::is_same_file(left, right) {
            if same {
                return true;
            }
        }
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => left == right,
    }
}

pub fn parent_dir_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

pub fn graft(src_path: &Path, out_path: &Path, overwrite: bool) -> Result<GraftResult, GraftError> {
    if !src_path.is_file() {
        return Err(GraftError(format!(
            "source file not found: {}",
            src_path.display()
        )));
    }
    if is_same_file(src_path, out_path) {
        return Err(GraftError(
            "refusing to modify source in place; choose a distinct --output path".into(),
        ));
    }
    let parent = parent_dir_or_dot(out_path);
    if !parent.is_dir() {
        return Err(GraftError(format!(
            "output parent directory does not exist: {}",
            parent.display()
        )));
    }
    if out_path.exists() && !overwrite {
        return Err(GraftError(format!(
            "output already exists (pass --overwrite to replace): {}",
            out_path.display()
        )));
    }

    let before = detect::classify(src_path);
    if before.state == detect::ERROR {
        return Err(GraftError(format!(
            "cannot read source file: {}",
            before.error.as_deref().unwrap_or("unknown")
        )));
    }
    if !before.has_gain_map() {
        return Err(GraftError(format!(
            "source has state '{}'; expected an Apple or Ultra HDR gain map",
            before.state
        )));
    }

    match before.container.as_str() {
        "jpeg" => graft_jpeg(src_path, out_path, &before),
        "isobmff" => graft_isobmff(src_path, out_path, &before),
        other => Err(GraftError(format!("unsupported container: '{other}'"))),
    }
}

fn graft_jpeg(
    src_path: &Path,
    out_path: &Path,
    before: &FileReport,
) -> Result<GraftResult, GraftError> {
    if before.rules_fired.iter().any(|r| r == detect::ISO_JPEG) {
        return Err(GraftError(
            "source JPEG already carries ISO 21496-1 APP2 metadata".into(),
        ));
    }
    let raw = fs::read(src_path).map_err(|e| GraftError(e.to_string()))?;
    let mut win = FileWindow::open(src_path).map_err(|e| GraftError(e.to_string()))?;
    let images = jpeg::walk(&mut win).map_err(|e| GraftError(e.to_string()))?;
    let mpf_index = jpeg::find_mpf(&images[0]);
    if images.len() < 2 {
        return Err(GraftError(
            "source JPEG has no secondary gain map image to graft".into(),
        ));
    }

    let gm_idx =
        detect::locate_jpeg_gain_map_index(&images, before.gain_map.as_ref(), mpf_index.as_ref())
            .unwrap_or(1);
    let slices = slice_jpeg_images(&raw, &images)?;
    let before_pri_sha = sha256_jpeg_entropy(slices[0], &images[0])?;
    let before_gm_sha = sha256_jpeg_entropy(slices[gm_idx], &images[gm_idx])?;

    let (metadata, meta_source) = extract_jpeg_metadata(&images[0], &images[gm_idx]);
    let encoded_meta = metadata.encode().map_err(GraftError)?;

    let mut gm_payload = Vec::with_capacity(detect::ISO_NAMESPACE.len() + encoded_meta.len());
    gm_payload.extend_from_slice(detect::ISO_NAMESPACE);
    gm_payload.extend_from_slice(&encoded_meta);
    let gm_iso_seg = jpeg::build_app_segment(jpeg::APP2, &gm_payload).map_err(GraftError)?;

    let mut new_slices: Vec<Vec<u8>> = slices.iter().map(|s| s.to_vec()).collect();
    new_slices[gm_idx] =
        insert_segment_after_leading_apps(slices[gm_idx], &images[gm_idx], &gm_iso_seg);

    let mut pri_payload = Vec::with_capacity(detect::ISO_NAMESPACE.len() + 4);
    pri_payload.extend_from_slice(detect::ISO_NAMESPACE);
    pri_payload.extend_from_slice(&[0, 0, 0, 0]);
    let pri_iso_seg = jpeg::build_app_segment(jpeg::APP2, &pri_payload).map_err(GraftError)?;

    let secondary_sizes: Vec<usize> = new_slices[1..].iter().map(Vec::len).collect();
    new_slices[0] = rebuild_jpeg_primary(
        slices[0],
        &images[0],
        &pri_iso_seg,
        mpf_index.as_ref(),
        &secondary_sizes,
        gm_idx,
        new_slices[gm_idx].len(),
    )?;

    let assembled: Vec<u8> = new_slices.into_iter().flatten().collect();

    let after_report = atomic_write_and_verify(
        out_path,
        |fh| {
            fh.write_all(&assembled)
                .map_err(|e| GraftError(e.to_string()))
        },
        |tmp_path| {
            let mut after_win =
                FileWindow::open(tmp_path).map_err(|e| GraftError(e.to_string()))?;
            let after_images = jpeg::walk(&mut after_win).map_err(|e| GraftError(e.to_string()))?;
            if after_images.len() != images.len() {
                return Err(GraftError(format!(
                    "grafted JPEG image count changed ({} -> {})",
                    images.len(),
                    after_images.len()
                )));
            }
            let after_raw = fs::read(tmp_path).map_err(|e| GraftError(e.to_string()))?;
            let after_slices = slice_jpeg_images(&after_raw, &after_images)?;
            if sha256_jpeg_entropy(after_slices[0], &after_images[0])? != before_pri_sha {
                return Err(GraftError(
                    "primary JPEG bitstream SHA-256 invariance check failed".into(),
                ));
            }
            if sha256_jpeg_entropy(after_slices[gm_idx], &after_images[gm_idx])? != before_gm_sha {
                return Err(GraftError(
                    "gain map JPEG bitstream SHA-256 invariance check failed".into(),
                ));
            }
            let after = detect::classify(tmp_path);
            if after.error.is_some() || !after.has_gain_map() {
                return Err(GraftError(format!(
                    "grafted JPEG failed classification: {} ({:?})",
                    after.state, after.error
                )));
            }
            if !after.rules_fired.iter().any(|r| r == detect::ISO_JPEG) {
                return Err(GraftError(
                    "grafted JPEG did not pass ISO 21496-1 detection".into(),
                ));
            }
            if after.evidence.iter().any(|e| e.rule == "length-mismatch") {
                return Err(GraftError(
                    "grafted JPEG produced a Container:Directory length mismatch".into(),
                ));
            }
            Ok(after)
        },
    )?;

    Ok(GraftResult {
        input_path: src_path.to_path_buf(),
        output_path: out_path.to_path_buf(),
        container: "jpeg".into(),
        before_state: before.state.clone(),
        after_state: after_report.state,
        after_rules_fired: after_report.rules_fired,
        primary_sha256: before_pri_sha,
        gainmap_sha256: Some(before_gm_sha),
        mdat_sha256: None,
        invariance_verified: true,
        metadata_source: meta_source,
        headroom_stops: metadata.alternate_hdr_headroom,
        orientation_warning: after_report.orientation_mismatch,
    })
}

fn slice_jpeg_images<'a>(
    raw: &'a [u8],
    images: &[jpeg::JpegImage],
) -> Result<Vec<&'a [u8]>, GraftError> {
    let mut offsets: Vec<usize> = Vec::with_capacity(images.len());
    for img in images {
        let start = usize::try_from(img.offset)
            .map_err(|_| GraftError(format!("JPEG image {} offset overflows usize", img.index)))?;
        if start > raw.len() {
            return Err(GraftError(format!(
                "JPEG image {} offset {start} exceeds file length {}",
                img.index,
                raw.len()
            )));
        }
        offsets.push(start);
    }
    let mut sorted = offsets.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out = Vec::with_capacity(images.len());
    for (img, &start) in images.iter().zip(&offsets) {
        let end = sorted
            .iter()
            .copied()
            .find(|&o| o > start)
            .unwrap_or(raw.len());
        if start > end || end > raw.len() {
            return Err(GraftError(format!(
                "JPEG image {} slice [{start}..{end}] is out of bounds for length {}",
                img.index,
                raw.len()
            )));
        }
        out.push(&raw[start..end]);
    }
    Ok(out)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn sha256_jpeg_entropy(img_bytes: &[u8], image: &jpeg::JpegImage) -> Result<String, GraftError> {
    let ent_abs = jpeg::entropy_offset(image)
        .ok_or_else(|| GraftError(format!("JPEG image {} has no SOS marker", image.index)))?;
    let rel = (ent_abs - image.offset) as usize;
    if rel == 0 || rel > img_bytes.len() {
        return Err(GraftError(format!(
            "JPEG image {} entropy offset out of bounds",
            image.index
        )));
    }
    Ok(sha256_hex(&img_bytes[rel..]))
}

fn extract_jpeg_metadata(
    primary: &jpeg::JpegImage,
    secondary: &jpeg::JpegImage,
) -> (IsoGainMapMetadata, String) {
    let pri_xmp: Vec<xmp::Xmp> = jpeg::collect_xmp(primary)
        .into_iter()
        .map(|p| xmp::Xmp::new(p.text))
        .collect();
    let sec_xmp: Vec<xmp::Xmp> = jpeg::collect_xmp(secondary)
        .into_iter()
        .map(|p| xmp::Xmp::new(p.text))
        .collect();
    resolve_gain_map_metadata(&pri_xmp, &sec_xmp, jpeg::read_exif(primary).as_ref())
}

pub(crate) fn parse_gain_map_metadata_opt(
    primary_xmp: &[xmp::Xmp],
    secondary_xmp: &[xmp::Xmp],
    primary_exif: Option<&exif::ExifInfo>,
) -> Option<(IsoGainMapMetadata, String)> {
    let mut combined = Vec::with_capacity(secondary_xmp.len() + primary_xmp.len());
    combined.extend(secondary_xmp.iter().cloned());
    combined.extend(primary_xmp.iter().cloned());
    if let Some(m) = IsoGainMapMetadata::from_hdrgm_xmp(&combined) {
        return Some((m, "hdrgm-xmp".into()));
    }
    for pkt in &combined {
        if let Some(raw_hr) = pkt.get(xmp::HDRGAINMAP_NS, "HDRGainMapHeadroom") {
            if let Ok(linear) = raw_hr.trim().parse::<f64>() {
                if linear.is_finite() && linear > 0.0 {
                    return Some((
                        IsoGainMapMetadata::from_apple_headroom(linear.log2()),
                        "apple-xmp".into(),
                    ));
                }
            }
        }
    }
    if let Some(info) = primary_exif {
        if let (Some(g), Some(h)) = (info.apple_hdr_gain, info.apple_hdr_headroom) {
            let stops = exif::apple_headroom_stops(g, h);
            return Some((
                IsoGainMapMetadata::from_apple_headroom(stops),
                "apple-makernote".into(),
            ));
        }
    }
    None
}

fn resolve_gain_map_metadata(
    primary_xmp: &[xmp::Xmp],
    secondary_xmp: &[xmp::Xmp],
    primary_exif: Option<&exif::ExifInfo>,
) -> (IsoGainMapMetadata, String) {
    parse_gain_map_metadata_opt(primary_xmp, secondary_xmp, primary_exif).unwrap_or_else(|| {
        (
            IsoGainMapMetadata::from_apple_headroom(DEFAULT_APPLE_HEADROOM_STOPS),
            "apple-default".into(),
        )
    })
}

fn insert_segment_after_leading_apps(
    img_bytes: &[u8],
    image: &jpeg::JpegImage,
    new_segment: &[u8],
) -> Vec<u8> {
    let mut insert_at = 2usize;
    for seg in &image.segments {
        let rel_off = (seg.offset - image.offset) as usize;
        if seg.marker == 0xE0 || seg.marker == jpeg::APP1 {
            insert_at = rel_off + 4 + seg.payload.len();
        } else {
            break;
        }
    }
    let mut out = Vec::with_capacity(img_bytes.len() + new_segment.len());
    out.extend_from_slice(&img_bytes[..insert_at]);
    out.extend_from_slice(new_segment);
    out.extend_from_slice(&img_bytes[insert_at..]);
    out
}

fn rebuild_jpeg_primary(
    primary_bytes: &[u8],
    primary: &jpeg::JpegImage,
    iso_segment: &[u8],
    mpf_index: Option<&jpeg::MpfIndex>,
    secondary_sizes: &[usize],
    gm_idx: usize,
    new_gm_size: usize,
) -> Result<Vec<u8>, GraftError> {
    let mpf_seg = primary
        .app_segments(jpeg::APP2, jpeg::MPF_ID)
        .first()
        .copied();
    let big_endian = mpf_index.is_none_or(|m| m.big_endian);

    let mut leading_apps: Vec<Vec<u8>> = Vec::new();
    let mut after_apps: Vec<Vec<u8>> = Vec::new();
    let mut past_leading = false;
    let mut sos_rel = None;

    for seg in &primary.segments {
        let rel_off = (seg.offset - primary.offset) as usize;
        if seg.marker == jpeg::SOS {
            sos_rel = Some(rel_off);
            break;
        }
        if mpf_seg.is_some_and(|m| m.offset == seg.offset) {
            continue;
        }
        let seg_end = if jpeg::is_standalone(seg.marker) {
            rel_off + 2
        } else {
            rel_off + 4 + seg.payload.len()
        };
        let seg_bytes = if seg.marker == jpeg::APP1 && seg.payload.starts_with(jpeg::XMP_ID) {
            patch_xmp_gainmap_length(&seg.payload, new_gm_size)?
        } else {
            primary_bytes[rel_off..seg_end].to_vec()
        };
        if !past_leading && (seg.marker == 0xE0 || seg.marker == jpeg::APP1) {
            leading_apps.push(seg_bytes);
        } else {
            past_leading = true;
            after_apps.push(seg_bytes);
        }
    }

    let sos_rel = sos_rel.ok_or_else(|| GraftError("primary JPEG has no SOS segment".into()))?;
    let mut prefix = vec![0xFF, 0xD8];
    for s in &leading_apps {
        prefix.extend_from_slice(s);
    }
    prefix.extend_from_slice(iso_segment);

    let mut suffix = Vec::new();
    for s in &after_apps {
        suffix.extend_from_slice(s);
    }
    suffix.extend_from_slice(&primary_bytes[sos_rel..]);

    let mut attrs = vec![0x0003_0000u32];
    attrs.resize(1 + secondary_sizes.len(), 0);
    if let Some(mpf) = mpf_index {
        for (i, img) in mpf.images.iter().enumerate() {
            if i < attrs.len() {
                attrs[i] = img.attribute;
            }
        }
    }
    if gm_idx < attrs.len() && jpeg::is_mp_non_gainmap(attrs[gm_idx] & 0x00FF_FFFF) {
        attrs[gm_idx] = 0;
    }

    let mut probe_entries = vec![(attrs[0], 0u32, 0u32)];
    for (i, &sz) in secondary_sizes.iter().enumerate() {
        probe_entries.push((attrs[i + 1], sz as u32, 0));
    }
    let probe_mpf = jpeg::build_mpf_app2(&probe_entries, big_endian).map_err(GraftError)?;
    let primary_size = prefix.len() + probe_mpf.len() + suffix.len();
    let mpf_tiff_base = prefix.len() + 4 + jpeg::MPF_ID.len();

    let mut real_entries = vec![(attrs[0], primary_size as u32, 0u32)];
    let mut cursor = primary_size;
    for (i, &sz) in secondary_sizes.iter().enumerate() {
        real_entries.push((attrs[i + 1], sz as u32, (cursor - mpf_tiff_base) as u32));
        cursor += sz;
    }
    let real_mpf = jpeg::build_mpf_app2(&real_entries, big_endian).map_err(GraftError)?;
    if real_mpf.len() != probe_mpf.len() {
        return Err(GraftError("internal MPF layout length mismatch".into()));
    }
    let mut out = Vec::with_capacity(primary_size);
    out.extend_from_slice(&prefix);
    out.extend_from_slice(&real_mpf);
    out.extend_from_slice(&suffix);
    Ok(out)
}

fn patch_xmp_gainmap_length(app1_payload: &[u8], new_length: usize) -> Result<Vec<u8>, GraftError> {
    let body = app1_payload
        .strip_prefix(jpeg::XMP_ID)
        .ok_or_else(|| GraftError("XMP APP1 segment missing identifier".into()))?;
    let has_trailing_nul = body.ends_with(&[0]);
    let trimmed = match body.iter().rposition(|&b| b != 0) {
        Some(idx) => &body[..=idx],
        None => &[],
    };
    let text = String::from_utf8_lossy(trimmed);
    let prefixes = xmp::Xmp::new(text.as_ref()).prefixes_for(xmp::ITEM_NS);
    if prefixes.is_empty() {
        return jpeg::build_app_segment(jpeg::APP1, app1_payload).map_err(GraftError);
    }
    let pfx = prefixes
        .iter()
        .map(|p| regex::escape(p))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = format!(
        r#"(?s)((?:^|[\s<])(?:{pfx}):Semantic\s*=\s*(?:"GainMap"|'GainMap')[^>]*?\s(?:{pfx}):Length\s*=\s*["'])(\d+)(["'])|((?:^|[\s<])(?:{pfx}):Length\s*=\s*["'])(\d+)(["'][^>]*?\s(?:{pfx}):Semantic\s*=\s*(?:"GainMap"|'GainMap'))"#
    );
    let re = Regex::new(&pattern).map_err(|e| GraftError(e.to_string()))?;
    let mut matched = false;
    let patched = re.replace_all(&text, |caps: &Captures<'_>| {
        matched = true;
        if let (Some(a), Some(b)) = (caps.get(1), caps.get(3)) {
            format!("{}{}{}", a.as_str(), new_length, b.as_str())
        } else {
            format!(
                "{}{}{}",
                caps.get(4).unwrap().as_str(),
                new_length,
                caps.get(6).unwrap().as_str()
            )
        }
    });
    if !matched {
        return jpeg::build_app_segment(jpeg::APP1, app1_payload).map_err(GraftError);
    }
    let mut full = Vec::with_capacity(jpeg::XMP_ID.len() + patched.len() + 1);
    full.extend_from_slice(jpeg::XMP_ID);
    full.extend_from_slice(patched.as_bytes());
    if has_trailing_nul {
        full.push(0);
    }
    jpeg::build_app_segment(jpeg::APP1, &full).map_err(GraftError)
}

fn graft_isobmff(
    src_path: &Path,
    out_path: &Path,
    before: &FileReport,
) -> Result<GraftResult, GraftError> {
    if before.rules_fired.iter().any(|r| r == detect::ISO_HEIF) {
        return Err(GraftError(
            "source ISOBMFF already carries an ISO 21496-1 tmap item".into(),
        ));
    }
    let mut win = FileWindow::open(src_path).map_err(|e| GraftError(e.to_string()))?;
    let win_size = win.size;
    let top_boxes =
        isobmff::iter_boxes(&mut win, 0, win_size).map_err(|e| GraftError(e.to_string()))?;
    let meta = isobmff::read_meta(&mut win)
        .map_err(|e| GraftError(e.to_string()))?
        .ok_or_else(|| {
            GraftError("source ISOBMFF has no readable meta box or primary item".into())
        })?;
    let primary_id = meta.primary_item.ok_or_else(|| {
        GraftError("source ISOBMFF has no readable meta box or primary item".into())
    })?;
    let gain_map_id = before
        .gain_map
        .as_ref()
        .and_then(|g| g.item_id)
        .ok_or_else(|| {
            GraftError("source ISOBMFF has no resolved gain map item_id to bridge".into())
        })?;
    if gain_map_id == primary_id {
        return Err(GraftError(
            "gain map item_id collides with primary item_id".into(),
        ));
    }
    let mdat_boxes: Vec<&isobmff::IsoBox> =
        top_boxes.iter().filter(|b| b.box_type == "mdat").collect();
    if mdat_boxes.is_empty() {
        return Err(GraftError("source ISOBMFF has no mdat box".into()));
    }

    let before_mdat_sha = sha256_mdat_boxes(&mut win, &mdat_boxes)?;
    let tracked_ids = tracked_isobmff_items(&meta, primary_id, gain_map_id);
    let before_item_hashes = hash_iloc_items(&mut win, &meta, &tracked_ids);

    let (metadata, meta_source) =
        extract_isobmff_metadata(&mut win, &meta, primary_id, gain_map_id);
    let tmap_payload = metadata.encode_tmap_payload().map_err(GraftError)?;
    let tmap_id = next_unique_id(
        meta.items
            .iter()
            .map(|i| i.item_id)
            .chain(meta.group_ids.iter().copied()),
        "tmap item_id",
    )?;

    let ftyp_box = top_boxes
        .iter()
        .find(|b| b.box_type == "ftyp")
        .ok_or_else(|| GraftError("source ISOBMFF is missing required ftyp or meta box".into()))?;
    let meta_box = top_boxes
        .iter()
        .find(|b| b.box_type == "meta")
        .ok_or_else(|| GraftError("source ISOBMFF is missing required ftyp or meta box".into()))?;

    let new_ftyp = rebuild_ftyp_with_tmap(ftyp_box)?;
    let new_meta = rebuild_isobmff_meta(
        &mut win,
        &top_boxes,
        ftyp_box,
        &new_ftyp,
        meta_box,
        &meta,
        primary_id,
        gain_map_id,
        tmap_id,
        &tmap_payload,
    )?;

    let primary_sha = before_item_hashes
        .get(&primary_id)
        .cloned()
        .unwrap_or_else(|| before_mdat_sha.clone());

    let after_report = atomic_write_and_verify(
        out_path,
        |fh| {
            for b in &top_boxes {
                if b.offset == ftyp_box.offset {
                    fh.write_all(&new_ftyp)
                        .map_err(|e| GraftError(e.to_string()))?;
                } else if b.offset == meta_box.offset {
                    fh.write_all(&new_meta)
                        .map_err(|e| GraftError(e.to_string()))?;
                } else {
                    copy_window_range(&mut win, b.offset, b.size, fh)?;
                }
            }
            Ok(())
        },
        |tmp_path| {
            let mut after_win =
                FileWindow::open(tmp_path).map_err(|e| GraftError(e.to_string()))?;
            let after_size = after_win.size;
            let after_top = isobmff::iter_boxes(&mut after_win, 0, after_size)
                .map_err(|e| GraftError(e.to_string()))?;
            let after_mdat: Vec<&isobmff::IsoBox> =
                after_top.iter().filter(|b| b.box_type == "mdat").collect();
            if sha256_mdat_boxes(&mut after_win, &after_mdat)? != before_mdat_sha {
                return Err(GraftError(
                    "ISOBMFF mdat payload SHA-256 invariance check failed".into(),
                ));
            }
            let after_meta = isobmff::read_meta(&mut after_win)
                .map_err(|e| GraftError(e.to_string()))?
                .ok_or_else(|| GraftError("grafted ISOBMFF meta box could not be parsed".into()))?;
            if !before_item_hashes.is_empty() {
                let after_hashes = hash_iloc_items(&mut after_win, &after_meta, &tracked_ids);
                if after_hashes != before_item_hashes {
                    return Err(GraftError(
                        "ISOBMFF primary/gain-map iloc item SHA-256 invariance check failed".into(),
                    ));
                }
            }
            if meta.iloc.is_some() {
                let resolved_tmap = isobmff::read_item_data(
                    &mut after_win,
                    &after_meta,
                    tmap_id,
                    isobmff::MAX_PAYLOAD,
                );
                if resolved_tmap.as_deref() != Some(tmap_payload.as_slice()) {
                    return Err(GraftError(
                        "grafted tmap iloc extent does not resolve to payload".into(),
                    ));
                }
            }
            let after = detect::classify(tmp_path);
            if after.error.is_some() || after.state != detect::ISO_HEIF {
                return Err(GraftError(format!(
                    "grafted ISOBMFF failed ISO 21496-1 check: {} ({:?})",
                    after.state, after.error
                )));
            }
            if after.gain_map.as_ref().and_then(|g| g.item_id) != Some(gain_map_id) {
                return Err(GraftError(
                    "grafted ISOBMFF tmap does not point to original gain map item".into(),
                ));
            }
            Ok(after)
        },
    )?;

    Ok(GraftResult {
        input_path: src_path.to_path_buf(),
        output_path: out_path.to_path_buf(),
        container: "isobmff".into(),
        before_state: before.state.clone(),
        after_state: after_report.state,
        after_rules_fired: after_report.rules_fired,
        primary_sha256: primary_sha,
        gainmap_sha256: before_item_hashes.get(&gain_map_id).cloned(),
        mdat_sha256: Some(before_mdat_sha),
        invariance_verified: true,
        metadata_source: meta_source,
        headroom_stops: metadata.alternate_hdr_headroom,
        orientation_warning: after_report.orientation_mismatch,
    })
}

fn sha256_mdat_boxes(
    win: &mut FileWindow,
    mdat_boxes: &[&isobmff::IsoBox],
) -> Result<String, GraftError> {
    let mut hasher = Sha256::new();
    for b in mdat_boxes {
        let mut pos = b.body_offset();
        let mut remaining = b.size - b.header_size;
        while remaining > 0 {
            let chunk = win
                .read_at(pos, remaining.min(CHUNK as u64) as usize)
                .map_err(|e| GraftError(e.to_string()))?;
            if chunk.is_empty() {
                return Err(GraftError(
                    "unexpected EOF while hashing mdat payload".into(),
                ));
            }
            hasher.update(&chunk);
            pos += chunk.len() as u64;
            remaining -= chunk.len() as u64;
        }
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn tracked_isobmff_items(meta: &isobmff::MetaBox, primary_id: u32, gain_map_id: u32) -> Vec<u32> {
    let mut ids = vec![primary_id, gain_map_id];
    ids.extend(meta.references_from(primary_id, "dimg"));
    ids.extend(meta.references_from(gain_map_id, "dimg"));
    let mut out = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn hash_iloc_items(
    win: &mut FileWindow,
    meta: &isobmff::MetaBox,
    item_ids: &[u32],
) -> HashMap<u32, String> {
    let mut hashes = HashMap::new();
    if meta.iloc.is_none() {
        return hashes;
    }
    for &id in item_ids {
        if let Some(data) = isobmff::read_item_data(win, meta, id, 64 << 20) {
            hashes.insert(id, sha256_hex(&data));
        }
    }
    hashes
}

pub(crate) fn extract_isobmff_metadata_opt(
    win: &mut FileWindow,
    meta: &isobmff::MetaBox,
    primary_id: u32,
    gain_map_id: u32,
) -> Option<(IsoGainMapMetadata, String)> {
    let mime_ids: HashSet<u32> = meta
        .items
        .iter()
        .filter(|i| i.item_type == "mime")
        .map(|i| i.item_id)
        .collect();
    let collect = |w: &mut FileWindow, target: u32| -> Vec<xmp::Xmp> {
        let mut out = Vec::new();
        for item_id in meta.references_to(target, "cdsc") {
            if !mime_ids.contains(&item_id) {
                continue;
            }
            if let Some(blob) = isobmff::read_item_data(w, meta, item_id, isobmff::MAX_PAYLOAD) {
                out.push(xmp::Xmp::new(String::from_utf8_lossy(&blob).into_owned()));
            }
        }
        out
    };
    let pri_xmp = collect(win, primary_id);
    let sec_xmp = collect(win, gain_map_id);
    let pri_exif = isobmff::read_item_exif(win, meta, primary_id);
    parse_gain_map_metadata_opt(&pri_xmp, &sec_xmp, pri_exif.as_ref())
}

fn extract_isobmff_metadata(
    win: &mut FileWindow,
    meta: &isobmff::MetaBox,
    primary_id: u32,
    gain_map_id: u32,
) -> (IsoGainMapMetadata, String) {
    extract_isobmff_metadata_opt(win, meta, primary_id, gain_map_id).unwrap_or_else(|| {
        (
            IsoGainMapMetadata::from_apple_headroom(DEFAULT_APPLE_HEADROOM_STOPS),
            "apple-default".into(),
        )
    })
}

fn rebuild_ftyp_with_tmap(ftyp_box: &isobmff::IsoBox) -> Result<Vec<u8>, GraftError> {
    if ftyp_box.payload.len() < 8 {
        return Err(GraftError("source ISOBMFF has truncated ftyp box".into()));
    }
    let mut body = ftyp_box.payload.clone();
    let mut has_tmap = false;
    let mut pos = 8;
    while pos + 4 <= body.len() {
        if &body[pos..pos + 4] == b"tmap" {
            has_tmap = true;
            break;
        }
        pos += 4;
    }
    if !has_tmap {
        body.extend_from_slice(b"tmap");
    }
    Ok(isobmff::pack_box("ftyp", &body))
}

#[allow(clippy::too_many_arguments)]
fn rebuild_isobmff_meta(
    win: &mut FileWindow,
    top_boxes: &[isobmff::IsoBox],
    ftyp_box: &isobmff::IsoBox,
    new_ftyp: &[u8],
    meta_box: &isobmff::IsoBox,
    meta: &isobmff::MetaBox,
    primary_id: u32,
    gain_map_id: u32,
    tmap_id: u32,
    tmap_payload: &[u8],
) -> Result<Vec<u8>, GraftError> {
    let child_start = isobmff::children_start(win, meta_box)
        .map_err(|e| GraftError(e.to_string()))?
        .ok_or_else(|| GraftError("could not locate meta child boxes".into()))?;
    let meta_prefix = win
        .read_at(
            meta_box.body_offset(),
            (child_start - meta_box.body_offset()) as usize,
        )
        .map_err(|e| GraftError(e.to_string()))?;
    let children = isobmff::iter_boxes(win, child_start, meta_box.offset + meta_box.size)
        .map_err(|e| GraftError(e.to_string()))?;

    let old_idat_body = match children.iter().find(|c| c.box_type == "idat") {
        Some(c) => win
            .read_at(c.body_offset(), (c.size - c.header_size) as usize)
            .map_err(|e| GraftError(e.to_string()))?,
        None => Vec::new(),
    };
    let tmap_idat_offset = old_idat_body.len() as u64;
    let mut new_idat_body = old_idat_body;
    new_idat_body.extend_from_slice(tmap_payload);
    let new_idat = isobmff::pack_box("idat", &new_idat_body);

    let mut new_children: Vec<Vec<u8>> = Vec::new();
    let mut saw_iref = false;
    let mut saw_grpl = false;
    let mut saw_idat = false;
    let mut iloc_slot: Option<usize> = None;

    for child in &children {
        let raw_child = win
            .read_at(child.offset, child.size as usize)
            .map_err(|e| GraftError(e.to_string()))?;
        match child.box_type.as_str() {
            "iinf" => new_children.push(patch_iinf(&child.payload, tmap_id)?),
            "iref" => {
                saw_iref = true;
                new_children.push(patch_iref(
                    &child.payload,
                    tmap_id,
                    primary_id,
                    gain_map_id,
                )?);
            }
            "iprp" => new_children.push(patch_iprp(win, child, meta, primary_id, tmap_id)?),
            "grpl" => {
                saw_grpl = true;
                new_children.push(patch_grpl(&child.payload, tmap_id, primary_id, meta)?);
            }
            "idat" => {
                saw_idat = true;
                new_children.push(new_idat.clone());
            }
            "iloc" => {
                iloc_slot = Some(new_children.len());
                new_children.push(Vec::new());
            }
            _ => new_children.push(raw_child),
        }
    }
    if !saw_iref {
        new_children.push(build_iref(tmap_id, primary_id, gain_map_id));
    }
    if !saw_grpl {
        new_children.push(build_grpl(tmap_id, primary_id, meta)?);
    }
    if !saw_idat {
        new_children.push(new_idat);
    }

    let (Some(slot), Some(orig_iloc)) = (iloc_slot, meta.iloc.as_ref()) else {
        let mut body = meta_prefix;
        for c in &new_children {
            body.extend_from_slice(c);
        }
        return Ok(isobmff::pack_box("meta", &body));
    };

    let mut base_iloc = append_tmap_to_iloc(
        orig_iloc,
        tmap_id,
        tmap_idat_offset,
        tmap_payload.len() as u64,
    );
    let mut probe_iloc_bytes = isobmff::serialize_iloc(&base_iloc);
    new_children[slot] = probe_iloc_bytes.clone();
    let mut probe_meta = pack_meta(&meta_prefix, &new_children);
    let mut shifts = compute_top_box_shifts(
        top_boxes,
        ftyp_box.offset,
        new_ftyp.len() as u64,
        meta_box.offset,
        probe_meta.len() as u64,
    );
    let mut shifted = shift_iloc_offsets(&base_iloc, &shifts);

    if needs_64bit_iloc(&shifted) {
        base_iloc = isobmff::IlocBox {
            version: base_iloc.version,
            offset_size: if base_iloc.offset_size > 0 { 8 } else { 0 },
            length_size: base_iloc.length_size,
            base_offset_size: if base_iloc.base_offset_size > 0 { 8 } else { 0 },
            index_size: base_iloc.index_size,
            items: base_iloc.items,
        };
        probe_iloc_bytes = isobmff::serialize_iloc(&base_iloc);
        new_children[slot] = probe_iloc_bytes.clone();
        probe_meta = pack_meta(&meta_prefix, &new_children);
        shifts = compute_top_box_shifts(
            top_boxes,
            ftyp_box.offset,
            new_ftyp.len() as u64,
            meta_box.offset,
            probe_meta.len() as u64,
        );
        shifted = shift_iloc_offsets(&base_iloc, &shifts);
    }

    let final_iloc = isobmff::serialize_iloc(&shifted);
    if final_iloc.len() != probe_iloc_bytes.len() {
        return Err(GraftError("internal iloc layout length mismatch".into()));
    }
    new_children[slot] = final_iloc;
    Ok(pack_meta(&meta_prefix, &new_children))
}

fn pack_meta(prefix: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut body = prefix.to_vec();
    for c in children {
        body.extend_from_slice(c);
    }
    isobmff::pack_box("meta", &body)
}

fn patch_iinf(payload: &[u8], tmap_id: u32) -> Result<Vec<u8>, GraftError> {
    if payload.len() < 4 {
        return Err(GraftError("truncated iinf box header".into()));
    }
    let version = payload[0];
    let flags = ((payload[1] as u32) << 16) | ((payload[2] as u32) << 8) | payload[3] as u32;
    let (count, existing_start) = if version == 0 {
        let c = exif::read_u16(payload, 4, true)
            .ok_or_else(|| GraftError("truncated iinf v0 entry count".into()))?;
        (c as u32, 6)
    } else {
        let c = exif::read_u32(payload, 4, true)
            .ok_or_else(|| GraftError("truncated iinf v1 entry count".into()))?;
        (c, 8)
    };
    let existing = payload
        .get(existing_start..)
        .ok_or_else(|| GraftError("truncated iinf box payload".into()))?;
    let new_count = count
        .checked_add(1)
        .ok_or_else(|| GraftError("iinf entry count overflow".into()))?;
    let out_version = if version > 0 || new_count > 0xFFFF || tmap_id > 0xFFFF {
        1
    } else {
        0
    };
    let infe_ver = if tmap_id > 0xFFFF { 3 } else { 2 };
    let mut infe_payload = Vec::new();
    if infe_ver == 3 {
        infe_payload.extend_from_slice(&tmap_id.to_be_bytes());
    } else {
        infe_payload.extend_from_slice(&(tmap_id as u16).to_be_bytes());
    }
    infe_payload.extend_from_slice(&0u16.to_be_bytes());
    infe_payload.extend_from_slice(b"tmapGMap\x00");
    let new_infe = isobmff::pack_full_box("infe", infe_ver, 0, &infe_payload);

    let mut body = Vec::new();
    if out_version == 0 {
        body.extend_from_slice(&(new_count as u16).to_be_bytes());
    } else {
        body.extend_from_slice(&new_count.to_be_bytes());
    }
    body.extend_from_slice(existing);
    body.extend_from_slice(&new_infe);
    Ok(isobmff::pack_full_box("iinf", out_version, flags, &body))
}

fn push_id(out: &mut Vec<u8>, id: u32, width: usize) {
    if width == 4 {
        out.extend_from_slice(&id.to_be_bytes());
    } else {
        out.extend_from_slice(&(id as u16).to_be_bytes());
    }
}

fn build_dimg_entry(tmap_id: u32, primary_id: u32, gain_map_id: u32, width: usize) -> Vec<u8> {
    let mut payload = Vec::new();
    push_id(&mut payload, tmap_id, width);
    payload.extend_from_slice(&2u16.to_be_bytes());
    push_id(&mut payload, primary_id, width);
    push_id(&mut payload, gain_map_id, width);
    isobmff::pack_box("dimg", &payload)
}

fn patch_iref(
    payload: &[u8],
    tmap_id: u32,
    primary_id: u32,
    gain_map_id: u32,
) -> Result<Vec<u8>, GraftError> {
    if payload.len() < 4 {
        return Err(GraftError("truncated iref box header".into()));
    }
    let version = payload[0];
    let flags = ((payload[1] as u32) << 16) | ((payload[2] as u32) << 8) | payload[3] as u32;
    let max_id = tmap_id.max(primary_id).max(gain_map_id);
    if version == 0 && max_id <= 0xFFFF {
        let mut body = payload[4..].to_vec();
        body.extend_from_slice(&build_dimg_entry(tmap_id, primary_id, gain_map_id, 2));
        return Ok(isobmff::pack_full_box("iref", 0, flags, &body));
    }
    if version > 0 {
        let mut body = payload[4..].to_vec();
        body.extend_from_slice(&build_dimg_entry(tmap_id, primary_id, gain_map_id, 4));
        return Ok(isobmff::pack_full_box("iref", version, flags, &body));
    }
    let mut upgraded = Vec::new();
    for r in isobmff::parse_iref(payload) {
        let mut p = Vec::new();
        push_id(&mut p, r.from_id, 4);
        p.extend_from_slice(&(r.to_ids.len() as u16).to_be_bytes());
        for to in r.to_ids {
            push_id(&mut p, to, 4);
        }
        upgraded.extend_from_slice(&isobmff::pack_box(&r.ref_type, &p));
    }
    upgraded.extend_from_slice(&build_dimg_entry(tmap_id, primary_id, gain_map_id, 4));
    Ok(isobmff::pack_full_box("iref", 1, flags, &upgraded))
}

fn build_iref(tmap_id: u32, primary_id: u32, gain_map_id: u32) -> Vec<u8> {
    let max_id = tmap_id.max(primary_id).max(gain_map_id);
    let ver = u8::from(max_id > 0xFFFF);
    let entry = build_dimg_entry(
        tmap_id,
        primary_id,
        gain_map_id,
        if ver == 1 { 4 } else { 2 },
    );
    isobmff::pack_full_box("iref", ver, 0, &entry)
}

fn patch_iprp(
    win: &mut FileWindow,
    iprp_box: &isobmff::IsoBox,
    meta: &isobmff::MetaBox,
    primary_id: u32,
    tmap_id: u32,
) -> Result<Vec<u8>, GraftError> {
    let tmap_props: Vec<u32> = meta
        .ipma_associations
        .get(&primary_id)
        .map(|list| {
            list.iter()
                .copied()
                .filter(|&idx| {
                    idx >= 1
                        && (idx as usize) <= meta.ipco_types.len()
                        && matches!(
                            meta.ipco_types[idx as usize - 1].as_str(),
                            "ispe" | "irot" | "imir"
                        )
                })
                .collect()
        })
        .unwrap_or_default();
    if tmap_props.is_empty() {
        return win
            .read_at(iprp_box.offset, iprp_box.size as usize)
            .map_err(|e| GraftError(e.to_string()));
    }
    let children =
        isobmff::iter_boxes(win, iprp_box.body_offset(), iprp_box.offset + iprp_box.size)
            .map_err(|e| GraftError(e.to_string()))?;
    let mut rebuilt = Vec::new();
    let mut patched = false;
    for child in &children {
        if child.box_type == "ipma" && !patched && child.payload.len() >= 8 {
            rebuilt.extend_from_slice(&append_ipma_entry(&child.payload, tmap_id, &tmap_props)?);
            patched = true;
        } else {
            let raw = win
                .read_at(child.offset, child.size as usize)
                .map_err(|e| GraftError(e.to_string()))?;
            rebuilt.extend_from_slice(&raw);
        }
    }
    Ok(isobmff::pack_box("iprp", &rebuilt))
}

fn append_ipma_entry(
    payload: &[u8],
    item_id: u32,
    prop_indices: &[u32],
) -> Result<Vec<u8>, GraftError> {
    if payload.len() < 8 {
        return Err(GraftError("truncated ipma box header".into()));
    }
    let version = payload[0];
    let flags = ((payload[1] as u32) << 16) | ((payload[2] as u32) << 8) | payload[3] as u32;
    let entry_count = exif::read_u32(payload, 4, true).unwrap_or(0);
    let upgrade = version < 1 && item_id > 0xFFFF;
    let out_version = if upgrade { 1 } else { version };
    let id_width = if out_version < 1 { 2 } else { 4 };
    let idx_width = if flags & 1 != 0 { 2 } else { 1 };
    let new_count = entry_count
        .checked_add(1)
        .ok_or_else(|| GraftError("ipma entry count overflows u32".into()))?;
    let prop_count = u8::try_from(prop_indices.len())
        .map_err(|_| GraftError("ipma property association count overflows u8".into()))?;
    let mut body = Vec::new();
    body.extend_from_slice(&new_count.to_be_bytes());
    if upgrade {
        let mut pos = 8usize;
        for _ in 0..entry_count {
            let header_end = pos
                .checked_add(3)
                .ok_or_else(|| GraftError("ipma entry offset overflow".into()))?;
            if header_end > payload.len() {
                return Err(GraftError("truncated ipma entry".into()));
            }
            let old_id = exif::read_u16(payload, pos, true).unwrap() as u32;
            let assoc_count = payload[pos + 2] as usize;
            let assocs_len = assoc_count
                .checked_mul(idx_width)
                .ok_or_else(|| GraftError("ipma association length overflow".into()))?;
            let assocs_end = header_end
                .checked_add(assocs_len)
                .ok_or_else(|| GraftError("ipma association offset overflow".into()))?;
            let assocs = payload
                .get(header_end..assocs_end)
                .ok_or_else(|| GraftError("truncated ipma association list".into()))?;
            push_id(&mut body, old_id, 4);
            body.push(assoc_count as u8);
            body.extend_from_slice(assocs);
            pos = assocs_end;
        }
    } else {
        body.extend_from_slice(&payload[8..]);
    }
    push_id(&mut body, item_id, id_width);
    body.push(prop_count);
    for &idx in prop_indices {
        if idx_width == 2 {
            body.extend_from_slice(&(idx as u16).to_be_bytes());
        } else {
            body.push(idx as u8);
        }
    }
    Ok(isobmff::pack_full_box("ipma", out_version, flags, &body))
}

fn next_unique_id(ids: impl IntoIterator<Item = u32>, label: &str) -> Result<u32, GraftError> {
    ids.into_iter()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| GraftError(format!("cannot allocate {label}: u32 overflow")))
}

fn build_altr_box(
    tmap_id: u32,
    primary_id: u32,
    meta: &isobmff::MetaBox,
    extra_group_ids: &[u32],
) -> Result<Vec<u8>, GraftError> {
    let group_id = next_unique_id(
        meta.items
            .iter()
            .map(|i| i.item_id)
            .chain(std::iter::once(tmap_id))
            .chain(meta.group_ids.iter().copied())
            .chain(extra_group_ids.iter().copied()),
        "grpl group_id",
    )?;
    let mut payload = Vec::with_capacity(16);
    payload.extend_from_slice(&group_id.to_be_bytes());
    payload.extend_from_slice(&2u32.to_be_bytes());
    payload.extend_from_slice(&tmap_id.to_be_bytes());
    payload.extend_from_slice(&primary_id.to_be_bytes());
    Ok(isobmff::pack_full_box("altr", 0, 0, &payload))
}

fn patch_grpl(
    payload: &[u8],
    tmap_id: u32,
    primary_id: u32,
    meta: &isobmff::MetaBox,
) -> Result<Vec<u8>, GraftError> {
    let existing = isobmff::parse_grpl_group_ids(payload);
    let mut body = payload.to_vec();
    body.extend_from_slice(&build_altr_box(tmap_id, primary_id, meta, &existing)?);
    Ok(isobmff::pack_box("grpl", &body))
}

fn build_grpl(
    tmap_id: u32,
    primary_id: u32,
    meta: &isobmff::MetaBox,
) -> Result<Vec<u8>, GraftError> {
    Ok(isobmff::pack_box(
        "grpl",
        &build_altr_box(tmap_id, primary_id, meta, &[])?,
    ))
}

fn append_tmap_to_iloc(
    iloc: &isobmff::IlocBox,
    tmap_id: u32,
    idat_offset: u64,
    length: u64,
) -> isobmff::IlocBox {
    let mut items = iloc.items.clone();
    items.push(isobmff::IlocItem {
        item_id: tmap_id,
        construction_method: 1,
        data_ref_index: 0,
        base_offset: 0,
        extents: vec![isobmff::IlocExtent {
            index: 0,
            offset: idat_offset,
            length,
        }],
    });
    isobmff::IlocBox {
        version: iloc.version.max(if tmap_id > 0xFFFF { 2 } else { 1 }),
        offset_size: iloc.offset_size.max(4),
        length_size: iloc.length_size.max(4),
        base_offset_size: iloc.base_offset_size,
        index_size: iloc.index_size,
        items,
    }
}

fn compute_top_box_shifts(
    top_boxes: &[isobmff::IsoBox],
    ftyp_old_offset: u64,
    new_ftyp_size: u64,
    meta_old_offset: u64,
    new_meta_size: u64,
) -> Vec<(u64, u64, i128)> {
    let mut shifts = Vec::new();
    let mut new_pos = 0u64;
    for b in top_boxes {
        if b.offset == ftyp_old_offset {
            new_pos += new_ftyp_size;
        } else if b.offset == meta_old_offset {
            new_pos += new_meta_size;
        } else {
            shifts.push((
                b.offset,
                b.offset + b.size,
                new_pos as i128 - b.offset as i128,
            ));
            new_pos += b.size;
        }
    }
    shifts
}

fn delta_for_offset(pos: u64, shifts: &[(u64, u64, i128)]) -> i128 {
    for &(start, end, delta) in shifts {
        if start <= pos && pos < end {
            return delta;
        }
    }
    shifts.last().map_or(0, |s| s.2)
}

fn shift_iloc_offsets(iloc: &isobmff::IlocBox, shifts: &[(u64, u64, i128)]) -> isobmff::IlocBox {
    let items = iloc
        .items
        .iter()
        .map(|item| {
            if item.construction_method != 0 {
                return item.clone();
            }
            if iloc.base_offset_size > 0 && item.base_offset > 0 {
                let first_abs = item
                    .base_offset
                    .saturating_add(item.extents.first().map_or(0, |e| e.offset));
                let delta = delta_for_offset(first_abs, shifts);
                let shifted = (item.base_offset as i128 + delta).max(0) as u64;
                isobmff::IlocItem {
                    base_offset: shifted,
                    ..item.clone()
                }
            } else {
                let extents = item
                    .extents
                    .iter()
                    .map(|e| {
                        let delta = delta_for_offset(e.offset, shifts);
                        isobmff::IlocExtent {
                            index: e.index,
                            offset: (e.offset as i128 + delta).max(0) as u64,
                            length: e.length,
                        }
                    })
                    .collect();
                isobmff::IlocItem {
                    extents,
                    ..item.clone()
                }
            }
        })
        .collect();
    isobmff::IlocBox {
        items,
        ..iloc.clone()
    }
}

fn needs_64bit_iloc(iloc: &isobmff::IlocBox) -> bool {
    let max_u32 = u32::MAX as u64;
    iloc.items.iter().any(|item| {
        (iloc.base_offset_size == 4 && item.base_offset > max_u32)
            || (iloc.offset_size == 4 && item.extents.iter().any(|e| e.offset > max_u32))
    })
}

fn copy_window_range(
    win: &mut FileWindow,
    offset: u64,
    length: u64,
    fh: &mut dyn Write,
) -> Result<(), GraftError> {
    let mut pos = offset;
    let mut remaining = length;
    while remaining > 0 {
        let chunk = win
            .read_at(pos, remaining.min(CHUNK as u64) as usize)
            .map_err(|e| GraftError(e.to_string()))?;
        if chunk.is_empty() {
            return Err(GraftError(
                "unexpected EOF while copying ISOBMFF box".into(),
            ));
        }
        fh.write_all(&chunk)
            .map_err(|e| GraftError(e.to_string()))?;
        pos += chunk.len() as u64;
        remaining -= chunk.len() as u64;
    }
    Ok(())
}

fn atomic_write_and_verify<T>(
    out_path: &Path,
    writer: impl FnOnce(&mut dyn Write) -> Result<(), GraftError>,
    verifier: impl FnOnce(&Path) -> Result<T, GraftError>,
) -> Result<T, GraftError> {
    let parent = parent_dir_or_dot(out_path);
    let mut tmp = tempfile::Builder::new()
        .prefix(".gmaudit-graft-")
        .tempfile_in(parent)
        .map_err(|e| GraftError(e.to_string()))?;
    writer(tmp.as_file_mut())?;
    tmp.as_file_mut()
        .flush()
        .map_err(|e| GraftError(e.to_string()))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| GraftError(e.to_string()))?;
    let verified = verifier(tmp.path())?;
    persist_replace(tmp, out_path)?;
    Ok(verified)
}

fn persist_replace(tmp: NamedTempFile, out_path: &Path) -> Result<(), GraftError> {
    tmp.persist(out_path)
        .map_err(|e| GraftError(e.error.to_string()))?;
    Ok(())
}

fn float_to_rational(value: f64) -> (i128, i128) {
    if !value.is_finite() || value == 0.0 {
        return (0, 1);
    }
    let sign = if value < 0.0 { -1i128 } else { 1i128 };
    let abs = value.abs();
    let bits = abs.to_bits();
    let raw_exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mant, exp2) = if raw_exp == 0 {
        (frac as i128, -1074i32)
    } else {
        (((1u64 << 52) | frac) as i128, raw_exp - 1023 - 52)
    };
    let (mut n, mut d) = if exp2 >= 0 {
        if exp2 > 50 {
            return (sign * (i32::MAX as i128), 1);
        }
        (mant << exp2, 1i128)
    } else {
        let shift = -exp2;
        if shift > 62 {
            let scaled = (abs * MAX_DENOMINATOR as f64).round() as i128;
            let g = gcd(scaled, MAX_DENOMINATOR);
            return (sign * (scaled / g), MAX_DENOMINATOR / g);
        }
        (mant, 1i128 << shift)
    };
    let g = gcd(n, d);
    n /= g;
    d /= g;
    (sign * n, d)
}

fn gcd(mut a: i128, mut b: i128) -> i128 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Port of CPython `Fraction.limit_denominator(MAX_DENOMINATOR)`.
fn limit_denominator(mut num: i128, mut den: i128) -> (i128, i128) {
    if den <= MAX_DENOMINATOR {
        return (num, den);
    }
    let sign = if num < 0 { -1 } else { 1 };
    num = num.abs();
    let (orig_n, orig_d) = (num, den);
    let (mut p0, mut q0, mut p1, mut q1) = (0i128, 1i128, 1i128, 0i128);
    loop {
        let a = num / den;
        let q2 = q0 + a * q1;
        if q2 > MAX_DENOMINATOR {
            break;
        }
        (p0, q0, p1, q1) = (p1, q1, p0 + a * p1, q2);
        let rem = num - a * den;
        if rem == 0 {
            break;
        }
        num = den;
        den = rem;
    }
    let k = (MAX_DENOMINATOR - q0) / q1;
    let bound1_n = p0 + k * p1;
    let bound1_d = q0 + k * q1;
    let diff1 = (bound1_n * orig_d - orig_n * bound1_d).abs() * q1;
    let diff2 = (p1 * orig_d - orig_n * q1).abs() * bound1_d;
    if diff2 <= diff1 {
        (sign * p1, q1)
    } else {
        (sign * bound1_n, bound1_d)
    }
}

fn clamp_rational(n: i128, d: i128, min_n: i128, max_n: i128) -> (i128, u32) {
    let d = d.clamp(1, u32::MAX as i128);
    if n >= min_n && n <= max_n {
        return (n, d as u32);
    }
    let limit = if n < 0 { min_n.abs() } else { max_n };
    let abs_n = n.unsigned_abs();
    let ud = d as u128;
    let ulimit = limit as u128;
    if abs_n / ud >= ulimit {
        return (if n < 0 { min_n } else { max_n }, 1);
    }
    // Scale denominator down proportionally so numerator fits while preserving n/d.
    let new_d = (ud.saturating_mul(ulimit) / abs_n).max(1).min(ud);
    let scaled_abs = (abs_n.saturating_mul(new_d) + ud / 2) / ud;
    let signed = if n < 0 {
        -(scaled_abs.min(ulimit) as i128)
    } else {
        scaled_abs.min(ulimit) as i128
    };
    (signed.clamp(min_n, max_n), new_d as u32)
}

fn to_signed_rational(value: f64) -> (i32, u32) {
    let v = if value.is_finite() { value } else { 0.0 };
    let (rn, rd) = float_to_rational(v);
    let (n, d) = limit_denominator(rn, rd);
    let (cn, cd) = clamp_rational(n, d, i32::MIN as i128, i32::MAX as i128);
    (cn as i32, cd)
}

fn to_unsigned_rational(value: f64) -> (u32, u32) {
    let v = if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    };
    let (rn, rd) = float_to_rational(v);
    let (n, d) = limit_denominator(rn, rd);
    let (cn, cd) = clamp_rational(n, d, 0, u32::MAX as i128);
    (cn as u32, cd)
}

fn parse_xmp_floats(raw: Option<&str>, default: f64) -> Vec<f64> {
    let Some(raw) = raw else {
        return vec![default];
    };
    let items: Vec<String> = RDF_LI_RE
        .captures_iter(raw)
        .map(|c| c[1].to_string())
        .collect();
    let tokens: Vec<&str> = if items.is_empty() {
        vec![raw]
    } else {
        items.iter().map(String::as_str).collect()
    };
    let out: Vec<f64> = tokens
        .into_iter()
        .filter_map(|t| t.trim().parse::<f64>().ok())
        .collect();
    if out.is_empty() {
        vec![default]
    } else {
        out
    }
}

fn parse_xmp_scalar(raw: Option<&str>, default: f64) -> f64 {
    parse_xmp_floats(raw, default)[0]
}

fn broadcast(values: &[f64], count: usize) -> Vec<f64> {
    if values.len() >= count {
        values[..count].to_vec()
    } else {
        vec![values[0]; count]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_iinf_iref_and_ipma_reject_truncated_payloads_and_upgrade_ids() {
        assert!(patch_iinf(&[0, 0, 0], 5).is_err());
        assert!(patch_iinf(&[0, 0, 0, 0, 0], 5).is_err());
        assert!(patch_iinf(&[1, 0, 0, 0, 0, 0, 0], 5).is_err());
        assert!(patch_iinf(&[1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF], 5).is_err());
        assert!(patch_iref(&[0, 0, 0], 5, 1, 2).is_err());
        assert!(append_ipma_entry(&[0, 0, 0, 0, 0, 0, 0], 5, &[1]).is_err());
        assert!(append_ipma_entry(&[0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF], 5, &[1]).is_err());
        assert!(append_ipma_entry(&[0, 0, 0, 0, 0, 0, 0, 0], 5, &vec![1u32; 256]).is_err());

        // iinf v0 -> v1 upgrade when tmap_id > u16::MAX.
        let iinf_v0 = [0u8, 0, 0, 0, 0, 0];
        let patched_iinf = patch_iinf(&iinf_v0, 70_000).unwrap();
        assert_eq!(patched_iinf[8], 1); // version byte inside packed box

        // iref v0 with existing 2-byte cdsc -> v1 with 4-byte ids.
        let mut iref_v0 = vec![0u8, 0, 0, 0];
        let mut cdsc = Vec::new();
        cdsc.extend_from_slice(&3u16.to_be_bytes());
        cdsc.extend_from_slice(&1u16.to_be_bytes());
        cdsc.extend_from_slice(&1u16.to_be_bytes());
        iref_v0.extend_from_slice(&isobmff::pack_box("cdsc", &cdsc));
        let patched_iref = patch_iref(&iref_v0, 70_000, 1, 2).unwrap();
        assert_eq!(patched_iref[8], 1);
        let refs = isobmff::parse_iref(&patched_iref[8..]);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].ref_type, "cdsc");
        assert_eq!(refs[1].from_id, 70_000);
        assert_eq!(refs[1].to_ids, vec![1, 2]);
    }

    #[test]
    fn needs_64bit_iloc_triggers_upgrade_beyond_u32_max() {
        let iloc = isobmff::IlocBox {
            version: 1,
            offset_size: 4,
            length_size: 4,
            base_offset_size: 4,
            index_size: 0,
            items: vec![isobmff::IlocItem {
                item_id: 1,
                construction_method: 0,
                data_ref_index: 0,
                base_offset: u32::MAX as u64 - 10,
                extents: vec![isobmff::IlocExtent {
                    index: 0,
                    offset: 16,
                    length: 100,
                }],
            }],
        };
        assert!(!needs_64bit_iloc(&iloc));
        let shifted = shift_iloc_offsets(&iloc, &[(u32::MAX as u64, u32::MAX as u64 + 100, 64)]);
        assert!(needs_64bit_iloc(&shifted));
    }

    #[test]
    fn from_hdrgm_xmp_supports_multichannel_and_base_hdr_swap() {
        let pkt = xmp::Xmp::new(
            r#"<rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/"
                hdrgm:Version="1.0"
                hdrgm:BaseRenditionIsHDR="True"
                hdrgm:HDRCapacityMin="0.0"
                hdrgm:HDRCapacityMax="3.0"
                hdrgm:OffsetSDR="0.01"
                hdrgm:OffsetHDR="0.02">
                <hdrgm:GainMapMax><rdf:Seq><rdf:li>1.0</rdf:li><rdf:li>2.0</rdf:li><rdf:li>3.0</rdf:li></rdf:Seq></hdrgm:GainMapMax>
            </rdf:Description>"#,
        );
        let meta = IsoGainMapMetadata::from_hdrgm_xmp(&[pkt]).unwrap();
        assert!(meta.is_multichannel());
        assert_eq!(meta.base_hdr_headroom, 3.0);
        assert_eq!(meta.alternate_hdr_headroom, 0.0);
        assert_eq!(meta.channels[0].base_offset, 0.02);
        assert_eq!(meta.channels[0].alternate_offset, 0.01);
        assert_eq!(meta.channels[2].gain_map_max, 3.0);

        let enc = meta.encode_tmap_payload().unwrap();
        let dec = IsoGainMapMetadata::decode_tmap_payload(&enc).unwrap();
        assert!(dec.is_multichannel());
        assert!((dec.channels[1].gain_map_max - 2.0).abs() < 1e-6);
        assert!(IsoGainMapMetadata::decode_tmap_payload(&[1u8; 25]).is_err());
        let mut zero_den = enc.clone();
        zero_den[10..14].copy_from_slice(&0u32.to_be_bytes());
        assert!(IsoGainMapMetadata::decode_tmap_payload(&zero_den).is_err());
    }

    #[test]
    fn rationals_preserve_ratio_when_clamping_large_values() {
        let (n, d) = to_signed_rational(2_000_000_000.5);
        assert!((n as f64 / d as f64 - 2_000_000_000.5).abs() <= 1.0);
        assert_eq!(d, 1);

        let (n2, d2) = to_signed_rational(1_000_000_000.75);
        assert_eq!(d2, 2);
        assert!((n2 as f64 / d2 as f64 - 1_000_000_000.75).abs() <= 0.5);

        let (nn, nd) = to_signed_rational(-2_000_000_000.5);
        assert!((nn as f64 / nd as f64 - (-2_000_000_000.5)).abs() <= 1.0);

        assert_eq!(to_signed_rational(3_000_000_000.5), (i32::MAX, 1));
        assert_eq!(to_signed_rational(-3_000_000_000.5), (i32::MIN, 1));
        assert_eq!(to_signed_rational(f64::NAN), (0, 1));
        assert_eq!(to_unsigned_rational(-5.0), (0, 1));

        let (un, ud) = to_unsigned_rational(3_000_000_000.5);
        assert!((un as f64 / ud as f64 - 3_000_000_000.5).abs() <= 1.0);
        assert_eq!(to_unsigned_rational(5_000_000_000.0), (u32::MAX, 1));
        assert_eq!(to_unsigned_rational(1.0 / 64.0), (1, 64));
        assert_eq!(to_unsigned_rational(1e-5), (1, 100_000));
    }

    #[test]
    fn patch_xmp_length_handles_both_attr_orders_and_trailing_nul() {
        let mut p1 = jpeg::XMP_ID.to_vec();
        p1.extend_from_slice(br#"<rdf:li Item:Semantic="GainMap" Item:Length="100"/>"#);
        p1.push(0);
        let seg1 = patch_xmp_gainmap_length(&p1, 2048).unwrap();
        assert!(seg1.ends_with(&[0]));
        assert!(String::from_utf8_lossy(&seg1).contains(r#"Item:Length="2048""#));

        let mut p2 = jpeg::XMP_ID.to_vec();
        p2.extend_from_slice(br#"<rdf:li Item:Length="55" Item:Semantic="GainMap"/>"#);
        let seg2 = patch_xmp_gainmap_length(&p2, 999).unwrap();
        assert!(String::from_utf8_lossy(&seg2).contains(r#"Item:Length="999""#));
        assert!(patch_xmp_gainmap_length(b"not-xmp", 10).is_err());
    }

    #[test]
    fn rebuild_ftyp_with_tmap_is_idempotent() {
        let ftyp = isobmff::IsoBox {
            box_type: "ftyp".into(),
            offset: 0,
            size: 20,
            header_size: 8,
            payload: b"heic\x00\x00\x00\x00mif1".to_vec(),
            truncated: false,
        };
        let once = rebuild_ftyp_with_tmap(&ftyp).unwrap();
        assert!(once.ends_with(b"tmap"));
        let already = isobmff::IsoBox {
            payload: once[8..].to_vec(),
            ..ftyp.clone()
        };
        assert_eq!(rebuild_ftyp_with_tmap(&already).unwrap(), once);
        let short = isobmff::IsoBox {
            payload: b"heic".to_vec(),
            ..ftyp
        };
        assert!(rebuild_ftyp_with_tmap(&short).is_err());
    }

    #[test]
    fn slice_jpeg_images_handles_out_of_order_duplicate_and_oob_offsets() {
        let raw = b"0123456789abcdefghij";
        let mk = |index, offset| jpeg::JpegImage {
            index,
            offset,
            segments: Vec::new(),
        };
        let images = vec![mk(0, 0), mk(1, 12), mk(2, 5)];
        let slices = slice_jpeg_images(raw, &images).unwrap();
        assert_eq!(slices[0], b"01234");
        assert_eq!(slices[1], b"cdefghij");
        assert_eq!(slices[2], b"56789ab");

        let dup = vec![mk(0, 0), mk(1, 5), mk(2, 5)];
        let dup_slices = slice_jpeg_images(raw, &dup).unwrap();
        assert_eq!(dup_slices[0], b"01234");
        assert_eq!(dup_slices[1], b"56789abcdefghij");
        assert_eq!(dup_slices[2], b"56789abcdefghij");

        let oob = vec![mk(0, 0), mk(1, 99)];
        assert!(slice_jpeg_images(raw, &oob).is_err());
    }

    #[test]
    fn append_ipma_entry_upgrades_v0_to_v1_for_large_item_ids() {
        // flags = 0 (1-byte assoc index) and flags = 1 (2-byte assoc index, preserving essential bit).
        for flags in [0u32, 1u32] {
            let mut payload = vec![0u8, 0, 0, flags as u8];
            payload.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
            payload.extend_from_slice(&7u16.to_be_bytes()); // old item_id = 7
            payload.push(1); // assoc_count = 1
            if flags & 1 != 0 {
                payload.extend_from_slice(&0x8003u16.to_be_bytes());
            } else {
                payload.push(0x83);
            }
            let box_bytes = append_ipma_entry(&payload, 70_000, &[2, 5]).unwrap();
            assert_eq!(box_bytes[8], 1); // upgraded to version 1
            assert_eq!(box_bytes[11], flags as u8);
            let parsed_count = exif::read_u32(&box_bytes, 12, true).unwrap();
            assert_eq!(parsed_count, 2);
            let entry0_id = exif::read_u32(&box_bytes, 16, true).unwrap();
            assert_eq!(entry0_id, 7);
            assert_eq!(box_bytes[20], 1);
            let after_entry0 = if flags & 1 != 0 {
                assert_eq!(exif::read_u16(&box_bytes, 21, true), Some(0x8003));
                23
            } else {
                assert_eq!(box_bytes[21], 0x83);
                22
            };
            assert_eq!(exif::read_u32(&box_bytes, after_entry0, true), Some(70_000));
            assert_eq!(box_bytes[after_entry0 + 4], 2);
        }

        // Truncated existing entry fails cleanly instead of producing corrupt output.
        let trunc = [0u8, 0, 0, 0, 0, 0, 0, 1, 0, 7];
        assert!(append_ipma_entry(&trunc, 70_000, &[1]).is_err());
    }

    #[test]
    fn grpl_allocation_avoids_existing_ids_and_guards_u32_max() {
        let mut meta = isobmff::MetaBox {
            offset: 0,
            primary_item: Some(1),
            items: vec![isobmff::ItemInfo {
                item_id: 2,
                item_type: "hvc1".into(),
                name: String::new(),
            }],
            references: Vec::new(),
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
        let existing_grpl = isobmff::pack_full_box("altr", 0, 0, &[0, 0, 0, 10, 0, 0, 0, 0]);
        let patched = patch_grpl(&existing_grpl, 3, 1, &meta).unwrap();
        assert_eq!(isobmff::parse_grpl_group_ids(&patched[8..]), vec![10, 11]);

        let overflow_grpl = isobmff::pack_full_box(
            "altr",
            0,
            0,
            &u32::MAX
                .to_be_bytes()
                .into_iter()
                .chain([0, 0, 0, 0])
                .collect::<Vec<_>>(),
        );
        assert!(patch_grpl(&overflow_grpl, 3, 1, &meta).is_err());

        meta.group_ids = vec![u32::MAX];
        assert!(build_altr_box(3, 1, &meta, &[]).is_err());
        assert!(next_unique_id([1, u32::MAX], "test_id").is_err());
    }

    #[test]
    fn patch_xmp_length_handles_custom_prefixes_collisions_and_multiple_items() {
        let mut payload = jpeg::XMP_ID.to_vec();
        payload.extend_from_slice(
            br#"<rdf:Description xmlns:Item="http://example.com/other/" xmlns:it="http://ns.google.com/photos/1.0/container/item/">
                <rdf:li Item:Semantic="GainMap" Item:Length="77"/>
                <rdf:li it:Semantic="GainMap" it:Length="100"/>
                <rdf:li it:Length='200' it:Semantic='GainMap'/>
            </rdf:Description>"#,
        );
        let seg = patch_xmp_gainmap_length(&payload, 4096).unwrap();
        let text = String::from_utf8_lossy(&seg);
        assert!(text.contains(r#"Item:Length="77""#));
        assert!(text.contains(r#"it:Length="4096""#));
        assert!(text.contains("it:Length='4096'"));
        assert!(!text.contains(r#"it:Length="100""#));
        assert!(!text.contains("it:Length='200'"));
    }
}
