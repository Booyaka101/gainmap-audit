"""Tests for lossless Apple/Ultra HDR to ISO 21496-1 container grafting."""

from __future__ import annotations

import hashlib
import json
import struct
from pathlib import Path

import pytest
from builders import (
    app_segment,
    apple_aux_xmp,
    hdrgm_xmp,
    jpeg_bytes,
    mpf_app2,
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

from gainmap_audit import cli, detect, dhash, graft, isobmff, jpeg, xmp
from gainmap_audit.reader import FileWindow

CORPUS = Path(__file__).parent / "corpus"


def _build_apple_exif(maker33: tuple[int, int], maker48: tuple[int, int]) -> bytes:
    """Build a minimal big-endian EXIF APP1 payload with Apple MakerNote tags 33 and 48."""
    # Apple MakerNote: "Apple iOS\0\0\1MM" (14B) + IFD (30B) + 2 rationals (16B).
    mn_ifd_count = struct.pack(">H", 2)
    rat_off = 14 + 2 + 2 * 12 + 4
    mn_e1 = struct.pack(">HHII", 0x0021, 10, 1, rat_off)
    mn_e2 = struct.pack(">HHII", 0x0030, 10, 1, rat_off + 8)
    mn = (
        b"Apple iOS\x00\x00\x01MM"
        + mn_ifd_count
        + mn_e1
        + mn_e2
        + struct.pack(">I", 0)
        + struct.pack(">ii", *maker33)
        + struct.pack(">ii", *maker48)
    )
    # TIFF header (8B) + IFD0 (ExifIFD) + ExifIFD (MakerNote) + mn bytes.
    ifd0_off = 8
    exif_ifd_off = 8 + 2 + 12 + 4
    mn_off = exif_ifd_off + 2 + 12 + 4
    tiff = (
        b"MM"
        + struct.pack(">HI", 42, ifd0_off)
        + struct.pack(">H", 1)
        + struct.pack(">HHII", 0x8769, 4, 1, exif_ifd_off)
        + struct.pack(">I", 0)
        + struct.pack(">H", 1)
        + struct.pack(">HHII", 0x927C, 7, len(mn), mn_off)
        + struct.pack(">I", 0)
        + mn
    )
    return b"Exif\x00\x00" + tiff


# ---------------------------------------------------------------------------
# ISO 21496-1 metadata codec & corpus decoding
# ---------------------------------------------------------------------------


def test_iso_metadata_roundtrip_single_and_multichannel():
    single = graft.IsoGainMapMetadata.from_apple_headroom(2.25)
    raw_single = single.encode()
    assert len(raw_single) == 61
    decoded_single = graft.IsoGainMapMetadata.decode(raw_single)
    assert decoded_single.alternate_hdr_headroom == pytest.approx(2.25, abs=1e-5)
    assert len(decoded_single.channels) == 1
    assert decoded_single.channels[0].gain_map_max == pytest.approx(2.25, abs=1e-5)

    multi = graft.IsoGainMapMetadata(
        base_hdr_headroom=0.0,
        alternate_hdr_headroom=3.5,
        channels=(
            graft.IsoGainMapChannel(-1.25, 3.5, 1.1, 0.015625, 0.015625),
            graft.IsoGainMapChannel(-0.5, 3.2, 0.9, 0.015625, 0.015625),
            graft.IsoGainMapChannel(-0.75, 3.4, 1.0, 0.015625, 0.015625),
        ),
    )
    tmap_bytes = multi.encode_tmap_payload()
    assert len(tmap_bytes) == 142
    decoded_multi = graft.IsoGainMapMetadata.decode_tmap_payload(tmap_bytes)
    assert decoded_multi.is_multichannel
    assert decoded_multi.alternate_hdr_headroom == pytest.approx(3.5, abs=1e-5)
    assert decoded_multi.channels[0].gain_map_min == pytest.approx(-1.25, abs=1e-5)
    assert decoded_multi.channels[1].gamma == pytest.approx(0.9, abs=1e-5)


def test_iso_metadata_decodes_real_corpus_small_uhdr_and_seine():
    with FileWindow(CORPUS / "small_uhdr.jpg") as win:
        images = jpeg.walk(win)
        iso_seg = images[1].app_segments(jpeg.APP2, detect.ISO_NAMESPACE)[0]
        meta_jpg = graft.IsoGainMapMetadata.decode(iso_seg.payload[len(detect.ISO_NAMESPACE) :])
    assert meta_jpg.is_multichannel
    assert meta_jpg.alternate_hdr_headroom == pytest.approx(3.947876, abs=1e-4)

    with FileWindow(CORPUS / "seine_sdr_gainmap_notmapbrand.avif") as win:
        meta_box = isobmff.read_meta(win)
        assert meta_box is not None
        tmap_id = meta_box.items_of_type("tmap")[0].item_id
        tmap_raw = isobmff.read_item_data(win, meta_box, tmap_id)
        assert tmap_raw is not None
        meta_avif = graft.IsoGainMapMetadata.decode_tmap_payload(tmap_raw)
    assert meta_avif.is_multichannel
    assert meta_avif.alternate_hdr_headroom == pytest.approx(1.3, abs=1e-4)


def test_iso_metadata_from_hdrgm_xmp_base_is_hdr_and_seq():
    xml = (
        '<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF '
        'xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">'
        '<rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" '
        'hdrgm:Version="1.0" hdrgm:BaseRenditionIsHDR="True" '
        'hdrgm:HDRCapacityMin="0.0" hdrgm:HDRCapacityMax="3.0" '
        'hdrgm:OffsetSDR="0.015625" hdrgm:OffsetHDR="0.03125">'
        "<hdrgm:GainMapMax><rdf:Seq>"
        "<rdf:li>2.5</rdf:li><rdf:li>2.75</rdf:li><rdf:li>3.0</rdf:li>"
        "</rdf:Seq></hdrgm:GainMapMax>"
        "</rdf:Description></rdf:RDF></x:xmpmeta>"
    )
    meta_iso = graft.IsoGainMapMetadata.from_hdrgm_xmp([xmp.Xmp(xml)])
    assert meta_iso is not None
    assert meta_iso.is_multichannel
    assert meta_iso.base_hdr_headroom == pytest.approx(3.0)
    assert meta_iso.alternate_hdr_headroom == pytest.approx(0.0)
    assert [c.gain_map_max for c in meta_iso.channels] == pytest.approx([2.5, 2.75, 3.0])
    assert meta_iso.channels[0].base_offset == pytest.approx(0.03125)
    assert meta_iso.channels[0].alternate_offset == pytest.approx(0.015625)


# ---------------------------------------------------------------------------
# Real corpus JPEG and HEIC grafting
# ---------------------------------------------------------------------------


def test_graft_real_apple_jpeg_is_lossless_and_iso_compliant(tmp_path):
    src = CORPUS / "apple_gainmap_new.jpg"
    src_bytes_before = src.read_bytes()
    out = tmp_path / "apple_iso.jpg"

    res = graft.graft(src, out)

    assert src.read_bytes() == src_bytes_before
    assert res.container == "jpeg"
    assert res.before_state == detect.APPLE_AUX
    assert res.after_state == detect.ISO_JPEG
    assert detect.ISO_JPEG in res.after_rules_fired
    assert res.invariance_verified is True
    assert res.metadata_source == "apple-xmp"
    assert res.headroom_stops == pytest.approx(2.180397, abs=1e-3)
    assert res.gainmap_sha256 is not None

    # Verify visual dHash is 0 distance after lossless container graft.
    h_before = dhash.compute_dhash(src)
    h_after = dhash.compute_dhash(out)
    assert h_before is not None and h_after == h_before

    # Verify secondary ISO APP2 decodes cleanly.
    with FileWindow(out) as win:
        imgs = jpeg.walk(win)
        assert len(imgs) == 2
        sec_iso = imgs[1].app_segments(jpeg.APP2, detect.ISO_NAMESPACE)
        assert len(sec_iso) == 1
        parsed = graft.IsoGainMapMetadata.decode(sec_iso[0].payload[len(detect.ISO_NAMESPACE) :])
        assert parsed.alternate_hdr_headroom == pytest.approx(2.180397, abs=1e-3)


def test_graft_real_ultrahdr_jpeg_bridges_hdrgm_to_iso_app2(tmp_path):
    src = CORPUS / "paris_exif_xmp_gainmap_bigendian.jpg"
    out = tmp_path / "paris_iso.jpg"

    res = graft.graft(src, out)

    assert res.before_state == detect.ULTRAHDR
    assert detect.ISO_JPEG in res.after_rules_fired
    assert detect.ULTRAHDR in res.after_rules_fired
    assert res.metadata_source == "hdrgm-xmp"
    assert res.headroom_stops == pytest.approx(3.5, abs=1e-4)
    assert res.invariance_verified is True

    after = detect.classify(out)
    assert not any(e.rule == "length-mismatch" for e in after.evidence)


def test_graft_real_apple_heic_is_lossless_and_preserves_mdat_and_iloc(tmp_path):
    src = CORPUS / "apple_hdr_sample.heic"
    out = tmp_path / "apple_iso.heic"

    res = graft.graft(src, out)

    assert res.container == "isobmff"
    assert res.before_state == detect.APPLE_AUX
    assert res.after_state == detect.ISO_HEIF
    assert detect.ISO_HEIF in res.after_rules_fired
    assert detect.APPLE_AUX in res.after_rules_fired  # dual-compatible auxC preserved
    assert res.metadata_source == "apple-makernote"
    assert res.headroom_stops == pytest.approx(2.182001, abs=1e-3)
    assert res.invariance_verified is True
    assert res.mdat_sha256 is not None

    with FileWindow(out) as win:
        assert "tmap" in isobmff.brands(win)
        meta_after = isobmff.read_meta(win)
        assert meta_after is not None
        tmap_items = meta_after.items_of_type("tmap")
        assert len(tmap_items) == 1
        tmap_id = tmap_items[0].item_id
        assert meta_after.references_from(tmap_id, "dimg") == (7, 10)
        tmap_raw = isobmff.read_item_data(win, meta_after, tmap_id)
        assert tmap_raw is not None
        decoded = graft.IsoGainMapMetadata.decode_tmap_payload(tmap_raw)
        assert decoded.alternate_hdr_headroom == pytest.approx(2.182001, abs=1e-3)


# ---------------------------------------------------------------------------
# Synthetic JPEG & ISOBMFF edge cases
# ---------------------------------------------------------------------------


def test_graft_jpeg_appended_ultrahdr_without_mpf_synthesizes_mpf(tmp_path):
    src = tmp_path / "appended.jpg"
    out = tmp_path / "appended_iso.jpg"
    primary = jpeg_bytes([xmp_app1(hdrgm_xmp(with_container=False))])
    secondary = jpeg_bytes([xmp_app1(apple_aux_xmp())])
    src.write_bytes(primary + secondary)

    res = graft.graft(src, out)
    assert res.invariance_verified is True
    assert detect.ISO_JPEG in res.after_rules_fired
    with FileWindow(out) as win:
        imgs = jpeg.walk(win)
        assert len(imgs) == 2
        assert jpeg.find_mpf(imgs[0]) is not None


def test_graft_jpeg_preserves_little_endian_mpf_and_thumbnail(tmp_path):
    src = tmp_path / "le_mpf.jpg"
    out = tmp_path / "le_mpf_iso.jpg"
    exif_seg = app_segment(jpeg.APP1, _build_apple_exif((150, 100), (0, 1)))
    thumb = jpeg_bytes([])
    # Secondary gain map has Apple aux XMP without explicit headroom -> falls back to MakerNote.
    gm = jpeg_bytes([xmp_app1(apple_aux_xmp())])

    # Build primary with little-endian MPF pointing to thumbnail (idx 1) and gain map (idx 2).
    probe_mpf = mpf_app2([(0x030000, 0, 0), (0x010001, len(thumb), 0), (0, len(gm), 0)], False)
    probe = jpeg_bytes([exif_seg, probe_mpf])
    base = 2 + len(exif_seg) + 4 + len(jpeg.MPF_ID)
    real_mpf = mpf_app2(
        [
            (0x030000, len(probe), 0),
            (0x010001, len(thumb), len(probe) - base),
            (0, len(gm), len(probe) + len(thumb) - base),
        ],
        big_endian=False,
    )
    data = jpeg_bytes([exif_seg, real_mpf]) + thumb + gm
    src.write_bytes(data)

    res = graft.graft(src, out)
    assert res.after_state == detect.ISO_JPEG
    assert res.metadata_source == "apple-makernote"
    assert res.headroom_stops == pytest.approx(2.3, abs=1e-3)
    with FileWindow(out) as win:
        imgs = jpeg.walk(win)
        assert len(imgs) == 3
        mpf_idx = jpeg.find_mpf(imgs[0])
        assert mpf_idx is not None and mpf_idx.big_endian is False
        assert imgs[2].app_segments(jpeg.APP2, detect.ISO_NAMESPACE)


def test_graft_synthetic_heic_without_iloc_and_with_depth_plus_gainmap(tmp_path):
    src = tmp_path / "portrait.heic"
    out = tmp_path / "portrait_iso.heic"
    depth_type = "urn:mpeg:mpegB:cicp:aux:disparity"
    props = ipco([auxc(depth_type), auxc(isobmff.APPLE_GAIN_MAP_AUX)])
    heic = isobmff_file(
        "heic",
        ["heic", "mif1"],
        [
            pitm(1),
            iinf(
                [
                    infe(1, "hvc1", b"Primary"),
                    infe(2, "hvc1", b"Depth"),
                    infe(3, "hvc1", b"GainMap"),
                ]
            ),
            iref([iref_entry("auxl", 2, [1]), iref_entry("auxl", 3, [1])]),
            iprp([props, ipma([(2, [1]), (3, [2])])]),
        ],
    )
    src.write_bytes(heic)

    res = graft.graft(src, out)
    assert res.after_state == detect.ISO_HEIF
    assert res.metadata_source == "apple-default"
    assert res.invariance_verified is True
    after = detect.classify(out)
    assert after.gain_map is not None and after.gain_map.item_id == 3


def test_graft_synthetic_heic_iloc_v0_and_mdat_before_meta(tmp_path):
    """Test iloc v0 -> v1 upgrade AND unusual box order (ftyp -> mdat -> meta)."""
    src = tmp_path / "mdat_first.heic"
    out = tmp_path / "mdat_first_iso.heic"
    ftyp_b = ftyp("heic", ["heic", "mif1"])
    pri_payload = b"PRIMARY-HEVC-BITSTREAM-BYTES"
    gm_payload = b"GAINMAP-HEVC-BITSTREAM-BYTES"
    mdat_b = box("mdat", pri_payload + gm_payload)
    pri_off = len(ftyp_b) + 8
    gm_off = pri_off + len(pri_payload)

    # Build iloc v0 pointing into the preceding mdat.
    iloc_v0_body = (
        bytes([0x44, 0x00])
        + struct.pack(">H", 2)
        + struct.pack(">HHHII", 1, 0, 1, pri_off, len(pri_payload))
        + struct.pack(">HHHII", 2, 0, 1, gm_off, len(gm_payload))
    )
    iloc_box = full_box("iloc", 0, iloc_v0_body)
    props = ipco([auxc(isobmff.APPLE_GAIN_MAP_AUX)])
    meta_b = meta(
        [
            pitm(1),
            iinf([infe(1, "hvc1", b"Primary"), infe(2, "hvc1", b"GainMap")]),
            iref([iref_entry("auxl", 2, [1])]),
            iprp([props, ipma([(2, [1])])]),
            iloc_box,
        ]
    )
    src.write_bytes(ftyp_b + mdat_b + meta_b)

    res = graft.graft(src, out)
    assert res.after_state == detect.ISO_HEIF
    assert res.invariance_verified is True
    assert res.primary_sha256 == hashlib.sha256(pri_payload).hexdigest()
    assert res.gainmap_sha256 == hashlib.sha256(gm_payload).hexdigest()
    assert res.mdat_sha256 == hashlib.sha256(pri_payload + gm_payload).hexdigest()


# ---------------------------------------------------------------------------
# Safety gates, errors, atomic cleanup, and CLI wiring
# ---------------------------------------------------------------------------


def test_graft_safety_rejections(tmp_path):
    src = CORPUS / "apple_gainmap_new.jpg"
    with pytest.raises(graft.GraftError, match="in place"):
        graft.graft(src, src)

    existing = tmp_path / "exists.jpg"
    existing.write_bytes(b"placeholder")
    with pytest.raises(graft.GraftError, match="already exists"):
        graft.graft(src, existing, overwrite=False)

    # Already-ISO inputs are rejected cleanly.
    with pytest.raises(graft.GraftError, match="already carries ISO 21496-1"):
        graft.graft(CORPUS / "small_uhdr.jpg", tmp_path / "out1.jpg")
    with pytest.raises(graft.GraftError, match="already carries an ISO 21496-1"):
        graft.graft(CORPUS / "seine_sdr_gainmap_notmapbrand.avif", tmp_path / "out2.avif")

    # Plain SDR has no gain map to graft.
    with pytest.raises(graft.GraftError, match="state 'none'"):
        graft.graft(CORPUS / "sample_srgb.jpg", tmp_path / "out3.jpg")


def test_graft_atomic_cleanup_leaves_no_partial_file_on_invariant_failure(tmp_path, monkeypatch):
    src = CORPUS / "apple_gainmap_new.jpg"
    out = tmp_path / "should_not_exist.jpg"

    def _corrupt_hash(_img_bytes: bytes, _image: jpeg.JpegImage) -> str:
        # Return different hashes on successive calls to trigger invariance failure.
        _corrupt_hash.calls += 1
        return f"hash-{_corrupt_hash.calls}"

    _corrupt_hash.calls = 0
    monkeypatch.setattr(graft, "_sha256_jpeg_entropy", _corrupt_hash)

    with pytest.raises(graft.GraftError, match="SHA-256 invariance"):
        graft.graft(src, out)

    assert not out.exists()
    assert list(tmp_path.iterdir()) == []


def test_cli_graft_table_json_overwrite_and_exit_codes(tmp_path, capsys):
    src = CORPUS / "apple_gainmap_new.jpg"
    out = tmp_path / "cli_out.jpg"

    code = cli.main(["graft", str(src), "-o", str(out)])
    stdout = capsys.readouterr().out
    assert code == cli.EXIT_OK
    assert "GRAFTED" in stdout
    assert "apple-aux -> iso-jpeg" in stdout
    assert "verified" in stdout

    # Refuses overwrite without -f/--overwrite -> EXIT_USAGE.
    code_dup = cli.main(["graft", str(src), "-o", str(out)])
    capsys.readouterr()
    assert code_dup == cli.EXIT_USAGE

    # With --overwrite and --json -> EXIT_OK and valid JSON schema.
    code_json = cli.main(["graft", str(src), "-o", str(out), "--overwrite", "--json"])
    payload = json.loads(capsys.readouterr().out)
    assert code_json == cli.EXIT_OK
    assert payload["graft"]["after_state"] == "iso-jpeg"
    assert payload["graft"]["invariance_verified"] is True

    # Already-ISO input -> EXIT_FINDINGS.
    code_iso = cli.main(["graft", str(CORPUS / "small_uhdr.jpg"), "-o", str(tmp_path / "x.jpg")])
    capsys.readouterr()
    assert code_iso == cli.EXIT_FINDINGS

    # In-place attempt -> EXIT_USAGE.
    code_inplace = cli.main(["graft", str(out), "-o", str(out), "--overwrite"])
    capsys.readouterr()
    assert code_inplace == cli.EXIT_USAGE

    # Hardlink alias of source must also be refused in place even with --overwrite.
    src_copy = tmp_path / "src_copy.jpg"
    src_copy.write_bytes(src.read_bytes())
    hardlink = tmp_path / "src_hardlink.jpg"
    hardlink.hardlink_to(src_copy)
    with pytest.raises(graft.GraftError, match="in place"):
        graft.graft(src_copy, hardlink, overwrite=True)
    code_hl = cli.main(["graft", str(src_copy), "-o", str(hardlink), "--overwrite"])
    capsys.readouterr()
    assert code_hl == cli.EXIT_USAGE
