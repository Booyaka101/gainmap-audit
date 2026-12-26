//! Single-file gain map classification and orientation checks.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::reader::FileWindow;
use crate::{exif, isobmff, jpeg, xmp};

pub const NONE: &str = "none";
pub const ULTRAHDR: &str = "ultrahdr";
pub const ISO_JPEG: &str = "iso-jpeg";
pub const ISO_HEIF: &str = "iso-heif";
pub const APPLE_AUX: &str = "apple-aux";
pub const ORPHANED: &str = "orphaned";
pub const ERROR: &str = "error";
pub const ORIENTATION_MISMATCH: &str = "orientation-mismatch";

const MIN_ASPECT_FOR_ORIENTATION_CHECK: f64 = 1.15;

pub const STATES: &[&str] = &[
    NONE, ULTRAHDR, ISO_JPEG, ISO_HEIF, APPLE_AUX, ORPHANED, ERROR,
];
const PRECEDENCE: &[&str] = &[ULTRAHDR, ISO_JPEG, ISO_HEIF, APPLE_AUX, ORPHANED];

pub const ISO_NAMESPACE: &[u8] = b"urn:iso:std:iso:ts:21496:-1\x00";
pub const ISO_NAMESPACE_PREFIX: &[u8] = b"urn:iso:std:iso:ts:21496";

pub fn is_gain_map_state(state: &str) -> bool {
    matches!(state, ULTRAHDR | ISO_JPEG | ISO_HEIF | APPLE_AUX)
}

pub fn is_image_extension(ext: &str) -> bool {
    matches!(
        ext,
        ".jpg" | ".jpeg" | ".jpe" | ".jfif" | ".heic" | ".heif" | ".hif" | ".avif"
    )
}

pub fn path_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub rule: String,
    pub detail: String,
    pub offset: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GainMap {
    pub source: String,
    pub offset: Option<u64>,
    pub length: Option<u64>,
    pub mime: String,
    pub item_id: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct FileReport {
    pub path: PathBuf,
    pub state: String,
    pub container: String,
    pub size: u64,
    pub evidence: Vec<Evidence>,
    pub gain_map: Option<GainMap>,
    pub error: Option<String>,
    pub rules_fired: Vec<String>,
    pub ultrahdr: Option<String>,
    pub orientation_mismatch: Option<String>,
}

#[derive(Serialize)]
pub struct FileReportJson<'a> {
    pub path: String,
    pub state: &'a str,
    pub container: &'a str,
    pub size: u64,
    pub rules_fired: &'a [String],
    pub evidence: &'a [Evidence],
    pub gain_map: Option<&'a GainMap>,
    pub error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation_mismatch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultrahdr: Option<&'a str>,
}

impl FileReport {
    pub fn has_gain_map(&self) -> bool {
        is_gain_map_state(&self.state)
    }

    pub fn as_json(&self) -> FileReportJson<'_> {
        FileReportJson {
            path: path_posix(&self.path),
            state: &self.state,
            container: &self.container,
            size: self.size,
            rules_fired: &self.rules_fired,
            evidence: &self.evidence,
            gain_map: self.gain_map.as_ref(),
            error: self.error.as_deref(),
            orientation_mismatch: self.orientation_mismatch.as_deref(),
            ultrahdr: self.ultrahdr.as_deref(),
        }
    }
}

struct Findings {
    evidence: Vec<Evidence>,
    states: HashMap<&'static str, Option<GainMap>>,
}

impl Findings {
    fn new() -> Self {
        Self {
            evidence: Vec::new(),
            states: HashMap::new(),
        }
    }

    fn note(&mut self, rule: &str, detail: impl Into<String>, offset: Option<u64>) {
        self.evidence.push(Evidence {
            rule: rule.into(),
            detail: detail.into(),
            offset,
        });
    }

    fn fire(
        &mut self,
        state: &'static str,
        detail: impl Into<String>,
        offset: Option<u64>,
        gain_map: Option<GainMap>,
    ) {
        self.evidence.push(Evidence {
            rule: state.into(),
            detail: detail.into(),
            offset,
        });
        if !self.states.contains_key(state) || gain_map.is_some() {
            self.states.insert(state, gain_map);
        }
    }

    fn resolve(&mut self, container: &str) -> (&'static str, Option<GainMap>, Vec<String>) {
        let state = PRECEDENCE
            .iter()
            .copied()
            .find(|s| self.states.contains_key(s))
            .unwrap_or(NONE);
        if state == NONE && self.evidence.is_empty() {
            self.note(
                NONE,
                format!("no gain map signal in the {container} metadata"),
                None,
            );
        }
        let fired = PRECEDENCE
            .iter()
            .filter(|s| self.states.contains_key(**s))
            .map(|s| (*s).to_string())
            .collect();
        let gm = self.states.remove(state).flatten();
        (state, gm, fired)
    }
}

fn error_report(path: PathBuf, container: &str, size: u64, error: String) -> FileReport {
    FileReport {
        path,
        state: ERROR.into(),
        container: container.into(),
        size,
        evidence: Vec::new(),
        gain_map: None,
        error: Some(error),
        rules_fired: Vec::new(),
        ultrahdr: None,
        orientation_mismatch: None,
    }
}

fn container_of(head: &[u8]) -> &'static str {
    if jpeg::is_jpeg(head) {
        "jpeg"
    } else if isobmff::is_isobmff(head) {
        "isobmff"
    } else {
        "unknown"
    }
}

pub enum MediaKind {
    Jpeg,
    Isobmff,
}

pub fn open_media(path: &Path) -> Option<(FileWindow, MediaKind)> {
    let mut win = FileWindow::open(path).ok()?;
    if win.size < 12 {
        return None;
    }
    let head = win.read_at(0, 16).ok()?;
    let kind = if jpeg::is_jpeg(&head) {
        MediaKind::Jpeg
    } else if isobmff::is_isobmff(&head) {
        MediaKind::Isobmff
    } else {
        return None;
    };
    Some((win, kind))
}

pub fn classify(path: &Path) -> FileReport {
    let resolved = path.to_path_buf();
    let mut win = match FileWindow::open(&resolved) {
        Ok(w) => w,
        Err(e) => return error_report(resolved, "unknown", 0, e.to_string()),
    };
    if win.size == 0 {
        return error_report(resolved, "unknown", 0, "empty file".into());
    }
    let head = match win.read_at(0, 16) {
        Ok(h) => h,
        Err(e) => return error_report(resolved, "unknown", win.size, e.to_string()),
    };
    if jpeg::is_jpeg(&head) {
        return classify_jpeg(&mut win, resolved)
            .unwrap_or_else(|e| error_report(path.to_path_buf(), "jpeg", win.size, e));
    }
    if isobmff::is_isobmff(&head) {
        return classify_isobmff(&mut win, resolved)
            .unwrap_or_else(|e| error_report(path.to_path_buf(), "isobmff", win.size, e));
    }
    error_report(
        resolved,
        container_of(&head),
        win.size,
        "not a JPEG, HEIC or AVIF file".into(),
    )
}

fn classify_jpeg(win: &mut FileWindow, path: PathBuf) -> Result<FileReport, String> {
    let images = jpeg::walk(win).map_err(|e| e.to_string())?;
    let primary = &images[0];
    let mut found = Findings::new();

    let index = jpeg::find_mpf(primary);
    if let Some(ref idx) = index {
        let mut detail = format!("MPF index lists {} images", idx.count);
        for img in &idx.images {
            detail.push_str(&format!(
                "; image {} type 0x{:06x} at {} ({} bytes)",
                img.index,
                img.mp_type(),
                img.offset,
                img.size
            ));
        }
        found.note("mpf", detail, Some(idx.offset));
    }

    let primary_packets: Vec<(u64, xmp::Xmp)> = jpeg::collect_xmp(primary)
        .into_iter()
        .map(|p| (p.offset, xmp::Xmp::new(p.text)))
        .collect();
    let secondary_xmp: Vec<(&jpeg::JpegImage, xmp::Xmp)> = images[1..]
        .iter()
        .flat_map(|img| {
            jpeg::collect_xmp(img)
                .into_iter()
                .map(move |pkt| (img, xmp::Xmp::new(pkt.text)))
        })
        .collect();

    rule_ultrahdr(&mut found, &images, &primary_packets, index.as_ref());
    rule_iso_jpeg(&mut found, primary);
    rule_apple_jpeg(&mut found, &secondary_xmp, index.as_ref());
    rule_orphaned(&mut found, index.as_ref(), &secondary_xmp);

    let (state, gain_map, fired) = found.resolve("JPEG");
    let mismatch = if is_gain_map_state(state) {
        check_jpeg_orientation(&mut found, &images, gain_map.as_ref(), index.as_ref())
    } else {
        None
    };

    Ok(FileReport {
        path,
        state: state.into(),
        container: "jpeg".into(),
        size: win.size,
        evidence: found.evidence,
        gain_map,
        error: None,
        rules_fired: fired,
        ultrahdr: None,
        orientation_mismatch: mismatch,
    })
}

fn rule_ultrahdr(
    found: &mut Findings,
    images: &[jpeg::JpegImage],
    packets: &[(u64, xmp::Xmp)],
    index: Option<&jpeg::MpfIndex>,
) {
    for (offset, packet) in packets {
        let Some(version) = packet.get(xmp::HDRGM_NS, "Version") else {
            continue;
        };
        let declared = if packet.declares(xmp::HDRGM_NS) {
            "declared"
        } else {
            "undeclared"
        };
        let claim =
            format!("hdrgm:Version=\"{version}\" in the primary XMP ({declared} namespace)");
        match container_gain_map(packet, index, images) {
            None => found.fire(
                ORPHANED,
                format!("{claim}, but no image in the file holds the gain map it names"),
                Some(*offset),
                None,
            ),
            Some(gm) => found.fire(ULTRAHDR, claim, Some(*offset), Some(gm)),
        }
        if let Some(item) = packet.gain_map_item() {
            let mime = if item.mime.is_empty() {
                "unset"
            } else {
                &item.mime
            };
            let len_str = item.length.map_or_else(|| "None".into(), |l| l.to_string());
            found.note(
                "gcontainer",
                format!(
                    "Container:Directory item Item:Semantic=\"GainMap\" Item:Mime={mime} Item:Length={len_str}"
                ),
                Some(*offset),
            );
            check_container_length(found, &item, index);
        }
        return;
    }
}

fn container_gain_map(
    packet: &xmp::Xmp,
    index: Option<&jpeg::MpfIndex>,
    images: &[jpeg::JpegImage],
) -> Option<GainMap> {
    let item = packet.gain_map_item();
    let (entry, offset, source) = match index {
        None => (None, images.get(1).map(|i| i.offset), "appended"),
        Some(idx) => {
            let parsed: HashSet<u64> = images[1..].iter().map(|i| i.offset).collect();
            let ent = idx
                .gain_map_candidates()
                .into_iter()
                .find(|c| parsed.contains(&c.offset));
            (ent, ent.map(|e| e.offset), "mpf")
        }
    };
    let offset = offset?;
    let length = item
        .as_ref()
        .and_then(|i| i.length.filter(|&l| l > 0))
        .or_else(|| entry.map(|e| e.size as u64));
    let mime = item
        .as_ref()
        .map_or_else(|| "image/jpeg".into(), |i| i.mime.clone());
    Some(GainMap {
        source: if item.is_some() {
            format!("gcontainer+{source}")
        } else {
            source.into()
        },
        offset: Some(offset),
        length,
        mime,
        item_id: None,
    })
}

fn check_container_length(
    found: &mut Findings,
    item: &xmp::ContainerItem,
    index: Option<&jpeg::MpfIndex>,
) {
    let (Some(item_len), Some(idx)) = (item.length, index) else {
        return;
    };
    let candidates = idx.gain_map_candidates();
    let Some(secondary) = candidates.first() else {
        return;
    };
    if item_len != secondary.size as u64 {
        found.note(
            "length-mismatch",
            format!(
                "Item:Length={item_len} but the MPF entry is {} bytes; one of the two was rewritten without the other",
                secondary.size
            ),
            Some(secondary.offset),
        );
    }
}

fn rule_iso_jpeg(found: &mut Findings, primary: &jpeg::JpegImage) {
    for seg in &primary.segments {
        if seg.marker != jpeg::APP2 {
            continue;
        }
        if seg.payload.starts_with(ISO_NAMESPACE) {
            let extra = seg.payload.len() - ISO_NAMESPACE.len();
            found.fire(
                ISO_JPEG,
                format!(
                    "APP2 identifier urn:iso:std:iso:ts:21496:-1 ({extra} bytes of ISO 21496-1 metadata)"
                ),
                Some(seg.payload_offset()),
                Some(GainMap {
                    source: "iso-app2".into(),
                    offset: Some(seg.payload_offset()),
                    length: None,
                    mime: String::new(),
                    item_id: None,
                }),
            );
            return;
        }
        if seg.payload.starts_with(ISO_NAMESPACE_PREFIX) {
            found.fire(
                ISO_JPEG,
                "APP2 identifier urn:iso:std:iso:ts:21496 (pre-final prefix, not the full :-1 literal)",
                Some(seg.payload_offset()),
                Some(GainMap {
                    source: "iso-app2-prefix".into(),
                    offset: Some(seg.payload_offset()),
                    length: None,
                    mime: String::new(),
                    item_id: None,
                }),
            );
            return;
        }
    }
}

fn rule_apple_jpeg(
    found: &mut Findings,
    secondary_xmp: &[(&jpeg::JpegImage, xmp::Xmp)],
    index: Option<&jpeg::MpfIndex>,
) {
    for (image, packet) in secondary_xmp {
        let aux_type = packet.get(xmp::APDI_NS, "AuxiliaryImageType");
        let gm_ver = packet.get(xmp::HDRGAINMAP_NS, "HDRGainMapVersion");
        let detail = if aux_type.as_deref() == Some(isobmff::APPLE_GAIN_MAP_AUX) {
            format!(
                "apdi:AuxiliaryImageType={} in MPF image {}",
                isobmff::APPLE_GAIN_MAP_AUX,
                image.index
            )
        } else if let Some(ver) = gm_ver {
            format!(
                "HDRGainMap:HDRGainMapVersion={ver} in MPF image {}",
                image.index
            )
        } else {
            continue;
        };
        let size = index
            .and_then(|idx| idx.images.iter().find(|i| i.index == image.index))
            .map(|i| i.size as u64);
        found.fire(
            APPLE_AUX,
            detail,
            Some(image.offset),
            Some(GainMap {
                source: "mpf-apple".into(),
                offset: Some(image.offset),
                length: size,
                mime: "image/jpeg".into(),
                item_id: None,
            }),
        );
        return;
    }
}

fn rule_orphaned(
    found: &mut Findings,
    index: Option<&jpeg::MpfIndex>,
    secondary_xmp: &[(&jpeg::JpegImage, xmp::Xmp)],
) {
    if !found.states.is_empty() {
        return;
    }
    let Some(idx) = index else { return };
    let candidates = idx.gain_map_candidates();
    let Some(secondary) = candidates.first() else {
        return;
    };
    let stranded = secondary_xmp
        .iter()
        .any(|(_, pkt)| pkt.declares(xmp::HDRGM_NS));
    let detail = if stranded {
        format!(
            "MPF image {} still carries an hdrgm XMP packet but the primary XMP has no hdrgm:Version, so viewers render SDR",
            secondary.index
        )
    } else {
        format!(
            "MPF lists {} images and image {} is not a thumbnail (type 0x{:06x}), but no gain map metadata reaches a viewer",
            idx.count,
            secondary.index,
            secondary.mp_type()
        )
    };
    found.fire(
        ORPHANED,
        detail,
        Some(secondary.offset),
        Some(GainMap {
            source: "mpf-orphan".into(),
            offset: Some(secondary.offset),
            length: Some(secondary.size as u64),
            mime: String::new(),
            item_id: None,
        }),
    );
}

fn classify_isobmff(win: &mut FileWindow, path: PathBuf) -> Result<FileReport, String> {
    let mut found = Findings::new();
    let compatible = isobmff::brands(win).map_err(|e| e.to_string())?;
    if !compatible.is_empty() {
        let mut uniq = Vec::new();
        for b in &compatible {
            if !uniq.contains(b) {
                uniq.push(b.clone());
            }
        }
        found.note("ftyp", format!("brands {}", uniq.join(", ")), Some(0));
    }

    let meta = isobmff::read_meta(win).map_err(|e| e.to_string())?;
    match meta {
        None => rule_apple_urn_scan(&mut found, win, "no meta box could be walked")?,
        Some(ref m) => {
            rule_iso_heif(&mut found, m, &compatible);
            rule_apple_heif(&mut found, m);
            if found.states.is_empty() {
                rule_apple_urn_scan(
                    &mut found,
                    win,
                    "meta box carries no tmap item or gain map auxC",
                )?;
            }
        }
    }

    let (state, gain_map, fired) = found.resolve("ISOBMFF");
    let mismatch = if is_gain_map_state(state) {
        meta.as_ref()
            .and_then(|m| check_isobmff_orientation(&mut found, win, m, gain_map.as_ref()))
    } else {
        None
    };

    Ok(FileReport {
        path,
        state: state.into(),
        container: "isobmff".into(),
        size: win.size,
        evidence: found.evidence,
        gain_map,
        error: None,
        rules_fired: fired,
        ultrahdr: None,
        orientation_mismatch: mismatch,
    })
}

fn rule_iso_heif(found: &mut Findings, meta: &isobmff::MetaBox, compatible: &[String]) {
    let Some(item) = meta
        .items_of_type(isobmff::TMAP_ITEM_TYPE)
        .into_iter()
        .next()
    else {
        return;
    };
    let inputs = meta.references_from(item.item_id, "dimg");
    let mut detail = format!("iinf item {} has item_type tmap", item.item_id);
    if !inputs.is_empty() {
        let names: Vec<String> = inputs.iter().map(u32::to_string).collect();
        detail.push_str(&format!(
            ", iref dimg -> base and gain map items {}",
            names.join(", ")
        ));
    } else {
        detail.push_str(" but no iref dimg links it to a base image");
    }
    if compatible.iter().any(|b| b == isobmff::TMAP_ITEM_TYPE) {
        detail.push_str("; ftyp declares the tmap brand");
    }
    let gain_input = inputs.get(1).copied();
    found.fire(
        ISO_HEIF,
        detail,
        Some(meta.offset),
        Some(GainMap {
            source: "tmap-item".into(),
            offset: None,
            length: None,
            mime: String::new(),
            item_id: Some(gain_input.unwrap_or(item.item_id)),
        }),
    );
}

fn rule_apple_heif(found: &mut Findings, meta: &isobmff::MetaBox) {
    if !meta
        .aux_types
        .iter()
        .any(|a| a == isobmff::APPLE_GAIN_MAP_AUX)
    {
        return;
    }
    let linked = meta.items_with_aux_type(isobmff::APPLE_GAIN_MAP_AUX);
    let (gain_item, mut detail) = if let Some(&id) = linked.first() {
        (
            Some(id),
            format!(
                "ipma links item {id} to auxC aux_type {}",
                isobmff::APPLE_GAIN_MAP_AUX
            ),
        )
    } else {
        let fallback = meta
            .items
            .iter()
            .find(|i| !meta.references_from(i.item_id, "auxl").is_empty())
            .map(|i| i.item_id);
        let mut msg = format!(
            "auxC aux_type {} under iprp>ipco, no ipma association",
            isobmff::APPLE_GAIN_MAP_AUX
        );
        if let Some(id) = fallback {
            msg.push_str(&format!("; guessing item {id} from its auxl reference"));
        }
        (fallback, msg)
    };
    let base_items = gain_item
        .map(|id| meta.references_from(id, "auxl"))
        .unwrap_or_default();
    if let Some(&base) = base_items.first() {
        detail.push_str(&format!("; iref auxl -> base item {base}"));
    } else if !linked.is_empty() {
        detail.push_str("; no iref auxl links it to a base item");
    }
    found.fire(
        APPLE_AUX,
        detail,
        Some(meta.offset),
        Some(GainMap {
            source: "auxc-item".into(),
            offset: None,
            length: None,
            mime: String::new(),
            item_id: gain_item,
        }),
    );
}

fn rule_apple_urn_scan(
    found: &mut Findings,
    win: &mut FileWindow,
    why: &str,
) -> Result<(), String> {
    let hit = isobmff::scan_meta_for(win, isobmff::APPLE_GAIN_MAP_AUX.as_bytes())
        .map_err(|e| e.to_string())?;
    let Some(hit) = hit else {
        found.note(
            "urn-scan",
            format!("{why}; the Apple gain map URN is absent too"),
            None,
        );
        return Ok(());
    };
    found.fire(
        APPLE_AUX,
        format!(
            "{why}; found the literal {} by byte scan",
            isobmff::APPLE_GAIN_MAP_AUX
        ),
        Some(hit),
        Some(GainMap {
            source: "urn-scan".into(),
            offset: Some(hit),
            length: None,
            mime: String::new(),
            item_id: None,
        }),
    );
    found.note(
        "urn-scan",
        "state came from a literal byte scan, not a parsed box tree",
        Some(hit),
    );
    Ok(())
}

fn dimensions_transposed(p: Option<(u32, u32)>, g: Option<(u32, u32)>) -> bool {
    let (Some((pw, ph)), Some((gw, gh))) = (p, g) else {
        return false;
    };
    if pw.min(ph) == 0 || gw.min(gh) == 0 {
        return false;
    }
    let p_ratio = pw.max(ph) as f64 / pw.min(ph) as f64;
    let g_ratio = gw.max(gh) as f64 / gw.min(gh) as f64;
    if p_ratio < MIN_ASPECT_FOR_ORIENTATION_CHECK || g_ratio < MIN_ASPECT_FOR_ORIENTATION_CHECK {
        return false;
    }
    (pw > ph) != (gw > gh)
}

pub fn locate_jpeg_gain_map_index(
    images: &[jpeg::JpegImage],
    gain_map: Option<&GainMap>,
    index: Option<&jpeg::MpfIndex>,
) -> Option<usize> {
    if images.len() < 2 {
        return None;
    }
    if let Some(off) = gain_map.and_then(|g| g.offset) {
        if let Some(pos) = images[1..].iter().position(|i| i.offset == off) {
            return Some(pos + 1);
        }
    }
    if let Some(idx) = index {
        let cand_offsets: HashSet<u64> =
            idx.gain_map_candidates().iter().map(|c| c.offset).collect();
        if let Some(pos) = images[1..]
            .iter()
            .position(|i| cand_offsets.contains(&i.offset))
        {
            return Some(pos + 1);
        }
    }
    Some(1)
}

fn check_jpeg_orientation(
    found: &mut Findings,
    images: &[jpeg::JpegImage],
    gain_map: Option<&GainMap>,
    index: Option<&jpeg::MpfIndex>,
) -> Option<String> {
    let primary = &images[0];
    let gm_idx = locate_jpeg_gain_map_index(images, gain_map, index)?;
    let secondary = &images[gm_idx];
    let pri_exif = jpeg::read_exif(primary);
    let sec_exif = jpeg::read_exif(secondary);
    let pri_orient = pri_exif.and_then(|e| e.orientation).unwrap_or(1);
    if let Some(sec_orient) = sec_exif.and_then(|e| e.orientation) {
        if sec_orient != pri_orient {
            let detail = format!(
                "primary EXIF Orientation={pri_orient} ({}) disagrees with gain map image {} EXIF Orientation={sec_orient} ({})",
                exif::orientation_label(pri_orient),
                secondary.index,
                exif::orientation_label(sec_orient)
            );
            found.note(ORIENTATION_MISMATCH, &detail, Some(secondary.offset));
            return Some(detail);
        }
    }
    let pri_dims = jpeg::image_dimensions(primary);
    let sec_dims = jpeg::image_dimensions(secondary);
    if dimensions_transposed(pri_dims, sec_dims) {
        let (pw, ph) = pri_dims.unwrap();
        let (sw, sh) = sec_dims.unwrap();
        let detail = format!(
            "primary coded dimensions {pw}x{ph} are transposed relative to gain map image {} coded dimensions {sw}x{sh}",
            secondary.index
        );
        found.note(ORIENTATION_MISMATCH, &detail, Some(secondary.offset));
        return Some(detail);
    }
    None
}

fn check_isobmff_orientation(
    found: &mut Findings,
    win: &mut FileWindow,
    meta: &isobmff::MetaBox,
    gain_map: Option<&GainMap>,
) -> Option<String> {
    let pri_id = meta.primary_item?;
    let gm_id = gain_map?.item_id?;
    if gm_id == pri_id {
        return None;
    }
    let pri_rot = meta.item_rotations.get(&pri_id).copied().unwrap_or(0);
    let gm_rot = meta.item_rotations.get(&gm_id).copied().unwrap_or(0);
    if pri_rot != gm_rot {
        let detail = format!(
            "primary item {pri_id} irot={pri_rot} deg disagrees with gain map item {gm_id} irot={gm_rot} deg"
        );
        found.note(ORIENTATION_MISMATCH, &detail, Some(meta.offset));
        return Some(detail);
    }
    let pri_mir = meta.item_mirrors.get(&pri_id).copied();
    let gm_mir = meta.item_mirrors.get(&gm_id).copied();
    if pri_mir != gm_mir {
        let fmt_opt = |v: Option<u32>| v.map_or_else(|| "None".into(), |n| n.to_string());
        let detail = format!(
            "primary item {pri_id} imir={} disagrees with gain map item {gm_id} imir={}",
            fmt_opt(pri_mir),
            fmt_opt(gm_mir)
        );
        found.note(ORIENTATION_MISMATCH, &detail, Some(meta.offset));
        return Some(detail);
    }
    let pri_exif = isobmff::read_item_exif(win, meta, pri_id);
    let gm_exif = isobmff::read_item_exif(win, meta, gm_id);
    if let Some(gm_orient) = gm_exif.and_then(|e| e.orientation) {
        let pri_orient = pri_exif.and_then(|e| e.orientation).unwrap_or(1);
        if gm_orient != pri_orient {
            let detail = format!(
                "primary item {pri_id} EXIF Orientation={pri_orient} ({}) disagrees with gain map item {gm_id} EXIF Orientation={gm_orient} ({})",
                exif::orientation_label(pri_orient),
                exif::orientation_label(gm_orient)
            );
            found.note(ORIENTATION_MISMATCH, &detail, Some(meta.offset));
            return Some(detail);
        }
    }
    let pri_dims = meta.item_dimensions.get(&pri_id).copied();
    let gm_dims = meta.item_dimensions.get(&gm_id).copied();
    if dimensions_transposed(pri_dims, gm_dims) {
        let (pw, ph) = pri_dims.unwrap();
        let (gw, gh) = gm_dims.unwrap();
        let detail = format!(
            "primary item {pri_id} ispe {pw}x{ph} is transposed relative to gain map item {gm_id} ispe {gw}x{gh}"
        );
        found.note(ORIENTATION_MISMATCH, &detail, Some(meta.offset));
        return Some(detail);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_img(index: usize, offset: u64) -> jpeg::JpegImage {
        jpeg::JpegImage {
            index,
            offset,
            segments: Vec::new(),
        }
    }

    #[test]
    fn locate_jpeg_gain_map_index_prefers_offset_then_mpf_then_one() {
        assert_eq!(
            locate_jpeg_gain_map_index(&[stub_img(0, 0)], None, None),
            None
        );
        let imgs = vec![stub_img(0, 0), stub_img(1, 100), stub_img(2, 500)];
        let gm = GainMap {
            source: "mpf".into(),
            offset: Some(500),
            length: None,
            mime: "image/jpeg".into(),
            item_id: None,
        };
        assert_eq!(locate_jpeg_gain_map_index(&imgs, Some(&gm), None), Some(2));

        let mpf = jpeg::MpfIndex {
            offset: 10,
            big_endian: true,
            count: 3,
            images: vec![
                jpeg::MpfImage {
                    index: 0,
                    attribute: 0x0003_0000,
                    size: 100,
                    data_offset: 0,
                    offset: 0,
                },
                jpeg::MpfImage {
                    index: 1,
                    attribute: 0x0001_0001, // thumbnail: not a gain map candidate
                    size: 400,
                    data_offset: 90,
                    offset: 100,
                },
                jpeg::MpfImage {
                    index: 2,
                    attribute: 0,
                    size: 200,
                    data_offset: 490,
                    offset: 500,
                },
            ],
        };
        assert_eq!(locate_jpeg_gain_map_index(&imgs, None, Some(&mpf)), Some(2));
        assert_eq!(locate_jpeg_gain_map_index(&imgs, None, None), Some(1));
    }

    #[test]
    fn dimensions_transposed_ignores_squares_and_zeros() {
        assert!(dimensions_transposed(
            Some((4000, 3000)),
            Some((1500, 2000))
        ));
        assert!(!dimensions_transposed(
            Some((4000, 3000)),
            Some((2000, 1500))
        ));
        assert!(!dimensions_transposed(Some((1000, 950)), Some((950, 1000))));
        assert!(!dimensions_transposed(Some((0, 3000)), Some((1500, 2000))));
        assert!(!dimensions_transposed(None, Some((1500, 2000))));
    }

    #[test]
    fn rule_iso_jpeg_recognizes_pre_final_prefix_and_full_namespace() {
        let mut f = Findings::new();
        let pri = jpeg::JpegImage {
            index: 0,
            offset: 0,
            segments: vec![jpeg::Segment {
                marker: jpeg::APP2,
                offset: 2,
                payload: b"urn:iso:std:iso:ts:21496\x00".to_vec(),
            }],
        };
        rule_iso_jpeg(&mut f, &pri);
        let (state, gm, _) = f.resolve("JPEG");
        assert_eq!(state, ISO_JPEG);
        assert_eq!(gm.unwrap().source, "iso-app2-prefix");
    }

    #[test]
    fn rule_ultrahdr_flags_missing_payload_as_orphaned() {
        let mut f = Findings::new();
        let pkt = xmp::Xmp::new(
            r#"<rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0"/>"#,
        );
        rule_ultrahdr(&mut f, &[stub_img(0, 0)], &[(20, pkt)], None);
        let (state, gm, _) = f.resolve("JPEG");
        assert_eq!(state, ORPHANED);
        assert!(gm.is_none());
    }
}
