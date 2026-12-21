"""Lossless Apple/Ultra HDR to ISO/IEC 21496-1 container metadata bridge.

Grafts standards-compliant ISO 21496-1 metadata into JPEG (APP2) and ISOBMFF
HEIC/AVIF (``tmap`` derived item + ``idat``/``iloc``) containers without ever
re-encoding the primary SDR image or gain map bitstreams.

Every graft operation is gated on two hard invariants verified on the output
file before it is atomically moved into place:
1. Primary image bitstream SHA-256 invariance (JPEG primary + gain map entropy
   payloads; ISOBMFF ``mdat`` payloads and existing ``iloc`` item extents).
2. Self-verification via :func:`gainmap_audit.detect.classify` confirming the
   grafted output is recognized as ISO 21496-1 compliant.
"""

from __future__ import annotations

import hashlib
import math
import os
import re
import struct
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from typing import Any

from . import detect, exif, isobmff, jpeg, xmp
from .reader import CHUNK, FileWindow

_DEFAULT_APPLE_HEADROOM_STOPS = 2.0
_MAX_DENOMINATOR = 1_000_000
_INT32_MIN = -(1 << 31)
_INT32_MAX = (1 << 31) - 1
_UINT32_MAX = (1 << 32) - 1

_GAINMAP_LENGTH_ATTR_RE = re.compile(
    r'(Item:Semantic\s*=\s*["\']GainMap["\'][^>]*?Item:Length\s*=\s*["\'])(\d+)(["\'])'
    r'|(Item:Length\s*=\s*["\'])(\d+)(["\'][^>]*?Item:Semantic\s*=\s*["\']GainMap["\'])',
    re.DOTALL,
)
_RDF_LI_RE = re.compile(r"<rdf:li[^>]*>(.*?)</rdf:li>", re.DOTALL)


class GraftError(Exception):
    """The file cannot be grafted or failed a post-graft safety invariant."""


@dataclass(frozen=True)
class IsoGainMapChannel:
    """Per-channel ISO/IEC 21496-1 gain map tone-mapping parameters."""

    gain_map_min: float = 0.0
    gain_map_max: float = _DEFAULT_APPLE_HEADROOM_STOPS
    gamma: float = 1.0
    base_offset: float = 0.0
    alternate_offset: float = 0.0


@dataclass(frozen=True)
class IsoGainMapMetadata:
    """ISO/IEC 21496-1 binary GainMapMetadata structure."""

    minimum_version: int = 0
    writer_version: int = 0
    use_base_colour_space: bool = True
    base_hdr_headroom: float = 0.0
    alternate_hdr_headroom: float = _DEFAULT_APPLE_HEADROOM_STOPS
    channels: tuple[IsoGainMapChannel, ...] = (IsoGainMapChannel(),)

    @property
    def is_multichannel(self) -> bool:
        return len(self.channels) == 3

    def encode(self) -> bytes:
        """Encode to the ISO/IEC 21496-1 binary GainMapMetadata payload."""
        if len(self.channels) not in (1, 3):
            raise ValueError("ISO 21496-1 requires 1 or 3 gain map channels")
        flags = (0x80 if self.is_multichannel else 0) | (
            0x40 if self.use_base_colour_space else 0
        )
        base_n, base_d = _to_rational(self.base_hdr_headroom, signed=False)
        alt_n, alt_d = _to_rational(self.alternate_hdr_headroom, signed=False)
        out = bytearray(
            struct.pack(
                ">HHBIIII",
                self.minimum_version,
                self.writer_version,
                flags,
                base_n,
                base_d,
                alt_n,
                alt_d,
            )
        )
        for ch in self.channels:
            gmin_n, gmin_d = _to_rational(ch.gain_map_min, signed=True)
            gmax_n, gmax_d = _to_rational(ch.gain_map_max, signed=True)
            gam_n, gam_d = _to_rational(max(ch.gamma, 1e-6), signed=False)
            boff_n, boff_d = _to_rational(ch.base_offset, signed=True)
            aoff_n, aoff_d = _to_rational(ch.alternate_offset, signed=True)
            out.extend(
                struct.pack(
                    ">iIiIIIiIiI",
                    gmin_n,
                    gmin_d,
                    gmax_n,
                    gmax_d,
                    gam_n,
                    gam_d,
                    boff_n,
                    boff_d,
                    aoff_n,
                    aoff_d,
                )
            )
        return bytes(out)

    def encode_tmap_payload(self) -> bytes:
        """Encode as a ToneMapDerivedImageItem (version 0 byte + GainMapMetadata)."""
        return b"\x00" + self.encode()

    @classmethod
    def decode(cls, data: bytes) -> IsoGainMapMetadata:
        """Decode an ISO/IEC 21496-1 binary GainMapMetadata payload."""
        if len(data) < 21:
            raise ValueError("ISO 21496-1 metadata too short")
        min_ver, writer_ver, flags, base_n, base_d, alt_n, alt_d = struct.unpack(
            ">HHBIIII", data[:21]
        )
        if base_d == 0 or alt_d == 0:
            raise ValueError("ISO 21496-1 headroom denominator is zero")
        multichannel = bool(flags & 0x80)
        use_base_cs = bool(flags & 0x40)
        chan_count = 3 if multichannel else 1
        expected = 21 + chan_count * 40
        if len(data) < expected:
            raise ValueError(
                f"ISO 21496-1 metadata truncated: need {expected} bytes, got {len(data)}"
            )
        channels: list[IsoGainMapChannel] = []
        pos = 21
        for _ in range(chan_count):
            (
                gmin_n,
                gmin_d,
                gmax_n,
                gmax_d,
                gam_n,
                gam_d,
                boff_n,
                boff_d,
                aoff_n,
                aoff_d,
            ) = struct.unpack(">iIiIIIiIiI", data[pos : pos + 40])
            pos += 40
            if 0 in (gmin_d, gmax_d, gam_d, boff_d, aoff_d):
                raise ValueError("ISO 21496-1 channel denominator is zero")
            channels.append(
                IsoGainMapChannel(
                    gain_map_min=gmin_n / gmin_d,
                    gain_map_max=gmax_n / gmax_d,
                    gamma=gam_n / gam_d,
                    base_offset=boff_n / boff_d,
                    alternate_offset=aoff_n / aoff_d,
                )
            )
        return cls(
            minimum_version=min_ver,
            writer_version=writer_ver,
            use_base_colour_space=use_base_cs,
            base_hdr_headroom=base_n / base_d,
            alternate_hdr_headroom=alt_n / alt_d,
            channels=tuple(channels),
        )

    @classmethod
    def decode_tmap_payload(cls, data: bytes) -> IsoGainMapMetadata:
        if len(data) < 22 or data[0] != 0:
            raise ValueError("unsupported or truncated tmap derived item payload")
        return cls.decode(data[1:])

    @classmethod
    def from_apple_headroom(cls, stops: float) -> IsoGainMapMetadata:
        clamped = max(0.0, stops)
        return cls(
            base_hdr_headroom=0.0,
            alternate_hdr_headroom=clamped,
            channels=(
                IsoGainMapChannel(
                    gain_map_min=0.0,
                    gain_map_max=clamped,
                    gamma=1.0,
                    base_offset=0.0,
                    alternate_offset=0.0,
                ),
            ),
        )

    @classmethod
    def from_hdrgm_xmp(cls, packets: list[xmp.Xmp]) -> IsoGainMapMetadata | None:
        """Convert Adobe/Google ``hdrgm`` XMP properties into ISO 21496-1 metadata."""
        merged: dict[str, str] = {}
        props = (
            "GainMapMin",
            "GainMapMax",
            "Gamma",
            "OffsetSDR",
            "OffsetHDR",
            "HDRCapacityMin",
            "HDRCapacityMax",
            "BaseRenditionIsHDR",
        )
        found_any = False
        for pkt in packets:
            if not pkt.declares(xmp.HDRGM_NS) and not pkt.has(xmp.HDRGM_NS, "Version"):
                continue
            for name in props:
                val = pkt.get(xmp.HDRGM_NS, name)
                if val is not None and name not in merged:
                    merged[name] = val
                    found_any = True
        if not found_any or "GainMapMax" not in merged:
            return None

        gmin_v = _parse_xmp_floats(merged.get("GainMapMin"), 0.0)
        gmax_v = _parse_xmp_floats(merged.get("GainMapMax"), 1.0)
        gamma_v = _parse_xmp_floats(merged.get("Gamma"), 1.0)
        off_sdr_v = _parse_xmp_floats(merged.get("OffsetSDR"), 1.0 / 64.0)
        off_hdr_v = _parse_xmp_floats(merged.get("OffsetHDR"), 1.0 / 64.0)
        cap_min = _parse_xmp_scalar(merged.get("HDRCapacityMin"), 0.0)
        cap_max = _parse_xmp_scalar(merged.get("HDRCapacityMax"), max(gmax_v))
        base_is_hdr = merged.get("BaseRenditionIsHDR", "").strip().lower() == "true"

        is_multi = any(len(v) == 3 for v in (gmin_v, gmax_v, gamma_v, off_sdr_v, off_hdr_v))
        count = 3 if is_multi else 1
        gmin_c = _broadcast(gmin_v, count)
        gmax_c = _broadcast(gmax_v, count)
        gamma_c = _broadcast(gamma_v, count)
        off_sdr_c = _broadcast(off_sdr_v, count)
        off_hdr_c = _broadcast(off_hdr_v, count)

        base_headroom = cap_max if base_is_hdr else cap_min
        alt_headroom = cap_min if base_is_hdr else cap_max
        channels = tuple(
            IsoGainMapChannel(
                gain_map_min=gmin_c[i],
                gain_map_max=gmax_c[i],
                gamma=max(gamma_c[i], 1e-6),
                base_offset=off_hdr_c[i] if base_is_hdr else off_sdr_c[i],
                alternate_offset=off_sdr_c[i] if base_is_hdr else off_hdr_c[i],
            )
            for i in range(count)
        )
        return cls(
            base_hdr_headroom=max(0.0, base_headroom),
            alternate_hdr_headroom=max(0.0, alt_headroom),
            channels=channels,
        )


@dataclass(frozen=True)
class GraftResult:
    """Audit record returned after a verified lossless graft operation."""

    input_path: Path
    output_path: Path
    container: str
    before_state: str
    after_state: str
    after_rules_fired: tuple[str, ...]
    primary_sha256: str
    gainmap_sha256: str | None
    mdat_sha256: str | None
    invariance_verified: bool
    metadata_source: str
    headroom_stops: float
    orientation_warning: str | None = None

    def as_dict(self) -> dict[str, Any]:
        data: dict[str, Any] = {
            "input": self.input_path.as_posix(),
            "output": self.output_path.as_posix(),
            "container": self.container,
            "before_state": self.before_state,
            "after_state": self.after_state,
            "after_rules_fired": list(self.after_rules_fired),
            "primary_sha256": self.primary_sha256,
            "invariance_verified": self.invariance_verified,
            "metadata_source": self.metadata_source,
            "headroom_stops": round(self.headroom_stops, 6),
        }
        if self.gainmap_sha256 is not None:
            data["gainmap_sha256"] = self.gainmap_sha256
        if self.mdat_sha256 is not None:
            data["mdat_sha256"] = self.mdat_sha256
        if self.orientation_warning is not None:
            data["orientation_warning"] = self.orientation_warning
        return data


def is_same_file(left: Path, right: Path) -> bool:
    """Return True if ``left`` and ``right`` refer to the same file (including hard links)."""
    try:
        if left.exists() and right.exists() and left.samefile(right):
            return True
    except OSError:
        pass
    return left.resolve() == right.resolve()


def graft(
    source: str | os.PathLike[str],
    output: str | os.PathLike[str],
    *,
    overwrite: bool = False,
) -> GraftResult:
    """Losslessly graft ISO 21496-1 metadata from ``source`` into ``output``.

    Never modifies ``source`` in place. Writes to a temporary file beside
    ``output``, verifies primary bitstream SHA-256 invariance and detector
    compliance, and only then atomically moves the output into place.
    """
    src_path = Path(source)
    out_path = Path(output)
    if not src_path.is_file():
        raise GraftError(f"source file not found: {src_path}")
    if is_same_file(src_path, out_path):
        raise GraftError("refusing to modify source in place; choose a distinct --output path")
    if not out_path.parent.is_dir():
        raise GraftError(f"output parent directory does not exist: {out_path.parent}")
    if out_path.exists() and not overwrite:
        raise GraftError(f"output already exists (pass --overwrite to replace): {out_path}")

    before = detect.classify(src_path)
    if before.state == detect.ERROR:
        raise GraftError(f"cannot read source file: {before.error}")
    if not before.has_gain_map:
        raise GraftError(
            f"source has state {before.state!r}; expected an Apple or Ultra HDR gain map"
        )

    if before.container == "jpeg":
        return _graft_jpeg(src_path, out_path, before)
    if before.container == "isobmff":
        return _graft_isobmff(src_path, out_path, before)
    raise GraftError(f"unsupported container: {before.container!r}")


# ---------------------------------------------------------------------------
# JPEG lossless ISO 21496-1 APP2 bridge
# ---------------------------------------------------------------------------


def _graft_jpeg(
    src_path: Path, out_path: Path, before: detect.FileReport
) -> GraftResult:
    if detect.ISO_JPEG in before.rules_fired:
        raise GraftError("source JPEG already carries ISO 21496-1 APP2 metadata")

    raw = src_path.read_bytes()
    with FileWindow(src_path) as win:
        images = jpeg.walk(win)
        mpf_index = jpeg.find_mpf(images[0])
    if len(images) < 2:
        raise GraftError("source JPEG has no secondary gain map image to graft")

    gm_idx = _pick_jpeg_gain_map_index(images, before, mpf_index)
    slices = _slice_jpeg_images(raw, images)
    before_pri_sha = _sha256_jpeg_entropy(slices[0], images[0])
    before_gm_sha = _sha256_jpeg_entropy(slices[gm_idx], images[gm_idx])

    metadata, meta_source = _extract_jpeg_metadata(images[0], images[gm_idx])

    # 1. Insert full ISO 21496-1 APP2 metadata into the gain map secondary image.
    gm_iso_seg = jpeg.build_app_segment(jpeg.APP2, detect.ISO_NAMESPACE + metadata.encode())
    new_slices = list(slices)
    new_slices[gm_idx] = _insert_segment_after_leading_apps(
        slices[gm_idx], images[gm_idx], gm_iso_seg
    )

    # 2. Insert 4-byte ISO 21496-1 version APP2 into the primary image and rebuild MPF.
    pri_iso_seg = jpeg.build_app_segment(
        jpeg.APP2, detect.ISO_NAMESPACE + struct.pack(">HH", 0, 0)
    )
    new_primary = _rebuild_jpeg_primary(
        slices[0],
        images[0],
        pri_iso_seg,
        mpf_index,
        [len(s) for s in new_slices[1:]],
        gm_idx,
        len(new_slices[gm_idx]),
    )
    new_slices[0] = new_primary
    assembled = b"".join(new_slices)

    verified_after: list[detect.FileReport] = []

    def _verify(tmp_path: Path) -> None:
        with FileWindow(tmp_path) as after_win:
            after_images = jpeg.walk(after_win)
            if len(after_images) != len(images):
                raise GraftError(
                    f"grafted JPEG image count changed ({len(images)} -> {len(after_images)})"
                )
            after_raw = tmp_path.read_bytes()
            after_slices = _slice_jpeg_images(after_raw, after_images)
            after_pri_sha = _sha256_jpeg_entropy(after_slices[0], after_images[0])
            after_gm_sha = _sha256_jpeg_entropy(after_slices[gm_idx], after_images[gm_idx])
            if after_pri_sha != before_pri_sha:
                raise GraftError("primary JPEG bitstream SHA-256 invariance check failed")
            if after_gm_sha != before_gm_sha:
                raise GraftError("gain map JPEG bitstream SHA-256 invariance check failed")

        after = detect.classify(tmp_path)
        if after.error is not None or not after.has_gain_map:
            raise GraftError(f"grafted JPEG failed classification: {after.state} ({after.error})")
        if detect.ISO_JPEG not in after.rules_fired:
            raise GraftError("grafted JPEG did not pass ISO 21496-1 detection")
        if any(e.rule == "length-mismatch" for e in after.evidence):
            raise GraftError("grafted JPEG produced a Container:Directory length mismatch")
        verified_after.append(after)

    _atomic_write_and_verify(out_path, lambda fh: fh.write(assembled), _verify)
    after_report = verified_after[0]
    return GraftResult(
        input_path=src_path,
        output_path=out_path,
        container="jpeg",
        before_state=before.state,
        after_state=after_report.state,
        after_rules_fired=after_report.rules_fired,
        primary_sha256=before_pri_sha,
        gainmap_sha256=before_gm_sha,
        mdat_sha256=None,
        invariance_verified=True,
        metadata_source=meta_source,
        headroom_stops=metadata.alternate_hdr_headroom,
        orientation_warning=after_report.orientation_mismatch,
    )


def _pick_jpeg_gain_map_index(
    images: tuple[jpeg.JpegImage, ...],
    report: detect.FileReport,
    mpf_index: jpeg.MpfIndex | None,
) -> int:
    if report.gain_map and report.gain_map.offset is not None:
        for idx in range(1, len(images)):
            if images[idx].offset == report.gain_map.offset:
                return idx
    if mpf_index and mpf_index.gain_map_candidates:
        cand_offsets = {c.offset for c in mpf_index.gain_map_candidates}
        for idx in range(1, len(images)):
            if images[idx].offset in cand_offsets:
                return idx
    return 1


def _slice_jpeg_images(raw: bytes, images: tuple[jpeg.JpegImage, ...]) -> list[bytes]:
    bounds = [img.offset for img in images] + [len(raw)]
    return [raw[bounds[i] : bounds[i + 1]] for i in range(len(images))]


def _sha256_jpeg_entropy(img_bytes: bytes, image: jpeg.JpegImage) -> str:
    ent_abs = jpeg.entropy_offset(image)
    if ent_abs is None:
        raise GraftError(f"JPEG image {image.index} has no SOS marker")
    rel = ent_abs - image.offset
    if not 0 < rel <= len(img_bytes):
        raise GraftError(f"JPEG image {image.index} entropy offset out of bounds")
    return hashlib.sha256(img_bytes[rel:]).hexdigest()


def _extract_jpeg_metadata(
    primary: jpeg.JpegImage, secondary: jpeg.JpegImage
) -> tuple[IsoGainMapMetadata, str]:
    pri_xmp = [xmp.Xmp(p.text) for p in jpeg.collect_xmp(primary)]
    sec_xmp = [xmp.Xmp(p.text) for p in jpeg.collect_xmp(secondary)]
    return _resolve_gain_map_metadata(pri_xmp, sec_xmp, jpeg.read_exif(primary))


def _resolve_gain_map_metadata(
    primary_xmp: list[xmp.Xmp],
    secondary_xmp: list[xmp.Xmp],
    primary_exif: exif.ExifInfo | None,
) -> tuple[IsoGainMapMetadata, str]:
    """Resolve ISO 21496-1 metadata from hdrgm XMP, Apple XMP, or Apple MakerNote."""
    from_hdrgm = IsoGainMapMetadata.from_hdrgm_xmp([*secondary_xmp, *primary_xmp])
    if from_hdrgm is not None:
        return from_hdrgm, "hdrgm-xmp"

    for pkt in (*secondary_xmp, *primary_xmp):
        raw_hr = pkt.get(xmp.HDRGAINMAP_NS, "HDRGainMapHeadroom")
        if raw_hr is not None:
            try:
                linear = float(raw_hr.strip())
                if linear > 0.0:
                    return IsoGainMapMetadata.from_apple_headroom(math.log2(linear)), "apple-xmp"
            except ValueError:
                pass

    if (
        primary_exif is not None
        and primary_exif.apple_hdr_gain is not None
        and primary_exif.apple_hdr_headroom is not None
    ):
        stops = exif.apple_headroom_stops(
            primary_exif.apple_hdr_gain, primary_exif.apple_hdr_headroom
        )
        return IsoGainMapMetadata.from_apple_headroom(stops), "apple-makernote"

    return IsoGainMapMetadata.from_apple_headroom(_DEFAULT_APPLE_HEADROOM_STOPS), "apple-default"


def _insert_segment_after_leading_apps(
    img_bytes: bytes, image: jpeg.JpegImage, new_segment: bytes
) -> bytes:
    """Insert ``new_segment`` after SOI and leading APP0/APP1 segments."""
    insert_at = 2
    for seg in image.segments:
        rel_off = seg.offset - image.offset
        if seg.marker in (0xE0, jpeg.APP1):
            insert_at = rel_off + 4 + len(seg.payload)
        else:
            break
    return img_bytes[:insert_at] + new_segment + img_bytes[insert_at:]


def _rebuild_jpeg_primary(
    primary_bytes: bytes,
    primary: jpeg.JpegImage,
    iso_segment: bytes,
    mpf_index: jpeg.MpfIndex | None,
    secondary_sizes: list[int],
    gm_idx: int,
    new_gm_size: int,
) -> bytes:
    """Rebuild primary JPEG headers with ISO APP2 + updated MPF while keeping scan verbatim."""
    # Locate the first non-APP/MPF header or scan boundary; keep everything from SOS
    # (and all quantization/Huffman/SOF segments) verbatim.
    mpf_seg = next(iter(primary.app_segments(jpeg.APP2, jpeg.MPF_ID)), None)
    big_endian = mpf_index.big_endian if mpf_index is not None else True

    # Collect segments up to SOS, stripping old MPF so we insert one freshly computed MPF.
    # Also update Container:Directory Item:Length for GainMap if present in APP1 XMP.
    leading_apps: list[bytes] = []
    after_apps: list[bytes] = []
    past_leading = False
    sos_rel = None

    for seg in primary.segments:
        rel_off = seg.offset - primary.offset
        if seg.marker == jpeg.SOS:
            sos_rel = rel_off
            break
        if mpf_seg is not None and seg.offset == mpf_seg.offset:
            continue
        seg_end = (
            rel_off + 2 if seg.marker in jpeg.STANDALONE else rel_off + 4 + len(seg.payload)
        )
        seg_bytes = primary_bytes[rel_off:seg_end]
        if seg.marker == jpeg.APP1 and seg.payload.startswith(jpeg.XMP_ID):
            seg_bytes = _patch_xmp_gainmap_length(seg.payload, new_gm_size)
        if not past_leading and seg.marker in (0xE0, jpeg.APP1):
            leading_apps.append(seg_bytes)
        else:
            past_leading = True
            after_apps.append(seg_bytes)

    if sos_rel is None:
        raise GraftError("primary JPEG has no SOS segment")

    prefix = b"\xff\xd8" + b"".join(leading_apps) + iso_segment
    suffix = b"".join(after_apps) + primary_bytes[sos_rel:]

    # Determine MPF attributes to preserve for each image.
    attrs = [0x030000] + [0x000000] * len(secondary_sizes)
    if mpf_index is not None:
        for i, mpf_img in enumerate(mpf_index.images):
            if i < len(attrs):
                attrs[i] = mpf_img.attribute
    # Ensure the gain map secondary is never marked as a thumbnail.
    if gm_idx < len(attrs) and (attrs[gm_idx] & 0x00FFFFFF) in jpeg.MP_TYPE_NON_GAINMAP:
        attrs[gm_idx] = 0x000000

    # Two-pass fixed-size MPF build so data_offsets are exact relative to the MPF TIFF header.
    probe_entries = [(attrs[0], 0, 0)] + [
        (attrs[i + 1], sz, 0) for i, sz in enumerate(secondary_sizes)
    ]
    probe_mpf = jpeg.build_mpf_app2(probe_entries, big_endian=big_endian)
    primary_size = len(prefix) + len(probe_mpf) + len(suffix)
    mpf_tiff_base = len(prefix) + 4 + len(jpeg.MPF_ID)

    real_entries = [(attrs[0], primary_size, 0)]
    cursor = primary_size
    for i, sz in enumerate(secondary_sizes):
        real_entries.append((attrs[i + 1], sz, cursor - mpf_tiff_base))
        cursor += sz
    real_mpf = jpeg.build_mpf_app2(real_entries, big_endian=big_endian)
    if len(real_mpf) != len(probe_mpf):
        raise GraftError("internal MPF layout length mismatch")
    return prefix + real_mpf + suffix


def _patch_xmp_gainmap_length(app1_payload: bytes, new_length: int) -> bytes:
    """Update ``Item:Length`` for ``Item:Semantic="GainMap"`` in an APP1 XMP segment."""
    body = app1_payload[len(jpeg.XMP_ID) :]
    has_trailing_nul = body.endswith(b"\x00")
    text = body.rstrip(b"\x00").decode("utf-8", "replace")

    def _replace(match: re.Match[str]) -> str:
        if match.group(1) is not None:
            return f"{match.group(1)}{new_length}{match.group(3)}"
        return f"{match.group(4)}{new_length}{match.group(6)}"

    patched, count = _GAINMAP_LENGTH_ATTR_RE.subn(_replace, text, count=1)
    if count == 0:
        return jpeg.build_app_segment(jpeg.APP1, app1_payload)
    encoded = patched.encode("utf-8") + (b"\x00" if has_trailing_nul else b"")
    return jpeg.build_app_segment(jpeg.APP1, jpeg.XMP_ID + encoded)


# ---------------------------------------------------------------------------
# ISOBMFF (HEIC/AVIF) lossless ISO 21496-1 tmap + auxC bridge
# ---------------------------------------------------------------------------


def _graft_isobmff(
    src_path: Path, out_path: Path, before: detect.FileReport
) -> GraftResult:
    if detect.ISO_HEIF in before.rules_fired:
        raise GraftError("source ISOBMFF already carries an ISO 21496-1 tmap item")

    with FileWindow(src_path) as win:
        top_boxes = list(isobmff.iter_boxes(win, 0, win.size))
        meta = isobmff.read_meta(win)
        if meta is None or meta.primary_item is None:
            raise GraftError("source ISOBMFF has no readable meta box or primary item")
        if before.gain_map is None or before.gain_map.item_id is None:
            raise GraftError("source ISOBMFF has no resolved gain map item_id to bridge")

        primary_id = meta.primary_item
        gain_map_id = before.gain_map.item_id
        if gain_map_id == primary_id:
            raise GraftError("gain map item_id collides with primary item_id")

        mdat_boxes = [b for b in top_boxes if b.type == "mdat"]
        if not mdat_boxes:
            raise GraftError("source ISOBMFF has no mdat box")

        before_mdat_sha = _sha256_mdat_boxes(win, mdat_boxes)
        tracked_ids = _tracked_isobmff_items(meta, primary_id, gain_map_id)
        before_item_hashes = _hash_iloc_items(win, meta, tracked_ids)

        metadata, meta_source = _extract_isobmff_metadata(win, meta, primary_id, gain_map_id)
        tmap_payload = metadata.encode_tmap_payload()

        tmap_id = max((i.item_id for i in meta.items), default=0) + 1
        ftyp_box = next((b for b in top_boxes if b.type == "ftyp"), None)
        meta_box = next((b for b in top_boxes if b.type == "meta"), None)
        if ftyp_box is None or meta_box is None:
            raise GraftError("source ISOBMFF is missing required ftyp or meta box")

        new_ftyp = _rebuild_ftyp_with_tmap(ftyp_box)
        new_meta = _rebuild_isobmff_meta(
            win,
            top_boxes,
            ftyp_box,
            new_ftyp,
            meta_box,
            meta,
            primary_id,
            gain_map_id,
            tmap_id,
            tmap_payload,
        )

        # Primary hash recorded for reporting: primary item bytes if iloc present,
        # otherwise mdat payload hash (both are verified identically!).
        primary_sha = before_item_hashes.get(primary_id, before_mdat_sha)

        def _write_stream(fh: Any) -> None:
            for box in top_boxes:
                if box.offset == ftyp_box.offset:
                    fh.write(new_ftyp)
                elif box.offset == meta_box.offset:
                    fh.write(new_meta)
                else:
                    _copy_window_range(win, box.offset, box.size, fh)

        verified_after: list[detect.FileReport] = []

        def _verify(tmp_path: Path) -> None:
            with FileWindow(tmp_path) as after_win:
                after_top = list(isobmff.iter_boxes(after_win, 0, after_win.size))
                after_mdat = [b for b in after_top if b.type == "mdat"]
                after_mdat_sha = _sha256_mdat_boxes(after_win, after_mdat)
                if after_mdat_sha != before_mdat_sha:
                    raise GraftError("ISOBMFF mdat payload SHA-256 invariance check failed")

                after_meta = isobmff.read_meta(after_win)
                if after_meta is None:
                    raise GraftError("grafted ISOBMFF meta box could not be parsed")
                if before_item_hashes:
                    after_item_hashes = _hash_iloc_items(after_win, after_meta, tracked_ids)
                    if after_item_hashes != before_item_hashes:
                        raise GraftError(
                            "ISOBMFF primary/gain-map iloc item SHA-256 invariance check failed"
                        )
                    resolved_tmap = isobmff.read_item_data(after_win, after_meta, tmap_id)
                    if resolved_tmap != tmap_payload:
                        raise GraftError("grafted tmap iloc extent does not resolve to payload")

            after = detect.classify(tmp_path)
            if after.error is not None or after.state != detect.ISO_HEIF:
                raise GraftError(
                    f"grafted ISOBMFF failed ISO 21496-1 check: {after.state} ({after.error})"
                )
            if after.gain_map is None or after.gain_map.item_id != gain_map_id:
                raise GraftError("grafted ISOBMFF tmap does not point to original gain map item")
            verified_after.append(after)

        _atomic_write_and_verify(out_path, _write_stream, _verify)

    after_report = verified_after[0]
    return GraftResult(
        input_path=src_path,
        output_path=out_path,
        container="isobmff",
        before_state=before.state,
        after_state=after_report.state,
        after_rules_fired=after_report.rules_fired,
        primary_sha256=primary_sha,
        gainmap_sha256=before_item_hashes.get(gain_map_id),
        mdat_sha256=before_mdat_sha,
        invariance_verified=True,
        metadata_source=meta_source,
        headroom_stops=metadata.alternate_hdr_headroom,
        orientation_warning=after_report.orientation_mismatch,
    )


def _sha256_mdat_boxes(win: FileWindow, mdat_boxes: list[isobmff.Box]) -> str:
    digest = hashlib.sha256()
    for box in mdat_boxes:
        pos = box.body_offset
        remaining = box.size - box.header_size
        while remaining > 0:
            chunk = win.read_at(pos, min(CHUNK, remaining))
            if not chunk:
                raise GraftError("unexpected EOF while hashing mdat payload")
            digest.update(chunk)
            pos += len(chunk)
            remaining -= len(chunk)
    return digest.hexdigest()


def _tracked_isobmff_items(
    meta: isobmff.MetaBox, primary_id: int, gain_map_id: int
) -> tuple[int, ...]:
    ids = [primary_id, gain_map_id]
    # Also track grid tiles if primary or gain map is a grid derived image.
    ids.extend(meta.references_from(primary_id, "dimg"))
    ids.extend(meta.references_from(gain_map_id, "dimg"))
    return tuple(dict.fromkeys(ids))


def _hash_iloc_items(
    win: FileWindow, meta: isobmff.MetaBox, item_ids: tuple[int, ...]
) -> dict[int, str]:
    if meta.iloc is None:
        return {}
    hashes: dict[int, str] = {}
    for item_id in item_ids:
        data = isobmff.read_item_data(win, meta, item_id, max_bytes=64 << 20)
        if data is not None:
            hashes[item_id] = hashlib.sha256(data).hexdigest()
    return hashes


def _extract_isobmff_metadata(
    win: FileWindow,
    meta: isobmff.MetaBox,
    primary_id: int,
    gain_map_id: int,
) -> tuple[IsoGainMapMetadata, str]:
    mime_ids = {i.item_id for i in meta.items if i.item_type == "mime"}
    pri_xmp: list[xmp.Xmp] = []
    sec_xmp: list[xmp.Xmp] = []
    for target, bucket in ((primary_id, pri_xmp), (gain_map_id, sec_xmp)):
        for item_id in meta.references_to(target, "cdsc"):
            if item_id not in mime_ids:
                continue
            blob = isobmff.read_item_data(win, meta, item_id)
            if blob:
                bucket.append(xmp.Xmp(blob.decode("utf-8", "replace")))
    pri_exif = isobmff.read_item_exif(win, meta, primary_id)
    return _resolve_gain_map_metadata(pri_xmp, sec_xmp, pri_exif)


def _rebuild_ftyp_with_tmap(ftyp_box: isobmff.Box) -> bytes:
    body = ftyp_box.payload
    compat = [body[i : i + 4] for i in range(8, len(body) - 3, 4)]
    if b"tmap" not in compat:
        body = body + b"tmap"
    return isobmff.pack_box("ftyp", body)


def _rebuild_isobmff_meta(
    win: FileWindow,
    top_boxes: list[isobmff.Box],
    ftyp_box: isobmff.Box,
    new_ftyp: bytes,
    meta_box: isobmff.Box,
    meta: isobmff.MetaBox,
    primary_id: int,
    gain_map_id: int,
    tmap_id: int,
    tmap_payload: bytes,
) -> bytes:
    """Rebuild ``meta`` box adding ``tmap`` item, ``dimg``, ``altr``, ``idat``, and ``iloc``."""
    child_start = isobmff._children_start(win, meta_box)
    if child_start is None:
        raise GraftError("could not locate meta child boxes")
    meta_prefix = win.read_at(meta_box.body_offset, child_start - meta_box.body_offset)
    children = list(isobmff.iter_boxes(win, child_start, meta_box.offset + meta_box.size))

    old_idat = next((c for c in children if c.type == "idat"), None)
    old_idat_body = (
        win.read_at(old_idat.body_offset, old_idat.size - old_idat.header_size)
        if old_idat is not None
        else b""
    )
    tmap_idat_offset = len(old_idat_body)
    new_idat = isobmff.pack_box("idat", old_idat_body + tmap_payload)

    new_children: list[bytes] = []
    saw_iref = False
    saw_grpl = False
    saw_idat = False
    iloc_slot: int | None = None

    for child in children:
        raw_child = win.read_at(child.offset, child.size)
        if child.type == "iinf":
            new_children.append(_patch_iinf(child.payload, tmap_id))
        elif child.type == "iref":
            saw_iref = True
            new_children.append(_patch_iref(child.payload, tmap_id, primary_id, gain_map_id))
        elif child.type == "iprp":
            new_children.append(_patch_iprp(win, child, meta, primary_id, tmap_id))
        elif child.type == "grpl":
            saw_grpl = True
            new_children.append(_patch_grpl(child.payload, tmap_id, primary_id, meta))
        elif child.type == "idat":
            saw_idat = True
            new_children.append(new_idat)
        elif child.type == "iloc":
            iloc_slot = len(new_children)
            new_children.append(b"")  # filled after exact size computation
        else:
            new_children.append(raw_child)

    if not saw_iref:
        new_children.append(_build_iref(tmap_id, primary_id, gain_map_id))
    if not saw_grpl:
        new_children.append(_build_grpl(tmap_id, primary_id, meta))
    if not saw_idat:
        new_children.append(new_idat)

    if iloc_slot is None or meta.iloc is None:
        return isobmff.pack_box("meta", meta_prefix + b"".join(new_children))

    # Two-pass iloc layout: first measure with placeholder offsets, then shift every
    # construction_method==0 file offset by the exact box-position delta.
    base_iloc = _append_tmap_to_iloc(meta.iloc, tmap_id, tmap_idat_offset, len(tmap_payload))
    probe_iloc_bytes = isobmff.serialize_iloc(base_iloc)
    new_children[iloc_slot] = probe_iloc_bytes
    probe_meta = isobmff.pack_box("meta", meta_prefix + b"".join(new_children))

    shifts = _compute_top_box_shifts(
        top_boxes, ftyp_box.offset, len(new_ftyp), meta_box.offset, len(probe_meta)
    )
    shifted_iloc = _shift_iloc_offsets(base_iloc, shifts)

    # If any shifted offset crossed 32 bits, upgrade offset/base_offset widths and re-shift.
    if _needs_64bit_iloc(shifted_iloc):
        base_iloc = isobmff.IlocBox(
            version=base_iloc.version,
            offset_size=8 if base_iloc.offset_size else 0,
            length_size=base_iloc.length_size,
            base_offset_size=8 if base_iloc.base_offset_size else 0,
            index_size=base_iloc.index_size,
            items=base_iloc.items,
        )
        probe_iloc_bytes = isobmff.serialize_iloc(base_iloc)
        new_children[iloc_slot] = probe_iloc_bytes
        probe_meta = isobmff.pack_box("meta", meta_prefix + b"".join(new_children))
        shifts = _compute_top_box_shifts(
            top_boxes, ftyp_box.offset, len(new_ftyp), meta_box.offset, len(probe_meta)
        )
        shifted_iloc = _shift_iloc_offsets(base_iloc, shifts)

    final_iloc_bytes = isobmff.serialize_iloc(shifted_iloc)
    if len(final_iloc_bytes) != len(probe_iloc_bytes):
        raise GraftError("internal iloc layout length mismatch")
    new_children[iloc_slot] = final_iloc_bytes
    return isobmff.pack_box("meta", meta_prefix + b"".join(new_children))


def _patch_iinf(payload: bytes, tmap_id: int) -> bytes:
    version = payload[0]
    flags = int.from_bytes(payload[1:4], "big")
    pos = 4
    if version == 0:
        count = struct.unpack(">H", payload[pos : pos + 2])[0]
        pos += 2
    else:
        count = struct.unpack(">I", payload[pos : pos + 4])[0]
        pos += 4
    existing_entries = payload[pos:]
    new_count = count + 1
    out_version = 1 if (version > 0 or new_count > 0xFFFF or tmap_id > 0xFFFF) else 0
    infe_ver = 3 if tmap_id > 0xFFFF else 2
    id_bytes = tmap_id.to_bytes(4 if infe_ver == 3 else 2, "big")
    infe_payload = id_bytes + struct.pack(">H", 0) + b"tmapGMap\x00"
    new_infe = isobmff.pack_full_box("infe", infe_ver, 0, infe_payload)
    count_bytes = struct.pack(">H" if out_version == 0 else ">I", new_count)
    iinf_body = count_bytes + existing_entries + new_infe
    return isobmff.pack_full_box("iinf", out_version, flags, iinf_body)


def _build_dimg_entry(tmap_id: int, primary_id: int, gain_map_id: int, id_width: int) -> bytes:
    payload = (
        tmap_id.to_bytes(id_width, "big")
        + struct.pack(">H", 2)
        + primary_id.to_bytes(id_width, "big")
        + gain_map_id.to_bytes(id_width, "big")
    )
    return isobmff.pack_box("dimg", payload)


def _patch_iref(payload: bytes, tmap_id: int, primary_id: int, gain_map_id: int) -> bytes:
    version = payload[0]
    flags = int.from_bytes(payload[1:4], "big")
    if version == 0 and max(tmap_id, primary_id, gain_map_id) <= 0xFFFF:
        entry = _build_dimg_entry(tmap_id, primary_id, gain_map_id, 2)
        return isobmff.pack_full_box("iref", 0, flags, payload[4:] + entry)
    if version > 0:
        entry = _build_dimg_entry(tmap_id, primary_id, gain_map_id, 4)
        return isobmff.pack_full_box("iref", version, flags, payload[4:] + entry)
    # Upgrade v0 iref to v1 when new IDs exceed 16 bits.
    upgraded = bytearray()
    for ref in isobmff._parse_iref(payload):
        p = (
            ref.from_id.to_bytes(4, "big")
            + struct.pack(">H", len(ref.to_ids))
            + b"".join(i.to_bytes(4, "big") for i in ref.to_ids)
        )
        upgraded.extend(isobmff.pack_box(ref.type, p))
    upgraded.extend(_build_dimg_entry(tmap_id, primary_id, gain_map_id, 4))
    return isobmff.pack_full_box("iref", 1, flags, bytes(upgraded))


def _build_iref(tmap_id: int, primary_id: int, gain_map_id: int) -> bytes:
    ver = 1 if max(tmap_id, primary_id, gain_map_id) > 0xFFFF else 0
    entry = _build_dimg_entry(tmap_id, primary_id, gain_map_id, 4 if ver else 2)
    return isobmff.pack_full_box("iref", ver, 0, entry)


def _patch_iprp(
    win: FileWindow,
    iprp_box: isobmff.Box,
    meta: isobmff.MetaBox,
    primary_id: int,
    tmap_id: int,
) -> bytes:
    """Preserve ipco verbatim and associate tmap_id with primary's ispe/irot in ipma."""
    tmap_props = [
        idx
        for idx in meta.ipma_associations.get(primary_id, ())
        if 1 <= idx <= len(meta.ipco_types) and meta.ipco_types[idx - 1] in ("ispe", "irot", "imir")
    ]
    if not tmap_props:
        return win.read_at(iprp_box.offset, iprp_box.size)

    children = list(isobmff.iter_boxes(win, iprp_box.body_offset, iprp_box.offset + iprp_box.size))
    rebuilt: list[bytes] = []
    patched = False
    for child in children:
        if child.type == "ipma" and not patched and len(child.payload) >= 8:
            rebuilt.append(_append_ipma_entry(child.payload, tmap_id, tmap_props))
            patched = True
        else:
            rebuilt.append(win.read_at(child.offset, child.size))
    return isobmff.pack_box("iprp", b"".join(rebuilt))


def _append_ipma_entry(payload: bytes, item_id: int, prop_indices: list[int]) -> bytes:
    version = payload[0]
    flags = int.from_bytes(payload[1:4], "big")
    (entry_count,) = struct.unpack(">I", payload[4:8])
    existing = payload[8:]
    if version < 1 and item_id > 0xFFFF:
        # Leave existing ipma untouched rather than rewriting all 16-bit IDs.
        return isobmff.pack_box("ipma", payload)
    id_width = 2 if version < 1 else 4
    idx_width = 2 if flags & 1 else 1
    entry = bytearray()
    entry.extend(item_id.to_bytes(id_width, "big"))
    entry.append(len(prop_indices))
    for idx in prop_indices:
        # Mark transformative properties (irot/imir) or ispe cleanly (essential bit = 0 for ispe).
        entry.extend(idx.to_bytes(idx_width, "big"))
    body = struct.pack(">I", entry_count + 1) + existing + bytes(entry)
    return isobmff.pack_full_box("ipma", version, flags, body)


def _build_altr_box(tmap_id: int, primary_id: int, meta: isobmff.MetaBox) -> bytes:
    group_id = max([*(i.item_id for i in meta.items), tmap_id], default=0) + 1
    payload = struct.pack(">IIII", group_id, 2, tmap_id, primary_id)
    return isobmff.pack_full_box("altr", 0, 0, payload)


def _patch_grpl(
    payload: bytes, tmap_id: int, primary_id: int, meta: isobmff.MetaBox
) -> bytes:
    return isobmff.pack_box("grpl", payload + _build_altr_box(tmap_id, primary_id, meta))


def _build_grpl(tmap_id: int, primary_id: int, meta: isobmff.MetaBox) -> bytes:
    return isobmff.pack_box("grpl", _build_altr_box(tmap_id, primary_id, meta))


def _append_tmap_to_iloc(
    iloc: isobmff.IlocBox, tmap_id: int, idat_offset: int, length: int
) -> isobmff.IlocBox:
    version = max(iloc.version, 2 if tmap_id > 0xFFFF else 1)
    offset_size = max(iloc.offset_size, 4)
    length_size = max(iloc.length_size, 4)
    tmap_entry = isobmff.IlocItem(
        item_id=tmap_id,
        construction_method=1,
        data_ref_index=0,
        base_offset=0,
        extents=(isobmff.IlocExtent(0, idat_offset, length),),
    )
    return isobmff.IlocBox(
        version=version,
        offset_size=offset_size,
        length_size=length_size,
        base_offset_size=iloc.base_offset_size,
        index_size=iloc.index_size,
        items=(*iloc.items, tmap_entry),
    )


def _compute_top_box_shifts(
    top_boxes: list[isobmff.Box],
    ftyp_old_offset: int,
    new_ftyp_size: int,
    meta_old_offset: int,
    new_meta_size: int,
) -> list[tuple[int, int, int]]:
    """Return ``(old_start, old_end, delta)`` for every untouched top-level box."""
    shifts: list[tuple[int, int, int]] = []
    new_pos = 0
    for box in top_boxes:
        if box.offset == ftyp_old_offset:
            new_pos += new_ftyp_size
        elif box.offset == meta_old_offset:
            new_pos += new_meta_size
        else:
            shifts.append((box.offset, box.offset + box.size, new_pos - box.offset))
            new_pos += box.size
    return shifts


def _delta_for_offset(pos: int, shifts: list[tuple[int, int, int]]) -> int:
    for start, end, delta in shifts:
        if start <= pos < end:
            return delta
    # Fallback for offsets pointing to end of file or last box.
    return shifts[-1][2] if shifts else 0


def _shift_iloc_offsets(
    iloc: isobmff.IlocBox, shifts: list[tuple[int, int, int]]
) -> isobmff.IlocBox:
    shifted_items: list[isobmff.IlocItem] = []
    for item in iloc.items:
        if item.construction_method != 0:
            shifted_items.append(item)
            continue
        if iloc.base_offset_size and item.base_offset > 0:
            first_abs = item.base_offset + (item.extents[0].offset if item.extents else 0)
            delta = _delta_for_offset(first_abs, shifts)
            shifted_items.append(
                isobmff.IlocItem(
                    item.item_id,
                    item.construction_method,
                    item.data_ref_index,
                    item.base_offset + delta,
                    item.extents,
                )
            )
        else:
            new_extents = tuple(
                isobmff.IlocExtent(
                    ext.index,
                    ext.offset + _delta_for_offset(ext.offset, shifts),
                    ext.length,
                )
                for ext in item.extents
            )
            shifted_items.append(
                isobmff.IlocItem(
                    item.item_id,
                    item.construction_method,
                    item.data_ref_index,
                    item.base_offset,
                    new_extents,
                )
            )
    return isobmff.IlocBox(
        iloc.version,
        iloc.offset_size,
        iloc.length_size,
        iloc.base_offset_size,
        iloc.index_size,
        tuple(shifted_items),
    )


def _needs_64bit_iloc(iloc: isobmff.IlocBox) -> bool:
    for item in iloc.items:
        if iloc.base_offset_size == 4 and item.base_offset > _UINT32_MAX:
            return True
        if iloc.offset_size == 4 and any(e.offset > _UINT32_MAX for e in item.extents):
            return True
    return False


def _copy_window_range(win: FileWindow, offset: int, length: int, fh: Any) -> None:
    pos = offset
    remaining = length
    while remaining > 0:
        chunk = win.read_at(pos, min(CHUNK, remaining))
        if not chunk:
            raise GraftError("unexpected EOF while copying ISOBMFF box")
        fh.write(chunk)
        pos += len(chunk)
        remaining -= len(chunk)


# ---------------------------------------------------------------------------
# Shared atomic output & rational helpers
# ---------------------------------------------------------------------------


def _atomic_write_and_verify(
    out_path: Path,
    writer: Callable[[Any], None],
    verifier: Callable[[Path], None],
) -> None:
    fd, tmp_name = tempfile.mkstemp(prefix=".gmaudit-graft-", dir=out_path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as fh:
            writer(fh)
            fh.flush()
            os.fsync(fh.fileno())
        verifier(tmp_path)
        os.replace(tmp_path, out_path)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _to_rational(value: float, *, signed: bool) -> tuple[int, int]:
    if not math.isfinite(value):
        value = 0.0
    if not signed:
        value = max(0.0, value)
    frac = Fraction(value).limit_denominator(_MAX_DENOMINATOR)
    num, den = frac.numerator, frac.denominator
    if signed:
        num = max(_INT32_MIN, min(_INT32_MAX, num))
    else:
        num = max(0, min(_UINT32_MAX, num))
    den = max(1, min(_UINT32_MAX, den))
    return num, den


def _parse_xmp_floats(raw: str | None, default: float) -> list[float]:
    if raw is None:
        return [default]
    items = _RDF_LI_RE.findall(raw)
    tokens = items if items else [raw]
    out: list[float] = []
    for tok in tokens:
        try:
            out.append(float(tok.strip()))
        except ValueError:
            pass
    return out or [default]


def _parse_xmp_scalar(raw: str | None, default: float) -> float:
    return _parse_xmp_floats(raw, default)[0]


def _broadcast(values: list[float], count: int) -> list[float]:
    if len(values) >= count:
        return values[:count]
    return [values[0]] * count


__all__ = [
    "GraftError",
    "GraftResult",
    "IsoGainMapChannel",
    "IsoGainMapMetadata",
    "graft",
]
