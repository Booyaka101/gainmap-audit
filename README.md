<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/banner-light.svg" />
    <img alt="gainmap-audit" src=".github/assets/banner-dark.svg" width="100%" />
  </picture>
</p>

<p align="center">
  <a href="https://github.com/Booyaka101/gainmap-audit/releases/latest"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-1-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-1-light.svg" />
    <img alt="Download binary" src=".github/assets/btn-1-dark.svg" height="34" />
  </picture></a>&nbsp;&nbsp;
  <a href="https://github.com/Booyaka101/gainmap-audit/releases/tag/v1.1.0"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-2-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-2-light.svg" />
    <img alt="Release v1.1.0" src=".github/assets/btn-2-dark.svg" height="34" />
  </picture></a>&nbsp;&nbsp;
  <a href="https://github.com/Booyaka101/gainmap-audit/tree/main/src"><picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/btn-3-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/btn-3-light.svg" />
    <img alt="View Source" src=".github/assets/btn-3-dark.svg" height="34" />
  </picture></a>
</p>

<p align="center">
  <a href="https://github.com/Booyaka101/gainmap-audit/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/Booyaka101/gainmap-audit/ci.yml?branch=main&amp;style=flat-square&amp;label=CI&amp;labelColor=181816&amp;color=1f6f4a" /></a>
  <a href="https://github.com/Booyaka101/gainmap-audit/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/Booyaka101/gainmap-audit?style=flat-square&amp;label=Release&amp;labelColor=181816&amp;color=c24d2c" /></a>
  <a href="https://github.com/Booyaka101/gainmap-audit"><img alt="Rust 1.85+" src="https://img.shields.io/badge/Rust-1.85%2B-5c5a54?style=flat-square&amp;labelColor=181816" /></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/Booyaka101/gainmap-audit?style=flat-square&amp;label=License&amp;labelColor=181816&amp;color=5c5a54" /></a>
  <a href="https://github.com/sponsors/Booyaka101"><img alt="Sponsors" src="https://img.shields.io/github/sponsors/Booyaka101?style=flat-square&amp;label=Sponsors&amp;labelColor=181816&amp;color=c24d2c" /></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a>&nbsp;&middot;&nbsp;<a href="#architecture">Architecture</a>&nbsp;&middot;&nbsp;<a href="#audit-snapshot">Audit Snapshot</a>&nbsp;&middot;&nbsp;<a href="#telemetry">Telemetry</a>&nbsp;&middot;&nbsp;<a href="#reference">Reference</a>&nbsp;&middot;&nbsp;<a href="#support">Support</a>
</p>

Find photos whose HDR gain map was lost in an editing round trip.

An HDR gain map is the extra metadata that lets a JPEG or HEIC render bright highlights on an HDR display while staying a normal SDR image everywhere else (Apple's "HDR photo" format, Google's Ultra HDR, and the ISO 21496-1 standard all work this way). Editors, resizers, and cloud photo libraries silently drop it: the photo still opens fine, it just renders flat everywhere from then on. `gmaudit` finds those photos before you notice months later that your library went dark.

**`gmaudit check`, `scan`, and `diff` never write to your images.** They open files read-only, parse container metadata, and report what they find. For lossless interoperability upgrades, the opt-in `gmaudit graft` subcommand bridges Apple HDR / Ultra HDR gain-map metadata into ISO 21496-1 APP2 (JPEG) or `tmap` (HEIF/AVIF) containers without re-encoding the primary SDR image or gain map bitstreams. Every `graft` write goes to a new output path atomically and is gated on exact primary bitstream SHA-256 invariance plus self-verification. If you need to rebuild a stripped gain map from pixels, that's a job for [libultrahdr](https://github.com/google/libultrahdr); `gmaudit` can shell out to its `ultrahdr_app` for cross-verification (`--verify-with-ultrahdr`) and only ever asks it to read, never to write a file.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/demo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/demo-light.svg" />
    <img alt="gainmap-audit terminal replay" src=".github/assets/demo-dark.svg" width="100%" />
  </picture>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg" />
  <img alt="" src=".github/assets/divider-dark.svg" width="100%" />
</picture>

## Quick Start

Download a native binary (`gmaudit.exe`, `gmaudit-linux-x86_64`, or `gmaudit-macos-aarch64`) from [GitHub Releases](https://github.com/Booyaka101/gainmap-audit/releases), or build from source with Rust 1.85+:

```sh
cargo build --release --locked
```

No runtime dependencies required. Legacy Python `0.2.0` stays frozen on [PyPI](https://pypi.org/project/gainmap-audit/) (`pip install gainmap-audit==0.2.0`), while `1.0.0+` ships as native Rust binaries.

### Detect stripped gain maps across a round trip

An iPhone photo with an Apple HDR gain map, exported through an editor that doesn't understand gain maps, comes back as a plain JPEG with the same name. Nothing in a file browser or thumbnail flags this:

```console
$ gmaudit diff photos/ export/
VERDICT   PAIR                           STATE
STRIPPED  IMG_0421.HEIC -> IMG_0421.jpg  apple-aux -> none
1 pair: 1 stripped
$ echo $?
1
```

`gmaudit` paired the files by name, classified each one, and flagged the loss. The same photo can also come back `iso-heif -> none` (Apple began shipping ISO 21496-1 gain maps in iOS 18). Either way, once the source carried a gain map and the export doesn't, `gmaudit` calls it `STRIPPED`. Add `-r` / `--recursive` to descend into subdirectories.

### Classify a single file or folder

```console
$ gmaudit check IMG_0421.HEIC
STATE      PATH             SIZE    RULES      ERROR
APPLE-AUX  IMG_0421.HEIC    238982  apple-aux
1 file: 1 apple-aux
```

```console
$ gmaudit scan tests/corpus -r
```

Hidden directories, `@eaDir`, `@__thumb`, `.thumbnails`, `$RECYCLE.BIN`, and sidecar files (`.xmp`, `.aae`) are skipped automatically.

### Losslessly graft Apple / Ultra HDR metadata to ISO 21496-1

```console
$ gmaudit graft IMG_0421.HEIC -o IMG_0421_iso.heic
$ gmaudit graft apple_photo.jpg -o apple_photo_iso.jpg --json
```

Writes a new ISO/IEC 21496-1 compliant file without re-encoding the primary SDR image or gain map bitstreams. For JPEG, it inserts ISO 21496-1 APP2 segments and updates MPF offsets (plus `Container:Directory` length when present). For HEIF/AVIF, it adds a `tmap` derived item referencing the original primary and gain map items, stores the ISO 21496-1 metadata in `idat`/`iloc`, and preserves existing `auxC` metadata for backwards compatibility. It never modifies the source in place, refuses to overwrite an existing `--output` unless `--overwrite` is passed, and atomically verifies primary bitstream / `mdat` SHA-256 invariance and `gmaudit` ISO 21496-1 detection before moving the output into place.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg" />
  <img alt="" src=".github/assets/divider-dark.svg" width="100%" />
</picture>

## Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/pipeline-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/pipeline-light.svg" />
    <img alt="gainmap-audit architecture pipeline" src=".github/assets/pipeline-dark.svg" width="100%" />
  </picture>
</p>

Four independent rules run against every file; each records its own evidence, and the highest-precedence rule that fired wins the reported state (`ultrahdr` > `iso-jpeg` > `iso-heif` > `apple-aux` > `orphaned`):

1. **`ultrahdr`**: `hdrgm:Version` in the primary image's XMP (Adobe/Google Ultra HDR), cross-referenced against `Container:Directory` and any MPF secondary image.
2. **`iso-jpeg`**: an APP2 segment identified by `urn:iso:std:iso:ts:21496:-1` (or the pre-final `urn:iso:std:iso:ts:21496` prefix) paired with a located secondary gain-map image (non-thumbnail MPF entry with non-zero size, or appended JPEG secondary). Without a secondary image, it reports `orphaned`.
3. **`iso-heif`**: a `tmap` derived item in the HEIF/AVIF `meta` box linked via `iref` `dimg` to two distinct items present in `iinf` (with non-empty, non-zero-length `iloc` extents when present). Unlinked or payload-less `tmap` items report `orphaned`.
4. **`apple-aux`**: an `auxC` box naming `urn:com:apple:photo:2020:aux:hdrgainmap` (HEIC), or an MPF secondary image whose own XMP carries `apdi:AuxiliaryImageType` or `HDRGainMap:HDRGainMapVersion` (JPEG). If the container can't be parsed at all, a byte-level scan for the same URN literal is used as a fallback (evidence rule `urn-scan`), so a file with an unusual box layout still gets flagged rather than silently reported clean.

Non-image ISOBMFF containers (such as MP4, MOV, M4A, or CR3 files whose `ftyp` brands lack a still-image brand like `heic`, `mif1`, or `avif`) report `state: error` as unsupported rather than SDR HEIF.

A fifth state, **`orphaned`**, is not a gain map flavour but a warning: the metadata and the payload no longer agree, so no viewer can render the file as HDR. It fires both ways round. The MPF index still lists a second image that looks like a gain map while nothing in the primary XMP points a viewer at it, or the primary XMP names a gain map that no image in the file actually holds.

That second case is what an editor produces when it re-encodes the primary and copies the XMP across, and it is why `gmaudit` will not call a file `ultrahdr` on the strength of an `hdrgm:Version` attribute alone. There has to be a payload it can point at: an MPF entry with a real image behind it, or an appended image found by scanning. An MPF entry whose bytes are gone is not enough, and neither is an entry MPF labels a thumbnail.

`--fail-on orphaned` is on by default because a file in this state has lost its HDR rendering just as surely as one that was stripped outright. `gmaudit` never crashes on a bad file: truncated, zero-byte, unreadable, or non-image files are reported with `state: error` and a reason, not a traceback.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg" />
  <img alt="" src=".github/assets/divider-dark.svg" width="100%" />
</picture>

## Audit Snapshot

Lossy round trips drop or break gain maps silently; `diff` flags the break and `graft` upgrades interoperable metadata while proving bitstream invariance:

```diff
- STRIPPED  IMG_0421.HEIC -> IMG_0421.jpg  apple-aux -> none
- ORPHANED  export_pil.jpg                 hdrgm XMP present, MPF payload missing
+ GRAFTED   IMG_0421.HEIC -> IMG_0421_iso.heic  apple-aux -> iso-heif (tmap)
+ VERIFIED  primary sha256 & mdat sha256 unchanged (ISO/IEC 21496-1)
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg" />
  <img alt="" src=".github/assets/divider-dark.svg" width="100%" />
</picture>

## Telemetry

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/metrics-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/metrics-light.svg" />
    <img alt="gainmap-audit measured telemetry" src=".github/assets/metrics-dark.svg" width="100%" />
  </picture>
</p>

CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --locked` across Ubuntu, macOS, and Windows. The local real-file lab in [`lab/`](lab/README.md) audits 102 camera, encoder, and editor round-trip files and cross-checks verdicts against `ultrahdr_app`.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/divider-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/divider-light.svg" />
  <img alt="" src=".github/assets/divider-dark.svg" width="100%" />
</picture>

## Reference

<details>
<summary><strong>Diff verdicts and pairing modes</strong></summary>

`gmaudit diff` pairs files by filename stem, case-insensitively, so an extension change across the round trip (`.HEIC` in, `.jpg` out) still matches.

`--match` modes:

- `stem` (default): case-insensitive filename stem.
- `relpath`: path relative to each root, if your export keeps the folder structure.
- `auto`: filename stem first, then EXIF capture timestamp fallback, then pure-stdlib thumbnail / JPEG DCT-DC perceptual `dHash` fallback when filenames and EXIF timestamps diverge.
- `dhash`: perceptual `dHash` pairing directly (tune with `--dhash-threshold N`, default `10`).

Each pair gets one of:

| Verdict | Meaning |
|---|---|
| `OK` | both sides carry a gain map |
| `STRIPPED` | source had one, export doesn't |
| `ORPHANED` | source had one, export has broken/unreachable gain map plumbing |
| `DEGRADED` | source never had one, export ended up with broken gain map plumbing anyway |
| `ADDED` | export gained a gain map the source didn't have |
| `SDR-BOTH` | neither side has one |
| `UNPAIRED-SOURCE` | no matching export found |
| `UNPAIRED-EXPORT` | no matching source found |
| `AMBIGUOUS` | more than one file on either side shares the same pairing key |
| `ERROR` | one side couldn't be read/parsed |

</details>

<details>
<summary><strong>CLI options, exit codes, and sample outputs</strong></summary>

Global options:

- `--json`: emit JSON instead of the table (`diff` emits `{"pairs": [...]}`).
- `--csv PATH`: also write results as CSV to `PATH` (`check`/`scan` include `orientation_mismatch` and `ultrahdr`; `diff` includes `match_method` and `dhash_distance`).
- `--fail-on LIST`: comma-separated states/verdicts that make the process exit 1. Default: `stripped,orphaned`. Also accepts `orientation-mismatch` to fail when a gain map's EXIF `Orientation`, ISOBMFF `irot`/`imir`, or coded aspect axis disagrees with the primary image.
- `--verify-with-ultrahdr [PATH]`: ask libultrahdr's `ultrahdr_app` about every JPEG and record its answer alongside our own, with a warning on stderr wherever the two disagree. Looks up `ultrahdr_app` on `PATH` if no argument is given. Reported as `decoded`, `no-gainmap`, or `undecodable: <reason>` for a file it recognises but refuses to read, such as a gain map whose XMP is missing `hdrgm:GainMapMax`. Uses probe mode (`-m 1 -j FILE -P`), which reads the gain map metadata and writes nothing. libultrahdr before 1.5.0 has no `-P` and says so by name, so those builds get the full decode instead, in a scratch directory because that dumps a raw frame into its working directory.

Exit codes:

- `0`: ran clean, nothing matched `--fail-on`.
- `1`: at least one file/pair matched `--fail-on`, or one couldn't be read/parsed at all.
- `2`: usage error: bad flags, missing directory, unreadable arguments.

Sample `gmaudit check --json` output:

```json
{
  "files": [
    {
      "path": "IMG_0421.HEIC",
      "state": "apple-aux",
      "container": "isobmff",
      "size": 238982,
      "rules_fired": ["apple-aux"],
      "evidence": [
        {"rule": "ftyp", "detail": "brands heic, mif1, MiHE, miaf, MiHB", "offset": 0},
        {
          "rule": "apple-aux",
          "detail": "ipma links item 10 to auxC aux_type urn:com:apple:photo:2020:aux:hdrgainmap; iref auxl -> base item 7",
          "offset": 36
        }
      ],
      "gain_map": {"source": "auxc-item", "offset": null, "length": null, "mime": "", "item_id": 10},
      "error": null,
      "headroom_stops": 2.182001,
      "gain_map_metadata": {
        "source": "apple-makernote",
        "base_hdr_headroom": 0.0,
        "alternate_hdr_headroom": 2.182001,
        "channels": [
          {"gain_map_min": 0.0, "gain_map_max": 2.182001, "gamma": 1.0, "base_offset": 0.0, "alternate_offset": 0.0}
        ]
      }
    }
  ]
}
```

Sample `gmaudit scan tests/corpus` output:

```console
$ gmaudit scan tests/corpus
STATE      PATH                                                   SIZE    RULES      ERROR
APPLE-AUX  tests\corpus\apple_gainmap_new.jpg                     50824   apple-aux
APPLE-AUX  tests\corpus\apple_hdr_sample.heic                     238982  apple-aux
NONE       tests\corpus\circle_auxl_two_targets.avif              986     -
NONE       tests\corpus\circle_custom_properties.avif             1065    -
ISO-HEIF   tests\corpus\color_grid_gainmap_different_grid.avif    3101    iso-heif
NONE       tests\corpus\colors-animated-8bpc-depth-exif-xmp.avif  7506    -
NONE       tests\corpus\colors_sdr_srgb.avif                      18845   -
ULTRAHDR   tests\corpus\paris_exif_xmp_gainmap_bigendian.jpg      47579   ultrahdr
NONE       tests\corpus\paris_xmp_trailing_null.jpg               6862    -
NONE       tests\corpus\sample_srgb.jpg                           154458  -
ISO-HEIF   tests\corpus\seine_sdr_gainmap_notmapbrand.avif        129769  iso-heif
ISO-JPEG   tests\corpus\small_uhdr.jpg                            39385   iso-jpeg
12 files: 6 none, 2 apple-aux, 2 iso-heif, 1 ultrahdr, 1 iso-jpeg
```

</details>

<details>
<summary><strong>Testing and lab environment</strong></summary>

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

The integration suite in `tests/cli_integration.rs` classifies the committed corpus of real sample files (`tests/corpus/`, sourced and licensed per [`tests/corpus/SOURCES.md`](tests/corpus/SOURCES.md)), checks real alpha and depth auxiliary items against false positives, verifies `orphaned` detection on stripped Ultra HDR bytes, round-trips `graft` on JPEG/HEIC/Ultra HDR with hardlink refusal and invariance verification, and validates the `--verify-with-ultrahdr` stub contract.

`lab/` is a larger environment that CI does not run: it fetches around fifty real files from libavif, Awesome-Gain-Maps and libultrahdr, pushes them through Pillow, OpenCV and ffmpeg, encodes fresh ones with `ultrahdr_app`, then audits the lot and cross-checks every verdict against libultrahdr's own decoder. See [`lab/README.md`](lab/README.md). It needs network access and third-party encoders, which is why it is kept out of `tests/`.

</details>

<details>
<summary><strong>Limitations</strong></summary>

- Detects the four gain map flavours in current use. A future or proprietary flavour with none of these markers reports `none`, correctly meaning "no gain map found," not "verified absent by inspecting pixels."
- Pure-stdlib perceptual `dHash` pairing decodes baseline JPEG DCT-DC grids and embedded EXIF IFD1 thumbnails (in JPEG, HEIC, and AVIF). Progressive JPEGs or HEIC/AVIF files without an embedded JPEG thumbnail fall back to filename or EXIF timestamp pairing.
- `--verify-with-ultrahdr` only checks JPEGs, since that's what `ultrahdr_app` reads. It also needs a built `ultrahdr_app`, which libultrahdr does not ship as a release binary, so you have to build it yourself.

</details>

## Support

If gainmap-audit saves you from losing HDR gain maps in an edit round trip, you can support maintenance via [GitHub Sponsors](https://github.com/sponsors/Booyaka101).

Licensed under the [MIT License](LICENSE). Copyright Christo Bosch.
