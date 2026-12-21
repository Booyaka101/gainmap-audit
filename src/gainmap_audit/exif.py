"""Pure-stdlib EXIF/TIFF metadata extraction.

Parses only the fields needed for gain map auditing, orientation checking,
perceptual fallback pairing, and lossless Apple-to-ISO metadata grafting:
IFD0 orientation, capture timestamps, IFD1 JPEG thumbnails, and Apple
MakerNote HDR headroom tags (0x0021 / 0x0030).
"""

from __future__ import annotations

import struct
from dataclasses import dataclass

TAG_ORIENTATION = 0x0112
TAG_DATETIME = 0x0132
TAG_JPEG_INTERCHANGE_FORMAT = 0x0201
TAG_JPEG_INTERCHANGE_LENGTH = 0x0202
TAG_EXIF_IFD = 0x8769
TAG_DATETIME_ORIGINAL = 0x9003
TAG_DATETIME_DIGITIZED = 0x9004
TAG_MAKERNOTE = 0x927C

APPLE_MAKERNOTE_PREFIX = b"Apple iOS\x00"
APPLE_TAG_HDR_GAIN = 0x0021
APPLE_TAG_HDR_HEADROOM = 0x0030

ORIENTATION_LABELS: dict[int, str] = {
    1: "normal",
    2: "mirror-horizontal",
    3: "rotate-180",
    4: "mirror-vertical",
    5: "mirror-horizontal-rotate-270-cw",
    6: "rotate-90-cw",
    7: "mirror-horizontal-rotate-90-cw",
    8: "rotate-270-cw",
}

# Orientations that swap image width and height (90/270 degree rotations).
TRANSPOSED_ORIENTATIONS = frozenset({5, 6, 7, 8})


@dataclass(frozen=True)
class ExifInfo:
    """Selected EXIF fields parsed from a TIFF header."""

    orientation: int | None = None
    datetime_original: str | None = None
    thumbnail: bytes | None = None
    apple_hdr_gain: float | None = None
    apple_hdr_headroom: float | None = None


def orientation_label(value: int) -> str:
    return ORIENTATION_LABELS.get(value, f"unknown-{value}")


def parse_exif(raw: bytes) -> ExifInfo | None:
    """Parse selected EXIF fields from a byte buffer containing a TIFF header.

    Accepts either a raw TIFF header (``MM\\x00*`` / ``II*\\x00``) or an EXIF
    block prefixed with ``Exif\\x00\\x00``.
    """
    tiff = _locate_tiff(raw)
    if tiff is None or len(tiff) < 8:
        return None
    endian = ">" if tiff[:2] == b"MM" else "<"
    magic, ifd0_offset = struct.unpack(endian + "HI", tiff[2:8])
    if magic != 42 or ifd0_offset < 8 or ifd0_offset >= len(tiff):
        return None

    ifd0, next_ifd = _read_ifd(tiff, endian, ifd0_offset)
    orientation = _read_int(ifd0.get(TAG_ORIENTATION), endian)
    if orientation is not None and not 1 <= orientation <= 8:
        orientation = None

    dt_fallback = _read_ascii(tiff, ifd0.get(TAG_DATETIME), endian)
    dt_original: str | None = None
    apple_gain: float | None = None
    apple_headroom: float | None = None

    exif_offset = _read_int(ifd0.get(TAG_EXIF_IFD), endian)
    if exif_offset is not None and 8 <= exif_offset < len(tiff):
        exif_ifd, _ = _read_ifd(tiff, endian, exif_offset)
        dt_original = (
            _read_ascii(tiff, exif_ifd.get(TAG_DATETIME_ORIGINAL), endian)
            or _read_ascii(tiff, exif_ifd.get(TAG_DATETIME_DIGITIZED), endian)
        )
        makernote = _read_bytes(tiff, exif_ifd.get(TAG_MAKERNOTE), endian)
        if makernote:
            apple_gain, apple_headroom = _parse_apple_makernote(makernote)

    thumbnail: bytes | None = None
    if next_ifd and 8 <= next_ifd < len(tiff):
        ifd1, _ = _read_ifd(tiff, endian, next_ifd)
        thumb_off = _read_int(ifd1.get(TAG_JPEG_INTERCHANGE_FORMAT), endian)
        thumb_len = _read_int(ifd1.get(TAG_JPEG_INTERCHANGE_LENGTH), endian)
        if (
            thumb_off is not None
            and thumb_len is not None
            and thumb_len >= 4
            and thumb_off + thumb_len <= len(tiff)
        ):
            candidate = tiff[thumb_off : thumb_off + thumb_len]
            if candidate[:3] == b"\xff\xd8\xff":
                thumbnail = candidate

    return ExifInfo(
        orientation=orientation,
        datetime_original=dt_original or dt_fallback,
        thumbnail=thumbnail,
        apple_hdr_gain=apple_gain,
        apple_hdr_headroom=apple_headroom,
    )


def apple_headroom_stops(maker33: float, maker48: float) -> float:
    """Compute Apple HDR headroom in log2 stops from MakerNote tags 33 and 48.

    Implements Apple's documented piecewise linear mapping from MakerNote
    tags 0x0021 (HDRGain) and 0x0030 (HDRHeadroom) to log2 display headroom.
    """
    if maker33 < 1.0:
        if maker48 <= 0.01:
            stops = -20.0 * maker48 + 1.8
        else:
            stops = -0.101 * maker48 + 1.601
    else:
        if maker48 <= 0.01:
            stops = -70.0 * maker48 + 2.3
        else:
            stops = -0.303 * maker48 + 1.603
    return max(0.0, stops)


def _locate_tiff(raw: bytes) -> bytes | None:
    if raw[:4] in (b"MM\x00*", b"II*\x00"):
        return raw
    if raw.startswith(b"Exif\x00\x00") and raw[6:10] in (b"MM\x00*", b"II*\x00"):
        return raw[6:]
    for sig in (b"MM\x00*", b"II*\x00"):
        pos = raw.find(sig, 0, min(len(raw), 32))
        if pos != -1:
            return raw[pos:]
    return None


def _read_ifd(
    buf: bytes, endian: str, offset: int
) -> tuple[dict[int, tuple[int, int, bytes]], int]:
    if offset < 0 or offset + 2 > len(buf):
        return {}, 0
    (count,) = struct.unpack(endian + "H", buf[offset : offset + 2])
    entries: dict[int, tuple[int, int, bytes]] = {}
    pos = offset + 2
    for _ in range(min(count, 256)):
        if pos + 12 > len(buf):
            break
        tag, typ, cnt = struct.unpack(endian + "HHI", buf[pos : pos + 8])
        entries[tag] = (typ, cnt, buf[pos + 8 : pos + 12])
        pos += 12
    next_ifd = 0
    if pos + 4 <= len(buf):
        (next_ifd,) = struct.unpack(endian + "I", buf[pos : pos + 4])
    return entries, next_ifd


def _read_int(entry: tuple[int, int, bytes] | None, endian: str) -> int | None:
    """Decode a single TIFF SHORT (type 3) or LONG (type 4) inline value."""
    if entry is None:
        return None
    typ, cnt, val_raw = entry
    if cnt < 1:
        return None
    if typ == 3:
        return struct.unpack(endian + "H", val_raw[:2])[0]
    if typ == 4:
        return struct.unpack(endian + "I", val_raw)[0]
    return None


def _read_bytes(buf: bytes, entry: tuple[int, int, bytes] | None, endian: str) -> bytes | None:
    if entry is None:
        return None
    _typ, cnt, val_raw = entry
    if cnt <= 0:
        return None
    if cnt <= 4:
        return val_raw[:cnt]
    (off,) = struct.unpack(endian + "I", val_raw)
    if off + cnt > len(buf):
        return None
    return buf[off : off + cnt]


def _read_ascii(buf: bytes, entry: tuple[int, int, bytes] | None, endian: str) -> str | None:
    raw = _read_bytes(buf, entry, endian)
    if not raw:
        return None
    text = raw.split(b"\x00", 1)[0].decode("ascii", "replace").strip()
    return text or None


def _parse_apple_makernote(mn: bytes) -> tuple[float | None, float | None]:
    if not mn.startswith(APPLE_MAKERNOTE_PREFIX) or len(mn) < 16:
        return None, None
    byte_order = mn[12:14]
    if byte_order not in (b"MM", b"II"):
        return None, None
    endian = ">" if byte_order == b"MM" else "<"
    entries, _ = _read_ifd(mn, endian, 14)
    gain = _read_srational(mn, entries.get(APPLE_TAG_HDR_GAIN), endian)
    headroom = _read_srational(mn, entries.get(APPLE_TAG_HDR_HEADROOM), endian)
    return gain, headroom


def _read_srational(
    buf: bytes, entry: tuple[int, int, bytes] | None, endian: str
) -> float | None:
    if entry is None:
        return None
    typ, cnt, val_raw = entry
    if typ not in (5, 10) or cnt < 1:
        return None
    (off,) = struct.unpack(endian + "I", val_raw)
    if off + 8 > len(buf):
        return None
    fmt = "ii" if typ == 10 else "II"
    num, den = struct.unpack(endian + fmt, buf[off : off + 8])
    if den == 0:
        return None
    return num / den
