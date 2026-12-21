"""Pure-stdlib perceptual dHash via EXIF thumbnail or JPEG DCT-DC decoding.

Computes a 64-bit difference hash (9x8 luma grid -> 8x8 horizontal gradient
bits) without any external image library. When an EXIF IFD1 JPEG thumbnail is
present (in JPEG, HEIC, or AVIF), its tiny bitstream is decoded directly; for
JPEGs without a thumbnail, the primary baseline JPEG's DCT DC coefficients are
decoded to obtain an exact 1/8-scale luminance image with no IDCT required.
"""

from __future__ import annotations

import os
import re
import struct
from dataclasses import dataclass

from . import isobmff, jpeg
from .reader import FileError, FileWindow

_SOF_BASELINE = frozenset({0xC0, 0xC1})
_DQT = 0xDB
_DHT = 0xC4
_DRI = 0xDD
_EOI = 0xD9

# Guard against decoding multi-dozen-megapixel primary scans when no thumbnail exists.
_MAX_PRIMARY_DECODE_BYTES = 12 << 20
_MAX_MCUS = 200_000

_MARKER_RE = re.compile(rb"\xff([^\x00])")


@dataclass(frozen=True)
class _HuffTable:
    """Fast 8-bit LUT plus canonical fallback for 9..16-bit JPEG Huffman codes."""

    fast: tuple[tuple[int, int] | None, ...]
    by_len: tuple[dict[int, int], ...]


def hamming_distance(a: int, b: int) -> int:
    """Bitwise Hamming distance between two 64-bit hashes."""
    return (a ^ b).bit_count()


def compute_dhash(path: str | os.PathLike[str]) -> int | None:
    """Compute a 64-bit perceptual dHash for ``path``, or ``None`` if undecodable."""
    try:
        win = FileWindow(path)
    except FileError:
        return None
    with win:
        if win.size < 12:
            return None
        head = win.read_at(0, 16)
        if jpeg.is_jpeg(head):
            return _dhash_jpeg_file(win)
        if isobmff.is_isobmff(head):
            return _dhash_isobmff_file(win)
        return None


def _dhash_jpeg_file(win: FileWindow) -> int | None:
    try:
        images = jpeg.walk(win)
    except (jpeg.JpegError, FileError):
        return None
    primary = images[0]
    info = jpeg.read_exif(primary)
    orientation = info.orientation if info and info.orientation else 1

    # Prefer embedded EXIF thumbnail when available: fast even on huge JPEGs.
    if info and info.thumbnail:
        thumb_hash = dhash_from_jpeg_bytes(info.thumbnail, orientation=orientation)
        if thumb_hash is not None:
            return thumb_hash

    primary_end = images[1].offset if len(images) > 1 else win.size
    if primary_end > _MAX_PRIMARY_DECODE_BYTES:
        return None
    raw = win.read_at(0, primary_end)
    return dhash_from_jpeg_bytes(raw, orientation=orientation)


def _dhash_isobmff_file(win: FileWindow) -> int | None:
    meta = isobmff.read_meta(win)
    if meta is None or meta.primary_item is None:
        return None

    rotation = meta.item_rotations.get(meta.primary_item, 0)
    mirror = meta.item_mirrors.get(meta.primary_item)
    orientation = _isobmff_transform_to_exif(rotation, mirror)

    info = isobmff.read_item_exif(win, meta, meta.primary_item)
    if info and info.thumbnail:
        eff_orient = orientation if orientation != 1 else (info.orientation or 1)
        thumb_hash = dhash_from_jpeg_bytes(info.thumbnail, orientation=eff_orient)
        if thumb_hash is not None:
            return thumb_hash

    # Fall back to a JPEG `thmb` item if the ISOBMFF file stores one.
    for thmb_id in meta.references_to(meta.primary_item, "thmb"):
        item_info = next((i for i in meta.items if i.item_id == thmb_id), None)
        if item_info is None or item_info.item_type != "jpeg":
            continue
        blob = isobmff.read_item_data(win, meta, thmb_id)
        if blob and blob[:3] == b"\xff\xd8\xff":
            thumb_hash = dhash_from_jpeg_bytes(blob, orientation=orientation)
            if thumb_hash is not None:
                return thumb_hash
    return None


def _isobmff_transform_to_exif(rotation_ccw: int, mirror: int | None) -> int:
    """Map ISOBMFF irot (CCW degrees) + imir into an EXIF orientation code."""
    rot = rotation_ccw % 360
    if mirror is None:
        return {0: 1, 90: 8, 180: 3, 270: 6}.get(rot, 1)
    if mirror == 1:  # horizontal mirror
        return {0: 2, 90: 5, 180: 4, 270: 7}.get(rot, 1)
    return {0: 4, 90: 7, 180: 2, 270: 5}.get(rot, 1)


def dhash_from_jpeg_bytes(data: bytes, orientation: int = 1) -> int | None:
    """Decode baseline JPEG luma DCT DC blocks and return a 64-bit dHash."""
    grid = decode_jpeg_dc_grid(data)
    if grid is None:
        return None
    oriented = _apply_orientation(grid, orientation)
    sampled = _resample_grid(oriented, 9, 8)
    return _hash_9x8(sampled)


def decode_jpeg_dc_grid(data: bytes) -> list[list[float]] | None:
    """Decode the luma DCT-DC coefficient grid of a baseline JPEG image.

    Returns a 2D list ``grid[row][col]`` of scaled DC luma values, or ``None``
    if the stream is progressive, truncated, synthetic/non-decodable, or too
    small (< 8x8).
    """
    if len(data) < 32 or data[:2] != b"\xff\xd8":
        return None

    qt_dc: dict[int, int] = {}
    dc_tables: dict[int, _HuffTable] = {}
    ac_tables: dict[int, _HuffTable] = {}
    restart_interval = 0
    width = 0
    height = 0
    components: list[tuple[int, int, int, int]] = []  # (cid, h, v, qt_id)
    scan_comps: list[tuple[int, int, int]] = []  # (cid, dc_id, ac_id)
    entropy_start = -1

    pos = 2
    n = len(data)
    while pos + 1 < n:
        if data[pos] != 0xFF:
            return None
        while pos < n and data[pos] == 0xFF:
            pos += 1
        if pos >= n:
            return None
        marker = data[pos]
        pos += 1
        if marker in jpeg.STANDALONE:
            if marker == _EOI:
                return None
            continue
        if pos + 2 > n:
            return None
        length = struct.unpack(">H", data[pos : pos + 2])[0]
        if length < 2 or pos + length > n:
            return None
        payload = data[pos + 2 : pos + length]
        pos += length

        if marker == _DQT:
            _parse_dqt(payload, qt_dc)
        elif marker == _DHT:
            if not _parse_dht(payload, dc_tables, ac_tables):
                return None
        elif marker == _DRI and len(payload) >= 2:
            (restart_interval,) = struct.unpack(">H", payload[:2])
        elif marker in _SOF_BASELINE:
            parsed = _parse_sof(payload)
            if parsed is None:
                return None
            width, height, components = parsed
        elif marker == 0xC2:  # progressive JPEG: skip cleanly
            return None
        elif marker == jpeg.SOS:
            scan_comps = _parse_sos(payload)
            entropy_start = pos
            break

    if (
        entropy_start < 0
        or width < 8
        or height < 8
        or not components
        or not scan_comps
    ):
        return None

    comp_map = {cid: (idx, h, v, tq) for idx, (cid, h, v, tq) in enumerate(components)}
    if any(cid not in comp_map for cid, _, _ in scan_comps):
        return None

    # Resolve luma (first frame component) parameters.
    luma_cid, luma_h, luma_v, luma_tq = components[0]
    luma_q0 = float(qt_dc.get(luma_tq, 16))
    non_interleaved = len(scan_comps) == 1
    if non_interleaved:
        luma_h = 1
        luma_v = 1
        mcu_cols = (width + 7) // 8
        mcu_rows = (height + 7) // 8
    else:
        max_h = max(c[1] for c in components)
        max_v = max(c[2] for c in components)
        mcu_cols = (width + max_h * 8 - 1) // (max_h * 8)
        mcu_rows = (height + max_v * 8 - 1) // (max_v * 8)
    if mcu_cols == 0 or mcu_rows == 0 or mcu_cols * mcu_rows > _MAX_MCUS:
        return None

    grid_w = mcu_cols * luma_h
    grid_h = mcu_rows * luma_v
    grid = [[0.0] * grid_w for _ in range(grid_h)]

    # Build per-scan-component decoding plan.
    plan: list[tuple[int, int, int, _HuffTable, _HuffTable, bool]] = []
    for cid, td, ta in scan_comps:
        dc_t = dc_tables.get(td)
        ac_t = ac_tables.get(ta)
        if dc_t is None or ac_t is None:
            return None
        _idx, h, v, _tq = comp_map[cid]
        # Single-component scan uses 1x1 sampling per MCU.
        if non_interleaved:
            h, v = 1, 1
        plan.append((cid, h, v, dc_t, ac_t, cid == luma_cid))

    if not any(is_luma for *_, is_luma in plan):
        return None

    segments = _split_entropy_segments(data, entropy_start)
    if not segments:
        return None

    seg_idx = 0
    reader = _BitReader(segments[0])
    dc_pred = [0] * len(plan)
    mcu_index = 0
    total_mcus = mcu_cols * mcu_rows
    decoded_mcus = 0

    for my in range(mcu_rows):
        for mx in range(mcu_cols):
            if restart_interval > 0 and mcu_index > 0 and mcu_index % restart_interval == 0:
                seg_idx += 1
                if seg_idx >= len(segments):
                    break
                reader = _BitReader(segments[seg_idx])
                dc_pred = [0] * len(plan)

            ok = True
            for ci, (_cid, ch, cv, dc_t, ac_t, is_luma) in enumerate(plan):
                for bv in range(cv):
                    for bh in range(ch):
                        cat = reader.decode_huff(dc_t)
                        if cat is None or cat > 11:
                            ok = False
                            break
                        if cat:
                            bits = reader.read_bits(cat)
                            if bits is None:
                                ok = False
                                break
                            if bits < (1 << (cat - 1)):
                                bits -= (1 << cat) - 1
                            dc_pred[ci] += bits
                        if is_luma:
                            gy = my * luma_v + bv
                            gx = mx * luma_h + bh
                            if gy < grid_h and gx < grid_w:
                                grid[gy][gx] = dc_pred[ci] * luma_q0
                        if not _skip_ac(reader, ac_t):
                            ok = False
                            break
                    if not ok:
                        break
                if not ok:
                    break

            if not ok:
                break
            decoded_mcus += 1
            mcu_index += 1
        else:
            continue
        break

    if decoded_mcus < max(1, total_mcus // 2):
        return None
    return grid


def _parse_dqt(payload: bytes, qt_dc: dict[int, int]) -> None:
    pos = 0
    while pos < len(payload):
        pq_tq = payload[pos]
        precision = pq_tq >> 4
        tq = pq_tq & 0x0F
        pos += 1
        step = 64 if precision == 0 else 128
        if pos + step > len(payload):
            break
        qt_dc[tq] = (
            payload[pos]
            if precision == 0
            else struct.unpack(">H", payload[pos : pos + 2])[0]
        )
        pos += step


def _parse_dht(
    payload: bytes,
    dc_tables: dict[int, _HuffTable],
    ac_tables: dict[int, _HuffTable],
) -> bool:
    pos = 0
    while pos + 17 <= len(payload):
        tc_th = payload[pos]
        tc = tc_th >> 4
        th = tc_th & 0x0F
        counts = payload[pos + 1 : pos + 17]
        total = sum(counts)
        pos += 17
        if pos + total > len(payload):
            return False
        symbols = payload[pos : pos + total]
        pos += total
        table = _build_huff_table(counts, symbols)
        if table is None:
            return False
        if tc == 0:
            dc_tables[th] = table
        elif tc == 1:
            ac_tables[th] = table
    return pos == len(payload)


def _build_huff_table(counts: bytes, symbols: bytes) -> _HuffTable | None:
    fast: list[tuple[int, int] | None] = [None] * 256
    by_len: list[dict[int, int]] = [{} for _ in range(17)]
    code = 0
    sym_idx = 0
    for length in range(1, 17):
        cnt = counts[length - 1]
        limit = 1 << length
        for _ in range(cnt):
            if code >= limit or sym_idx >= len(symbols):
                return None
            sym = symbols[sym_idx]
            sym_idx += 1
            if length <= 8:
                shift = 8 - length
                base = code << shift
                span = 1 << shift
                entry = (sym, length)
                for k in range(base, base + span):
                    fast[k] = entry
            else:
                by_len[length][code] = sym
            code += 1
        code <<= 1
    return _HuffTable(tuple(fast), tuple(by_len))


def _parse_sof(payload: bytes) -> tuple[int, int, list[tuple[int, int, int, int]]] | None:
    if len(payload) < 6:
        return None
    _precision, height, width, num_comp = struct.unpack(">BHHB", payload[:6])
    if num_comp < 1 or len(payload) < 6 + num_comp * 3:
        return None
    comps: list[tuple[int, int, int, int]] = []
    for i in range(num_comp):
        cid = payload[6 + i * 3]
        hv = payload[7 + i * 3]
        tq = payload[8 + i * 3]
        h, v = hv >> 4, hv & 0x0F
        if h == 0 or v == 0:
            return None
        comps.append((cid, h, v, tq))
    return width, height, comps


def _parse_sos(payload: bytes) -> list[tuple[int, int, int]]:
    if not payload:
        return []
    ns = payload[0]
    if len(payload) < 1 + ns * 2:
        return []
    return [
        (payload[1 + i * 2], payload[2 + i * 2] >> 4, payload[2 + i * 2] & 0x0F)
        for i in range(ns)
    ]


def _split_entropy_segments(data: bytes, start: int) -> list[bytes]:
    """Extract unstuffed entropy segments, splitting on RST0..RST7 markers."""
    segments: list[bytes] = []
    cur = start
    for match in _MARKER_RE.finditer(data, start):
        code = match.group(1)[0]
        if code == 0xFF:
            continue
        pos = match.start()
        if 0xD0 <= code <= 0xD7:
            segments.append(data[cur:pos].replace(b"\xff\x00", b"\xff"))
            cur = match.end()
            continue
        segments.append(data[cur:pos].replace(b"\xff\x00", b"\xff"))
        return segments
    segments.append(data[cur:].replace(b"\xff\x00", b"\xff"))
    return segments


class _BitReader:
    """MSB-first bit reader over an unstuffed JPEG entropy segment."""

    __slots__ = ("_data", "_len", "_pos", "_buf", "_cnt")

    def __init__(self, data: bytes) -> None:
        self._data = data
        self._len = len(data)
        self._pos = 0
        self._buf = 0
        self._cnt = 0

    def _fill(self, need: int) -> None:
        while self._cnt < need and self._pos < self._len:
            self._buf = (self._buf << 8) | self._data[self._pos]
            self._pos += 1
            self._cnt += 8

    def read_bits(self, n: int) -> int | None:
        if self._cnt < n:
            self._fill(n)
            if self._cnt < n:
                return None
        self._cnt -= n
        return (self._buf >> self._cnt) & ((1 << n) - 1)

    def decode_huff(self, table: _HuffTable) -> int | None:
        if self._cnt < 8:
            self._fill(8)
        if self._cnt >= 8:
            peek = (self._buf >> (self._cnt - 8)) & 0xFF
            hit = table.fast[peek]
            if hit is not None:
                self._cnt -= hit[1]
                return hit[0]
        elif self._cnt > 0:
            peek = (self._buf << (8 - self._cnt)) & 0xFF
            hit = table.fast[peek]
            if hit is not None and hit[1] <= self._cnt:
                self._cnt -= hit[1]
                return hit[0]
        else:
            return None

        # Slow path for 9..16-bit codes.
        if self._cnt < 16:
            self._fill(16)
        max_len = min(16, self._cnt)
        by_len = table.by_len
        for length in range(9, max_len + 1):
            code = (self._buf >> (self._cnt - length)) & ((1 << length) - 1)
            sym = by_len[length].get(code)
            if sym is not None:
                self._cnt -= length
                return sym
        return None


def _skip_ac(reader: _BitReader, ac_table: _HuffTable) -> bool:
    k = 1
    while k < 64:
        rs = reader.decode_huff(ac_table)
        if rs is None:
            return False
        if rs == 0:
            return True
        run = rs >> 4
        size = rs & 0x0F
        k += run
        if size and reader.read_bits(size) is None:
            return False
        k += 1
    return True


def _apply_orientation(grid: list[list[float]], orientation: int) -> list[list[float]]:
    """Transform a 2D grid according to EXIF orientation 1..8."""
    if orientation == 1 or not grid:
        return grid
    h = len(grid)
    w = len(grid[0])
    if orientation == 2:
        return [row[::-1] for row in grid]
    if orientation == 3:
        return [row[::-1] for row in reversed(grid)]
    if orientation == 4:
        return list(reversed(grid))
    if orientation == 5:
        return [[grid[r][c] for r in range(h)] for c in range(w)]
    if orientation == 6:
        return [[grid[h - 1 - r][c] for r in range(h)] for c in range(w)]
    if orientation == 7:
        return [[grid[h - 1 - r][w - 1 - c] for r in range(h)] for c in range(w)]
    if orientation == 8:
        return [[grid[r][w - 1 - c] for r in range(h)] for c in range(w)]
    return grid


def _resample_grid(grid: list[list[float]], out_w: int, out_h: int) -> list[list[float]]:
    """Resample a 2D float grid to ``out_w x out_h`` using area/bilinear sampling."""
    in_h = len(grid)
    in_w = len(grid[0])
    result: list[list[float]] = []
    for oy in range(out_h):
        y0 = oy * in_h / out_h
        y1 = (oy + 1) * in_h / out_h
        iy0 = int(y0)
        iy1 = min(in_h, max(iy0 + 1, int(y1) + (1 if y1 > int(y1) else 0)))
        row: list[float] = []
        for ox in range(out_w):
            x0 = ox * in_w / out_w
            x1 = (ox + 1) * in_w / out_w
            ix0 = int(x0)
            ix1 = min(in_w, max(ix0 + 1, int(x1) + (1 if x1 > int(x1) else 0)))
            acc = 0.0
            weight = 0.0
            for iy in range(iy0, iy1):
                wy = min(iy + 1.0, y1) - max(float(iy), y0)
                if wy <= 0.0:
                    wy = 1.0
                src_row = grid[iy]
                for ix in range(ix0, ix1):
                    wx = min(ix + 1.0, x1) - max(float(ix), x0)
                    if wx <= 0.0:
                        wx = 1.0
                    w = wx * wy
                    acc += src_row[ix] * w
                    weight += w
            row.append(acc / weight if weight else 0.0)
        result.append(row)
    return result


def _hash_9x8(grid: list[list[float]]) -> int:
    bits = 0
    for y in range(8):
        row = grid[y]
        for x in range(8):
            bits = (bits << 1) | (1 if row[x] > row[x + 1] else 0)
    return bits
