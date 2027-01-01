//! Pair source files with exports across an editing round trip.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::detect::{self, path_posix, FileReport, MediaKind};
use crate::{dhash, isobmff, jpeg};

pub const DEFAULT_DHASH_THRESHOLD: u32 = 10;
pub const MATCH_MODES: &[&str] = &["stem", "relpath", "dhash", "auto"];

pub const OK: &str = "ok";
pub const STRIPPED: &str = "stripped";
pub const ORPHANED: &str = "orphaned";
pub const DEGRADED: &str = "degraded";
pub const ADDED: &str = "added";
pub const SDR_BOTH: &str = "sdr-both";
pub const UNPAIRED_SOURCE: &str = "unpaired-source";
pub const UNPAIRED_EXPORT: &str = "unpaired-export";
pub const AMBIGUOUS: &str = "ambiguous";
pub const ERROR: &str = "error";

pub const VERDICTS: &[&str] = &[
    OK,
    STRIPPED,
    ORPHANED,
    DEGRADED,
    ADDED,
    SDR_BOTH,
    UNPAIRED_SOURCE,
    UNPAIRED_EXPORT,
    AMBIGUOUS,
    ERROR,
];

fn is_skip_dir(name: &str) -> bool {
    matches!(name, "@eaDir" | "@__thumb" | ".thumbnails" | "$RECYCLE.BIN")
}

#[derive(Debug, Clone)]
pub struct Pair {
    pub stem: String,
    pub sources: Vec<PathBuf>,
    pub exports: Vec<PathBuf>,
    pub match_method: String,
    pub dhash_distance: Option<u32>,
}

impl Pair {
    pub fn ambiguous(&self) -> bool {
        !self.sources.is_empty()
            && !self.exports.is_empty()
            && (self.sources.len() > 1 || self.exports.len() > 1)
    }

    pub fn unpaired_source(&self) -> bool {
        !self.sources.is_empty() && self.exports.is_empty()
    }

    pub fn unpaired_export(&self) -> bool {
        !self.exports.is_empty() && self.sources.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct Diff {
    pub stem: String,
    pub verdict: String,
    pub source: Option<FileReport>,
    pub export: Option<FileReport>,
    pub extra_exports: Vec<FileReport>,
    pub extra_sources: Vec<FileReport>,
    pub match_method: String,
    pub dhash_distance: Option<u32>,
}

pub fn iter_image_files(root: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    while let Some(current) = stack.pop() {
        if let Ok(canon) = fs::canonicalize(&current) {
            if !seen_dirs.insert(canon) {
                continue;
            }
        }
        let Ok(rd) = fs::read_dir(&current) else {
            continue;
        };
        let mut entries: Vec<(String, PathBuf, bool)> = rd
            .flatten()
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                let is_dir = path.is_dir();
                (name, path, is_dir)
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path, is_dir) in entries {
            if name.starts_with('.') || is_skip_dir(&name) {
                continue;
            }
            if is_dir {
                if recursive {
                    stack.push(path);
                }
                continue;
            }
            if let Some(ext) = path.extension() {
                let dot_ext = format!(".{}", ext.to_string_lossy().to_lowercase());
                if detect::is_image_extension(&dot_ext) {
                    out.push(path);
                }
            }
        }
    }
    out
}

pub fn stem_key(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn relpath_key(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut s = path_posix(rel);
    if let Some(ext) = rel.extension() {
        let suffix_len = ext.to_string_lossy().len() + 1;
        if s.len() >= suffix_len && s.is_char_boundary(s.len() - suffix_len) {
            s.truncate(s.len() - suffix_len);
        }
    }
    s.to_lowercase()
}

pub fn build_pairs(
    sources: &[PathBuf],
    exports: &[PathBuf],
    source_root: &Path,
    export_root: &Path,
    match_mode: &str,
    dhash_threshold: u32,
) -> Vec<Pair> {
    let mut src_list = sources.to_vec();
    let mut exp_list = exports.to_vec();
    src_list.sort();
    exp_list.sort();
    match match_mode {
        "dhash" => pair_by_dhash(&src_list, &exp_list, dhash_threshold),
        "auto" => pair_auto(
            &src_list,
            &exp_list,
            source_root,
            export_root,
            dhash_threshold,
        ),
        _ => pair_by_key(&src_list, &exp_list, source_root, export_root, match_mode),
    }
}

fn pair_by_key(
    sources: &[PathBuf],
    exports: &[PathBuf],
    source_root: &Path,
    export_root: &Path,
    mode: &str,
) -> Vec<Pair> {
    let mut by_key: BTreeMap<String, (Vec<PathBuf>, Vec<PathBuf>)> = BTreeMap::new();
    let key_for = |p: &Path, root: &Path| {
        if mode == "relpath" {
            relpath_key(p, root)
        } else {
            stem_key(p)
        }
    };
    for p in sources {
        by_key
            .entry(key_for(p, source_root))
            .or_default()
            .0
            .push(p.clone());
    }
    for p in exports {
        by_key
            .entry(key_for(p, export_root))
            .or_default()
            .1
            .push(p.clone());
    }
    by_key
        .into_iter()
        .map(|(key, (mut srcs, mut exps))| {
            srcs.sort();
            exps.sort();
            Pair {
                stem: key,
                sources: srcs,
                exports: exps,
                match_method: mode.to_string(),
                dhash_distance: None,
            }
        })
        .collect()
}

fn pair_auto(
    sources: &[PathBuf],
    exports: &[PathBuf],
    source_root: &Path,
    export_root: &Path,
    dhash_threshold: u32,
) -> Vec<Pair> {
    let initial = pair_by_key(sources, exports, source_root, export_root, "stem");
    let mut settled = Vec::new();
    let mut rem_src = Vec::new();
    let mut rem_exp = Vec::new();
    for p in initial {
        if p.unpaired_source() {
            rem_src.extend(p.sources);
        } else if p.unpaired_export() {
            rem_exp.extend(p.exports);
        } else {
            settled.push(p);
        }
    }
    if !rem_src.is_empty() && !rem_exp.is_empty() {
        let (exif_pairs, next_src, next_exp) = pair_by_exif_time(&rem_src, &rem_exp);
        settled.extend(exif_pairs);
        rem_src = next_src;
        rem_exp = next_exp;
    }
    if !rem_src.is_empty() && !rem_exp.is_empty() {
        settled.extend(pair_by_dhash(&rem_src, &rem_exp, dhash_threshold));
    } else {
        rem_src.sort();
        rem_exp.sort();
        for p in rem_src {
            settled.push(Pair {
                stem: stem_key(&p),
                sources: vec![p],
                exports: Vec::new(),
                match_method: "stem".into(),
                dhash_distance: None,
            });
        }
        for p in rem_exp {
            settled.push(Pair {
                stem: stem_key(&p),
                sources: Vec::new(),
                exports: vec![p],
                match_method: "stem".into(),
                dhash_distance: None,
            });
        }
    }
    settled.sort_by(|a, b| a.stem.cmp(&b.stem));
    settled
}

fn read_exif_timestamp(path: &Path) -> Option<String> {
    let (mut win, kind) = detect::open_media(path)?;
    match kind {
        MediaKind::Jpeg => {
            let images = jpeg::walk(&mut win).ok()?;
            jpeg::read_exif(&images[0]).and_then(|e| e.datetime_original)
        }
        MediaKind::Isobmff => {
            let meta = isobmff::read_meta(&mut win).ok()??;
            let pri = meta.primary_item?;
            isobmff::read_item_exif(&mut win, &meta, pri).and_then(|e| e.datetime_original)
        }
    }
}

fn pair_by_exif_time(
    sources: &[PathBuf],
    exports: &[PathBuf],
) -> (Vec<Pair>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut src_by_ts: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut exp_by_ts: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut rem_src = Vec::new();
    let mut rem_exp = Vec::new();

    for p in sources {
        match read_exif_timestamp(p) {
            Some(ts) => src_by_ts.entry(ts).or_default().push(p.clone()),
            None => rem_src.push(p.clone()),
        }
    }
    for p in exports {
        match read_exif_timestamp(p) {
            Some(ts) => exp_by_ts.entry(ts).or_default().push(p.clone()),
            None => rem_exp.push(p.clone()),
        }
    }

    let keys: BTreeSet<String> = src_by_ts.keys().chain(exp_by_ts.keys()).cloned().collect();
    let mut matched = Vec::new();
    for ts in keys {
        let mut srcs = src_by_ts.remove(&ts).unwrap_or_default();
        let mut exps = exp_by_ts.remove(&ts).unwrap_or_default();
        srcs.sort();
        exps.sort();
        if srcs.len() == 1 && exps.len() == 1 {
            let label = format!("{}~{}", stem_key(&srcs[0]), stem_key(&exps[0]));
            matched.push(Pair {
                stem: label,
                sources: srcs,
                exports: exps,
                match_method: "exif-time".into(),
                dhash_distance: None,
            });
        } else {
            rem_src.extend(srcs);
            rem_exp.extend(exps);
        }
    }
    rem_src.sort();
    rem_exp.sort();
    (matched, rem_src, rem_exp)
}

fn pair_by_dhash(sources: &[PathBuf], exports: &[PathBuf], threshold: u32) -> Vec<Pair> {
    let src_hashes: HashMap<&Path, Option<u64>> = sources
        .iter()
        .map(|p| (p.as_path(), dhash::compute_dhash(p)))
        .collect();
    let exp_hashes: HashMap<&Path, Option<u64>> = exports
        .iter()
        .map(|p| (p.as_path(), dhash::compute_dhash(p)))
        .collect();

    let mut candidates: Vec<(u32, &PathBuf, &PathBuf)> = Vec::new();
    for s in sources {
        let Some(sh) = src_hashes.get(s.as_path()).copied().flatten() else {
            continue;
        };
        for e in exports {
            let Some(eh) = exp_hashes.get(e.as_path()).copied().flatten() else {
                continue;
            };
            let dist = dhash::hamming_distance(sh, eh);
            if dist <= threshold {
                candidates.push((dist, s, e));
            }
        }
    }
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| path_posix(a.1).cmp(&path_posix(b.1)))
            .then_with(|| path_posix(a.2).cmp(&path_posix(b.2)))
    });

    let mut used_src: HashSet<PathBuf> = HashSet::new();
    let mut used_exp: HashSet<PathBuf> = HashSet::new();
    let mut pairs = Vec::new();

    for &(dist, s, e) in &candidates {
        if used_src.contains(s) || used_exp.contains(e) {
            continue;
        }
        let tied_exps: Vec<&PathBuf> = candidates
            .iter()
            .filter(|&&(d2, s2, e2)| s2 == s && d2 == dist && !used_exp.contains(e2))
            .map(|&(_, _, e2)| e2)
            .collect();
        let tied_srcs: Vec<&PathBuf> = candidates
            .iter()
            .filter(|&&(d2, s2, e2)| e2 == e && d2 == dist && !used_src.contains(s2))
            .map(|&(_, s2, _)| s2)
            .collect();

        if tied_exps.len() > 1 || tied_srcs.len() > 1 {
            let mut amb_s: BTreeSet<PathBuf> = tied_srcs.into_iter().cloned().collect();
            amb_s.insert(s.clone());
            let mut amb_e: BTreeSet<PathBuf> = tied_exps.into_iter().cloned().collect();
            amb_e.insert(e.clone());
            let amb_srcs: Vec<PathBuf> = amb_s.into_iter().collect();
            let amb_exps: Vec<PathBuf> = amb_e.into_iter().collect();
            let label = format!("{}~{}", stem_key(&amb_srcs[0]), stem_key(&amb_exps[0]));
            used_src.extend(amb_srcs.iter().cloned());
            used_exp.extend(amb_exps.iter().cloned());
            pairs.push(Pair {
                stem: label,
                sources: amb_srcs,
                exports: amb_exps,
                match_method: "dhash".into(),
                dhash_distance: Some(dist),
            });
            continue;
        }

        let sk = stem_key(s);
        let ek = stem_key(e);
        let label = if sk == ek { sk } else { format!("{sk}~{ek}") };
        used_src.insert(s.clone());
        used_exp.insert(e.clone());
        pairs.push(Pair {
            stem: label,
            sources: vec![s.clone()],
            exports: vec![e.clone()],
            match_method: "dhash".into(),
            dhash_distance: Some(dist),
        });
    }

    let mut rem_s: Vec<PathBuf> = sources
        .iter()
        .filter(|p| !used_src.contains(*p))
        .cloned()
        .collect();
    rem_s.sort();
    for s in rem_s {
        pairs.push(Pair {
            stem: stem_key(&s),
            sources: vec![s],
            exports: Vec::new(),
            match_method: "dhash".into(),
            dhash_distance: None,
        });
    }
    let mut rem_e: Vec<PathBuf> = exports
        .iter()
        .filter(|p| !used_exp.contains(*p))
        .cloned()
        .collect();
    rem_e.sort();
    for e in rem_e {
        pairs.push(Pair {
            stem: stem_key(&e),
            sources: Vec::new(),
            exports: vec![e],
            match_method: "dhash".into(),
            dhash_distance: None,
        });
    }
    pairs.sort_by(|a, b| a.stem.cmp(&b.stem));
    pairs
}

pub fn diff_pair(pair: &Pair, reports: &HashMap<PathBuf, FileReport>) -> Vec<Diff> {
    if pair.unpaired_source() {
        return vec![Diff {
            stem: pair.stem.clone(),
            verdict: UNPAIRED_SOURCE.into(),
            source: Some(reports[&pair.sources[0]].clone()),
            export: None,
            extra_exports: Vec::new(),
            extra_sources: Vec::new(),
            match_method: pair.match_method.clone(),
            dhash_distance: None,
        }];
    }
    if pair.unpaired_export() {
        return vec![Diff {
            stem: pair.stem.clone(),
            verdict: UNPAIRED_EXPORT.into(),
            source: None,
            export: Some(reports[&pair.exports[0]].clone()),
            extra_exports: Vec::new(),
            extra_sources: Vec::new(),
            match_method: pair.match_method.clone(),
            dhash_distance: None,
        }];
    }
    if pair.ambiguous() {
        let srcs: Vec<FileReport> = pair.sources.iter().map(|p| reports[p].clone()).collect();
        let exps: Vec<FileReport> = pair.exports.iter().map(|p| reports[p].clone()).collect();
        return vec![Diff {
            stem: pair.stem.clone(),
            verdict: AMBIGUOUS.into(),
            source: Some(srcs[0].clone()),
            export: Some(exps[0].clone()),
            extra_exports: exps[1..].to_vec(),
            extra_sources: srcs[1..].to_vec(),
            match_method: pair.match_method.clone(),
            dhash_distance: pair.dhash_distance,
        }];
    }
    let src = &reports[&pair.sources[0]];
    let exp = &reports[&pair.exports[0]];
    vec![Diff {
        stem: pair.stem.clone(),
        verdict: verdict(src, exp).into(),
        source: Some(src.clone()),
        export: Some(exp.clone()),
        extra_exports: Vec::new(),
        extra_sources: Vec::new(),
        match_method: pair.match_method.clone(),
        dhash_distance: pair.dhash_distance,
    }]
}

pub fn verdict(source: &FileReport, export: &FileReport) -> &'static str {
    if source.state == detect::ERROR || export.state == detect::ERROR {
        return ERROR;
    }
    let src_has = source.has_gain_map();
    let exp_has = export.has_gain_map();
    if src_has && exp_has {
        return OK;
    }
    if export.state == detect::ORPHANED {
        return if src_has { ORPHANED } else { DEGRADED };
    }
    if src_has {
        return STRIPPED;
    }
    if exp_has {
        return ADDED;
    }
    SDR_BOTH
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_report(path: &str, state: &str) -> FileReport {
        FileReport {
            path: PathBuf::from(path),
            state: state.into(),
            container: "jpeg".into(),
            size: 100,
            evidence: Vec::new(),
            gain_map: None,
            error: None,
            rules_fired: Vec::new(),
            ultrahdr: None,
            orientation_mismatch: None,
            headroom_stops: None,
            gain_map_metadata: None,
        }
    }

    #[test]
    fn stem_and_relpath_keys_normalize_case_and_extension() {
        assert_eq!(stem_key(Path::new("/a/IMG_001.JPG")), "img_001");
        assert_eq!(
            relpath_key(Path::new("root/Sub/Photo.HEIC"), Path::new("root")),
            "sub/photo"
        );
        assert_eq!(
            relpath_key(Path::new("root/café.jpeg"), Path::new("root")),
            "café"
        );
        assert_eq!(
            relpath_key(Path::new("root/noext"), Path::new("root")),
            "noext"
        );
    }

    #[test]
    fn build_pairs_stem_and_relpath_distinguish_subdirectories() {
        let src_root = Path::new("src");
        let exp_root = Path::new("exp");
        let sources = vec![
            PathBuf::from("src/a/same.jpg"),
            PathBuf::from("src/b/same.jpg"),
        ];
        let exports = vec![
            PathBuf::from("exp/a/same.jpg"),
            PathBuf::from("exp/b/same.jpg"),
        ];

        let stem_pairs = build_pairs(&sources, &exports, src_root, exp_root, "stem", 10);
        assert_eq!(stem_pairs.len(), 1);
        assert!(stem_pairs[0].ambiguous());

        let rel_pairs = build_pairs(&sources, &exports, src_root, exp_root, "relpath", 10);
        assert_eq!(rel_pairs.len(), 2);
        assert!(rel_pairs.iter().all(|p| !p.ambiguous()));
        assert_eq!(rel_pairs[0].stem, "a/same");
        assert_eq!(rel_pairs[1].stem, "b/same");
    }

    #[test]
    fn verdict_matrix_covers_all_transitions() {
        let hdr = fake_report("s.heic", detect::APPLE_AUX);
        let iso = fake_report("e.jpg", detect::ISO_JPEG);
        let none = fake_report("n.jpg", detect::NONE);
        let orphan = fake_report("o.jpg", detect::ORPHANED);
        let err = fake_report("x.jpg", detect::ERROR);

        assert_eq!(verdict(&hdr, &iso), OK);
        assert_eq!(verdict(&hdr, &none), STRIPPED);
        assert_eq!(verdict(&hdr, &orphan), ORPHANED);
        assert_eq!(verdict(&none, &orphan), DEGRADED);
        assert_eq!(verdict(&none, &iso), ADDED);
        assert_eq!(verdict(&none, &none), SDR_BOTH);
        assert_eq!(verdict(&err, &iso), ERROR);
        assert_eq!(verdict(&hdr, &err), ERROR);
    }

    #[test]
    fn pair_flags_and_auto_fallback_exif_and_dhash_tie_break() {
        let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let exp_dir = tmp.path().join("exp");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&exp_dir).unwrap();

        let s1 = src_dir.join("orig.jpg");
        let e1 = exp_dir.join("dup_a.jpg");
        let e2 = exp_dir.join("dup_b.jpg");
        std::fs::copy(corpus.join("sample_srgb.jpg"), &s1).unwrap();
        std::fs::copy(corpus.join("sample_srgb.jpg"), &e1).unwrap();
        std::fs::copy(corpus.join("sample_srgb.jpg"), &e2).unwrap();

        // Identical files at distance 0 tie -> ambiguous pair.
        let pairs = build_pairs(
            std::slice::from_ref(&s1),
            &[e1.clone(), e2.clone()],
            &src_dir,
            &exp_dir,
            "dhash",
            10,
        );
        assert_eq!(pairs.len(), 1);
        assert!(pairs[0].ambiguous());
        assert_eq!(pairs[0].dhash_distance, Some(0));

        // Auto mode with non-matching stems falls through to dhash tie-break cleanly.
        let auto_pairs = build_pairs(&[s1], &[e1, e2], &src_dir, &exp_dir, "auto", 10);
        assert_eq!(auto_pairs.len(), 1);
        assert!(auto_pairs[0].ambiguous());
        assert_eq!(auto_pairs[0].match_method, "dhash");
    }

    #[test]
    fn auto_mode_pairs_by_exif_timestamp_before_dhash() {
        let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let exp_dir = tmp.path().join("exp");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&exp_dir).unwrap();

        let s1 = src_dir.join("shot_alpha.jpg");
        let e1 = exp_dir.join("renamed_beta.jpg");
        std::fs::copy(corpus.join("paris_exif_xmp_gainmap_bigendian.jpg"), &s1).unwrap();
        std::fs::copy(corpus.join("paris_exif_xmp_gainmap_bigendian.jpg"), &e1).unwrap();

        assert!(read_exif_timestamp(&s1).is_some());
        let pairs = build_pairs(&[s1], &[e1], &src_dir, &exp_dir, "auto", 10);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].match_method, "exif-time");
        assert!(!pairs[0].ambiguous());
    }
}
