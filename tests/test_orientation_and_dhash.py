"""Tests for EXIF/ISOBMFF orientation consistency checks and pure-stdlib dHash pairing."""

from __future__ import annotations

import json
import struct
from pathlib import Path

import pytest
from builders import (
    app_segment,
    apple_aux_xmp,
    concat_mpf,
    hdrgm_xmp,
    jpeg_bytes,
    xmp_app1,
)
from builders_isobmff import (
    auxc,
    box,
    ftyp,
    full_box,
    iinf,
    infe,
    ipco,
    ipma,
    iprp,
    iref,
    iref_entry,
    isobmff_file,
    meta,
    pitm,
)

from gainmap_audit import cli, detect, dhash, exif, isobmff, jpeg, pairing

CORPUS = Path(__file__).parent / "corpus"


def _exif_app1(
    *,
    orientation: int | None = None,
    datetime_original: str | None = None,
    thumbnail: bytes | None = None,
) -> bytes:
    """Build a genuine big-endian EXIF APP1 payload with optional orientation/date/thumbnail."""
    ifd0_entries: list[tuple[int, int, int, bytes]] = []
    extra = bytearray()

    if orientation is not None:
        ifd0_entries.append((0x0112, 3, 1, struct.pack(">HH", orientation, 0)))

    # Reserve space for IFD0 -> ExifIFD -> IFD1 -> extra data cleanly.
    has_exif_ifd = datetime_original is not None
    if has_exif_ifd:
        ifd0_entries.append((0x8769, 4, 1, b"\x00\x00\x00\x00"))

    ifd0_size = 2 + len(ifd0_entries) * 12 + 4
    exif_ifd_off = 8 + ifd0_size
    exif_ifd_size = (2 + 12 + 4) if has_exif_ifd else 0
    ifd1_off = exif_ifd_off + exif_ifd_size if thumbnail is not None else 0
    ifd1_size = (2 + 2 * 12 + 4) if thumbnail is not None else 0
    data_start = 8 + ifd0_size + exif_ifd_size + ifd1_size

    dt_off = data_start
    dt_bytes = b""
    if datetime_original is not None:
        dt_bytes = datetime_original.encode("ascii") + b"\x00"
        extra.extend(dt_bytes)

    thumb_off = data_start + len(extra)
    if thumbnail is not None:
        extra.extend(thumbnail)

    out = bytearray(b"MM" + struct.pack(">HI", 42, 8))
    out.extend(struct.pack(">H", len(ifd0_entries)))
    for tag, typ, cnt, val in ifd0_entries:
        if tag == 0x8769:
            val = struct.pack(">I", exif_ifd_off)
        out.extend(struct.pack(">HHI", tag, typ, cnt) + val)
    out.extend(struct.pack(">I", ifd1_off))

    if has_exif_ifd:
        out.extend(struct.pack(">H", 1))
        out.extend(struct.pack(">HHII", 0x9003, 2, len(dt_bytes), dt_off))
        out.extend(struct.pack(">I", 0))

    if thumbnail is not None:
        out.extend(struct.pack(">H", 2))
        out.extend(struct.pack(">HHII", 0x0201, 4, 1, thumb_off))
        out.extend(struct.pack(">HHII", 0x0202, 4, 1, len(thumbnail)))
        out.extend(struct.pack(">I", 0))

    out.extend(extra)
    return b"Exif\x00\x00" + bytes(out)


def _sized_jpeg(width: int, height: int, app_segments: list[bytes]) -> bytes:
    """Minimal framed JPEG with custom SOF0 width/height."""
    sof = bytes([0xFF, 0xC0, 0x00, 0x0B, 8]) + struct.pack(">HH", height, width) + bytes(
        [1, 1, 0x11, 0]
    )
    dqt = bytes([0xFF, 0xDB, 0x00, 0x43, 0x00]) + bytes([1] * 64)
    dht = bytes([0xFF, 0xC4, 0x00, 0x1F, 0x00]) + bytes(16) + bytes(range(1, 13))
    sos = bytes([0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00])
    return b"\xff\xd8" + b"".join(app_segments) + dqt + dht + sof + sos + b"\xaa\x55\xff\xd9"


def _ispe(width: int, height: int) -> bytes:
    return full_box("ispe", 0, struct.pack(">II", width, height))


def _irot(angle_ccw: int) -> bytes:
    return box("irot", bytes([(angle_ccw // 90) & 0x03]))


def _imir(axis: int) -> bytes:
    return box("imir", bytes([axis & 0x01]))


# ---------------------------------------------------------------------------
# EXIF & ISOBMFF orientation consistency checks
# ---------------------------------------------------------------------------


def test_all_corpus_files_have_consistent_orientation():
    for path in sorted(CORPUS.iterdir()):
        if path.suffix.lower() not in detect.IMAGE_EXTENSIONS:
            continue
        rep = detect.classify(path)
        assert rep.orientation_mismatch is None, f"{path.name}: {rep.orientation_mismatch}"


def test_jpeg_explicit_exif_orientation_mismatch_is_caught(tmp_path):
    pri_exif = app_segment(jpeg.APP1, _exif_app1(orientation=6))
    sec_exif = app_segment(jpeg.APP1, _exif_app1(orientation=1))
    secondary = _sized_jpeg(400, 300, [sec_exif, xmp_app1(apple_aux_xmp())])
    primary_apps = [pri_exif, xmp_app1(hdrgm_xmp(with_container=False))]
    # Build primary with matching 400x300 coded dimensions so only EXIF tag disagrees.
    data = concat_mpf(primary_apps, secondary)
    path = tmp_path / "rotated_exif.jpg"
    path.write_bytes(data)

    rep = detect.classify(path)
    assert rep.state == detect.ULTRAHDR
    assert rep.orientation_mismatch is not None
    assert "Orientation=6" in rep.orientation_mismatch
    assert "Orientation=1" in rep.orientation_mismatch
    assert any(e.rule == detect.ORIENTATION_MISMATCH for e in rep.evidence)
    assert rep.as_dict()["orientation_mismatch"] == rep.orientation_mismatch


def test_jpeg_explicit_exif_orientation_agreement_passes(tmp_path):
    pri_exif = app_segment(jpeg.APP1, _exif_app1(orientation=6))
    sec_exif = app_segment(jpeg.APP1, _exif_app1(orientation=6))
    secondary = jpeg_bytes([sec_exif, xmp_app1(apple_aux_xmp())])
    data = concat_mpf([pri_exif, xmp_app1(hdrgm_xmp())], secondary)
    path = tmp_path / "aligned_exif.jpg"
    path.write_bytes(data)

    rep = detect.classify(path)
    assert rep.orientation_mismatch is None
    assert "orientation_mismatch" not in rep.as_dict()


def test_jpeg_transposed_coded_dimensions_flags_rotated_gain_map(tmp_path):
    # Primary was baked into portrait (300x400) while gain map stayed landscape (200x150).
    secondary = _sized_jpeg(200, 150, [xmp_app1(apple_aux_xmp())])
    primary_probe = _sized_jpeg(
        300,
        400,
        [jpeg.build_mpf_app2([(0x030000, 0, 0), (0, len(secondary), 0)])],
    )
    base = 2 + 4 + len(jpeg.MPF_ID)
    real_mpf = jpeg.build_mpf_app2(
        [(0x030000, len(primary_probe), 0), (0, len(secondary), len(primary_probe) - base)]
    )
    data = _sized_jpeg(300, 400, [real_mpf]) + secondary
    path = tmp_path / "transposed.jpg"
    path.write_bytes(data)

    rep = detect.classify(path)
    assert rep.state == detect.APPLE_AUX
    assert rep.orientation_mismatch is not None
    assert "300x400" in rep.orientation_mismatch
    assert "200x150" in rep.orientation_mismatch


def test_isobmff_irot_and_imir_and_ispe_orientation_mismatches(tmp_path):
    # 1. irot mismatch: primary rotated 90 deg, gain map 0 deg.
    props1 = ipco([_ispe(800, 600), _irot(90), _ispe(400, 300), auxc(isobmff.APPLE_GAIN_MAP_AUX)])
    heic1 = isobmff_file(
        "heic",
        ["heic", "mif1"],
        [
            pitm(1),
            iinf([infe(1, "hvc1", b"Primary"), infe(2, "hvc1", b"GainMap")]),
            iref([iref_entry("auxl", 2, [1])]),
            iprp([props1, ipma([(1, [1, 2]), (2, [3, 4])])]),
        ],
    )
    p1 = tmp_path / "irot_mismatch.heic"
    p1.write_bytes(heic1)
    r1 = detect.classify(p1)
    assert r1.state == detect.APPLE_AUX
    assert r1.orientation_mismatch is not None
    assert "irot=90 deg" in r1.orientation_mismatch

    # 2. imir mismatch: primary mirrored, gain map unmirrored.
    props2 = ipco([_ispe(800, 600), _imir(1), _ispe(400, 300), auxc(isobmff.APPLE_GAIN_MAP_AUX)])
    heic2 = isobmff_file(
        "heic",
        ["heic", "mif1"],
        [
            pitm(1),
            iinf([infe(1, "hvc1", b"Primary"), infe(2, "hvc1", b"GainMap")]),
            iref([iref_entry("auxl", 2, [1])]),
            iprp([props2, ipma([(1, [1, 2]), (2, [3, 4])])]),
        ],
    )
    p2 = tmp_path / "imir_mismatch.heic"
    p2.write_bytes(heic2)
    r2 = detect.classify(p2)
    assert r2.orientation_mismatch is not None
    assert "imir" in r2.orientation_mismatch

    # 3. ispe transposed dimensions: primary 800x600 vs gain map 300x400.
    props3 = ipco([_ispe(800, 600), _ispe(300, 400), auxc(isobmff.APPLE_GAIN_MAP_AUX)])
    heic3 = isobmff_file(
        "heic",
        ["heic", "mif1"],
        [
            pitm(1),
            iinf([infe(1, "hvc1", b"Primary"), infe(2, "hvc1", b"GainMap")]),
            iref([iref_entry("auxl", 2, [1])]),
            iprp([props3, ipma([(1, [1]), (2, [2, 3])])]),
        ],
    )
    p3 = tmp_path / "ispe_transposed.heic"
    p3.write_bytes(heic3)
    r3 = detect.classify(p3)
    assert r3.orientation_mismatch is not None
    assert "800x600" in r3.orientation_mismatch and "300x400" in r3.orientation_mismatch


def test_isobmff_exif_item_orientation_mismatch(tmp_path):
    pri_exif_blob = struct.pack(">I", 6) + _exif_app1(orientation=8)
    gm_exif_blob = struct.pack(">I", 6) + _exif_app1(orientation=1)
    ftyp_b = ftyp("heic", ["heic", "mif1"])
    props = ipco([_ispe(800, 600), auxc(isobmff.APPLE_GAIN_MAP_AUX)])

    def _build(pri_off: int, gm_off: int) -> bytes:
        iloc_body = (
            bytes([0x44, 0x00])
            + struct.pack(">H", 2)
            + struct.pack(">HHHII", 3, 0, 1, pri_off, len(pri_exif_blob))
            + struct.pack(">HHHII", 4, 0, 1, gm_off, len(gm_exif_blob))
        )
        m = meta(
            [
                pitm(1),
                iinf(
                    [
                        infe(1, "hvc1", b"Primary"),
                        infe(2, "hvc1", b"GainMap"),
                        infe(3, "Exif", b"ExifPri"),
                        infe(4, "Exif", b"ExifGm"),
                    ]
                ),
                iref(
                    [
                        iref_entry("auxl", 2, [1]),
                        iref_entry("cdsc", 3, [1]),
                        iref_entry("cdsc", 4, [2]),
                    ]
                ),
                iprp([props, ipma([(1, [1]), (2, [1, 2])])]),
                full_box("iloc", 0, iloc_body),
            ]
        )
        return ftyp_b + m + box("mdat", pri_exif_blob + gm_exif_blob)

    probe = _build(0, 0)
    mdat_body_off = len(probe) - len(pri_exif_blob) - len(gm_exif_blob)
    path = tmp_path / "exif_heic_mismatch.heic"
    path.write_bytes(_build(mdat_body_off, mdat_body_off + len(pri_exif_blob)))

    rep = detect.classify(path)
    assert rep.state == detect.APPLE_AUX
    assert rep.orientation_mismatch is not None
    assert "Orientation=8" in rep.orientation_mismatch
    assert "Orientation=1" in rep.orientation_mismatch


def test_cli_fail_on_orientation_mismatch(tmp_path, capsys):
    pri_exif = app_segment(jpeg.APP1, _exif_app1(orientation=6))
    sec_exif = app_segment(jpeg.APP1, _exif_app1(orientation=1))
    path = tmp_path / "rot.jpg"
    secondary = jpeg_bytes([sec_exif, xmp_app1(apple_aux_xmp())])
    path.write_bytes(concat_mpf([pri_exif, xmp_app1(hdrgm_xmp())], secondary))

    code_default = cli.main(["check", str(path)])
    out_default = capsys.readouterr().out
    assert code_default == cli.EXIT_OK
    assert detect.ORIENTATION_MISMATCH in out_default

    code_fail = cli.main(["check", str(path), "--fail-on", detect.ORIENTATION_MISMATCH])
    capsys.readouterr()
    assert code_fail == cli.EXIT_FINDINGS


# ---------------------------------------------------------------------------
# Pure-stdlib thumbnail / DCT-DC dHash & fallback pairing
# ---------------------------------------------------------------------------


def test_pure_stdlib_dhash_matches_real_paris_pair_and_separates_unrelated():
    h_paris_uhdr = dhash.compute_dhash(CORPUS / "paris_exif_xmp_gainmap_bigendian.jpg")
    h_paris_sdr = dhash.compute_dhash(CORPUS / "paris_xmp_trailing_null.jpg")
    h_srgb = dhash.compute_dhash(CORPUS / "sample_srgb.jpg")
    h_apple = dhash.compute_dhash(CORPUS / "apple_gainmap_new.jpg")
    h_small = dhash.compute_dhash(CORPUS / "small_uhdr.jpg")
    h_seine = dhash.compute_dhash(CORPUS / "seine_sdr_gainmap_notmapbrand.avif")

    all_hashes = (h_paris_uhdr, h_paris_sdr, h_srgb, h_apple, h_small, h_seine)
    assert all(h is not None for h in all_hashes)
    assert dhash.hamming_distance(h_paris_uhdr, h_paris_sdr) <= 10
    for other in (h_srgb, h_apple, h_small, h_seine):
        assert dhash.hamming_distance(h_paris_uhdr, other) >= 20


def test_dhash_returns_none_for_minimal_dummy_jpeg(tmp_path):
    dummy = tmp_path / "dummy.jpg"
    dummy.write_bytes(jpeg_bytes([]))
    assert dhash.compute_dhash(dummy) is None


def test_dhash_extracts_embedded_exif_thumbnail_from_heic(tmp_path):
    # Embed a real corpus JPEG as an EXIF IFD1 thumbnail inside a synthetic HEIC.
    thumb_bytes = (CORPUS / "paris_xmp_trailing_null.jpg").read_bytes()
    exif_blob = struct.pack(">I", 6) + _exif_app1(thumbnail=thumb_bytes)
    ftyp_b = ftyp("heic", ["heic", "mif1"])
    props = ipco([auxc(isobmff.APPLE_GAIN_MAP_AUX)])

    def _build(exif_off: int) -> bytes:
        iloc_body = (
            bytes([0x44, 0x00])
            + struct.pack(">H", 1)
            + struct.pack(">HHHII", 3, 0, 1, exif_off, len(exif_blob))
        )
        m = meta(
            [
                pitm(1),
                iinf(
                    [
                        infe(1, "hvc1", b"Primary"),
                        infe(2, "hvc1", b"GainMap"),
                        infe(3, "Exif", b"Exif"),
                    ]
                ),
                iref([iref_entry("auxl", 2, [1]), iref_entry("cdsc", 3, [1])]),
                iprp([props, ipma([(2, [1])])]),
                full_box("iloc", 0, iloc_body),
            ]
        )
        return ftyp_b + m + box("mdat", exif_blob)

    probe = _build(0)
    mdat_body_off = len(probe) - len(exif_blob)
    heic_path = tmp_path / "iphone_source.heic"
    heic_path.write_bytes(_build(mdat_body_off))

    h_heic = dhash.compute_dhash(heic_path)
    h_jpg = dhash.compute_dhash(CORPUS / "paris_exif_xmp_gainmap_bigendian.jpg")
    assert h_heic is not None and h_jpg is not None
    assert dhash.hamming_distance(h_heic, h_jpg) <= 10


def test_exif_apple_headroom_stops_piecewise_continuous():
    assert exif.apple_headroom_stops(0.5, 0.01) == pytest.approx(1.6, abs=1e-3)
    assert exif.apple_headroom_stops(0.5, 0.0101) == pytest.approx(1.6, abs=1e-3)
    assert exif.apple_headroom_stops(1.5, 0.01) == pytest.approx(1.6, abs=1e-3)
    assert exif.apple_headroom_stops(1.5, 0.0101) == pytest.approx(1.6, abs=1e-3)
    assert exif.apple_headroom_stops(1.5, 100.0) == 0.0


def test_pairing_auto_falls_back_through_stem_exif_time_and_dhash(tmp_path):
    src_dir = tmp_path / "src"
    exp_dir = tmp_path / "exp"
    src_dir.mkdir()
    exp_dir.mkdir()

    # 1. Exact stem match.
    (src_dir / "same.jpg").write_bytes(jpeg_bytes([]))
    (exp_dir / "same.jpg").write_bytes(jpeg_bytes([]))

    # 2. Divergent stem, matching EXIF DateTimeOriginal (no valid DCT-DC pixels).
    ts_exif = app_segment(jpeg.APP1, _exif_app1(datetime_original="2025:06:15 12:34:56"))
    (src_dir / "IMG_9001.jpg").write_bytes(jpeg_bytes([ts_exif]))
    (exp_dir / "vacation_export.jpg").write_bytes(jpeg_bytes([ts_exif]))

    # 3. Divergent stem AND divergent/missing EXIF -> pure-stdlib DCT-DC dHash fallback!
    (src_dir / "original_paris_uhdr.jpg").write_bytes(
        (CORPUS / "paris_exif_xmp_gainmap_bigendian.jpg").read_bytes()
    )
    (exp_dir / "renamed_flattened_copy.jpg").write_bytes(
        (CORPUS / "paris_xmp_trailing_null.jpg").read_bytes()
    )

    # 4. Unrelated export stays unpaired.
    (exp_dir / "other_scene.jpg").write_bytes((CORPUS / "sample_srgb.jpg").read_bytes())

    pairs = pairing.build_pairs(
        list(src_dir.iterdir()), list(exp_dir.iterdir()), src_dir, exp_dir, "auto"
    )
    by_method = {p.match_method: p for p in pairs if p.sources and p.exports}
    assert set(by_method) == {"stem", "exif-time", "dhash"}
    assert by_method["dhash"].sources[0].name == "original_paris_uhdr.jpg"
    assert by_method["dhash"].exports[0].name == "renamed_flattened_copy.jpg"
    assert by_method["dhash"].dhash_distance is not None
    assert by_method["dhash"].dhash_distance <= 10

    unpaired = [p for p in pairs if p.unpaired_export]
    assert [p.exports[0].name for p in unpaired] == ["other_scene.jpg"]


def test_pairing_dhash_detects_ambiguous_tie(tmp_path):
    src_dir = tmp_path / "src"
    exp_dir = tmp_path / "exp"
    src_dir.mkdir()
    exp_dir.mkdir()
    raw = (CORPUS / "sample_srgb.jpg").read_bytes()
    (src_dir / "orig.jpg").write_bytes(raw)
    (exp_dir / "copy_a.jpg").write_bytes(raw)
    (exp_dir / "copy_b.jpg").write_bytes(raw)

    pairs = pairing.build_pairs(
        list(src_dir.iterdir()), list(exp_dir.iterdir()), src_dir, exp_dir, "dhash"
    )
    assert len(pairs) == 1
    assert pairs[0].ambiguous is True
    assert pairs[0].dhash_distance == 0


def test_pairing_relpath_mode_end_to_end(tmp_path):
    src_dir = tmp_path / "src"
    exp_dir = tmp_path / "exp"
    (src_dir / "day1").mkdir(parents=True)
    (exp_dir / "day1").mkdir(parents=True)
    (src_dir / "day1" / "photo.HEIC").write_bytes(b"a")
    (exp_dir / "day1" / "photo.jpg").write_bytes(b"b")

    pairs = pairing.build_pairs(
        [src_dir / "day1" / "photo.HEIC"],
        [exp_dir / "day1" / "photo.jpg"],
        src_dir,
        exp_dir,
        "relpath",
    )
    assert len(pairs) == 1
    assert pairs[0].stem == "day1/photo"
    assert pairs[0].match_method == "relpath"


def test_cli_diff_match_auto_catches_stripped_renamed_photo(tmp_path, capsys):
    src_dir = tmp_path / "src"
    exp_dir = tmp_path / "exp"
    src_dir.mkdir()
    exp_dir.mkdir()
    (src_dir / "PXL_20220824_200742.jpg").write_bytes(
        (CORPUS / "paris_exif_xmp_gainmap_bigendian.jpg").read_bytes()
    )
    (exp_dir / "web_export_001.jpg").write_bytes(
        (CORPUS / "paris_xmp_trailing_null.jpg").read_bytes()
    )

    code = cli.main(["diff", str(src_dir), str(exp_dir), "--match", "auto", "--json"])
    data = json.loads(capsys.readouterr().out)
    assert code == cli.EXIT_FINDINGS
    assert len(data["pairs"]) == 1
    pair = data["pairs"][0]
    assert pair["verdict"] == pairing.STRIPPED
    assert pair["match_method"] == "dhash"
    assert pair["dhash_distance"] <= 10

    bad_code = cli.main(
        ["diff", str(src_dir), str(exp_dir), "--match", "dhash", "--dhash-threshold", "99"]
    )
    capsys.readouterr()
    assert bad_code == cli.EXIT_USAGE


def test_dhash_corrupt_dht_and_tiny_jpegs_return_none_without_crashing():
    # Overflowing DHT counts (5 codes of length 1 > 2^1) must return None, never IndexError.
    bad_dht_payload = bytes([0x00]) + bytes([5] + [0] * 15) + bytes([0, 1, 2, 3, 4])
    bad_dht = b"\xff\xc4" + struct.pack(">H", len(bad_dht_payload) + 2) + bad_dht_payload
    sof = b"\xff\xc0" + struct.pack(">HBHHBBBB", 11, 8, 16, 16, 1, 1, 0x11, 0)
    sos = b"\xff\xda" + struct.pack(">HBBBBBB", 8, 1, 1, 0x00, 0, 63, 0)
    corrupt_dht_jpeg = b"\xff\xd8" + bad_dht + sof + sos + b"\x00\x00\xff\xd9"
    assert dhash.dhash_from_jpeg_bytes(corrupt_dht_jpeg) is None

    # Truncated DHT payload and tiny (< 8x8) frame must also degrade cleanly to None.
    trunc_dht_jpeg = b"\xff\xd8\xff\xc4\x00\x05\x00\x01\x02\xff\xd9"
    assert dhash.dhash_from_jpeg_bytes(trunc_dht_jpeg) is None

    tiny_sof = b"\xff\xc0" + struct.pack(">HBHHBBBB", 11, 8, 4, 4, 1, 1, 0x11, 0)
    tiny_jpeg = b"\xff\xd8" + tiny_sof + sos + b"\x00\xff\xd9"
    assert dhash.dhash_from_jpeg_bytes(tiny_jpeg) is None
