use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use gainmap_audit::cli::{run, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE};
use gainmap_audit::detect::{self, APPLE_AUX, ISO_HEIF, ISO_JPEG, NONE, ORPHANED, ULTRAHDR};
use gainmap_audit::dhash::{decode_jpeg_dc_grid, hamming_distance};
use gainmap_audit::graft::{self, IsoGainMapChannel, IsoGainMapMetadata};
use gainmap_audit::isobmff;
use gainmap_audit::jpeg;
use gainmap_audit::reader::FileWindow;
use serde_json::Value;

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut full: Vec<&str> = vec!["gmaudit"];
    full.extend_from_slice(args);
    let code = run(full, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn corpus_matches_documented_states_and_invariants() {
    let expected: HashMap<&str, &str> = [
        ("small_uhdr.jpg", ISO_JPEG),
        ("sample_srgb.jpg", NONE),
        ("apple_gainmap_new.jpg", APPLE_AUX),
        ("paris_exif_xmp_gainmap_bigendian.jpg", ULTRAHDR),
        ("paris_xmp_trailing_null.jpg", NONE),
        ("colors_sdr_srgb.avif", NONE),
        ("seine_sdr_gainmap_notmapbrand.avif", ISO_HEIF),
        ("color_grid_gainmap_different_grid.avif", ISO_HEIF),
        ("circle_auxl_two_targets.avif", NONE),
        ("circle_custom_properties.avif", NONE),
        ("colors-animated-8bpc-depth-exif-xmp.avif", NONE),
        ("apple_hdr_sample.heic", APPLE_AUX),
    ]
    .into_iter()
    .collect();

    let dir = corpus_dir();
    let (code, stdout, _stderr) = run_cli(&["scan", dir.to_str().unwrap(), "--json"]);
    assert_eq!(code, EXIT_OK);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    let files = parsed["files"].as_array().unwrap();
    assert_eq!(files.len(), expected.len());
    for entry in files {
        let path_str = entry["path"].as_str().unwrap();
        let name = Path::new(path_str).file_name().unwrap().to_str().unwrap();
        assert_eq!(entry["state"].as_str().unwrap(), expected[name], "{name}");
        assert!(!entry["evidence"].as_array().unwrap().is_empty(), "{name}");
        assert!(entry["error"].is_null(), "{name}");
    }

    let grid = detect::classify(&dir.join("color_grid_gainmap_different_grid.avif"));
    assert_eq!(grid.gain_map.as_ref().unwrap().item_id, Some(28));

    let mut win = FileWindow::open(&dir.join("paris_xmp_trailing_null.jpg")).unwrap();
    let pkts = jpeg::collect_xmp(&jpeg::walk(&mut win).unwrap()[0]);
    assert_eq!(pkts.len(), 1);
    assert!(!pkts[0].text.contains('\0'));
    assert!(pkts[0].text.ends_with("?>"));
}

#[test]
fn real_non_gainmap_auxiliaries_are_not_flagged() {
    let dir = corpus_dir();
    for (name, aux_type) in [
        (
            "circle_auxl_two_targets.avif",
            "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
        ),
        (
            "circle_custom_properties.avif",
            "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
        ),
        (
            "colors-animated-8bpc-depth-exif-xmp.avif",
            "urn:mpeg:mpegB:cicp:systems:auxiliary:depth",
        ),
    ] {
        let mut win = FileWindow::open(&dir.join(name)).unwrap();
        let meta = isobmff::read_meta(&mut win).unwrap().unwrap();
        assert!(!meta.items_with_aux_type(aux_type).is_empty(), "{name}");
        assert!(
            meta.items_with_aux_type(isobmff::APPLE_GAIN_MAP_AUX)
                .is_empty(),
            "{name}"
        );
        assert_eq!(detect::classify(&dir.join(name)).state, NONE, "{name}");
    }
}

#[test]
fn stripped_ultrahdr_payload_is_orphaned() {
    let tmp = tempfile::tempdir().unwrap();
    let src = corpus_dir().join("paris_exif_xmp_gainmap_bigendian.jpg");
    let mut win = FileWindow::open(&src).unwrap();
    let images = jpeg::walk(&mut win).unwrap();
    assert_eq!(images.len(), 2);
    let truncated = win.read_at(0, images[1].offset as usize).unwrap();
    let dst = tmp.path().join("payload_gone.jpg");
    fs::write(&dst, truncated).unwrap();

    let report = detect::classify(&dst);
    assert_eq!(report.state, ORPHANED);
    assert!(!report.has_gain_map());
    assert!(report.gain_map.is_none());
}

#[test]
fn graft_round_trips_jpeg_heic_and_ultrahdr_and_blocks_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = corpus_dir();

    for (name, out_name, expected_state) in [
        ("apple_gainmap_new.jpg", "apple_iso.jpg", ISO_JPEG),
        ("apple_hdr_sample.heic", "apple_iso.heic", ISO_HEIF),
        (
            "paris_exif_xmp_gainmap_bigendian.jpg",
            "paris_iso.jpg",
            ULTRAHDR,
        ),
    ] {
        let src = dir.join(name);
        let dst = tmp.path().join(out_name);
        let (code, stdout, stderr) = run_cli(&[
            "graft",
            src.to_str().unwrap(),
            "-o",
            dst.to_str().unwrap(),
            "--json",
        ]);
        assert_eq!(code, EXIT_OK, "{name}: {stderr}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        let g = &v["graft"];
        assert_eq!(g["after_state"].as_str().unwrap(), expected_state);
        assert_eq!(g["invariance_verified"].as_bool(), Some(true));
        assert!(dst.is_file());
    }

    // Refuse overwrite without --overwrite and refuse hardlinked same-file target.
    let src = dir.join("apple_gainmap_new.jpg");
    let existing = tmp.path().join("apple_iso.jpg");
    let (code, _, _) = run_cli(&[
        "graft",
        src.to_str().unwrap(),
        "-o",
        existing.to_str().unwrap(),
    ]);
    assert_eq!(code, EXIT_USAGE);

    let copy = tmp.path().join("copy.jpg");
    fs::copy(&src, &copy).unwrap();
    let hardlink = tmp.path().join("hardlink.jpg");
    fs::hard_link(&copy, &hardlink).unwrap();
    assert!(graft::is_same_file(&copy, &hardlink));
    let (code, _, stderr) = run_cli(&[
        "graft",
        copy.to_str().unwrap(),
        "-o",
        hardlink.to_str().unwrap(),
        "--overwrite",
    ]);
    assert_eq!(code, EXIT_USAGE);
    assert!(stderr.contains("in place"));

    // Refuse JPEG already carrying ISO 21496-1 metadata.
    let already = dir.join("small_uhdr.jpg");
    let out = tmp.path().join("small_out.jpg");
    let (code, _, stderr) = run_cli(&[
        "graft",
        already.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(code, EXIT_FINDINGS);
    assert!(stderr.contains("already carries"));
}

#[test]
fn iso_metadata_encode_decode_round_trip() {
    let meta = IsoGainMapMetadata {
        minimum_version: 0,
        writer_version: 1,
        use_base_colour_space: true,
        base_hdr_headroom: 0.0,
        alternate_hdr_headroom: 2.5,
        channels: vec![
            IsoGainMapChannel {
                gain_map_min: -0.25,
                gain_map_max: 2.5,
                gamma: 1.2,
                base_offset: 1.0 / 64.0,
                alternate_offset: 1.0 / 64.0,
            },
            IsoGainMapChannel {
                gain_map_min: 0.0,
                gain_map_max: 2.0,
                gamma: 1.0,
                base_offset: 0.0,
                alternate_offset: 0.0,
            },
            IsoGainMapChannel {
                gain_map_min: 0.1,
                gain_map_max: 3.0,
                gamma: 0.8,
                base_offset: 0.0,
                alternate_offset: 0.015625,
            },
        ],
    };
    let payload = meta.encode_tmap_payload().unwrap();
    let back = IsoGainMapMetadata::decode_tmap_payload(&payload).unwrap();
    assert_eq!(back.channels.len(), 3);
    assert!((back.alternate_hdr_headroom - 2.5).abs() < 1e-6);
    assert!((back.channels[0].base_offset - 1.0 / 64.0).abs() < 1e-6);
}

#[test]
fn diff_modes_error_exit_and_csv_work() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    fs::copy(
        corpus_dir().join("apple_hdr_sample.heic"),
        src_dir.join("IMG_0421.HEIC"),
    )
    .unwrap();
    fs::copy(
        corpus_dir().join("sample_srgb.jpg"),
        dst_dir.join("IMG_0421.jpg"),
    )
    .unwrap();
    fs::write(src_dir.join("broken.jpg"), b"").unwrap();
    fs::copy(
        corpus_dir().join("sample_srgb.jpg"),
        dst_dir.join("broken.jpg"),
    )
    .unwrap();
    fs::copy(
        corpus_dir().join("sample_srgb.jpg"),
        src_dir.join("only-src.jpg"),
    )
    .unwrap();

    let csv_path = tmp.path().join("diff.csv");
    let (code, stdout, _) = run_cli(&[
        "diff",
        src_dir.to_str().unwrap(),
        dst_dir.to_str().unwrap(),
        "--json",
        "--csv",
        csv_path.to_str().unwrap(),
    ]);
    assert_eq!(code, EXIT_FINDINGS);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    let verdicts: HashMap<String, String> = v["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["stem"].as_str().unwrap().to_string(),
                p["verdict"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(verdicts["img_0421"], "stripped");
    assert_eq!(verdicts["broken"], "error");
    assert_eq!(verdicts["only-src"], "unpaired-source");
    let csv_text = fs::read_to_string(csv_path).unwrap();
    assert!(csv_text.starts_with("stem,verdict,source,source_state,export,export_state\r\n"));

    // Empty scan prints clean "0 files" and exits 0.
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (code, stdout, _) = run_cli(&["scan", empty.to_str().unwrap()]);
    assert_eq!(code, EXIT_OK);
    assert!(stdout.contains("0 files"));
    assert!(!stdout.contains("0 filess"));
}

#[test]
fn cli_usage_errors_and_help_exit_two() {
    let (code, _, stderr) = run_cli(&[]);
    assert_eq!(code, EXIT_USAGE);
    assert!(stderr.to_lowercase().contains("usage"));

    let (code, stdout, _) = run_cli(&["--version"]);
    assert_eq!(code, EXIT_OK);
    assert!(stdout.contains("gmaudit"));

    let (code, _, stderr) = run_cli(&["check", "x.jpg", "--fail-on", "bogus"]);
    assert_eq!(code, EXIT_USAGE);
    assert!(stderr.contains("unknown --fail-on"));

    let (code, _, _) = run_cli(&["scan", "/definitely/missing/dir/12345"]);
    assert_eq!(code, EXIT_USAGE);

    let (code, _, stderr) = run_cli(&[
        "diff",
        corpus_dir().to_str().unwrap(),
        corpus_dir().to_str().unwrap(),
        "--dhash-threshold",
        "65",
    ]);
    assert_eq!(code, EXIT_USAGE);
    assert!(stderr.contains("0 and 64"));
}

#[test]
fn dhash_rejects_corrupt_dht_and_computes_hamming() {
    assert_eq!(hamming_distance(0b1010, 0b0110), 2);
    // Overflowed DHT table (16 code-length-1 symbols cannot fit in 1 bit).
    let mut bad = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 35, 0x00, 16];
    bad.extend_from_slice(&[0u8; 15]);
    bad.extend_from_slice(&[0u8; 16]);
    bad.extend_from_slice(&[0u8; 16]);
    assert!(decode_jpeg_dc_grid(&bad).is_none());
}

fn write_ultrahdr_stub(dir: &Path, exit_code: i32, msg: &str, probe: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let p = dir.join("ultrahdr_app.cmd");
        let mut lines = vec!["@echo off".to_string()];
        if probe == "unsupported" {
            lines.push("echo %* | findstr /C:\" -P\" >nul".into());
            lines
                .push("if not errorlevel 1 (echo unsupported option -P 1>&2 & exit /b 127)".into());
        } else if probe == "required" {
            lines.push("echo %* | findstr /C:\" -P\" >nul".into());
            lines.push(
                "if errorlevel 1 (echo input uhdr image does not contain gainmap image 1>&2 & exit /b 127)"
                    .into(),
            );
        }
        lines.push("echo dump> outrgb.raw".into());
        if !msg.is_empty() {
            lines.push(format!("echo {msg} 1>&2"));
        }
        lines.push(format!("exit /b {exit_code}"));
        fs::write(&p, lines.join("\r\n") + "\r\n").unwrap();
        p
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("ultrahdr_app");
        let mut lines = vec!["#!/bin/sh".to_string()];
        if probe == "unsupported" {
            lines.push("case \" $*\" in *\" -P\"*) seen=yes ;; *) seen=no ;; esac".into());
            lines.push(
                "if [ \"$seen\" = yes ]; then echo \"unsupported option -P\" >&2; exit 127; fi"
                    .into(),
            );
        } else if probe == "required" {
            lines.push("case \" $*\" in *\" -P\"*) seen=yes ;; *) seen=no ;; esac".into());
            lines.push(
                "if [ \"$seen\" != yes ]; then echo \"input uhdr image does not contain gainmap image\" >&2; exit 127; fi"
                    .into(),
            );
        }
        lines.push("echo dump > outrgb.raw".into());
        if !msg.is_empty() {
            lines.push(format!("echo \"{msg}\" >&2"));
        }
        lines.push(format!("exit {exit_code}"));
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }
}

#[test]
fn verify_with_ultrahdr_stub_contract_and_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let uhdr_jpg = corpus_dir().join("small_uhdr.jpg");
    let sdr_jpg = corpus_dir().join("sample_srgb.jpg");
    let avif = corpus_dir().join("colors_sdr_srgb.avif");

    // Probe required -> proves -P passed; unsupported -> proves fallback without -P ran.
    for probe in ["required", "unsupported"] {
        let stub = write_ultrahdr_stub(tmp.path(), 0, "", probe);
        let (code, stdout, stderr) = run_cli(&[
            "check",
            "--verify-with-ultrahdr",
            stub.to_str().unwrap(),
            uhdr_jpg.to_str().unwrap(),
            "--json",
        ]);
        assert_eq!(code, EXIT_OK);
        assert!(!stderr.contains("disagreement"));
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(v["files"][0]["ultrahdr"].as_str(), Some("decoded"));
    }

    // Disagreement warning when stub decodes an SDR file.
    let stub = write_ultrahdr_stub(tmp.path(), 0, "", "ignore");
    let (_, _, stderr) = run_cli(&[
        "check",
        "--verify-with-ultrahdr",
        stub.to_str().unwrap(),
        sdr_jpg.to_str().unwrap(),
    ]);
    assert!(stderr.contains("!! disagreement"));
    assert!(!corpus_dir().join("outrgb.raw").exists());

    // Non-JPEG skipped, missing tool warned, undecodable reported without disagreement.
    let (_, stdout, _) = run_cli(&[
        "check",
        "--verify-with-ultrahdr",
        stub.to_str().unwrap(),
        avif.to_str().unwrap(),
        "--json",
    ]);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(v["files"][0].get("ultrahdr").is_none());

    let err_stub = write_ultrahdr_stub(
        tmp.path(),
        127,
        "xml parse error, could not find attribute hdrgm:GainMapMax",
        "ignore",
    );
    let (_, stdout, stderr) = run_cli(&[
        "check",
        "--verify-with-ultrahdr",
        err_stub.to_str().unwrap(),
        uhdr_jpg.to_str().unwrap(),
        "--json",
    ]);
    assert!(!stderr.contains("disagreement"));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        v["files"][0]["ultrahdr"].as_str(),
        Some("undecodable: xml parse error, could not find attribute hdrgm:GainMapMax")
    );

    let (code, stdout, stderr) = run_cli(&[
        "check",
        "--verify-with-ultrahdr",
        tmp.path().join("nope").to_str().unwrap(),
        uhdr_jpg.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code, EXIT_OK);
    assert!(stderr.contains("not found, skipping verification"));
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(v["files"][0].get("ultrahdr").is_none());
}
