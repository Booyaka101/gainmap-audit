"""Match source files to their exports across an editing round trip.

An export commonly changes extension (HEIC -> JPG -> AVIF) and Windows
filesystems are case-insensitive, so pairing is done on the file stem, not
the full name, compared case-insensitively.
"""

from __future__ import annotations

import os
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path

from . import detect, dhash, isobmff, jpeg
from .detect import FileReport
from .reader import FileError, FileWindow

SIDECAR_EXTENSIONS = frozenset({".xmp", ".aae"})
SKIP_DIR_NAMES = frozenset({"@eaDir", "@__thumb", ".thumbnails", "$RECYCLE.BIN"})

DEFAULT_DHASH_THRESHOLD = 10
MATCH_MODES = ("stem", "relpath", "dhash", "auto")

Matcher = Callable[[Path, Path], str]

OK = "ok"
STRIPPED = "stripped"
ORPHANED = "orphaned"
DEGRADED = "degraded"
ADDED = "added"
SDR_BOTH = "sdr-both"
UNPAIRED_SOURCE = "unpaired-source"
UNPAIRED_EXPORT = "unpaired-export"
AMBIGUOUS = "ambiguous"
ERROR = "error"

VERDICTS = (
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
)


@dataclass(frozen=True)
class Pair:
    stem: str
    sources: tuple[Path, ...]
    exports: tuple[Path, ...]
    match_method: str = "stem"
    dhash_distance: int | None = None

    @property
    def ambiguous(self) -> bool:
        # Either side can collide on a key: two source formats saved under
        # the same stem (HEIC + JPG from a dual-format capture) are just as
        # ambiguous as two exports matching one source.
        return bool(self.sources) and bool(self.exports) and (
            len(self.sources) > 1 or len(self.exports) > 1
        )

    @property
    def unpaired_source(self) -> bool:
        return bool(self.sources) and not self.exports

    @property
    def unpaired_export(self) -> bool:
        return bool(self.exports) and not self.sources


def iter_image_files(
    root: Path, recursive: bool, extensions: frozenset[str]
) -> Iterable[Path]:
    """Walk ``root`` yielding image files, skipping sidecars and known junk dirs."""
    seen_dirs: set[tuple[int, int]] = set()
    stack = [root]
    while stack:
        current = stack.pop()
        try:
            key = _dir_key(current)
        except OSError:
            continue
        if key is not None:
            if key in seen_dirs:
                continue  # symlink loop guard
            seen_dirs.add(key)
        try:
            entries = sorted(os.scandir(current), key=lambda e: e.name)
        except OSError:
            continue
        for entry in entries:
            name = entry.name
            if name.startswith(".") or name in SKIP_DIR_NAMES:
                continue
            if entry.is_dir(follow_symlinks=True):
                if recursive:
                    stack.append(Path(entry.path))
                continue
            if Path(name).suffix.lower() in extensions:
                yield Path(entry.path)


def _dir_key(path: Path) -> tuple[int, int] | None:
    try:
        stat = path.stat()
    except OSError:
        return None
    return (stat.st_dev, stat.st_ino) if stat.st_ino else None


def stem_key(path: Path, _root: Path | None = None) -> str:
    return path.stem.casefold()


def relpath_key(root: Path) -> Matcher:
    def key(path: Path, base: Path) -> str:
        rel = path.relative_to(base).with_suffix("")
        return rel.as_posix().casefold()

    return key


def build_pairs(
    sources: Iterable[Path],
    exports: Iterable[Path],
    source_root: Path,
    export_root: Path,
    match: str,
    *,
    dhash_threshold: int = DEFAULT_DHASH_THRESHOLD,
) -> list[Pair]:
    """Group sources and exports that share a matching key.

    Supported ``match`` modes:
    - ``"stem"``: case-insensitive filename stem (default).
    - ``"relpath"``: case-insensitive relative path without suffix.
    - ``"dhash"``: pure-stdlib thumbnail / DCT-DC perceptual dHash pairing.
    - ``"auto"``: stem match first, then EXIF capture timestamp fallback, then
      thumbnail / DCT-DC perceptual dHash fallback for remaining unpaired files.
    """
    src_list = sorted(sources)
    exp_list = sorted(exports)
    if match == "dhash":
        return _pair_by_dhash(src_list, exp_list, dhash_threshold)
    if match == "auto":
        return _pair_auto(src_list, exp_list, source_root, export_root, dhash_threshold)
    return _pair_by_key(src_list, exp_list, source_root, export_root, match)


def _pair_by_key(
    sources: list[Path],
    exports: list[Path],
    source_root: Path,
    export_root: Path,
    match: str,
) -> list[Pair]:
    source_key, export_key = _keyfuncs(match, source_root, export_root)
    by_key: dict[str, tuple[list[Path], list[Path]]] = {}
    for path in sources:
        by_key.setdefault(source_key(path, source_root), ([], []))[0].append(path)
    for path in exports:
        by_key.setdefault(export_key(path, export_root), ([], []))[1].append(path)
    return [
        Pair(key, tuple(sorted(srcs)), tuple(sorted(exps)), match_method=match)
        for key, (srcs, exps) in sorted(by_key.items())
    ]


def _pair_auto(
    sources: list[Path],
    exports: list[Path],
    source_root: Path,
    export_root: Path,
    dhash_threshold: int,
) -> list[Pair]:
    """Cascade: filename stem -> EXIF DateTimeOriginal -> perceptual dHash."""
    initial = _pair_by_key(sources, exports, source_root, export_root, "stem")
    settled: list[Pair] = []
    rem_sources: list[Path] = []
    rem_exports: list[Path] = []
    for p in initial:
        if p.unpaired_source:
            rem_sources.extend(p.sources)
        elif p.unpaired_export:
            rem_exports.extend(p.exports)
        else:
            settled.append(p)

    if rem_sources and rem_exports:
        exif_pairs, rem_sources, rem_exports = _pair_by_exif_time(rem_sources, rem_exports)
        settled.extend(exif_pairs)

    if rem_sources and rem_exports:
        settled.extend(_pair_by_dhash(rem_sources, rem_exports, dhash_threshold))
    else:
        for path in sorted(rem_sources):
            settled.append(Pair(stem_key(path), (path,), (), match_method="stem"))
        for path in sorted(rem_exports):
            settled.append(Pair(stem_key(path), (), (path,), match_method="stem"))

    return sorted(settled, key=lambda p: p.stem)


def _read_exif_timestamp(path: Path) -> str | None:
    try:
        win = FileWindow(path)
    except FileError:
        return None
    with win:
        if win.size < 12:
            return None
        head = win.read_at(0, 16)
        if jpeg.is_jpeg(head):
            try:
                primary = jpeg.walk(win)[0]
            except (jpeg.JpegError, FileError):
                return None
            info = jpeg.read_exif(primary)
            return info.datetime_original if info else None
        if isobmff.is_isobmff(head):
            meta = isobmff.read_meta(win)
            if meta is None or meta.primary_item is None:
                return None
            info = isobmff.read_item_exif(win, meta, meta.primary_item)
            return info.datetime_original if info else None
    return None


def _pair_by_exif_time(
    sources: list[Path], exports: list[Path]
) -> tuple[list[Pair], list[Path], list[Path]]:
    """Pair remaining files that share a unique EXIF capture timestamp."""
    src_by_ts: dict[str, list[Path]] = {}
    exp_by_ts: dict[str, list[Path]] = {}
    rem_src: list[Path] = []
    rem_exp: list[Path] = []

    for p in sources:
        ts = _read_exif_timestamp(p)
        if ts:
            src_by_ts.setdefault(ts, []).append(p)
        else:
            rem_src.append(p)
    for p in exports:
        ts = _read_exif_timestamp(p)
        if ts:
            exp_by_ts.setdefault(ts, []).append(p)
        else:
            rem_exp.append(p)

    matched: list[Pair] = []
    for ts in sorted(set(src_by_ts) | set(exp_by_ts)):
        srcs = sorted(src_by_ts.get(ts, ()))
        exps = sorted(exp_by_ts.get(ts, ()))
        if len(srcs) == 1 and len(exps) == 1:
            label = f"{stem_key(srcs[0])}~{stem_key(exps[0])}"
            matched.append(Pair(label, (srcs[0],), (exps[0],), match_method="exif-time"))
        else:
            # Leave ambiguous timestamp collisions (burst shots) or one-sided
            # timestamps for dHash fallback to disambiguate visually.
            rem_src.extend(srcs)
            rem_exp.extend(exps)
    return matched, sorted(rem_src), sorted(rem_exp)


def _pair_by_dhash(sources: list[Path], exports: list[Path], threshold: int) -> list[Pair]:
    """Match sources and exports by pure-stdlib perceptual dHash Hamming distance."""
    src_hashes = {p: dhash.compute_dhash(p) for p in sources}
    exp_hashes = {p: dhash.compute_dhash(p) for p in exports}

    # Build candidate edges within threshold, sorted by (distance, src_name, exp_name).
    candidates: list[tuple[int, Path, Path]] = []
    for s in sources:
        sh = src_hashes[s]
        if sh is None:
            continue
        for e in exports:
            eh = exp_hashes[e]
            if eh is None:
                continue
            dist = dhash.hamming_distance(sh, eh)
            if dist <= threshold:
                candidates.append((dist, s, e))

    # Group ties at the exact same minimum distance as ambiguous, otherwise greedily
    # match closest pairs deterministically.
    candidates.sort(key=lambda item: (item[0], item[1].as_posix(), item[2].as_posix()))
    used_src: set[Path] = set()
    used_exp: set[Path] = set()
    pairs: list[Pair] = []

    for dist, s, e in candidates:
        if s in used_src or e in used_exp:
            continue
        tied_exps = [
            e2 for d2, s2, e2 in candidates if s2 == s and d2 == dist and e2 not in used_exp
        ]
        tied_srcs = [
            s2 for d2, s2, e2 in candidates if e2 == e and d2 == dist and s2 not in used_src
        ]
        if len(tied_exps) > 1 or len(tied_srcs) > 1:
            amb_srcs = tuple(sorted(set(tied_srcs) | {s}))
            amb_exps = tuple(sorted(set(tied_exps) | {e}))
            label = f"{stem_key(amb_srcs[0])}~{stem_key(amb_exps[0])}"
            pairs.append(
                Pair(label, amb_srcs, amb_exps, match_method="dhash", dhash_distance=dist)
            )
            used_src.update(amb_srcs)
            used_exp.update(amb_exps)
            continue
        label = (
            stem_key(s)
            if stem_key(s) == stem_key(e)
            else f"{stem_key(s)}~{stem_key(e)}"
        )
        pairs.append(Pair(label, (s,), (e,), match_method="dhash", dhash_distance=dist))
        used_src.add(s)
        used_exp.add(e)

    for s in sorted(p for p in sources if p not in used_src):
        pairs.append(Pair(stem_key(s), (s,), (), match_method="dhash"))
    for e in sorted(p for p in exports if p not in used_exp):
        pairs.append(Pair(stem_key(e), (), (e,), match_method="dhash"))
    return sorted(pairs, key=lambda p: p.stem)


def _keyfuncs(match: str, source_root: Path, export_root: Path) -> tuple[Matcher, Matcher]:
    if match == "relpath":
        return relpath_key(source_root), relpath_key(export_root)
    if match == "stem":
        return stem_key, stem_key
    raise ValueError(f"unknown match mode: {match!r}")


@dataclass(frozen=True)
class Diff:
    stem: str
    verdict: str
    source: FileReport | None
    export: FileReport | None
    extra_exports: tuple[FileReport, ...] = ()
    extra_sources: tuple[FileReport, ...] = ()
    match_method: str = "stem"
    dhash_distance: int | None = None


def diff_pair(pair: Pair, reports: dict[Path, FileReport]) -> list[Diff]:
    """One :class:`Diff` per pair, or several for an ambiguous stem."""
    if pair.unpaired_source:
        return [
            Diff(
                pair.stem,
                UNPAIRED_SOURCE,
                reports[pair.sources[0]],
                None,
                match_method=pair.match_method,
            )
        ]
    if pair.unpaired_export:
        return [
            Diff(
                pair.stem,
                UNPAIRED_EXPORT,
                None,
                reports[pair.exports[0]],
                match_method=pair.match_method,
            )
        ]
    if pair.ambiguous:
        sources = tuple(reports[p] for p in pair.sources)
        exports = tuple(reports[p] for p in pair.exports)
        return [
            Diff(
                pair.stem,
                AMBIGUOUS,
                sources[0],
                exports[0],
                exports[1:],
                sources[1:],
                match_method=pair.match_method,
                dhash_distance=pair.dhash_distance,
            )
        ]
    source = reports[pair.sources[0]]
    export = reports[pair.exports[0]]
    return [
        Diff(
            pair.stem,
            verdict(source, export),
            source,
            export,
            match_method=pair.match_method,
            dhash_distance=pair.dhash_distance,
        )
    ]


def verdict(source: FileReport, export: FileReport) -> str:
    """Classify one (source, export) pair per the states each file already carries.

    DEGRADED is reserved for a source that never had a gain map ending up with
    an export stuck in ORPHANED: since ORPHANED means the container carries
    plumbing for a gain map (an MPF secondary) with no working pointer to it,
    that plumbing is a flavour the source did not have, appearing broken. When
    the source did carry a gain map, ORPHANED and STRIPPED keep their plain
    meaning regardless of any extension change across the pair -- an HDR HEIC
    exported to a plain JPEG with no gain map at all is STRIPPED, not DEGRADED.
    """
    if source.state == detect.ERROR or export.state == detect.ERROR:
        return ERROR

    src_has, exp_has = source.has_gain_map, export.has_gain_map

    if src_has and exp_has:
        return OK
    if export.state == detect.ORPHANED:
        return ORPHANED if src_has else DEGRADED
    if src_has:
        return STRIPPED
    if exp_has:
        return ADDED
    return SDR_BOTH
