# DcpDoctor

[![CI](https://github.com/PostPerfection/dcpdoctor/actions/workflows/ci.yml/badge.svg)](https://github.com/PostPerfection/dcpdoctor/actions/workflows/ci.yml)

[Documentation](https://postperfection.github.io/dcpdoctor/)

Current release: `v1.5.0`.

A comprehensive, professional-grade DCP (Digital Cinema Package) validator, analyzer, and diagnostic tool. Written in Rust.

DcpDoctor validates DCPs against SMPTE ST 429/ST 2067, Interop, and BV2.1 standards with the depth and precision required for theatrical distribution.

## Features

### Core Validation
- **Structure validation**: ASSETMAP, PKL, CPL parsing with full cross-referencing
- **Hash verification**: SHA-1 integrity checking for all assets
- **XML digital signatures**: enveloped signature verification plus embedded X.509 chain linkage and expiry checks. An encrypted package with an unsigned CPL or PKL errors (`dcp_not_signed`), an unsigned unencrypted one warns (`unencrypted_dcp_not_signed`)
- **Schema validation:** Well-formedness checks for every package XML file, with full XSD validation when schemas are supplied
- **Duplicate detection**: Identifies duplicate asset IDs across packages
- **Explicit skipped checks**: A check that cannot run reports `check_skipped` with the reason instead of looking like a clean result

### Standards Compliance
- **SMPTE ST 429**: SMPTE ST 429 checks
- **Interop**: Legacy Interop DCP support
- **BV2.1 (Bv2.1)**: SMPTE Best Practices for theatrical distribution:
  - ASSETMAP.xml naming enforcement
  - PKL .xml extension check
  - ContentVersion element requirement
  - ExtensionMetadata presence
  - MainMarkers in first reel
  - Approved EditRate validation (24/25/30/48/60 fps)
- **ISDCF Naming**: Content title naming convention validation

### Picture Validation
- **J2K bitrate analysis**: Per-frame bitrate scan of AS-DCP and AS-02 essence (default, `--no-mxf` skips). For a DCP the validate note reports the peak frame bitrate when it exceeds the DCI limit or comes within 5 percent of it. For an IMP it reports the peak and average. `frame-qc` on a directory of J2K frames prints min, max and average
- **DCI bitrate limit**: 250 Mbps at every resolution. IMF has no such limit, so an IMP's measured peak is reported as an info note
- **4K frame rate (ST 429-2 Table 1)**: 4K picture essence must run at 24/1, 25/1 or 30/1 (default, `--no-mxf` skips)
- **Deep J2K codestream**: Profile (RSIZ), decomposition levels, code-block sizes, wavelet type, component validation
- **Codestream forensics** (default, `--no-deep-j2k` or `--no-mxf` skips): one pass over every frame reports the track's codestream parameters, the fattest frame against the DCI per-frame byte cap, and any parameter that changes partway through (`j2k_parameters_vary`). It is also a section in `qc-report`. An IMP's AS-02 picture tracks are scanned the same way, minus the cinema-profile checks and the DCI cap, which IMF has no equivalent of
- **IMF App 2E picture checks**: Confirms every MainImage track uses an IMF JPEG 2000 profile, carries the matching picture coding label, matches the descriptor's pixel layout to the codestream component count and depth, and declares its color primaries and transfer characteristic
- **4K/2K detection**: Resolution and aspect ratio verification
- **Large MXF handling**: Partition validation reads the header, Random Index Pack, and a bounded tail window instead of loading a feature-length track file into memory

### Sound Validation
- **Audio level analysis**: `auto-qc` reports a channel's peak in dBFS when it clips
- **Clipping detection**: Flags audio near 0 dBFS
- **Silence detection**: Warns on channels below -80 dBFS
- **Channel count**: Validates channel configuration
- **MainSoundConfiguration (ST 429-16)**: Presence, the `<soundfield>/<channels>` grammar of section 4.4.2.10 (each channel `-` or one to six alphanumerics), and channel count matched against the sound MXF (flags garbage like `None`). A well-formed label outside the ST 428-12 and ISDCF set warns rather than failing the package
- **Sound channel labels**: the track's MCA labels against the CPL's MainSoundConfiguration, labels off the ISDCF Doc 4 channel order (HI on 7, VI-N on 8, Lc and Rc on 9 and 10, Lrs and Rrs on 11 and 12), and sound on a channel with no label. The last one reads the whole sound track, and `--no-deep-j2k` skips it
- **Quantization / block align**: 24-bit PCM and block-align check (default, `--no-mxf` skips)
- **MCA labeling**: Multi-Channel Audio label presence check
- **Audio sync drift**: Detects picture/sound duration mismatches per reel

### Subtitle & Caption Validation
- **SMPTE ST 429-5** timed text support
- **Timing validation**: TimeIn/TimeOut ordering and overlap detection
- **First-event timing (Bv2.1)**: Warns when the first reel's first subtitle starts under 4s in; ignores empty placeholder assets (avoids DCP-o-matic bug #2757)
- **Line count & length (Bv2.1)**: More than 3 lines at once, and subtitle lines over 52 (recommended) / 79 (max) characters, warn; closed-caption lines over 32 characters error. Character counts are unicode scalar values, not bytes
- **Track length (Bv2.1)**: Errors when a subtitle or closed caption track in a SMPTE reel does not last as long as the picture
- **Duration & spacing (Bv2.1)**: Warns on timed-text events shorter than 15 frames or gaps under 2 frames
- **Closed-caption character set**: Info note lists characters outside the ISDCF Doc 9 set (ISO 8859-1 plus U+266A)
- **Required element checks**: ReelNumber, Language, LoadFont
- **SubtitleID presence**: Unique identifier validation

### Encryption & Security
- **Encrypted content detection**: Identifies encrypted MXF assets
- **KDM validation**: Parse and validate Key Delivery Messages:
  - Validity period checking (expired / not-yet-valid)
  - CPL reference cross-validation against DCP
  - Content title extraction
- **Encrypted essence checks**: With `--kdm` and `--recipient-key` the essence checks decrypt and run, on a DCP's AS-DCP essence and an IMP's AS-02 track files alike. Without a key that covers a track, the checks that cannot run say so rather than passing quietly

### Dolby Atmos
- **IAB detection**: Identifies Immersive Audio Bitstream essence from the MXF essence type, read through asdcplib. The IAB descriptor carries no object count, and the note says so. A Dolby Atmos track reports the object count its own descriptor declares
- **IAB bitstream checks**: Every frame of a DCP Atmos track is checked against ST 2098-2, ST 429-18 and RDD 57 IAB Application Profile 1, and every frame of an IMP's IAB track against ST 2098-2 and ST 2067-201. Each finding is one `iab_constraint_violation` error or warning with its clause, its occurrence count, the number of frames it occurs in and the first of them. An `iab_stream_summary` gives the frame count, format, MaxRendered, the largest bed, object and frame sizes and the state of each constraint set. A frame that does not parse is an `iab_parse_error`. An encrypted Atmos track is checked with `--kdm` and `--recipient-key`. `--no-mxf` skips the checks

### Reel & Structure Analysis
- **Reel continuity**: Validates sequential entry points across reels
- **Stereo 3D**: Checks left/right eye consistency
- **Marker validation**: FFOC, LFOC, FFMC, LFMC presence (strict mode), plus FFOC=1 / LFOC=(reel duration - 1) offset checks per reel
- **Cross-reference integrity**: All PKL/CPL asset references resolve
- **Supplemental DCP**: Notes that a CPL looks supplemental when it carries `<OPL>`, `<OriginalPackagingList` or `<OriginalFileName`. Pass `--ov` to resolve its references against the OV
- **CPL metadata**: ContentTitleText/IssueDate, and SMPTE ContentVersion
- **Package hygiene**: Flags unreferenced and zero-byte files in the package dir

### Advanced Tools
- **DCP comparison/diff**: Side-by-side structural comparison of two DCPs
- **Checksum verification**: Verify all PKL asset hashes and sizes (DCP or IMF)
- **MXF essence extraction**: Extract video/audio tracks from MXF containers
- **Automated QC**: Detect black frames, freeze frames, audio silence, and audio clipping
- **IMP validation:** Route ST 2067 IMF packages to native checks and Netflix Photon without running IMF tools on DCPs
- **Schema validation**: XML schema validation against the vendored SMPTE ST 428-7, ST 429 and ST 430 XSDs and the Interop XSDs
- **IMF compliance**: Checks picture resolution and frame rate against per-platform limits (Netflix, Disney, Amazon, Apple, Cinema 2K and 4K, Broadcast HD and UHD)
- **Frame-level QC**: Per-frame J2K bitrate analysis with over/under-budget detection
- **QC reports**: HTML/PDF QC reports with package and track summary, plus per-track EBU R128 loudness
- **Loudness measurement**: EBU R128 (ITU-R BS.1770) and ISO 21727 Leq(m) measurement, plus normalization to a target, -23 LUFS by default
- **AV sync detection**: Audio/video sync drift detection and measurement
- **HDR validation**: HDR10, HLG, Dolby Vision metadata validation
- **Frame comparison**: Frame-by-frame PSNR/SSIM/VMAF comparison between IMPs or files
- **IMP info**: Display IMP package structure, tracks, and metadata
- **Theater compatibility profiles**: Pre-built profiles for major server vendors:
  - Dolby IMS3000, IMS2000, Cinema (Premium)
  - Barco SP4K, SP2K
  - Christie CP4440-RGB, CP2230
  - GDC SX-4000, SR-1000
  - IMAX Digital
  - NEC NC3541L
- **Automated fix suggestions**: Actionable remediation advice for common issues
- **SVG timeline visualization**: Visual reel structure diagram with timecodes
- **Manifest comparison**: Validate DCP against a reference manifest JSON
- **Content fingerprinting**: Perceptual picture hash to compare two packages (`diff --fingerprint`)
- **Batch processing**: Multi-DCP validation with summary table

### Output & Integration
- **Text/JSON/HTML reports**: Multiple output formats
- **REST API**: HTTP server mode (POST /validate, GET /health)
- **Directory watch**: Auto-validates new DCPs as they appear
- **Exit codes**: Machine-parseable pass/fail status

## Installation

### Pre-built binaries (recommended)

Download from the [GitHub Releases](https://github.com/PostPerfection/dcpdoctor/releases/latest) page:

| Platform | CLI | Desktop GUI |
|----------|-----|-------------|
| **Linux** (x86_64) | `dcpdoctor-linux-x86_64.tar.gz` | `.deb`, `.AppImage` |
| **macOS** (Apple Silicon) | `dcpdoctor-macos-aarch64.tar.gz` | `.dmg` |
| **Windows** (x86_64) | `dcpdoctor-windows-x86_64.zip` | `.msi` |

The Windows zip carries the DLLs the exe loads, the vcpkg libraries and the VC++ runtime. The Linux and macOS binaries link OpenSSL and Xerces-C dynamically, so both have to be installed (on macOS, `brew install openssl@3 xerces-c`). Extract and run.

Every package ships the XSDs from `schemas/`. XSD validation also needs `xmllint` on `PATH`, which no package bundles: install `libxml2-utils` on Debian and Ubuntu, macOS has it built in. Without it a validate reports `schema_validation_skipped`.

### Install from source

The build needs Rust 1.89+, CMake, a C++ compiler, and OpenSSL development files. Clone with `--recurse-submodules`, because `rust/Cargo.toml` builds postkit from `extern/postkit`. The following tools are runtime dependencies, invoked when the relevant checks run:

- `ffmpeg` / `ffprobe`: media analysis (auto-qc, loudness, HDR, frame-compare, mxf-extract)
- `xmllint`: XSD validation in `validate`, `kdm` and `schema-validate --schema-dir`

#### Linux (Ubuntu/Debian)

```bash
sudo apt-get install -y ffmpeg libxml2-utils
# For GUI: also install libwebkit2gtk-4.1-dev librsvg2-dev libgtk-3-dev libsoup-3.0-dev

cd rust
cargo build --release
# Binary at rust/target/release/dcpdoctor
```

#### macOS

```bash
brew install ffmpeg libxml2

cd rust
cargo build --release
```

#### Windows

```powershell
# ffmpeg (includes ffprobe) and xmllint via your package manager, e.g.:
winget install Gyan.FFmpeg

cd rust
cargo build --release
```

### Docker

No image is published. Build it from this repository, which needs the submodules checked out:

```bash
docker build -t dcpdoctor .
docker run --rm -v /path/to/dcp:/data/dcp:ro dcpdoctor validate /data/dcp
```

The image holds ffmpeg and ffprobe, xmllint with the schemas in `schemas/`, and Java 21 with the Photon jars from `scripts/fetch_photon.sh`, so a validate runs the XSD and Photon passes. It has no `weasyprint` or `wkhtmltopdf`, so `qc-report --output report.pdf` fails inside it and `--output report.html` works.

## Usage

### Basic Validation

```bash
# Validate a DCP
dcpdoctor /path/to/dcp

# INFO notes are always in the report, -v only raises the tracing level to DEBUG
dcpdoctor -v /path/to/dcp

# Quiet mode (errors only)
dcpdoctor -q /path/to/dcp

# Multiple DCPs (shows batch summary)
dcpdoctor /dcp1 /dcp2 /dcp3
```

### Standards & Compliance

```bash
# BV2.1 application profile check
dcpdoctor validate --bv21 /path/to/dcp

# Strict SMPTE compliance
dcpdoctor validate --strict /path/to/dcp

# Skip the per-frame JPEG 2000 pass
dcpdoctor validate --no-deep-j2k /path/to/dcp

# Skip MXF essence inspection (bitrate)
dcpdoctor validate --no-mxf /path/to/dcp
```

### Reports & Output

```bash
# JSON report
dcpdoctor --json /path/to/dcp

# HTML report
dcpdoctor validate --html -o report.html /path/to/dcp

# SVG timeline visualization
dcpdoctor validate --timeline timeline.svg /path/to/dcp

# Auto-fix repairable issues
dcpdoctor fix /path/to/dcp

# Dry-run (show what would be fixed without modifying)
dcpdoctor fix --dry-run /path/to/dcp
```

### Auto-Fix

The `fix` subcommand automatically repairs common issues:

| Issue | What it fixes |
|-------|---------------|
| PKL hash mismatch | Recomputes SHA-1 and rewrites PKL |
| PKL size mismatch | Rewrites the asset's `Size` alongside its `Hash` |
| CPL hash mismatch | Recomputes the asset's SHA-1 in a CPL that carries `Hash` elements, before the PKL pass |
| Wrong namespace | Swaps Interop↔SMPTE namespace URIs |
| Invalid ContentKind | Normalizes to canonical SMPTE value |

After fixing XML files, PKL hashes and sizes are automatically recalculated to keep everything consistent. `--dry-run` runs the same repair pass with every write skipped, so it lists exactly what `fix` would change and leaves the package byte for byte as it was.

A signed CPL or PKL is not rewritten: `fix` names each signed document a repair would touch and exits 1. `--break-signatures` writes those repairs and warns that each of those documents needs re-signing.

```bash
# Fix and then re-validate
dcpdoctor fix /path/to/dcp && dcpdoctor validate --strict /path/to/dcp
```

### Photon Integration (IMF)

dcpdoctor integrates [Netflix Photon](https://github.com/Netflix/photon) for deep IMF Application 2/2E conformance checks. It runs only when an ST 2067-3 Composition Playlist identifies an IMF package. SMPTE and Interop DCPs skip IMF and Photon validation.

Photon has to be fetched first. dcpdoctor does not build it: Netflix pins Gradle 8.5, which cannot read Java 25 class files. Run `scripts/fetch_photon.sh <dir>`, which pulls the checksum-pinned jars from Maven Central and checks that Photon starts from them. Point `PHOTON_DIR` at the result. Without jars, validation runs everything else and reports the skipped Photon pass as an INFO note.

**Requirements:** Java 11+ and Photon jars.

```bash
export PHOTON_DIR=~/.cache/photon
dcpdoctor validate /path/to/imp
```

Photon findings are merged into dcpdoctor's report with `[Photon]` prefix. Discovery order:
1. `PHOTON_DIR` environment variable (a jar, a directory of jars, or one with `build/libs/*.jar`)
2. `/usr/local/share/photon/libs/`
3. `/usr/share/photon/libs/`
4. `/opt/photon/build/libs/`
5. `~/.cache/dcpdoctor/photon/` and `~/.cache/dcpdoctor/photon/build/libs/`

### DCP Comparison

```bash
# Compare two DCPs
dcpdoctor diff /path/to/dcp_v1 /path/to/dcp_v2

# Include content hash comparison (slower)
dcpdoctor diff --hashes /path/to/dcp_v1 /path/to/dcp_v2

# Compare picture content by perceptual fingerprint
dcpdoctor diff --fingerprint /path/to/dcp_v1 /path/to/dcp_v2
```

### KDM Validation

```bash
# Validate KDM file
dcpdoctor kdm /path/to/kdm.xml

# Validate KDM against specific DCP: its CPL must be there and every encrypted asset's KeyId in the KDM
dcpdoctor kdm /path/to/kdm.xml --dcp /path/to/dcp

# Verify an encrypted DCP or IMP: decrypt essence with a KDM and run the full checks
dcpdoctor validate /path/to/dcp --kdm /path/to/kdm.xml --recipient-key /path/to/private.pem

# Show what a KDM or a PEM certificate file holds: KDM details, key ids, signature, every certificate and the chain check
dcpdoctor inspect /path/to/kdm.xml
dcpdoctor --json inspect /path/to/chain.pem
```

### Theater Profiles

```bash
# List all built-in theater profiles
dcpdoctor profiles

# Check DCP against specific theater
dcpdoctor profiles --check "dolby ims3000" --dcp /path/to/dcp
dcpdoctor profiles --check "imax" --dcp /path/to/dcp
```

### Manifest Comparison

```bash
# Compare DCP against reference manifest
dcpdoctor validate --manifest manifest.json /path/to/dcp
```

Manifest JSON format:
```json
{
  "assets": [
    {"filename": "picture.mxf", "size": 1234567890},
    {"filename": "sound.mxf", "size": 987654321}
  ]
}
```

### Server & Watch Modes

```bash
# REST API server
dcpdoctor serve --port 8080

# ... requiring a key on everything but /health
DCPDOCTOR_API_KEY=$(openssl rand -hex 32) dcpdoctor serve --bind 127.0.0.1 --port 8080

# Auto-validate new DCPs in a directory
dcpdoctor watch /ingest/incoming --interval 5000
```

`watch` prints one line per package, `<path>: PASS|FAIL (n errors, m warnings)`. A
package is validated once every file its `ASSETMAP` names is present and the
folder has stopped changing between polls, so a copy still in flight is left
alone, and each package is reported once.

REST API endpoints:
- `GET /health`: Returns `{"status": "ok"}`
- `POST /validate`: Body: `{"path": "/path/to/dcp"}`, returns validation result. Add an optional `"ov": "/path/to/ov"` to resolve a supplemental package's cross-package references against the OV.
- `POST /verify`: the same, with the package under `"dcp_dir"`. Kept for older callers.

`--api-key <key>`, or `DCPDOCTOR_API_KEY` in the environment, requires that key in
`X-Api-Key` or `Authorization: Bearer` on every request but `GET /health`.
Without one the server accepts any caller that reaches the port. The default
bind address is `127.0.0.1`, so only this machine can reach it: set a key before
binding `--bind 0.0.0.0` or any address others can reach. A body over 1 MiB is
refused with 413, a body that is not a validation request with 400, and a path
that does not exist with 404. The response is only ever the validation result,
never anything read out of the package.

### Performance Options

```bash
# Skip hash verification (fast structural check only)
dcpdoctor validate --no-hashes /path/to/dcp

# Skip signature verification
dcpdoctor validate --no-signatures /path/to/dcp
```

### Checksum Verification

```bash
# Verify all PKL checksums in a DCP or IMP
dcpdoctor checksum-verify /path/to/dcp

# JSON output
dcpdoctor checksum-verify --json /path/to/dcp

# Skip hash computation (just check sizes)
dcpdoctor checksum-verify --no-hash /path/to/dcp

# Stop on first mismatch
dcpdoctor checksum-verify --stop-on-error /path/to/dcp
```

### MXF Extraction

```bash
# Extract all essence from an MXF file
dcpdoctor mxf-extract /path/to/picture.mxf -o /output/dir

# Extract only audio
dcpdoctor mxf-extract /path/to/sound.mxf -o /output/dir --no-video

# Extract specific frame range
dcpdoctor mxf-extract /path/to/picture.mxf -o /output/dir --start-frame 100 --end-frame 200
```

### Automated QC

```bash
# Run full QC on a video file
dcpdoctor auto-qc --video /path/to/content.mxf

# QC with JSON output
dcpdoctor auto-qc --video /path/to/video.mxf --audio /path/to/audio.wav --json

# Custom thresholds
dcpdoctor auto-qc --video /path/to/content.mxf \
  --black-threshold 0.95 \
  --freeze-threshold 0.005 \
  --silence-threshold -50 \
  --clipping-threshold -1.0
```

### IMP Validation

```bash
# Validate an IMF package via Netflix Photon
dcpdoctor validate-imp /path/to/IMP/

# Check every package XML file for well-formedness
dcpdoctor schema-validate /path/to/IMP/

# Also validate recognized package XML files against supplied XSDs
dcpdoctor schema-validate /path/to/IMP/ --schema-dir /path/to/xsd/
```

### IMF Compliance

```bash
# Check Netflix delivery compliance
dcpdoctor imf-compliance /path/to/IMP/ --target netflix

# Check Cinema 4K compliance (non-strict)
dcpdoctor imf-compliance /path/to/IMP/ --target cinema4k --no-strict
```

### Frame-Level QC

```bash
# Analyze J2K bitrate compliance
dcpdoctor frame-qc /path/to/j2k/frames/ --max-bitrate 300 --min-bitrate 50
```

### QC Report

```bash
# Generate detailed HTML report
dcpdoctor qc-report /path/to/IMP/ -o report.html --title "Feature Film QC"

# PDF report with client name
dcpdoctor qc-report /path/to/IMP/ -o report.pdf --client "Studio A"
```

### Loudness

```bash
# Measure EBU R128 loudness
dcpdoctor loudness /path/to/audio.wav

# Normalize to -23 LUFS
dcpdoctor loudness /path/to/audio.wav -o normalized.wav --normalize --target -23
```

### AV Sync

```bash
# Check sync between video and audio
dcpdoctor av-sync --video /path/to/video.mxf --audio /path/to/audio.wav --fps-num 24
```

### HDR Validation

```bash
# Validate HDR10 metadata
dcpdoctor hdr-validate /path/to/video.mxf -s hdr10

# Validate with expected values
dcpdoctor hdr-validate /path/to/video.mxf -s hdr10 --max-cll 1000 --max-fall 400
```

### Frame Comparison

```bash
# Compare two IMPs (resolves each IMP's picture asset)
dcpdoctor frame-compare --imp-a /path/to/IMP_v1/ --imp-b /path/to/IMP_v2/

# Compare two files with VMAF
dcpdoctor frame-compare --file-a ref.mxf --file-b test.mxf --vmaf
```

### IMP Info

```bash
# Display IMP package details
dcpdoctor imp-info /path/to/IMP/
```

## Exit Codes

| Code | Meaning |
|---|---|
| `0` | All DCPs passed validation |
| `1` | One or more DCPs failed, or the program rejected its own arguments: no DCP directories given, `--normalize` without `--output`, an unknown `imf-compliance --target` |
| `2` | clap rejected the command line: an unknown flag, a missing value, a value that does not parse |

## Environment Variables

| Variable | Effect |
|---|---|
| `DCPDOCTOR_SCHEMA_DIR` | Directory of XSDs for the XSD pass, used instead of the `schemas/` a package ships |
| `PHOTON_DIR` | Path to a Photon jar or a directory of jars. dcpdoctor does not fetch or build Photon |
| `RUST_BACKTRACE` | Set to `1` for a detailed backtrace on crash |

## Running Tests

```bash
cd rust
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

GitHub Actions runs these Rust checks on Linux, macOS, and Windows. It also builds the frontend and checks the Tauri Rust crate on Linux.

`tests/fixtures/valid_smpte` is made by `tests/regenerate_valid_smpte.sh` with dcpwizard, which the script reads from `DCPWIZARD` or finds on `PATH`. dcpwizard must find libgrokj2k on the loader path, through `LD_LIBRARY_PATH` when grok is not a system library.

### Studio Validation

```bash
# Studio-level checks (loudness, color, resolution, encryption, reel duration) are on by default
dcpdoctor /path/to/dcp

# Skip studio checks
dcpdoctor --no-studio /path/to/dcp

# Netflix IMF delivery spec check
dcpdoctor --netflix /path/to/imf

# HDR metadata detection
dcpdoctor --hdr /path/to/dcp

# Dolby Atmos IAB deep inspection
dcpdoctor --atmos /path/to/dcp

# Accessibility track validation (AD/HI/CC)
dcpdoctor --accessibility /path/to/dcp

# Dolby Vision metadata detection and compliance
dcpdoctor --dolby-vision /path/to/dcp

# ProRes essence detection (non-DCI)
dcpdoctor --prores /path/to/dcp
```

### Facility Check

`facility-check` reports whether a package is ready for theater ingest. It checks the ASSETMAP, VOLINDEX, PKL, CPL and MXF files are present, namespace consistency, the PKL hashes, the signing certificates and ISDCF naming. On each SMPTE CPL it also checks the CompositionMetadataAsset for `Chain`, `Distributor`, `Facility` and `Luminance`, which some facilities' QC requires: a missing one is a warning, and an empty one or a `Luminance` without a positive value in `foot-lambert` or `candela-per-square-metre` is an error.

```bash
# Pre-delivery readiness check for theater ingest
dcpdoctor facility-check /path/to/dcp

# Skip hashing and naming checks
dcpdoctor facility-check /path/to/dcp --no-hashes --no-naming
```

### DCI Conformance

```bash
# Run 14 basic checks: ASSETMAP, VOLINDEX, PKL, CPL and MXFs present, PKL hashes and sizes match,
# CPL Id and required elements present, no empty MXF, a sound track, encryption status
dcpdoctor conformance /path/to/dcp

# Skip the empty MXF check or the encryption status check
dcpdoctor conformance /path/to/dcp --no-picture --no-security
```

## Desktop GUI (Tauri)

DcpDoctor includes an optional desktop GUI built with [Tauri](https://tauri.app), providing a modern native interface for DCP validation.

### GUI Features

- **Drag & drop**: Drop a DCP folder to validate
- **Visual results**: Color-coded severity badges (error/warning/info)
- **Filterable table**: Filter results by severity
- **Option chips**: Toggle Studio, Deep, Netflix, HDR, Atmos, IMF, Accessibility checks
- **Keyboard shortcuts**: Rebindable, listed under Ctrl+K
- **Cross-platform**: Builds for Linux (.deb, .rpm, AppImage), macOS (.dmg), Windows (.msi)
- **Sidecar architecture**: Bundles the `dcpdoctor` CLI binary, no separate install needed

### Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+O` | Open DCP folder |
| `Ctrl+Enter` | Validate |
| `Ctrl+1` to `Ctrl+4` | Filter results: all, errors, warnings, info |
| `Ctrl+,` | Toggle preferences |
| `Escape` | Close preferences |
| `Ctrl+K` | Show the shortcut list |

`Ctrl+K` opens the list. Click a shortcut there to rebind it: press the new combination, Backspace clears it, Escape cancels. A combination already in use is refused and names its owner. Reset buttons restore one shortcut or all of them, and the rebindings are saved across restarts. `Ctrl+K` itself is fixed.

### GUI Prerequisites

| Dependency | Platform | Install |
|---|---|---|
| Rust 1.89+ | All | [rustup.rs](https://rustup.rs) |
| Node.js 18+ | All | [nodejs.org](https://nodejs.org) |
| webkit2gtk-4.1 | Linux | `sudo dnf install webkit2gtk4.1-devel` (Fedora) / `sudo apt install libwebkit2gtk-4.1-dev` (Debian) |
| librsvg2 | Linux | `sudo dnf install librsvg2-devel` (Fedora) / `sudo apt install librsvg2-dev` (Debian) |
| gtk3 | Linux | `sudo dnf install gtk3-devel` (Fedora) / `sudo apt install libgtk-3-dev` (Debian) |
| libsoup3 | Linux | `sudo dnf install libsoup3-devel` (Fedora) / `sudo apt install libsoup-3.0-dev` (Debian) |

### Build the GUI

```bash
# Build the CLI (needed as sidecar)
cd rust && cargo build --release && cd ..

# Copy CLI binary as sidecar
cp rust/target/release/dcpdoctor gui/src-tauri/dcpdoctor-$(rustc -vV | grep host | cut -d' ' -f2)

# Install frontend dependencies
cd gui && pnpm install

# Build the desktop app
pnpm tauri build
```

Built packages are in `gui/src-tauri/target/release/bundle/`:
- **Linux:** `.deb`, `.rpm`, `.AppImage`
- **macOS:** `.dmg`
- **Windows:** `.msi`

### Development Mode

```bash
cd gui
pnpm tauri dev
```

This starts a hot-reloading dev server: edit `gui/src/` files and see changes live.

## Architecture

```
dcpdoctor/
├── rust/                 # Rust workspace
│   ├── crates/
│   │   ├── dcpdoctor-core/   # Core validation library
│   │   ├── dcpdoctor-cli/    # CLI binary
│   │   ├── dcpdoctor-imf/    # IMF validation logic shared with the wasm build
│   │   ├── dcpdoctor-parse/  # ASSETMAP, CPL and PKL parsers shared with the wasm build
│   │   └── dcpdoctor-wasm/   # Browser validator, excluded from the default workspace
│   └── Cargo.toml
├── gui/                  # Tauri desktop GUI
│   ├── src/              # Web frontend (HTML/CSS/JS)
│   ├── src-tauri/        # Rust backend (IPC commands)
│   └── package.json      # Node.js dependencies
├── docs/                 # GitHub Pages website, published at the site root
└── web/                  # Browser validator page, published at /validate
```

## License

AGPL-3.0-or-later. Copyright (C) 2026 Grok Image Compression Inc. See [LICENSE](LICENSE).
