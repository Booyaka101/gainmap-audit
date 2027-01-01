# Changelog

All notable changes to this project are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project uses [Semantic Versioning](https://semver.org/).

## [1.1.0] - 2027-01-01

### Fixed
- `detect::rule_iso_jpeg` now verifies a located secondary gain-map image
  (non-thumbnail MPF entry with non-zero size, or appended JPEG secondary)
  before firing `iso-jpeg`, classifying stripped ISO 21496-1 APP2 remnants
  (both full `:-1` and pre-final prefix) as `orphaned`.
- `detect::rule_iso_heif` now requires `iref dimg` to reference at least two
  distinct item IDs present in `iinf` (with non-empty, non-zero-length `iloc`
  extents when present, and an `idat` box for `construction_method = 1`),
  classifying unlinked or payload-less `tmap` items as `orphaned`.
- Tightened `isobmff::is_isobmff` and container dispatch in `detect.rs` to
  require a still-image `ftyp` brand (`heic`, `heix`, `hevc`, `hevx`, `mif1`,
  `msf1`, `avif`, `avis`, `heim`, `heis`, `tmap`) so MP4, MOV, M4A, and CR3
  containers report unsupported instead of SDR HEIF.
- Changed `isobmff::MetaBox::references_from` to collect all matching `iref`
  sub-boxes with `.filter()` and `.flat_map()` instead of stopping at the first.
- Changed `graft::slice_jpeg_images` to return `Result<Vec<&'a [u8]>, GraftError>`
  and compute each slice end from the next smallest offset strictly greater
  than `start` with explicit bounds checks, preventing panics on out-of-order
  or duplicate MPF offsets.
- Fixed `graft::append_ipma_entry` to upgrade `ipma` v0 boxes to v1 (rewriting
  existing 2-byte item IDs as 4-byte `u32`s while preserving `flags`, including
  `flags & 1 != 0` 2-byte property associations and essential bits) when
  `item_id > 0xFFFF`.
- Switched `tmap_id` and `grpl` `group_id` allocation to checked `u32`
  arithmetic (`checked_add(1)`) while avoiding collisions with existing `grpl`
  entity group IDs and returning `GraftError` on `u32::MAX` overflow.
- Updated `graft::patch_xmp_gainmap_length` to resolve arbitrary namespace
  prefixes bound to `http://ns.google.com/photos/1.0/container/item/` and
  replace all matching gain-map length attributes.
- Updated `cli::run_diff` to check `orientation_mismatch` across
  `extra_sources` and `extra_exports` as well as `source` and `export` when
  `--fail-on orientation-mismatch` is set.

### Added
- Optional `headroom_stops` and `gain_map_metadata` fields (source, base and
  alternate headroom, and per-channel min/max/gamma/offsets) in `check --json`,
  parsed from ISO 21496-1 APP2, ISO `tmap`, `hdrgm` XMP, Apple XMP, or Apple
  MakerNote metadata when present.
- `orientation_mismatch` and `ultrahdr` columns in `check`/`scan` CSV output,
  and `match_method` and `dhash_distance` columns in `diff` CSV output.

## [1.0.2] - 2026-12-27

### Fixed
- Bounded `dhash::decode_jpeg_dc_grid` allocation by rejecting out-of-spec SOF
  sampling factors (`h > 4` or `v > 4`, ITU-T T.81) and checking `grid_w * grid_h`
  with checked multiplication.
- Enforced an aggregate `MAX_EXTENDED_XMP` (16 MiB) allocation budget and
  `MAX_EXTENDED_XMP_GUIDS = 8` cap across distinct GUIDs in
  `jpeg::reassemble_extended`.
- Rejected truncated `ftyp` boxes shorter than 8 bytes in
  `graft::rebuild_ftyp_with_tmap`, checked `entry_count` (`u32`) and property
  count (`u8`) overflows in `graft::append_ipma_entry`, used `saturating_add` in
  `graft::shift_iloc_offsets`, and GCD-reduced the `shift > 62` fallback in
  `graft::float_to_rational`.
- Guarded `offset + size` in `isobmff::looks_like_box` and `pos + size` in
  `iter_boxes`, `parse_iinf`, and `parse_iref` with checked arithmetic.

## [1.0.1] - 2026-12-26

### Changed
- Aligned Rust MSRV metadata and documentation to `1.85` across `Cargo.toml`
  (`rust-version`), `README.md`, and `.github/readme-spec.json` (#8).

## [1.0.0] - 2026-12-26

### Changed
- Replaced the Python package (`src/gainmap_audit/`) and `pyproject.toml` with a
  pure Rust crate (`edition = "2021"`, MSRV `1.82`, MIT) building the standalone
  `gmaudit` native binary (`2,967,040 B` stripped LTO on Windows). PyPI stays
  frozen at `0.2.0`.
- Added cross-platform `release.yml` building and smoke-testing `gmaudit.exe`,
  `gmaudit-linux-x86_64`, and `gmaudit-macos-aarch64` with `SHA256SUMS.txt`.
- Updated `ci.yml` to run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  and `cargo test --locked` on Ubuntu, macOS, and Windows.
- Updated `lab/audit.py` to invoke the compiled `gmaudit` binary.
- Replaced Python unit test files with unit tests across `src/*.rs` and
  `tests/cli_integration.rs` while keeping the committed binary corpus in
  `tests/corpus/`.

### Fixed
- Fixed empty directory scan summary formatting (`0 files` instead of `0 filess`).

### Verified
- All three `gmaudit graft` binary outputs (`apple_iso.jpg`, `apple_iso.heic`,
  `paris_iso.jpg`) match the Python `0.2.0` baseline byte for byte.
- JSON, table, and CSV outputs match the Python `0.2.0` baseline across `scan`,
  `check`, `diff` (`stem`, `relpath`, `dhash`, `auto`), and `graft` (only
  Windows separator echo, OS error text, clap usage preamble, and version string
  differ).

## [0.2.0] - 2026-12-21

### Added
- Opt-in `gmaudit graft INPUT -o OUTPUT [--overwrite] [--json]` subcommand to
  losslessly bridge Apple HDR (`HDRGainMap` XMP and Apple MakerNote tags
  `0x0021`/`0x0030`) and Adobe/Google `hdrgm` XMP gain-map metadata into
  standards-compliant ISO/IEC 21496-1 APP2 (JPEG) and `tmap` + `idat`/`iloc`/`altr`
  (HEIF/AVIF ISOBMFF) containers without re-encoding the primary SDR image or
  gain-map bitstreams.
- Hard safety gates on every `graft` output: atomic temporary-file write (never
  modifies the source in place), exact primary image bitstream / `mdat` and
  `iloc` item SHA-256 invariance verification, and self-verification through
  `detect.classify()` confirming ISO 21496-1 compliance before replacing the
  target path.
- Pure-stdlib 64-bit perceptual `dHash` fallback pairing (`dhash.py`) decoding
  embedded EXIF IFD1 JPEG thumbnails (for JPEG, HEIC, and AVIF) and baseline
  JPEG DCT-DC luma grids with EXIF/ISOBMFF orientation normalization.
- `gmaudit diff --match auto` (cascading filename stem -> EXIF capture
  timestamp -> perceptual `dHash` fallback), `--match dhash`, and
  `--dhash-threshold N` (default `10`).
- Primary-vs-gain-map orientation consistency checks in `detect.classify()`
  catching EXIF `Orientation` disagreements, ISOBMFF `irot`/`imir`
  disagreements, and transposed coded dimensions (`SOF`/`ispe`), exposed via
  `orientation_mismatch` and `--fail-on orientation-mismatch`.

### Fixed
- `pairing.build_pairs` with `--match relpath` now passes both path and root to
  the relative-path matcher cleanly.

## [0.1.2] - 2026-09-22

### Fixed
- A JPEG whose primary XMP declares `hdrgm:Version` was reported as `ultrahdr`
  even when the file no longer held a gain map. Pillow, and anything else that
  re-encodes the primary while carrying the XMP across, produces exactly that
  file, so `gmaudit diff` reported those round trips as clean. The Ultra HDR
  rule now needs a payload it can point at, and reports `orphaned` when the
  metadata names a gain map nothing in the file holds. Found by running the
  round trip through real image libraries; libultrahdr's own decoder disagreed
  with `gmaudit` on seven of eight real exports before the fix and none after.
- An MPF entry whose bytes are gone no longer counts as a located gain map. A
  file truncated after its primary image kept its MPF index and still reported
  `ultrahdr` with an offset past the end of the file.
- An MPF secondary that MPF labels a thumbnail is no longer accepted as the
  payload an `hdrgm:Version` claim refers to.

### Changed
- `--verify-with-ultrahdr` uses `ultrahdr_app`'s probe mode (`-P`), which reads
  the gain map metadata without decoding and writes nothing at all. Builds older
  than libultrahdr 1.5.0 have no `-P` and report it by name, so those fall back
  to the full decode in a scratch directory as before.
- `gain_map.source` names what located the payload: `mpf`, `appended`, or those
  prefixed `gcontainer+` when the XMP container directory described it too. The
  bare `gcontainer` source is gone, since a container entry on its own never
  located anything.

### Added
- `lab/`, a real-file test environment: around fifty samples from libavif,
  Awesome-Gain-Maps and libultrahdr, round tripped through Pillow, OpenCV and
  ffmpeg, plus fresh files encoded by `ultrahdr_app`, all audited and
  cross-checked against libultrahdr. Not run by CI, and excluded from the sdist.

## [0.1.1] - 2026-09-22

### Fixed
- `--verify-with-uhdrtool` invoked `uhdrtool detect -in FILE`, a binary and
  subcommand that do not exist. libultrahdr ships `ultrahdr_app`, which takes
  `-m 1 -j FILE`, reports on stderr, and exits non-zero when there is no gain
  map. The option is now `--verify-with-ultrahdr` and speaks that interface.
  Verified against a locally built `ultrahdr_app`; the JSON field is now
  `ultrahdr` rather than `uhdrtool`.
- Cross-verification decodes in a temporary directory. `ultrahdr_app` writes
  the decoded frame to `outrgb.raw` in its working directory, so verifying a
  photo folder in place would have dropped a raw dump next to the photos.

### Added
- `.gitattributes` normalising text to LF and pinning the image corpus binary,
  so a Windows clone cannot alter the bytes the parsers are tested against.

### Changed
- `PROGRESS.md`, an internal build log, is excluded from the sdist. Tests and
  the corpus still ship, so the suite is runnable from a source release.

## [0.1.0] - 2026-09-22

Initial release.

### Added
- `gmaudit check` / `scan` / `diff` CLI subcommands with `--json`, `--csv`,
  `--fail-on`, and `--verify-with-uhdrtool` options.
- Detection of four HDR gain map flavours: Adobe/Google Ultra HDR
  (`ultrahdr`), ISO/IEC TS 21496-1 in JPEG (`iso-jpeg`) and in HEIF/AVIF
  (`iso-heif`), and Apple's auxiliary gain map (`apple-aux`).
- `orphaned` state for files whose MPF/HEIF plumbing still references a
  gain map that nothing points a viewer at.
- Filename-based pairing (`stem` or `relpath`) for auditing a source tree
  against its exports.
- Dependency-free, stdlib-only implementation; read-only, never modifies
  the files it inspects.
