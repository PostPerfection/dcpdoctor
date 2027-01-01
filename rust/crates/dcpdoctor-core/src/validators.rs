//! Individual DCP validators — encryption, reel continuity, stereo, markers,
//! cross-references, supplemental detection, audio channels.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::assetmap::AssetMap;
use crate::signature::has_signature;
use crate::{Code, Note, Severity, Standard};

// ─── Native MXF essence probes (asdcplib) ─────────────────────────────────────
// These read only header metadata and are used to confirm CPL-declared essence
// against the real MXF. They return None when the file is absent or unreadable,
// so callers fall back to the CPL-only (XML) check.

/// First `<Id>urn:uuid:...</Id>` in an essence block, resolved to its MXF path.
fn asset_file(block: &str, id_to_file: &HashMap<String, PathBuf>) -> Option<PathBuf> {
    let id_re = regex_lite::Regex::new(r"<Id>urn:uuid:([0-9a-fA-F-]+)</Id>").unwrap();
    let id = id_re.captures(block)?.get(1)?.as_str().to_lowercase();
    id_to_file.get(&id).cloned()
}

/// The `MainStereoscopicPicture` block of every reel, tolerating the msp-cpl
/// namespace prefix real 3D DCPs emit.
fn stereoscopic_picture_blocks(content: &str) -> Vec<&str> {
    let stereo_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainStereoscopicPicture(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainStereoscopicPicture>",
    )
    .unwrap();
    stereo_re
        .captures_iter(content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect()
}

/// A picture track's stored width, from the MXF descriptor. The CPL defines no
/// element carrying the picture size, so the essence is the only source.
fn picture_stored_width(path: &Path) -> Option<u32> {
    let mut reader = crate::j2k::PictureEssenceReader::open(
        path.to_str()?,
        crate::j2k::PictureEssenceFamily::Cinema,
    )?;
    Some(reader.picture_descriptor().ok()?.stored_width)
}

/// Probe a PCM MXF for ST 429-12 MCA label subdescriptors. `Some(true)` when the
/// header carries channel/soundfield labels, `Some(false)` when it reads as PCM
/// with none, `None` when the essence can't be read.
fn probe_sound_has_mca(path: &Path) -> Option<bool> {
    let path_str = path.to_str()?;
    let mut reader = asdcplib::pcm::MxfReader::new();
    reader.open_read(path_str).ok()?;
    let mca = reader.mca_labels().ok()?;
    Some(mca.channel_labels > 0 || mca.soundfield_groups > 0 || mca.has_mca_channel_assignment)
}

/// The AssetUUID an MXF carries in its own header. Every reader family exposes
/// it through the writer info, so pick the one matching the essence rather than
/// opening the file with each in turn.
fn mxf_asset_uuid(path: &Path) -> Option<[u8; 16]> {
    use asdcplib::EssenceType;

    let path_str = path.to_str()?;

    macro_rules! asset_uuid_from {
        ($reader:path $(, $extra:expr)*) => {{
            let mut reader = <$reader>::new();
            reader.open_read(path_str $(, $extra)*).ok()?;
            Some(reader.writer_info().ok()?.asset_uuid)
        }};
    }

    match asdcplib::essence_type(path_str).ok()? {
        EssenceType::Jpeg2000 => asset_uuid_from!(asdcplib::jp2k::MxfReader),
        EssenceType::Jpeg2000Stereo => asset_uuid_from!(asdcplib::jp2k::StereoMxfReader),
        EssenceType::Pcm24b48k | EssenceType::Pcm24b96k => {
            asset_uuid_from!(asdcplib::pcm::MxfReader)
        }
        EssenceType::TimedText => asset_uuid_from!(asdcplib::timed_text::MxfReader),
        EssenceType::DcDataDolbyAtmos => asset_uuid_from!(asdcplib::atmos::MxfReader),
        EssenceType::As02Jpeg2000 => asset_uuid_from!(asdcplib::as02::jp2k::MxfReader),
        // AS-02 sound is clip-wrapped, so its reader wants an edit rate to size a
        // frame. It only affects the frame count, never the header id read here.
        EssenceType::As02Pcm24b48k | EssenceType::As02Pcm24b96k => {
            asset_uuid_from!(
                asdcplib::as02::pcm::MxfReader,
                asdcplib::Rational::new(24, 1)
            )
        }
        EssenceType::As02TimedText => asset_uuid_from!(asdcplib::as02::timed_text::MxfReader),
        _ => None,
    }
}

/// Stored width and height from a picture MXF's own descriptor. Read through
/// asdcplib rather than `mxf::read_mxf_info`, which shells out to ffprobe: this
/// number lives in the MXF header, and sourcing it from an external decoder made
/// the rule that uses it disappear silently wherever ffmpeg is not installed.
/// `None` when the file is not picture essence or cannot be opened.
fn probe_picture_size(path: &Path) -> Option<(u32, u32)> {
    use asdcplib::EssenceType;

    let path_str = path.to_str()?;

    macro_rules! size_from {
        ($reader:path) => {{
            let mut reader = <$reader>::new();
            reader.open_read(path_str).ok()?;
            let descriptor = reader.picture_descriptor().ok()?;
            Some((descriptor.stored_width, descriptor.stored_height))
        }};
    }

    match asdcplib::essence_type(path_str).ok()? {
        EssenceType::Jpeg2000 => size_from!(asdcplib::jp2k::MxfReader),
        EssenceType::Jpeg2000Stereo => size_from!(asdcplib::jp2k::StereoMxfReader),
        EssenceType::As02Jpeg2000 => size_from!(asdcplib::as02::jp2k::MxfReader),
        _ => None,
    }
}

/// ST 429-2: the Id a CPL uses for a track file is that file's own AssetUUID, so
/// a package can satisfy every ASSETMAP and PKL reference and still hand the
/// projector an asset that disagrees about what it is. ClairMeta rejects this in
/// `check_assets_cpl_metadata`.
pub fn check_asset_id_matches_essence(
    cpl_path: &Path,
    id_to_file: &HashMap<String, PathBuf>,
) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let id_re =
        regex_lite::Regex::new(r"urn:uuid:([0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12})")
            .unwrap();
    let mut checked = HashSet::new();

    for capture in id_re.captures_iter(&content) {
        let declared = capture[1].to_lowercase();
        if !checked.insert(declared.clone()) {
            continue;
        }
        let Some(path) = id_to_file.get(&declared) else {
            continue; // not an asset of this package; other checks report that
        };
        if path.extension().and_then(|e| e.to_str()) != Some("mxf") {
            continue; // only MXF track files declare an id of their own
        }
        let Some(actual) = mxf_asset_uuid(path) else {
            continue;
        };
        let actual = uuid::Uuid::from_bytes(actual).hyphenated().to_string();
        if actual != declared {
            notes.push(Note {
                severity: Severity::Error,
                code: Code::MxfAssetIdMismatch,
                message: format!(
                    "CPL references asset {declared} but {} declares AssetUUID {actual}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ),
                file: Some(cpl_path.to_path_buf()),
                line: 0,
            });
        }
    }

    notes
}

/// Probe a picture MXF essence type. `Some(true)` for stereoscopic J2K,
/// `Some(false)` for mono J2K, `None` when it can't be identified.
fn probe_picture_is_stereo(path: &Path) -> Option<bool> {
    let path_str = path.to_str()?;
    match asdcplib::essence_type(path_str).ok()? {
        asdcplib::EssenceType::Jpeg2000Stereo => Some(true),
        asdcplib::EssenceType::Jpeg2000 | asdcplib::EssenceType::As02Jpeg2000 => Some(false),
        _ => None,
    }
}

// ─── ASSETMAP File Name (ST 429-9) ────────────────────────────────────────────

const SMPTE_ASSETMAP_NAME: &str = "ASSETMAP.xml";
const INTEROP_ASSETMAP_NAME: &str = "ASSETMAP";

/// ClairMeta `check_am_name`: the asset map file's own name has to match the
/// standard the document declares. Takes the standard `dcp::detect_standard`
/// already derived from the root namespace, so the two can never disagree about
/// what the package is.
pub fn check_assetmap_name(assetmap_path: &Path, standard: Standard) -> Vec<Note> {
    let name = assetmap_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();

    match standard {
        // ST 429-9:2014 Annex A.4 (normative): "Each Asset Map document shall be
        // a file named "ASSETMAP.xml"."
        Standard::Smpte if name != SMPTE_ASSETMAP_NAME => vec![Note {
            severity: Severity::Error,
            code: Code::AssetmapInvalidName,
            message: format!("SMPTE asset map must be named {SMPTE_ASSETMAP_NAME}, found {name}"),
            file: Some(assetmap_path.to_path_buf()),
            line: 0,
        }],
        // The Interop name comes from the MPEG Interop asset map spec v3.4 §6.2,
        // which is an informative annex and not SMPTE text, so this side warns.
        Standard::Interop if name != INTEROP_ASSETMAP_NAME => vec![Note {
            severity: Severity::Warning,
            code: Code::AssetmapInvalidName,
            message: format!(
                "Interop asset map should be named {INTEROP_ASSETMAP_NAME}, found {name}"
            ),
            file: Some(assetmap_path.to_path_buf()),
            line: 0,
        }],
        // an unrecognised namespace says nothing about which name is right
        _ => Vec::new(),
    }
}

// ─── ASSETMAP Chunk Length (ST 429-9 §7.4) ────────────────────────────────────

/// ClairMeta `check_assets_am_size`: a chunk's declared Length has to match the
/// asset on disk. ST 429-9:2014 §7.4: "It shall be absent, or equal to the
/// length in bytes of the asset." Absent is legal, so an asset map that
/// declares no Length is silent here.
pub fn check_assetmap_chunk_size(
    dcp_dir: &Path,
    assetmap_path: &Path,
    assetmap: &AssetMap,
) -> Vec<Note> {
    let mut notes = Vec::new();

    for asset in &assetmap.assets {
        if asset.length_unparseable {
            notes.push(Note {
                severity: Severity::Error,
                code: Code::XmlParseError,
                message: format!(
                    "ASSETMAP <Length> for {} is not an integer, so the chunk size check did not run",
                    asset.path
                ),
                file: Some(assetmap_path.to_path_buf()),
                line: 0,
            });
            continue;
        }
        let Some(declared) = asset.length else {
            continue;
        };
        // a missing file is already asset_not_found, so say nothing more here
        let Ok(metadata) = std::fs::metadata(dcp_dir.join(&asset.path)) else {
            continue;
        };
        let actual = metadata.len();
        if actual != declared {
            notes.push(Note {
                severity: Severity::Error,
                code: Code::AssetmapSizeMismatch,
                message: format!(
                    "ASSETMAP declares {declared} bytes for {} but the file is {actual} bytes",
                    asset.path
                ),
                file: Some(assetmap_path.to_path_buf()),
                line: 0,
            });
        }
    }

    notes
}

// ─── Encryption Detection ─────────────────────────────────────────────────────

const KEY_ID_ELEMENT: &[u8] = b"KeyId";

/// Check CPLs for encrypted content and whether a KDM is present, either
/// supplied to the run or lying in the package directory.
pub fn check_encryption(dcp_dir: &Path, cpl_paths: &[PathBuf], kdm_supplied: bool) -> Vec<Note> {
    let mut notes = Vec::new();

    for cpl_path in cpl_paths {
        let Ok(content) = std::fs::read_to_string(cpl_path) else {
            continue;
        };

        let key_id_count = key_id_count(&content);
        let has_enc_keys = content.contains("<EncryptedDocumentKey");

        if key_id_count > 0 || has_enc_keys {
            notes.push(Note {
                severity: Severity::Info,
                code: Code::EncryptionDetected,
                message: format!(
                    "CPL contains encrypted content ({key_id_count} encrypted assets)"
                ),
                file: Some(cpl_path.clone()),
                line: 0,
            });

            let kdm_in_package = std::fs::read_dir(dcp_dir)
                .map(|entries| {
                    entries.flatten().any(|e| {
                        let name = e.file_name().to_string_lossy().to_lowercase();
                        name.contains("kdm")
                    })
                })
                .unwrap_or(false);

            if !kdm_supplied && !kdm_in_package {
                notes.push(Note {
                    severity: Severity::Info,
                    code: Code::KdmRequired,
                    message: "No KDM supplied or found in the DCP directory for encrypted content"
                        .into(),
                    file: Some(cpl_path.clone()),
                    line: 0,
                });
            }
        }
    }

    notes
}

// a namespace prefix such as cpl:KeyId counts too
fn key_id_count(xml: &str) -> usize {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut count = 0;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) if e.local_name().as_ref() == KEY_ID_ELEMENT => {
                count += 1;
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return count,
            _ => {}
        }
    }
}

/// True if any CPL declares encrypted essence (a KeyId or an embedded
/// EncryptedDocumentKey), i.e. the package needs a KDM.
fn package_is_encrypted(cpl_paths: &[PathBuf]) -> bool {
    cpl_paths.iter().any(|p| {
        std::fs::read_to_string(p)
            .map(|c| cpl_is_encrypted(&c))
            .unwrap_or(false)
    })
}

pub(crate) fn cpl_is_encrypted(cpl: &str) -> bool {
    key_id_count(cpl) > 0 || cpl.contains("<EncryptedDocumentKey")
}

/// ClairMeta `check_dcp_signed`: an encrypted DCP must carry a signed CPL and
/// PKL. The KDM only delivers content keys, so an unsigned CPL/PKL leaves the
/// package's authenticity unverifiable (SMPTE ST 429-7/-8 require the signature
/// on encrypted packages). Closes the gap where a KDM-present-but-unsigned
/// package slipped through only as `kdm_required`.
///
/// An unencrypted package that is unsigned gets the separate
/// `unencrypted_dcp_not_signed` at WARNING. No SMPTE "shall" demands a
/// signature there, so this is a documented divergence from ClairMeta, which
/// errors on it.
pub fn check_dcp_signed(cpl_paths: &[PathBuf], pkl_paths: &[PathBuf]) -> Vec<Note> {
    let mut notes = Vec::new();
    let encrypted = package_is_encrypted(cpl_paths);
    let (severity, code) = if encrypted {
        (Severity::Error, Code::DcpNotSigned)
    } else {
        (Severity::Warning, Code::UnencryptedDcpNotSigned)
    };

    let mut check = |path: &PathBuf, kind: &str| {
        if let Ok(content) = std::fs::read_to_string(path)
            && !has_signature(&content)
        {
            let message = if encrypted {
                format!(
                    "encrypted DCP has an unsigned {kind}; encrypted packages must have a signed CPL and PKL"
                )
            } else {
                format!("DCP has an unsigned {kind}; signing the CPL and PKL is recommended")
            };
            notes.push(Note {
                severity,
                code,
                message,
                file: Some(path.clone()),
                line: 0,
            });
        }
    };
    for cpl in cpl_paths {
        check(cpl, "CPL");
    }
    for pkl in pkl_paths {
        check(pkl, "PKL");
    }
    notes
}

// ─── Reel Continuity ──────────────────────────────────────────────────────────

/// Check that reel entry-points form a continuous chain.
pub fn check_reel_continuity(cpl_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    // Find all reels and their MainPicture/MainImage entry+duration
    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let reels: Vec<&str> = reel_re
        .captures_iter(&content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();

    if reels.len() < 2 {
        return notes; // Single reel, nothing to check
    }

    let mut expected_entry: u64 = 0;

    for (i, reel) in reels.iter().enumerate() {
        // Look for MainPicture or MainImage block
        let pic_re = regex_lite::Regex::new(
            r"<(?:MainPicture|MainImage)>([\s\S]*?)</(?:MainPicture|MainImage)>",
        )
        .unwrap();
        let Some(pic_cap) = pic_re.captures(reel) else {
            continue;
        };
        let pic_block = pic_cap.get(1).unwrap().as_str();

        let entry_point = extract_u64(pic_block, "EntryPoint").unwrap_or(0);
        let duration = extract_u64(pic_block, "Duration").unwrap_or(0);

        if i > 0 && entry_point != 0 && entry_point != expected_entry {
            notes.push(Note {
                severity: Severity::Warning,
                code: Code::ReelDiscontinuity,
                message: format!(
                    "Reel {} EntryPoint {entry_point} does not follow previous reel (expected {expected_entry})",
                    i + 1
                ),
                file: Some(cpl_path.to_path_buf()),
                line: 0,
            });
        }

        expected_entry = entry_point + duration;
    }

    notes
}

// ─── Reel Coherence ───────────────────────────────────────────────────────────

/// Check that essence parameters are coherent across all reels of a composition.
///
/// Mirrors ClairMeta's `check_cpl_reel_coherence` (SMPTE ST 429-2 8.7): every
/// per-reel essence parameter that ClairMeta derives from the CPL must hold one
/// value across all reels that carry it. A parameter with two differing values is
/// "Mixed" and reported as an error. Encryption coherence is included: ClairMeta
/// keys it off `<KeyId>` presence, which is what makes ECL32 (one clear picture
/// reel among encrypted ones) incoherent. Values are only collected from reels
/// where the essence is present, so a track missing on some reels is not a
/// mismatch. Reports the first divergent reel per parameter.
pub fn check_reel_coherence(cpl_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let reels: Vec<&str> = reel_re
        .captures_iter(&content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();

    if reels.len() < 2 {
        return notes; // single reel is trivially coherent
    }

    // (label, essence tag alternatives, value extractor). Only the CPL-derivable
    // essence keys ClairMeta uses; MXF-probe keys (resolution, channel count,
    // sample rate) are read where present but the CPL rarely carries them.
    type ValueFn = fn(&str) -> Option<String>;
    let params: &[(&str, &[&str], ValueFn)] = &[
        (
            "picture edit rate",
            &["MainPicture", "MainStereoscopicPicture"],
            |b| extract_tag(b, "EditRate"),
        ),
        (
            "picture frame rate",
            &["MainPicture", "MainStereoscopicPicture"],
            |b| extract_tag(b, "FrameRate"),
        ),
        (
            "picture frame size",
            &["MainPicture", "MainStereoscopicPicture"],
            |b| extract_tag(b, "ScreenAspectRatio"),
        ),
        (
            "picture encryption",
            &["MainPicture", "MainStereoscopicPicture"],
            |b| Some(encrypted_str(b)),
        ),
        (
            "picture resolution",
            &["MainPicture", "MainStereoscopicPicture"],
            |b| extract_tag(b, "Resolution"),
        ),
        ("sound edit rate", &["MainSound"], |b| {
            extract_tag(b, "EditRate")
        }),
        ("sound encryption", &["MainSound"], |b| {
            Some(encrypted_str(b))
        }),
        ("sound channel count", &["MainSound"], |b| {
            extract_tag(b, "ChannelCount")
        }),
        ("sound sample rate", &["MainSound"], |b| {
            extract_tag(b, "SampleRate")
        }),
        ("subtitle edit rate", &["MainSubtitle"], |b| {
            extract_tag(b, "EditRate")
        }),
        // ST 429-2 §9.7.1: "All sound assets in a Composition Playlist shall
        // have identical values for the following metadata items: EditRate
        // element, Language element."
        ("sound language", &["MainSound"], |b| {
            extract_tag(b, "Language")
        }),
    ];

    let mut established: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let mut flagged: HashSet<&str> = HashSet::new();

    for (i, reel) in reels.iter().enumerate() {
        let mut values: Vec<(&str, String)> = Vec::new();
        for (label, tags, value_of) in params {
            if let Some(block) = essence_block(reel, tags)
                && let Some(value) = value_of(block)
            {
                values.push((label, value));
            }
        }
        // ST 429-2 §9.6.1 fixes the element name itself ("element name (i.e.,
        // MainPicture or MainStereoscopicPicture)"), which the table cannot see
        // because essence_block resolves both spellings to one block.
        if let Some(name) = PICTURE_ASSETS
            .iter()
            .copied()
            .find(|tag| essence_block(reel, &[*tag]).is_some())
        {
            values.push(("picture element name", name.to_string()));
        }

        for (label, value) in values {
            match established.get(label) {
                None => {
                    established.insert(label, value);
                }
                Some(first) if *first != value && !flagged.contains(label) => {
                    notes.push(Note {
                        severity: Severity::Error,
                        code: Code::ReelIncoherent,
                        message: format!(
                            "Reel {} {label} '{value}' is not coherent with earlier reels ('{first}')",
                            i + 1
                        ),
                        file: Some(cpl_path.to_path_buf()),
                        line: 0,
                    });
                    flagged.insert(label);
                }
                _ => {}
            }
        }
    }

    notes
}

// ─── CompositionMetadataAsset vs the Picture (ST 429-16 §4.4.1) ───────────────

/// ST 429-16:2014 §4.4.1 binds the CompositionMetadataAsset to the picture of
/// its own reel, in two sentences that are both "shall": "The value of the
/// `IntrinsicDuration` element of the `CompositionMetadataAsset` instance shall
/// be equal to the `Duration` element of the `MainPicture` or
/// `MainStereoscopicPicture` element from the same `Reel` element" and "The
/// value of the `EditRate` element of the `CompositionMetadataAsset` instance
/// shall be set to the value of the `EditRate` of the picture essence referenced
/// by `MainPicture` or `MainStereoscopicPicture` elements".
pub fn check_composition_metadata_asset(cpl_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    for (index, cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = cap.get(1).unwrap().as_str();
        let Some(meta) = essence_block(reel, &["CompositionMetadataAsset"]) else {
            continue;
        };
        let Some(picture) = essence_block(reel, PICTURE_ASSETS) else {
            continue;
        };

        let mut compare = |item: &str, expected: Option<String>, actual: Option<String>| {
            if let (Some(expected), Some(actual)) = (expected, actual)
                && expected != actual
            {
                notes.push(Note {
                    severity: Severity::Error,
                    code: Code::CompositionMetadataAssetMismatch,
                    message: format!(
                        "Reel {} CompositionMetadataAsset {item} '{actual}' must equal the picture's '{expected}'",
                        index + 1
                    ),
                    file: Some(cpl_path.to_path_buf()),
                    line: 0,
                });
            }
        };

        compare(
            "EditRate",
            extract_tag(picture, "EditRate"),
            extract_ns_tag(meta, "EditRate"),
        );
        compare(
            "IntrinsicDuration",
            extract_tag(picture, "Duration"),
            extract_ns_tag(meta, "IntrinsicDuration"),
        );
    }

    notes
}

// ─── CompositionMetadataAsset presence (Bv2.1 §8.6.1) ─────────────────────────

/// The metadata block ST 429-16 adds to a SMPTE CPL's reel.
const COMPOSITION_METADATA_ASSET: &str = "CompositionMetadataAsset";

/// A SMPTE CPL shall carry a CompositionMetadataAsset, and that block shall carry
/// a VersionNumber (libdcp MISSING_CPL_METADATA and
/// MISSING_CPL_METADATA_VERSION_NUMBER, both Bv2.1 "shall"s). Interop CPLs have
/// no such block, so this is SMPTE only. `check_composition_metadata_asset`
/// covers the block's agreement with the picture once it is present.
pub fn check_cpl_metadata_asset(cpl_path: &Path, standard: Standard) -> Vec<Note> {
    if standard != Standard::Smpte {
        return Vec::new();
    }
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return Vec::new();
    };
    if !content.contains("CompositionPlaylist") {
        return Vec::new();
    }

    let Some(metadata) = essence_block(&content, &[COMPOSITION_METADATA_ASSET]) else {
        return vec![
            Note::error(
                Code::MissingRequiredElement,
                "SMPTE CPL has no <CompositionMetadataAsset>",
            )
            .with_file(cpl_path),
        ];
    };
    if extract_ns_tag(metadata, "VersionNumber").is_none_or(|v| v.is_empty()) {
        return vec![
            Note::error(
                Code::MissingRequiredElement,
                "CPL <CompositionMetadataAsset> has no <VersionNumber>",
            )
            .with_file(cpl_path),
        ];
    }
    Vec::new()
}

// ─── MainPictureActiveArea (ST 429-16, libdcp INVALID_MAIN_PICTURE_ACTIVE_AREA) ─

/// The declared active picture rectangle inside the CompositionMetadataAsset.
const MAIN_PICTURE_ACTIVE_AREA: &str = "MainPictureActiveArea";

/// Chroma subsampling and the 2K/4K downsample both halve the frame, so an odd
/// active-area edge has no defined centre; ST 429-16 requires even numbers.
const ACTIVE_AREA_EDGE_MULTIPLE: u64 = 2;

/// The active area a CPL declares must have even width and height and must not
/// be larger than the picture the reel actually carries. The size comparison
/// needs the essence, so it is skipped when the MXF is absent.
pub fn check_main_picture_active_area(
    cpl_path: &Path,
    id_to_file: &HashMap<String, PathBuf>,
) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    for (index, cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = cap.get(1).unwrap().as_str();
        let Some(metadata) = essence_block(reel, &[COMPOSITION_METADATA_ASSET]) else {
            continue;
        };
        let Some(area) = essence_block(metadata, &[MAIN_PICTURE_ACTIVE_AREA]) else {
            continue;
        };
        let (Some(width), Some(height)) = (
            extract_ns_tag(area, "Width").and_then(|v| v.parse::<u64>().ok()),
            extract_ns_tag(area, "Height").and_then(|v| v.parse::<u64>().ok()),
        ) else {
            continue;
        };

        let mut invalid = |detail: String| {
            notes.push(
                Note::error(
                    Code::CplActiveAreaInvalid,
                    format!("Reel {} <MainPictureActiveArea> {detail}", index + 1),
                )
                .with_file(cpl_path),
            );
        };

        for (label, value) in [("width", width), ("height", height)] {
            if value % ACTIVE_AREA_EDGE_MULTIPLE != 0 {
                invalid(format!("{label} {value} is not a multiple of 2"));
            }
        }

        let picture_size = essence_block(reel, PICTURE_ASSETS)
            .and_then(|picture| asset_file(picture, id_to_file))
            .and_then(|path| probe_picture_size(&path));
        let Some((asset_width, asset_height)) = picture_size else {
            continue;
        };
        let (asset_width, asset_height) = (u64::from(asset_width), u64::from(asset_height));
        if asset_width > 0 && width > asset_width {
            invalid(format!(
                "width {width} is bigger than the asset width {asset_width}"
            ));
        }
        if asset_height > 0 && height > asset_height {
            invalid(format!(
                "height {height} is bigger than the asset height {asset_height}"
            ));
        }
    }

    notes
}

// ─── RFC 5646 languages and release territory (Bv2.1 §6.2.1) ──────────────────

/// CPL elements carrying a single RFC 5646 language tag.
const LANGUAGE_TAG_ELEMENTS: &[&str] = &["Language"];

/// CPL elements carrying a space-separated list of RFC 5646 language tags.
const LANGUAGE_TAG_LIST_ELEMENTS: &[&str] =
    &["MainSubtitleLanguageList", "AdditionalSubtitleLanguageList"];

/// ReleaseTerritory is a bare region subtag, not a whole tag. RFC 5646 writes a
/// region as two letters or three digits, so parsing `und-<territory>` applies
/// that same grammar rather than a second, hand-written one. libdcp special-cases
/// the UN M.49 world code "001", which this form already accepts.
const RELEASE_TERRITORY: &str = "ReleaseTerritory";
const UNDETERMINED_LANGUAGE: &str = "und";

/// ST 429-16 default scope for `ReleaseTerritory`, under which the value is a UN
/// M.49 numeric code rather than an RFC 5646 region subtag. libdcp skips its
/// region check for exactly this scope, so a territory declaring it is not
/// measured against a grammar it was never written to.
const UNM49_SCOPE: &str =
    "http://www.smpte-ra.org/schemas/429-16/2014/CPL-Metadata#scope/release-territory/UNM49";

/// True when `tag` is a valid RFC 5646 tag: well-formed *and* built from
/// subtags in the IANA registry. Grammar alone would accept "Deutsch" as a
/// language, which is exactly the value a mis-converted Interop package writes,
/// so libdcp checks against its own bundled registry and so do we.
fn is_valid_language_tag(tag: &str) -> bool {
    language_tags::LanguageTag::parse(tag).is_ok_and(|parsed| parsed.is_valid())
}

/// True when `territory` is a valid RFC 5646 region subtag, tested as the region
/// of an otherwise undetermined tag so the same registry backs both checks.
/// Subtags are case-insensitive (real CPLs write `us` as often as `US`) and the
/// parser canonicalises them, so the round-trip comparison ignores case.
fn is_valid_region_subtag(territory: &str) -> bool {
    language_tags::LanguageTag::parse(&format!("{UNDETERMINED_LANGUAGE}-{territory}")).is_ok_and(
        |tag| {
            tag.region()
                .is_some_and(|region| region.eq_ignore_ascii_case(territory))
                && tag.is_valid()
        },
    )
}

/// Every occurrence of a (possibly namespace-prefixed) element's text, in
/// document order.
fn all_ns_tag_values(xml: &str, tag: &str) -> Vec<String> {
    let Ok(re) = regex_lite::Regex::new(&format!(
        r"<(?:[\w-]+:)?{tag}(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?{tag}>"
    )) else {
        return Vec::new();
    };
    re.captures_iter(xml)
        .map(|c| c.get(1).unwrap().as_str().trim().to_string())
        .collect()
}

/// Each `ReleaseTerritory` as its declared `scope` and its value.
fn release_territories(xml: &str) -> Vec<(Option<String>, String)> {
    let Ok(re) = regex_lite::Regex::new(&format!(
        r"<(?:[\w-]+:)?{RELEASE_TERRITORY}((?:\s[^>]*)?)>([\s\S]*?)</(?:[\w-]+:)?{RELEASE_TERRITORY}>"
    )) else {
        return Vec::new();
    };
    let Ok(scope_re) = regex_lite::Regex::new(r#"scope\s*=\s*"([^"]*)""#) else {
        return Vec::new();
    };
    re.captures_iter(xml)
        .map(|c| {
            let attributes = c.get(1).unwrap().as_str();
            let scope = scope_re
                .captures(attributes)
                .map(|s| s.get(1).unwrap().as_str().to_string());
            (scope, c.get(2).unwrap().as_str().trim().to_string())
        })
        .collect()
}

/// Every language tag and the release territory a SMPTE CPL declares must be
/// well-formed RFC 5646 (libdcp INVALID_LANGUAGE). Interop CPLs predate the rule
/// and write plain names like "English", so this is SMPTE only.
pub fn check_cpl_languages(cpl_path: &Path, standard: Standard) -> Vec<Note> {
    let mut notes = Vec::new();
    if standard != Standard::Smpte {
        return notes;
    }
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };
    if !content.contains("CompositionPlaylist") {
        return notes;
    }

    let mut invalid = |element: &str, value: &str| {
        notes.push(
            Note::error(
                Code::CplInvalidLanguage,
                format!("<{element}> value '{value}' is not a valid RFC 5646 tag"),
            )
            .with_file(cpl_path),
        );
    };

    for element in LANGUAGE_TAG_ELEMENTS {
        for value in all_ns_tag_values(&content, element) {
            if !value.is_empty() && !is_valid_language_tag(&value) {
                invalid(element, &value);
            }
        }
    }
    for element in LANGUAGE_TAG_LIST_ELEMENTS {
        for list in all_ns_tag_values(&content, element) {
            for value in list.split_whitespace() {
                if !is_valid_language_tag(value) {
                    invalid(element, value);
                }
            }
        }
    }
    for (scope, territory) in release_territories(&content) {
        if scope.as_deref() == Some(UNM49_SCOPE) {
            continue;
        }
        if !territory.is_empty() && !is_valid_region_subtag(&territory) {
            invalid(RELEASE_TERRITORY, &territory);
        }
    }

    notes
}

// ─── Reel EditRate Beyond the Picture (ST 429-2) ──────────────────────────────

/// Reel asset classes whose EditRate no spec text pins to the picture's. ST
/// 429-2 §9.6.1 and §9.7.1 are the only per-asset-class EditRate equality rules
/// and they name picture and sound, and ST 429-16 §4.4.1 covers
/// CompositionMetadataAsset, so all three are checked elsewhere or not at all
/// rather than here at this severity.
const UNRULED_REEL_ASSETS: &[&str] = &[
    "MainMarkers",
    "MainSubtitle",
    "MainClosedCaption",
    "AuxData",
];

const PICTURE_ASSETS: &[&str] = &["MainPicture", "MainStereoscopicPicture"];

/// Every reel asset carries its own EditRate and only the picture's was ever
/// read, so a MainMarkers asset at 13 1 against a 24 1 picture passed clean.
/// Warning, not error: no "shall" makes these rates equal. ST 429-2 §9.9 is why
/// it matters anyway, since a marker Offset is compared against the reel
/// duration and that comparison only means anything if the two rates agree.
pub fn check_reel_edit_rates(cpl_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    for (index, cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = cap.get(1).unwrap().as_str();
        let Some(picture_rate) =
            essence_block(reel, PICTURE_ASSETS).and_then(|b| extract_tag(b, "EditRate"))
        else {
            continue;
        };

        for tag in UNRULED_REEL_ASSETS {
            let Some(rate) = essence_block(reel, &[tag]).and_then(|b| extract_tag(b, "EditRate"))
            else {
                continue;
            };
            if rate != picture_rate {
                notes.push(Note {
                    severity: Severity::Warning,
                    code: Code::ReelEditRateMismatch,
                    message: format!(
                        "Reel {} {tag} EditRate '{rate}' differs from the picture EditRate '{picture_rate}'",
                        index + 1
                    ),
                    file: Some(cpl_path.to_path_buf()),
                    line: 0,
                });
            }
        }
    }

    notes
}

/// First matching essence block in a reel (handles the stereoscopic alias and
/// the msp-cpl/axd namespaced forms).
fn essence_block<'a>(reel: &'a str, tags: &[&str]) -> Option<&'a str> {
    for tag in tags {
        let re = regex_lite::Regex::new(&format!(
            r"<(?:[\w-]+:)?{tag}(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?{tag}>"
        ))
        .unwrap();
        if let Some(cap) = re.captures(reel) {
            return Some(cap.get(1).unwrap().as_str());
        }
    }
    None
}

/// ClairMeta keys per-asset encryption off `<KeyId>` presence in the CPL.
/// An asset carries a `<KeyId>` exactly when its essence is encrypted.
fn is_encrypted(block: &str) -> bool {
    key_id_count(block) > 0
}

fn encrypted_str(block: &str) -> String {
    if is_encrypted(block) {
        "encrypted".into()
    } else {
        "clear".into()
    }
}

/// Reel elements that name real essence, so the ones that can be encrypted.
/// `MainMarkers` is deliberately absent: it carries no essence and so never a
/// `<KeyId>`, and counting it would make every encrypted DCP look partial.
const ESSENCE_TRACKS: [&str; 5] = [
    "MainPicture",
    "MainStereoscopicPicture",
    "MainSound",
    "MainSubtitle",
    "(?:Main)?ClosedCaption",
];

/// A composition must be wholly encrypted or wholly clear. Mixing the two
/// leaves part of the content playable by anyone while the rest needs a KDM,
/// and distributors reject the result even though each asset is well formed.
pub fn check_partial_encryption(cpl_path: &Path) -> Vec<Note> {
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return Vec::new();
    };

    let mut encrypted = Vec::new();
    let mut clear = Vec::new();
    for element in ESSENCE_TRACKS {
        for cap in track_regex(element).captures_iter(&content) {
            let block = cap.get(1).unwrap().as_str();
            let name = element.replace("(?:Main)?", "");
            if is_encrypted(block) {
                encrypted.push(name);
            } else {
                clear.push(name);
            }
        }
    }
    if encrypted.is_empty() || clear.is_empty() {
        return Vec::new();
    }
    vec![
        Note::error(
            Code::PartiallyEncrypted,
            format!(
                "composition mixes encrypted ({}) and clear ({}) essence; it must be wholly one or the other",
                encrypted.join(", "),
                clear.join(", ")
            ),
        )
        .with_file(cpl_path),
    ]
}

// ─── Playback compatibility ───────────────────────────────────────────────────

/// Rules about what installed equipment will actually play, as against what the
/// specifications permit. Everything here is a warning: the package conforms,
/// but shipping it risks a projector that cannot show it or a distributor QC
/// rejection, and that is worth saying before the DCP leaves the building.
pub fn check_playback_compatibility(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
) -> Vec<Note> {
    let mut notes = Vec::new();
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let warn = |code: Code, message: String| Note::warning(code, message).with_file(cpl_path);

    // one rate for the composition: the reels are already required to agree
    if let Some((numerator, denominator)) = first_picture_edit_rate(&content)
        && let Ok(frames_per_second) = u32::try_from(numerator / denominator.max(1))
        && let Some(message) = crate::server_compatibility::frame_rate_not_widely_played(
            frames_per_second,
            standard == Standard::Interop,
        )
    {
        notes.push(warn(Code::ProjectorFrameRateSupport, message));
    }

    // 4K 3D doubles an already-demanding decode; very few projectors manage it
    if let Some(block) = stereoscopic_picture_blocks(&content).first() {
        match asset_file(block, id_to_file).and_then(|path| picture_stored_width(&path)) {
            Some(width) => notes.extend(
                crate::server_compatibility::four_k_stereoscopic(width, true)
                    .map(|message| warn(Code::ProjectorFourKStereoSupport, message)),
            ),
            None => notes.push(warn(
                Code::CheckSkipped,
                "the 4K 3D playback check did not run: the stereoscopic picture essence would not read, so its stored width is unknown".into(),
            )),
        }
    }

    notes.extend(picture_size_and_rate_notes(&content, id_to_file, cpl_path));

    if let Some(channels) = first_sound_channel_count_of_cpl(cpl_path, id_to_file)
        && let Some(message) = crate::server_compatibility::unexpected_sound_channel_count(channels)
    {
        notes.push(warn(Code::DistributorAudioChannelCount, message));
    }

    notes
}

fn picture_size_and_rate_notes(
    content: &str,
    id_to_file: &HashMap<String, PathBuf>,
    cpl_path: &Path,
) -> Vec<Note> {
    use crate::server_compatibility::{
        flat_at_25_fps, four_k_above_30_fps, picture_size_rules_apply,
    };

    let Some((numerator, denominator)) = first_picture_edit_rate(content) else {
        return Vec::new();
    };
    let Ok(frames_per_second) = u32::try_from(numerator / denominator.max(1)) else {
        return Vec::new();
    };
    if !picture_size_rules_apply(frames_per_second) {
        return Vec::new();
    }
    let warn = |code: Code, message: String| Note::warning(code, message).with_file(cpl_path);

    let picture_path = first_picture_block(content).and_then(|block| asset_file(block, id_to_file));
    let Some((width, height)) = picture_path.and_then(|path| probe_picture_size(&path)) else {
        return vec![warn(
            Code::CheckSkipped,
            format!(
                "the Flat and 4K playback checks at {frames_per_second} fps did not run: the picture essence would not read, so its stored size is unknown"
            ),
        )];
    };

    let mut notes = Vec::new();
    if let Some(message) = flat_at_25_fps(width, height, frames_per_second) {
        notes.push(warn(Code::ProjectorFlatAt25Support, message));
    }
    if let Some(message) = four_k_above_30_fps(width, frames_per_second) {
        notes.push(warn(Code::ProjectorFourKHighFrameRateSupport, message));
    }
    notes
}

fn first_picture_block(content: &str) -> Option<&str> {
    let picture_re = regex_lite::Regex::new(PICTURE_TRACK_PATTERN).unwrap();
    Some(picture_re.captures(content)?.get(1)?.as_str())
}

/// EditRate of the first picture asset in the composition, whichever track type
/// carries it.
fn first_picture_edit_rate(content: &str) -> Option<(u64, u64)> {
    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").ok()?;
    reel_re
        .captures_iter(content)
        .find_map(|c| reel_picture_edit_rate(c.get(1).unwrap().as_str()))
}

// ─── Stereoscopic 3D ──────────────────────────────────────────────────────────

/// Check stereoscopic (ST 429-10) reels: eye consistency, duration, the doubled
/// FrameRate = 2x EditRate relationship, and that the essence is really a
/// stereoscopic J2K track where the MXF is available.
pub fn check_stereo(cpl_path: &Path, id_to_file: &HashMap<String, PathBuf>) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let stereo_reels = stereoscopic_picture_blocks(&content);

    if stereo_reels.is_empty() {
        return notes; // Not a 3D DCP
    }

    let stereo_err = |msg: String| Note {
        severity: Severity::Error,
        code: Code::StereoMismatch,
        message: msg,
        file: Some(cpl_path.to_path_buf()),
        line: 0,
    };

    for (i, block) in stereo_reels.iter().enumerate() {
        // Interop: check for LeftEye / RightEye sub-elements
        let has_left = block.contains("<LeftEye>");
        let has_right = block.contains("<RightEye>");

        if has_left || has_right {
            if !has_left {
                notes.push(stereo_err(format!(
                    "Stereoscopic reel {} missing LeftEye",
                    i + 1
                )));
            }
            if !has_right {
                notes.push(stereo_err(format!(
                    "Stereoscopic reel {} missing RightEye",
                    i + 1
                )));
            }
        }

        // Check Duration <= IntrinsicDuration
        let duration = extract_u64(block, "Duration");
        let intrinsic = extract_u64(block, "IntrinsicDuration");
        if let (Some(d), Some(intr)) = (duration, intrinsic)
            && d > intr
        {
            notes.push(stereo_err(format!(
                "Stereoscopic reel {} Duration exceeds IntrinsicDuration",
                i + 1
            )));
        }

        // ST 429-10: the interleaved L/R essence carries two frames per edit
        // unit, so FrameRate must be exactly twice EditRate.
        if let (Some((er_n, er_d)), Some((fr_n, fr_d))) = (
            extract_rate(block, "EditRate"),
            extract_rate(block, "FrameRate"),
        ) && !(fr_n == er_n * 2 && fr_d == er_d)
        {
            notes.push(stereo_err(format!(
                "Stereoscopic reel {} FrameRate {fr_n} {fr_d} is not twice EditRate {er_n} {er_d}",
                i + 1
            )));
        }

        // Confirm the referenced essence is a stereoscopic J2K MXF when present.
        if let Some(path) = asset_file(block, id_to_file)
            && probe_picture_is_stereo(&path) == Some(false)
        {
            notes.push(stereo_err(format!(
                "Stereoscopic reel {} references a non-stereoscopic J2K essence",
                i + 1
            )));
        }
    }

    notes
}

// ─── Marker Validation ────────────────────────────────────────────────────────

/// Validate markers (FFMC, LFMC, etc.) are present and well-formed.
pub fn check_markers(cpl_path: &Path, strict: bool) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    // Find MainMarkers / MarkerAsset blocks
    let markers_re = regex_lite::Regex::new(
        r"<(?:MainMarkers|MarkerAsset)>([\s\S]*?)</(?:MainMarkers|MarkerAsset)>",
    )
    .unwrap();
    let marker_blocks: Vec<&str> = markers_re
        .captures_iter(&content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();

    if marker_blocks.is_empty() {
        return notes;
    }

    let mut found_markers = HashSet::new();

    let marker_re = regex_lite::Regex::new(r"<Marker>([\s\S]*?)</Marker>").unwrap();
    for block in &marker_blocks {
        for cap in marker_re.captures_iter(block) {
            let m_block = cap.get(1).unwrap().as_str();
            let label = extract_tag(m_block, "Label").unwrap_or_default();
            if !label.is_empty() {
                found_markers.insert(label.clone());
            }

            // Check Offset is present
            if extract_tag(m_block, "Offset").is_none() {
                notes.push(Note {
                    severity: Severity::Warning,
                    code: Code::MarkerInvalid,
                    message: format!("Marker '{label}' missing Offset"),
                    file: Some(cpl_path.to_path_buf()),
                    line: 0,
                });
            }
        }
    }

    if strict {
        // Bv2.1 requires FFOC and LFOC in every composition, FFMC and FFEC only
        // in a feature (libdcp MISSING_FFMC_IN_FEATURE / MISSING_FFEC_IN_FEATURE)
        let kind_re = regex_lite::Regex::new(r"<ContentKind[^>]*>([^<]*)<").unwrap();
        let is_feature = kind_re
            .captures(&content)
            .is_some_and(|c| c[1].trim().eq_ignore_ascii_case("feature"));
        let mut required = vec![
            ("FFOC", "First Frame of Composition", Severity::Warning),
            ("LFOC", "Last Frame of Composition", Severity::Warning),
        ];
        if is_feature {
            required.push(("FFMC", "First Frame of Moving Content", Severity::Error));
            required.push(("FFEC", "First Frame of End Credits", Severity::Error));
        }
        for (label, desc, severity) in &required {
            if !found_markers.contains(*label) {
                notes.push(Note {
                    severity: *severity,
                    code: Code::MarkerMissing,
                    message: format!("Required marker missing: {label} ({desc})"),
                    file: Some(cpl_path.to_path_buf()),
                    line: 0,
                });
            }
        }

        // Recommended markers
        let recommended = [
            ("FFTC", "First Frame of Title Credits"),
            ("LFTC", "Last Frame of Title Credits"),
            ("FFOI", "First Frame of Intermission"),
            ("LFOI", "Last Frame of Intermission"),
            ("FFEC", "First Frame of End Credits"),
            ("LFEC", "Last Frame of End Credits"),
            ("FFMC", "First Frame of Moving Content"),
            ("LFMC", "Last Frame of Moving Content"),
        ];
        for (label, desc) in recommended {
            if required.iter().any(|(r, _, _)| *r == label) {
                continue;
            }
            if !found_markers.contains(label) {
                notes.push(Note {
                    severity: Severity::Info,
                    code: Code::MarkerMissing,
                    message: format!("Recommended marker not present: {label} ({desc})"),
                    file: Some(cpl_path.to_path_buf()),
                    line: 0,
                });
            }
        }
    }

    // FFOC/LFOC offset checks (SMPTE Bv2.1, matching libdcp/DCP-o-matic): FFOC in
    // the first reel must be at offset 1, LFOC in the last reel one less than that
    // reel's duration. The markers above are collected globally, so the per-reel
    // offset rule needs a separate reel scan.
    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let reels: Vec<&str> = reel_re
        .captures_iter(&content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    if let Some(first) = reels.first()
        && let Some(off) = marker_offset(first, "FFOC")
        && off != 1
    {
        notes.push(
            Note::warning(
                Code::MarkerInvalid,
                format!("The FFOC marker is {off} instead of 1"),
            )
            .with_file(cpl_path),
        );
    }
    if let Some(last) = reels.last()
        && let Some(off) = marker_offset(last, "LFOC")
        && let Some(dur) = reel_picture_duration(last)
        && off != dur.saturating_sub(1)
    {
        notes.push(
            Note::warning(
                Code::MarkerInvalid,
                format!(
                    "The LFOC marker is {off} instead of 1 less than the duration of the last reel"
                ),
            )
            .with_file(cpl_path),
        );
    }

    notes
}

/// Offset of the first Marker carrying `label` in a reel, if present.
fn marker_offset(reel: &str, label: &str) -> Option<u64> {
    let marker_re = regex_lite::Regex::new(r"<Marker>([\s\S]*?)</Marker>").unwrap();
    for cap in marker_re.captures_iter(reel) {
        let m = cap.get(1).unwrap().as_str();
        if extract_tag(m, "Label").as_deref() == Some(label) {
            return extract_u64(m, "Offset");
        }
    }
    None
}

const PICTURE_TRACK_PATTERN: &str = r"<(?:[\w-]+:)?(?:MainPicture|MainImage|MainStereoscopicPicture)(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?(?:MainPicture|MainImage|MainStereoscopicPicture)>";

/// Play duration of a reel's picture track.
fn reel_picture_duration(reel: &str) -> Option<u64> {
    let pic_re = regex_lite::Regex::new(PICTURE_TRACK_PATTERN).unwrap();
    let block = pic_re.captures(reel)?.get(1)?.as_str();
    extract_u64(block, "Duration")
}

/// Picture-track edit rate of a reel, as (num, den).
fn reel_picture_edit_rate(reel: &str) -> Option<(u64, u64)> {
    let pic_re = regex_lite::Regex::new(PICTURE_TRACK_PATTERN).unwrap();
    let block = pic_re.captures(reel)?.get(1)?.as_str();
    extract_rate(block, "EditRate")
}

// ─── Cross-Reference Integrity ────────────────────────────────────────────────

/// Verify that asset IDs referenced in CPLs exist in the known set (ASSETMAP/PKL).
///
/// OV-aware: when `ov_asset_ids` is `Some`, a reference that resolves in the OV
/// package passes and a reference in neither package is a real break. When no OV
/// is supplied, an unresolved ref means the package is a version file (VF)
/// referencing an external OV: this matches ClairMeta, which classifies any CPL
/// asset missing locally as VF. Since a legitimate VF ref and a corrupt one are
/// indistinguishable without the OV, unresolved refs are reported once as
/// [`Code::SupplementalOvNotProvided`] (a warning), not a hard error. Supply
/// `--ov` to turn genuinely broken refs back into errors.
pub fn check_cross_references(
    known_asset_ids: &[String],
    ov_asset_ids: Option<&HashSet<String>>,
    cpl_paths: &[PathBuf],
) -> Vec<Note> {
    use dcpdoctor_imf::{RefStatus, resolve_track_ref};

    let mut notes = Vec::new();

    let known_ids: HashSet<String> = known_asset_ids
        .iter()
        .map(|id| id.strip_prefix("urn:uuid:").unwrap_or(id).to_string())
        .collect();
    let empty = HashSet::new();
    let ov_ids = ov_asset_ids.unwrap_or(&empty);
    let ov_provided = ov_asset_ids.is_some();

    let id_re = regex_lite::Regex::new(r"<Id>(urn:uuid:[^<]+)</Id>").unwrap();

    let mut needs_ov = 0usize;
    for cpl_path in cpl_paths {
        let Ok(content) = std::fs::read_to_string(cpl_path) else {
            continue;
        };

        // Only check IDs within blocks that reference external asset files.
        // MainMarkers is an inline marker track (no file in the ASSETMAP), so it
        // is deliberately excluded to avoid false CrossRefBroken errors. The
        // optional prefix/attributes match the msp-cpl (429-10 stereo) and axd
        // (429-18 aux data) namespaced forms real DCPs emit.
        let asset_block_re = regex_lite::Regex::new(
            r"<(?:[\w-]+:)?(?:MainPicture|MainSound|MainSubtitle|MainStereoscopicPicture|(?:Main)?ClosedCaption|MainImage|AuxData)(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?(?:MainPicture|MainSound|MainSubtitle|MainStereoscopicPicture|(?:Main)?ClosedCaption|MainImage|AuxData)>",
        ).unwrap();

        for block_cap in asset_block_re.captures_iter(&content) {
            let block = block_cap.get(1).unwrap().as_str();
            for id_cap in id_re.captures_iter(block) {
                let raw_id = &id_cap[1];
                let normalized = raw_id
                    .strip_prefix("urn:uuid:")
                    .unwrap_or(raw_id)
                    .to_string();
                match resolve_track_ref(&normalized, &known_ids, ov_ids, ov_provided) {
                    RefStatus::Local | RefStatus::Ov => {}
                    RefStatus::BrokenWithOv => notes.push(Note {
                        severity: Severity::Error,
                        code: Code::CrossRefBroken,
                        message: format!(
                            "CPL references asset {normalized} not found in this package or the OV"
                        ),
                        file: Some(cpl_path.clone()),
                        line: 0,
                    }),
                    RefStatus::UnresolvedNoOv => needs_ov += 1,
                }
            }
        }
    }

    if needs_ov > 0 {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::SupplementalOvNotProvided,
            message: format!(
                "Supplemental DCP references {needs_ov} asset(s) not in this package; supply the OV with --ov to fully validate"
            ),
            file: None,
            line: 0,
        });
    }

    notes
}

// ─── Supplemental DCP Detection ───────────────────────────────────────────────

/// Whether a CPL's XML marks it as a supplemental/version-file package.
fn cpl_is_supplemental(content: &str) -> bool {
    content.contains("<OPL>")
        || content.contains("<OriginalPackagingList")
        || content.contains("<OriginalFileName")
}

/// Detect if CPLs are supplemental/version-file packages (OPL references).
pub fn check_supplemental(cpl_paths: &[PathBuf]) -> Vec<Note> {
    let mut notes = Vec::new();

    for cpl_path in cpl_paths {
        let Ok(content) = std::fs::read_to_string(cpl_path) else {
            continue;
        };

        if cpl_is_supplemental(&content) {
            notes.push(Note {
                severity: Severity::Info,
                code: Code::SupplementalOplMissing,
                message: "CPL appears to be a supplemental/version file package".into(),
                file: Some(cpl_path.clone()),
                line: 0,
            });
        }
    }

    notes
}

// ─── Audio Channel Labeling ───────────────────────────────────────────────────

/// Warn if sound reels lack MCA (ST 429-12) channel labeling. The labels live in
/// the sound MXF header, not the CPL, so when the essence is available its MCA
/// subdescriptors are read directly; only for XML-only validation (no readable
/// MXF) does this fall back to grepping the CPL for the label markers.
pub fn check_audio_channels(cpl_path: &Path, id_to_file: &HashMap<String, PathBuf>) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let sound_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?(?:MainSound|MainAudio)(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?(?:MainSound|MainAudio)>",
    )
    .unwrap();

    for (i, cap) in sound_re.captures_iter(&content).enumerate() {
        let block = cap.get(1).unwrap().as_str();

        // prefer the real MXF subdescriptors; fall back to the CPL markers only
        // when the essence is missing or unreadable
        let has_labels = match asset_file(block, id_to_file).and_then(|p| probe_sound_has_mca(&p)) {
            Some(present) => present,
            None => {
                block.contains("MCALabelDictionaryId") || block.contains("SoundFieldGroupLinkId")
            }
        };

        if !has_labels {
            notes.push(Note {
                severity: Severity::Info,
                code: Code::SoundInvalidChannelCount,
                message: format!("Reel {} sound has no MCA channel labeling metadata", i + 1),
                file: Some(cpl_path.to_path_buf()),
                line: 0,
            });
        }
    }

    notes
}

// ─── Auxiliary Data (ST 429-18) ───────────────────────────────────────────────

/// Surface an INFO for each ST 429-18 auxiliary-data track (e.g. Dolby Atmos
/// IAB). The AuxData element carries a DataType UL; where the MXF is available
/// its essence type enriches the note. Also checks the aux duration against the
/// reel's picture duration (ClairMeta `check_cpl_reel_duration_picture_aux`).
/// Cross-refs and PKL hashes for the aux asset are covered by the generic
/// asset checks.
pub fn check_aux_data(cpl_path: &Path, id_to_file: &HashMap<String, PathBuf>) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let aux_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?AuxData(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?AuxData>",
    )
    .unwrap();
    let pic_re = regex_lite::Regex::new(
        r"<(?:MainPicture|MainStereoscopicPicture|MainImage)(?:\s[^>]*)?>([\s\S]*?)</(?:MainPicture|MainStereoscopicPicture|MainImage)>",
    )
    .unwrap();

    for (i, reel_cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = reel_cap.get(1).unwrap().as_str();
        let Some(cap) = aux_re.captures(reel) else {
            continue;
        };
        let block = cap.get(1).unwrap().as_str();
        let is_atmos = block.contains("0e090604") // Dolby Atmos IAB data-essence UL
            || content.contains("dolby.com/schemas/2012/AD");
        let kind = if is_atmos {
            "Dolby Atmos / IAB"
        } else {
            "data-essence"
        };

        let mut msg = format!(
            "Reel {} carries a ST 429-18 auxiliary-data track ({kind})",
            i + 1
        );
        if let Some(path) = asset_file(block, id_to_file)
            && let Some(s) = path.to_str()
            && let Ok(etype) = asdcplib::essence_type(s)
        {
            msg.push_str(&format!("; essence {etype:?}"));
        }

        notes.push(Note::info(Code::AuxDataDetected, msg).with_file(cpl_path));

        let aux_dur = extract_u64(block, "Duration");
        let pic_dur = pic_re
            .captures(reel)
            .and_then(|c| extract_u64(c.get(1).unwrap().as_str(), "Duration"));
        // ST 429-2 §9.4: aux data is not timed text, so its Duration shall equal
        // the reel's picture duration.
        if let (Some(a), Some(p)) = (aux_dur, pic_dur)
            && a != p
        {
            notes.push(
                Note::error(
                    Code::CplMismatchedDurations,
                    format!(
                        "Reel {} aux-data duration {a} differs from picture duration {p}",
                        i + 1
                    ),
                )
                .with_file(cpl_path),
            );
        }
    }

    notes
}

// ─── CPL Label / Metadata ─────────────────────────────────────────────────────

/// Check a CPL for the identifying metadata every DCI CPL carries (ClairMeta
/// `check_cpl_metadata`). ContentVersion is SMPTE-only (Interop CPLs have none),
/// so it is scoped to that standard to avoid false positives on Interop.
pub fn check_cpl_metadata(cpl_path: &Path, standard: Standard) -> Vec<Note> {
    let mut notes = Vec::new();

    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };
    if !content.contains("CompositionPlaylist") {
        return notes;
    }

    let has = |tag: &str| extract_tag(&content, tag).is_some_and(|v| !v.trim().is_empty());

    if !has("ContentTitleText") {
        notes.push(
            Note::error(Code::MissingRequiredElement, "CPL missing ContentTitleText")
                .with_file(cpl_path),
        );
    }
    if !has("IssueDate") {
        notes.push(
            Note::warning(Code::MissingRequiredElement, "CPL missing IssueDate")
                .with_file(cpl_path),
        );
    }
    if standard == Standard::Smpte && !has("ContentVersion") {
        notes.push(
            Note::error(
                Code::MissingRequiredElement,
                "SMPTE CPL missing ContentVersion metadata",
            )
            .with_file(cpl_path),
        );
    }

    notes
}

// ─── Package File Hygiene ─────────────────────────────────────────────────────

/// Flag package-directory files that are neither referenced by the ASSETMAP nor
/// a standard package descriptor (ASSETMAP/VOLINDEX), plus any zero-byte file.
/// Mirrors ClairMeta's foreign-file and empty-file hygiene checks.
pub fn check_package_files(dcp_dir: &Path, referenced_paths: &[String]) -> Vec<Note> {
    let mut notes = Vec::new();
    let referenced: HashSet<&str> = referenced_paths.iter().map(String::as_str).collect();

    let Ok(entries) = std::fs::read_dir(dcp_dir) else {
        return notes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();

        // zero-byte files are always a hard error, descriptor or not
        if entry.metadata().map(|m| m.len()).unwrap_or(1) == 0 {
            notes.push(
                Note::error(
                    Code::EmptyFileInPackage,
                    format!("Zero-byte file in package: {name}"),
                )
                .with_file(&path),
            );
            continue;
        }

        // ASSETMAP/VOLINDEX are legitimate but never listed in the ASSETMAP
        let is_descriptor = matches!(
            name.to_ascii_uppercase().as_str(),
            "ASSETMAP" | "ASSETMAP.XML" | "VOLINDEX" | "VOLINDEX.XML"
        );
        if is_descriptor {
            continue;
        }

        if !referenced.contains(name.as_str()) {
            notes.push(
                Note::warning(
                    Code::ForeignFileInPackage,
                    format!("File in package not referenced by the ASSETMAP: {name}"),
                )
                .with_file(&path),
            );
        }
    }

    notes
}

// ─── MainSoundConfiguration (ST 429-16) ───────────────────────────────────────

/// The ST 428-12 and ISDCF channel labels a MainSoundConfiguration channel slot
/// is expected to carry. '-' marks an unused slot (ST 429-16). A well-formed
/// label outside this set is a warning, not an error: the set is what is known,
/// not what the grammar allows. DBOX2 is the secondary D-BOX motion code stream
/// of D-BOX Technical Note 124-915-0001-A04 Table 9, which ISDCF Doc 4 points at.
const SOUND_CHANNEL_LABELS: &[&str] = &[
    "L", "R", "C", "LFE", "Ls", "Rs", "Lss", "Rss", "Lrs", "Rrs", "Lc", "Rc", "Cs", "Ts", "Lw",
    "Rw", "Lsd", "Rsd", "Lts", "Rts", "HI", "VI", "VIN", "DBOX", "DBOX2", "FSK", "SLVS", "Sign",
    "-",
];

/// Longest channel token ST 429-16 section 4.4.2.10 allows.
const MAX_SOUND_CHANNEL_TOKEN_LEN: usize = 6;

fn composition_metadata_asset(cpl: &str) -> Option<&str> {
    let meta_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?CompositionMetadataAsset(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?CompositionMetadataAsset>",
    )
    .unwrap();
    Some(meta_re.captures(cpl)?.get(1)?.as_str())
}

pub(crate) fn main_sound_configuration(cpl: &str) -> Option<String> {
    extract_ns_tag(composition_metadata_asset(cpl)?, "MainSoundConfiguration")
}

pub(crate) fn sound_track_files(cpl: &str, id_to_file: &HashMap<String, PathBuf>) -> Vec<PathBuf> {
    let sound_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSound(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSound>",
    )
    .unwrap();
    sound_re
        .captures_iter(cpl)
        .filter_map(|block| asset_file(block.get(1)?.as_str(), id_to_file))
        .collect()
}

/// Validate the SMPTE ST 429-16 MainSoundConfiguration in a CPL's
/// CompositionMetadataAsset. Section 4.4.2.10 gives a grammar rather than a list
/// of labels: a soundfield token, a '/', then channels separated by ',', each
/// channel either '-' or one to six alphanumerics. A channel that ST 428-12
/// defines a symbol for should use that symbol, which makes an unknown but
/// well-formed label a warning and a value outside the grammar an error. The
/// declared channel count must also match the referenced MainSound MXF
/// (`actual_channels`). Interop CPLs carry no CompositionMetadataAsset, so this
/// is SMPTE-only. Garbage like "None" (a real easyDCP output) has no '/' and is
/// an error.
pub fn check_main_sound_configuration(
    cpl_path: &Path,
    standard: Standard,
    actual_channels: Option<u32>,
) -> Vec<Note> {
    let mut notes = Vec::new();
    if standard != Standard::Smpte {
        return notes;
    }
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    // act only where CompositionMetadataAsset is present; its absence is a
    // separate Bv2.1 concern handled elsewhere
    let Some(meta) = composition_metadata_asset(&content) else {
        return notes;
    };

    let Some(cfg) = extract_ns_tag(meta, "MainSoundConfiguration").filter(|v| !v.is_empty()) else {
        notes.push(
            Note::warning(
                Code::MainSoundConfigInvalid,
                "SMPTE CPL has CompositionMetadataAsset but no MainSoundConfiguration",
            )
            .with_file(cpl_path),
        );
        return notes;
    };

    let msc_err = |msg: String| Note::error(Code::MainSoundConfigInvalid, msg).with_file(cpl_path);

    // format: "<soundfield>/<ch>,<ch>,..." e.g. "51/L,R,C,LFE,Ls,Rs"
    let Some((soundfield, channels)) = cfg.split_once('/') else {
        notes.push(msc_err(format!(
            "MainSoundConfiguration '{cfg}' is not in <soundfield>/<channels> form"
        )));
        return notes;
    };
    let channel_list: Vec<&str> = channels.split(',').map(str::trim).collect();
    if soundfield.trim().is_empty() || channel_list.iter().any(|c| c.is_empty()) {
        notes.push(msc_err(format!(
            "MainSoundConfiguration '{cfg}' has an empty soundfield or channel"
        )));
        return notes;
    }
    for ch in &channel_list {
        let well_formed = *ch == "-"
            || (ch.len() <= MAX_SOUND_CHANNEL_TOKEN_LEN
                && ch.chars().all(|c| c.is_ascii_alphanumeric()));
        if !well_formed {
            notes.push(msc_err(format!(
                "MainSoundConfiguration '{cfg}' channel '{ch}' is not '-' or one to six alphanumerics"
            )));
            return notes;
        }
        if !SOUND_CHANNEL_LABELS.contains(ch) {
            notes.push(
                Note::warning(
                    Code::MainSoundConfigInvalid,
                    format!(
                        "MainSoundConfiguration '{cfg}' channel label '{ch}' is not an ST 428-12 symbol"
                    ),
                )
                .with_file(cpl_path),
            );
        }
    }

    let declared = channel_list.len();
    if let Some(actual) = actual_channels
        && actual as usize != declared
    {
        notes.push(
            Note::error(
                Code::SoundInvalidChannelCount,
                format!(
                    "MainSoundConfiguration has {declared} channels but sound assets have {actual}"
                ),
            )
            .with_file(cpl_path),
        );
    }

    notes
}

/// Channel count of a CPL's first MainSound MXF, read from the essence. Used to
/// feed [`check_main_sound_configuration`]'s cross-check. `None` when no readable
/// sound essence is available (XML-only validation).
pub fn first_sound_channel_count_of_cpl(
    cpl_path: &Path,
    id_to_file: &HashMap<String, PathBuf>,
) -> Option<u32> {
    let content = std::fs::read_to_string(cpl_path).ok()?;
    let sound_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSound(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSound>",
    )
    .unwrap();
    let block = sound_re.captures(&content)?.get(1)?.as_str();
    let path = asset_file(block, id_to_file)?;
    let s = path.to_str()?;
    let mut reader = asdcplib::pcm::MxfReader::new();
    reader.open_read(s).ok()?;
    Some(reader.audio_descriptor().ok()?.channel_count)
}

// ─── First Subtitle Timing (Bv2.1) ────────────────────────────────────────────

/// Bv2.1: the first displayable timed-text event should start at least 4s after
/// the composition start. Only the first reel matters, and subtitle assets with
/// zero Subtitle instances (empty placeholders, common in encrypted SMPTE DCPs)
/// are ignored, avoiding DCP-o-matic bug #2757's false positive.
pub fn check_first_subtitle_timing(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
) -> Vec<Note> {
    let mut notes = Vec::new();
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let Some(first_reel) = reel_re
        .captures(&content)
        .map(|c| c.get(1).unwrap().as_str())
    else {
        return notes;
    };

    let sub_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSubtitle(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSubtitle>",
    )
    .unwrap();
    let Some(sub) = sub_re
        .captures(first_reel)
        .map(|c| c.get(1).unwrap().as_str())
    else {
        return notes; // no subtitle in the first reel
    };

    let TimedTextSource::Document(xml) = timed_text_source(sub, id_to_file, keys) else {
        // essence absent or unreadable; check_timed_text_content reports the
        // encrypted case once for the whole CPL rather than each rule saying it
        return notes;
    };

    // reel edit rate converts frame-based times / the entry point to seconds
    let fps = extract_rate(sub, "EditRate")
        .or_else(|| reel_picture_edit_rate(first_reel))
        .map(|(n, d)| n as f64 / d.max(1) as f64)
        .unwrap_or(24.0);
    let entry = extract_u64(sub, "EntryPoint").unwrap_or(0) as f64 / fps;

    let time_re = regex_lite::Regex::new(r#"TimeIn\s*=\s*"([^"]*)""#).unwrap();
    let mut earliest: Option<f64> = None;
    for cap in time_re.captures_iter(&xml) {
        let Some(t) = subtitle_time_seconds(&cap[1], standard, fps) else {
            continue;
        };
        let shown = t - entry;
        if shown < 0.0 {
            continue; // before the reel entry point, not displayed here
        }
        earliest = Some(earliest.map_or(shown, |e| e.min(shown)));
    }

    // no parseable Subtitle events means an empty placeholder, nothing to flag
    let Some(first) = earliest else {
        return notes;
    };
    if first < 4.0 {
        notes.push(
            Note::warning(
                Code::SubtitleFirstEventEarly,
                format!(
                    "First subtitle appears {first:.1}s after composition start, less than the Bv2.1 minimum of 4s"
                ),
            )
            .with_file(cpl_path),
        );
    }

    notes
}

// ─── Timed-text reel structure (Bv2.1 §8.3.2) ─────────────────────────────────

/// The two timed-text track kinds a CPL reel can carry, and how the CPL names
/// them. `MainClosedCaption` is the digicine CC-CPL spelling real packages ship.
const TIMED_TEXT_TRACKS: [(TimedTextKind, &str); 2] = [
    (TimedTextKind::Subtitle, "MainSubtitle"),
    (TimedTextKind::ClosedCaption, "(?:Main)?ClosedCaption"),
];

fn track_regex(element: &str) -> regex_lite::Regex {
    regex_lite::Regex::new(&format!(
        r"<(?:[\w-]+:)?{element}(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?{element}>"
    ))
    .unwrap()
}

/// Reel-level timed-text rules that need the whole CPL rather than one document:
/// every timed-text asset must declare a zero `EntryPoint` (Bv2.1 §8.3.2); a
/// composition with subtitles must carry them on every reel and the same number
/// of closed captions on each; every subtitle asset must declare the same
/// `Language`; and no cue may run past the reel holding it.
pub fn check_timed_text_reels(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
) -> Vec<Note> {
    let mut notes = Vec::new();
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let reels: Vec<&str> = reel_re
        .captures_iter(&content)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    if reels.is_empty() {
        return notes;
    }

    let mut reels_with_subtitle = 0usize;
    let mut caption_counts: Vec<usize> = Vec::new();
    let mut language: Option<String> = None;
    let mut mismatched_language = false;

    for (reel_index, reel) in reels.iter().enumerate() {
        let mut captions_here = 0usize;
        let mut subtitle_here = false;
        for (kind, element) in TIMED_TEXT_TRACKS {
            for cap in track_regex(element).captures_iter(reel) {
                let block = cap.get(1).unwrap().as_str();
                match kind {
                    TimedTextKind::Subtitle => subtitle_here = true,
                    TimedTextKind::ClosedCaption => captions_here += 1,
                }
                notes.extend(entry_point_notes(block, kind, reel_index, cpl_path));

                let TimedTextSource::Document(xml) = timed_text_source(block, id_to_file, keys)
                else {
                    continue; // absence and encryption are reported once per CPL
                };
                if let TimedTextKind::Subtitle = kind
                    && let Some(found) = element_text(&xml, "Language")
                {
                    match &language {
                        None => language = Some(found),
                        Some(first) if *first != found => mismatched_language = true,
                        Some(_) => {}
                    }
                }
                let fps = extract_rate(block, "EditRate")
                    .or_else(|| reel_picture_edit_rate(reel))
                    .map(|(n, d)| n as f64 / d.max(1) as f64)
                    .unwrap_or(24.0);
                notes.extend(reel_boundary_notes(
                    &xml, block, reel, standard, fps, reel_index, cpl_path,
                ));
            }
        }
        reels_with_subtitle += usize::from(subtitle_here);
        caption_counts.push(captions_here);
    }

    if reels_with_subtitle > 0 && reels_with_subtitle < reels.len() {
        notes.push(
            Note::error(
                Code::SubtitleMissingFromReel,
                format!(
                    "{reels_with_subtitle} of {} reels carry a MainSubtitle; a composition with subtitles must have one on every reel",
                    reels.len()
                ),
            )
            .with_file(cpl_path),
        );
    }
    if let (Some(fewest), Some(most)) = (caption_counts.iter().min(), caption_counts.iter().max())
        && fewest != most
    {
        notes.push(
            Note::error(
                Code::ClosedCaptionCountMismatch,
                format!(
                    "reels carry between {fewest} and {most} closed captions; every reel must carry the same number"
                ),
            )
            .with_file(cpl_path),
        );
    }
    if mismatched_language {
        notes.push(
            Note::error(
                Code::SubtitleLanguageMismatch,
                "subtitle assets do not all declare the same <Language>".to_string(),
            )
            .with_file(cpl_path),
        );
    }

    notes
}

/// Bv2.1 §8.3.2: a timed-text reel asset must declare `<EntryPoint>`, and it
/// must be zero. A non-zero entry point makes the player drop the head of the
/// document, which reads on screen as missing subtitles rather than as an error.
fn entry_point_notes(
    block: &str,
    kind: TimedTextKind,
    reel_index: usize,
    cpl_path: &Path,
) -> Vec<Note> {
    let (track, code) = match kind {
        TimedTextKind::Subtitle => ("MainSubtitle", Code::SubtitleEntryPoint),
        TimedTextKind::ClosedCaption => ("ClosedCaption", Code::ClosedCaptionEntryPoint),
    };
    let Some(entry) = extract_u64(block, "EntryPoint") else {
        return vec![
            Note::error(
                code,
                format!("Reel {} {track} has no <EntryPoint>", reel_index + 1),
            )
            .with_file(cpl_path),
        ];
    };
    if entry == 0 {
        return Vec::new();
    }
    vec![
        Note::error(
            code,
            format!(
                "Reel {} {track} <EntryPoint> is {entry}, which must be 0",
                reel_index + 1
            ),
        )
        .with_file(cpl_path),
    ]
}

/// A cue that ends after the reel does never finishes on screen: the player cuts
/// to the next reel with the text still up, or drops it outright.
#[allow(clippy::too_many_arguments)]
fn reel_boundary_notes(
    xml: &str,
    block: &str,
    reel: &str,
    standard: Standard,
    fps: f64,
    reel_index: usize,
    cpl_path: &Path,
) -> Vec<Note> {
    let Some(duration) = extract_u64(block, "Duration").or_else(|| {
        track_regex("MainPicture")
            .captures(reel)
            .and_then(|c| extract_u64(c.get(1).unwrap().as_str(), "Duration"))
    }) else {
        return Vec::new();
    };
    let reel_seconds = duration as f64 / fps;
    let entry_seconds = extract_u64(block, "EntryPoint").unwrap_or(0) as f64 / fps;

    let time_re = regex_lite::Regex::new(r#"TimeOut\s*=\s*"([^"]*)""#).unwrap();
    let latest = time_re
        .captures_iter(xml)
        .filter_map(|cap| subtitle_time_seconds(&cap[1], standard, fps))
        .fold(f64::NEG_INFINITY, f64::max);
    if latest == f64::NEG_INFINITY {
        return Vec::new();
    }
    let shown = latest - entry_seconds;
    if shown <= reel_seconds {
        return Vec::new();
    }
    vec![
        Note::error(
            Code::SubtitleOverlapsReel,
            format!(
                "Reel {}: a cue ends at {shown:.3}s, past the reel's {reel_seconds:.3}s",
                reel_index + 1
            ),
        )
        .with_file(cpl_path),
    ]
}

/// A reel's timed-text document, or why the rules could not see one.
enum TimedTextSource {
    /// the document, whether it was a loose XML asset or wrapped essence
    Document(String),
    /// encrypted essence with no usable content key, so the rules skip. `had_kdm`
    /// separates "no KDM was supplied" from "the KDM does not cover this asset".
    Encrypted { had_kdm: bool },
    /// no such asset in the package
    Unavailable,
    /// the asset is there but would not read: an MXF that will not open or yield
    /// a document, or a loose XML file that will not read
    Unreadable(PathBuf),
}

/// The timed-text document a reel asset block points at: the plain-XML asset, or
/// the ST 428-7 resource inside the MXF, decrypted with `keys` where they cover
/// it. Fonts are not read: no rule here needs them, and they are the bulk of the
/// essence.
fn timed_text_source(
    block: &str,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
) -> TimedTextSource {
    let Some(path) = asset_file(block, id_to_file) else {
        return TimedTextSource::Unavailable;
    };
    let is_xml = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"));
    if is_xml {
        return match std::fs::read_to_string(&path) {
            Ok(xml) => TimedTextSource::Document(xml),
            Err(_) => TimedTextSource::Unreadable(path),
        };
    }
    match crate::subtitle::read_wrapped_timed_text(&path, keys, crate::subtitle::FontData::Omit) {
        Some(asset) if !asset.is_unreadable() => TimedTextSource::Document(asset.xml),
        Some(_) => TimedTextSource::Encrypted {
            had_kdm: keys.has_kdm(),
        },
        None => TimedTextSource::Unreadable(path),
    }
}

/// Convert a subtitle TimeIn to seconds. SMPTE ST 428-7 uses HH:MM:SS:TTT ticks
/// (250/s); Interop uses HH:MM:SS:FF editable units; decimal HH:MM:SS.mmm is
/// taken as-is.
fn subtitle_time_seconds(s: &str, standard: Standard, fps: f64) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (hms, tail) = if s.matches(':').count() == 3 {
        let idx = s.rfind(':').unwrap();
        (&s[..idx], Some(&s[idx + 1..]))
    } else {
        (s, None)
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let (sec, milli) = match parts[2].split_once('.') {
        Some((a, b)) => (a.parse::<f64>().ok()?, b),
        None => (parts[2].parse::<f64>().ok()?, ""),
    };
    let frac = if let Some(t) = tail {
        let v: f64 = t.parse().ok()?;
        match standard {
            Standard::Interop => v / fps,
            _ => v / 250.0, // SMPTE ticks are 1/250s
        }
    } else if !milli.is_empty() {
        let take = &milli[..milli.len().min(3)];
        format!("{take:0<3}").parse::<f64>().unwrap_or(0.0) / 1000.0
    } else {
        0.0
    };
    Some(h * 3600.0 + m * 60.0 + sec + frac)
}

// ─── Timed-text content (Bv2.1 §7.2.5-7.2.7) ──────────────────────────────────
// libdcp verify.cc thresholds: subtitle lines warn at 52 chars, "max" at 79 (both
// WARNING severity there); closed-caption lines error at 32 (BV21_ERROR); more
// than 3 lines at once is a line-count violation; a cue shorter than 15 frames or
// a gap under 2 frames warns. Character counts are unicode scalar values, not
// bytes (DoM bug #3097 counted '…' as 3).

const SUBTITLE_LINE_WARN: usize = 52;
const SUBTITLE_LINE_MAX: usize = 79;
const CCAP_LINE_MAX: usize = 32;
const MAX_LINES: usize = 3;
const MIN_DURATION_FRAMES: f64 = 15.0;
const MIN_SPACING_FRAMES: i64 = 2;

#[derive(Clone, Copy)]
enum TimedTextKind {
    Subtitle,
    ClosedCaption,
}

/// Where one `<Text>` sits on screen. Both spellings of each attribute appear in
/// the wild, and a document that gives neither takes the DCST defaults.
struct Placement {
    valign: String,
    vposition: f64,
}

const DEFAULT_VALIGN: &str = "center";
const TOP_VALIGN: &str = "top";
const VALIGN_ATTRIBUTE: &str = "valign";
const DEFAULT_VPOSITION: f64 = 50.0;

/// One `<Subtitle>` cue: its in/out in seconds, one string per `<Text>` line and
/// where each of those lines sits.
struct Cue {
    in_s: f64,
    out_s: f64,
    lines: Vec<String>,
    placements: Vec<Placement>,
}

/// Bv2.1 timed-text content checks over every MainSubtitle and ClosedCaption
/// asset in the CPL. Subtitle limits are looser (warnings), closed-caption limits
/// stricter (errors); assets whose essence is missing/encrypted are skipped.
pub fn check_timed_text_content(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
) -> Vec<Note> {
    let mut notes = Vec::new();
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };

    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let sub_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSubtitle(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSubtitle>",
    )
    .unwrap();
    // the digicine CC-CPL schema names the track element MainClosedCaption,
    // which is what real Bv2.1 packages ship
    let ccap_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?(?:Main)?ClosedCaption(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?(?:Main)?ClosedCaption>",
    )
    .unwrap();

    let mut skipped = SkippedEssence::default();
    for reel_cap in reel_re.captures_iter(&content) {
        let reel = reel_cap.get(1).unwrap().as_str();
        let blocks = sub_re
            .captures_iter(reel)
            .map(|cap| (TimedTextKind::Subtitle, cap))
            .chain(
                ccap_re
                    .captures_iter(reel)
                    .map(|cap| (TimedTextKind::ClosedCaption, cap)),
            );
        for (kind, cap) in blocks {
            let block = cap.get(1).unwrap().as_str();
            content_notes(
                block,
                reel,
                kind,
                standard,
                id_to_file,
                keys,
                cpl_path,
                &mut skipped,
                &mut notes,
            );
        }
    }
    notes.extend(skipped.note(cpl_path));
    notes
}

/// Timed-text assets whose essence could not be read, so the rules below never
/// saw them. Counted per CPL and reported once: saying it per rule per asset
/// would bury the findings that did run.
#[derive(Default)]
struct SkippedEssence {
    assets: u32,
    /// true when a KDM was supplied but did not carry the asset's content key,
    /// which is an operator error rather than the ordinary no-keys case.
    had_kdm: bool,
}

impl SkippedEssence {
    /// One note stating which assets the timed-text rules could not examine.
    /// A package validated without its KDM is a normal thing to do, so that case
    /// is informational; a KDM that does not cover the essence is a warning.
    fn note(&self, cpl_path: &Path) -> Option<Note> {
        if self.assets == 0 {
            return None;
        }
        let message = format!(
            "timed-text rules did not run on {} encrypted asset(s): {}",
            self.assets,
            if self.had_kdm {
                "the KDM does not carry their content keys"
            } else {
                "no KDM and recipient key were supplied"
            }
        );
        let note = if self.had_kdm {
            Note::warning(Code::KdmRequired, message)
        } else {
            Note::info(Code::KdmRequired, message)
        };
        Some(note.with_file(cpl_path))
    }
}

#[allow(clippy::too_many_arguments)]
fn content_notes(
    block: &str,
    reel: &str,
    kind: TimedTextKind,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
    cpl_path: &Path,
    skipped: &mut SkippedEssence,
    notes: &mut Vec<Note>,
) {
    let xml = match timed_text_source(block, id_to_file, keys) {
        TimedTextSource::Document(xml) => xml,
        TimedTextSource::Encrypted { had_kdm } => {
            skipped.assets += 1;
            skipped.had_kdm |= had_kdm;
            return;
        }
        TimedTextSource::Unavailable => return,
        TimedTextSource::Unreadable(path) => {
            notes.push(
                Note::error(
                    Code::MxfUnreadable,
                    "the timed-text asset could not be read, so the caption content rules did not run",
                )
                .with_file(&path),
            );
            return;
        }
    };
    let fps = extract_rate(block, "EditRate")
        .or_else(|| reel_picture_edit_rate(reel))
        .map(|(n, d)| n as f64 / d.max(1) as f64)
        .unwrap_or(24.0);
    let cues = parse_timed_text_cues(&xml, standard, fps);

    check_lines(&cues, kind, cpl_path, notes);
    check_durations_and_spacing(&cues, fps, cpl_path, notes);
    if let TimedTextKind::Subtitle = kind {
        check_top_aligned(&cues, cpl_path, notes);
    }
    if let TimedTextKind::ClosedCaption = kind {
        check_ccap_charset(&cues, cpl_path, notes);
        check_ccap_layout(&cues, cpl_path, notes);
        check_ccap_interop_overlap(&cues, standard, cpl_path, notes);
    }
}

/// Parse a subtitle/caption reel into cues, treating each `<Text>` element as one
/// displayed line (text of nested formatting elements is concatenated).
fn parse_timed_text_cues(xml: &str, standard: Standard, fps: f64) -> Vec<Cue> {
    use quick_xml::events::Event;

    let mut reader = dcpdoctor_parse::TextReader::new(xml);
    let mut cues = Vec::new();
    let mut cur: Option<Cue> = None;
    let mut text_depth: u32 = 0; // >0 while inside a <Text>
    let mut line = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match local_name(e.name()).as_str() {
                "Subtitle" => {
                    let tin = attr_val(&e, "TimeIn")
                        .and_then(|s| subtitle_time_seconds(&s, standard, fps));
                    let tout = attr_val(&e, "TimeOut")
                        .and_then(|s| subtitle_time_seconds(&s, standard, fps));
                    if let (Some(i), Some(o)) = (tin, tout) {
                        cur = Some(Cue {
                            in_s: i,
                            out_s: o,
                            lines: Vec::new(),
                            placements: Vec::new(),
                        });
                    }
                }
                "Text" if cur.is_some() => {
                    if text_depth == 0 {
                        line.clear();
                        if let Some(c) = cur.as_mut() {
                            c.placements.push(placement_of(&e));
                        }
                    }
                    text_depth += 1;
                }
                _ => {}
            },
            Ok(Event::Text(e)) => {
                if text_depth > 0 {
                    line.push_str(&dcpdoctor_parse::text_of(&e));
                }
            }
            Ok(Event::End(e)) => match local_name(e.name()).as_str() {
                "Text" if text_depth > 0 => {
                    text_depth -= 1;
                    if text_depth == 0
                        && let Some(c) = cur.as_mut()
                    {
                        c.lines.push(line.trim().to_string());
                    }
                }
                "Subtitle" => {
                    if let Some(c) = cur.take() {
                        cues.push(c);
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    cues
}

/// Text of the first element with this local name. Subtitle documents carry a
/// namespace prefix, which the plain `<tag>` search cannot see through.
fn element_text(xml: &str, name: &str) -> Option<String> {
    use quick_xml::events::Event;

    let mut reader = dcpdoctor_parse::TextReader::new(xml);
    let mut wanted = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => wanted = local_name(e.name()) == name,
            Ok(Event::Text(e)) if wanted => {
                let text = dcpdoctor_parse::text_of(&e).trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

fn placement_of(e: &quick_xml::events::BytesStart) -> Placement {
    Placement {
        valign: attr_val_ignoring_case(e, VALIGN_ATTRIBUTE)
            .unwrap_or_else(|| DEFAULT_VALIGN.to_string()),
        vposition: attr_val(e, "VPosition")
            .or_else(|| attr_val(e, "Vposition"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_VPOSITION),
    }
}

fn local_name(name: quick_xml::name::QName) -> String {
    String::from_utf8_lossy(name.local_name().as_ref()).into_owned()
}

fn attr_val(e: &quick_xml::events::BytesStart, name: &str) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        (a.key.local_name().as_ref() == name.as_bytes())
            .then(|| String::from_utf8_lossy(&a.value).into_owned())
    })
}

fn attr_val_ignoring_case(e: &quick_xml::events::BytesStart, name: &str) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        a.key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(name.as_bytes())
            .then(|| String::from_utf8_lossy(&a.value).into_owned())
    })
}

fn check_top_aligned(cues: &[Cue], cpl: &Path, notes: &mut Vec<Note>) {
    let earliest_top_aligned = cues
        .iter()
        .filter(|cue| {
            cue.placements
                .iter()
                .any(|placement| placement.valign.eq_ignore_ascii_case(TOP_VALIGN))
        })
        .min_by(|a, b| a.in_s.total_cmp(&b.in_s));
    let Some(cue) = earliest_top_aligned else {
        return;
    };
    let message = crate::server_compatibility::top_aligned_subtitle(&format!("{:.3}s", cue.in_s));
    notes.push(Note::warning(Code::SubtitleTopAligned, message).with_file(cpl));
}

/// Line-count and line-length checks. Counts unicode scalar values per line.
fn check_lines(cues: &[Cue], kind: TimedTextKind, cpl: &Path, notes: &mut Vec<Note>) {
    let (warn_len, max_len) = match kind {
        TimedTextKind::Subtitle => (SUBTITLE_LINE_WARN, SUBTITLE_LINE_MAX),
        TimedTextKind::ClosedCaption => (CCAP_LINE_MAX, CCAP_LINE_MAX),
    };

    let mut over_count = false;
    let mut over_warn = false;
    let mut over_max = false;
    let mut longest = 0usize;
    for c in cues {
        if c.lines.len() > MAX_LINES {
            over_count = true;
        }
        for line in &c.lines {
            let n = line.chars().count();
            longest = longest.max(n);
            if n > max_len {
                over_max = true;
            } else if n > warn_len {
                over_warn = true;
            }
        }
    }

    match kind {
        TimedTextKind::Subtitle => {
            if over_count {
                notes.push(
                    Note::warning(
                        Code::SubtitleLineCount,
                        "More than 3 subtitle lines are shown at once (Bv2.1 §7.2.7)",
                    )
                    .with_file(cpl),
                );
            }
            if over_max {
                notes.push(
                    Note::warning(
                        Code::SubtitleLineLength,
                        format!(
                            "A subtitle line exceeds the {SUBTITLE_LINE_MAX}-character maximum (longest {longest})"
                        ),
                    )
                    .with_file(cpl),
                );
            } else if over_warn {
                notes.push(
                    Note::warning(
                        Code::SubtitleLineLength,
                        format!(
                            "A subtitle line exceeds the recommended {SUBTITLE_LINE_WARN} characters (longest {longest})"
                        ),
                    )
                    .with_file(cpl),
                );
            }
        }
        TimedTextKind::ClosedCaption => {
            if over_count {
                notes.push(
                    Note::error(
                        Code::ClosedCaptionLineCount,
                        "More than 3 closed-caption lines are shown at once (Bv2.1 §7.2.6)",
                    )
                    .with_file(cpl),
                );
            }
            if over_max {
                notes.push(
                    Note::error(
                        Code::ClosedCaptionLineLength,
                        format!(
                            "A closed-caption line exceeds the {CCAP_LINE_MAX}-character limit (longest {longest})"
                        ),
                    )
                    .with_file(cpl),
                );
            }
        }
    }
}

/// Minimum-duration and minimum-gap checks, in editable units at the reel rate.
/// Both severities are warnings, matching libdcp for subtitles and captions.
fn check_durations_and_spacing(cues: &[Cue], fps: f64, cpl: &Path, notes: &mut Vec<Note>) {
    let mut too_short = false;
    let mut too_close = false;
    let mut last_out_frame: Option<i64> = None;

    for c in cues {
        // ceil the duration into frames, like libdcp's as_editable_units_ceil
        let dur_frames = ((c.out_s - c.in_s) * fps - 1e-6).ceil();
        if dur_frames < MIN_DURATION_FRAMES {
            too_short = true;
        }
        let in_frame = (c.in_s * fps - 1e-6).ceil() as i64;
        if let Some(prev_out) = last_out_frame {
            let distance = in_frame - prev_out;
            if (0..MIN_SPACING_FRAMES).contains(&distance) {
                too_close = true;
            }
        }
        last_out_frame = Some((c.out_s * fps + 1e-6).floor() as i64);
    }

    if too_short {
        notes.push(
            Note::warning(
                Code::SubtitleDuration,
                format!(
                    "A timed-text event is shorter than the Bv2.1 minimum of {} frames",
                    MIN_DURATION_FRAMES as i64
                ),
            )
            .with_file(cpl),
        );
    }
    if too_close {
        notes.push(
            Note::warning(
                Code::SubtitleSpacing,
                format!(
                    "Two timed-text events are separated by less than the Bv2.1 minimum of {MIN_SPACING_FRAMES} frames"
                ),
            )
            .with_file(cpl),
        );
    }
}

/// Within one caption cue every line must share a vertical alignment, and the
/// lines must be listed in the order they appear on screen. A caption renderer
/// draws them in document order, so a mixed alignment or a reversed list puts the
/// lines on screen in the wrong order with nothing else to show for it.
fn check_ccap_layout(cues: &[Cue], cpl: &Path, notes: &mut Vec<Note>) {
    let mut mismatched_valign = false;
    let mut incorrect_order = false;

    for cue in cues {
        let mut previous: Option<&Placement> = None;
        for placement in &cue.placements {
            let Some(last) = previous else {
                previous = Some(placement);
                continue;
            };
            if last.valign != placement.valign {
                mismatched_valign = true;
                break; // ordering is meaningless once the alignments disagree
            }
            // measured downward from the top for top/center, upward from the
            // bottom for bottom, so "further along" flips with the alignment
            let out_of_order = match last.valign.as_str() {
                "top" | "center" => placement.vposition < last.vposition,
                _ => placement.vposition > last.vposition,
            };
            if out_of_order {
                incorrect_order = true;
            }
            previous = Some(placement);
        }
    }

    if mismatched_valign {
        notes.push(
            Note::error(
                Code::ClosedCaptionLayout,
                "A caption cue mixes vertical alignments across its lines".to_string(),
            )
            .with_file(cpl),
        );
    }
    if incorrect_order {
        notes.push(
            Note::error(
                Code::ClosedCaptionLayout,
                "A caption cue lists its lines out of the order they appear on screen".to_string(),
            )
            .with_file(cpl),
        );
    }
}

/// Interop closed captions may not overlap in time: the format has no way to say
/// which of two simultaneous captions wins, so a player shows one of them and
/// the choice is its own. SMPTE allows it, which is the standard to move to.
fn check_ccap_interop_overlap(cues: &[Cue], standard: Standard, cpl: &Path, notes: &mut Vec<Note>) {
    if standard != Standard::Interop {
        return;
    }
    let mut ordered: Vec<&Cue> = cues.iter().collect();
    ordered.sort_by(|a, b| a.in_s.total_cmp(&b.in_s));
    let overlaps = ordered.windows(2).any(|pair| pair[1].in_s < pair[0].out_s);
    if !overlaps {
        return;
    }
    notes.push(
        Note::error(
            Code::ClosedCaptionInteropOverlap,
            "Interop closed captions overlap in time, which the format does not allow; use SMPTE"
                .to_string(),
        )
        .with_file(cpl),
    );
}

/// ISDCF Doc 9 recommends the ISO 8859-1 set plus U+266A (♪) for closed captions;
/// flag any character outside it as an Info note so authors can review portability.
fn check_ccap_charset(cues: &[Cue], cpl: &Path, notes: &mut Vec<Note>) {
    let mut out_of_set: std::collections::BTreeSet<char> = std::collections::BTreeSet::new();
    for c in cues {
        for ch in c.lines.iter().flat_map(|l| l.chars()) {
            if !isdcf_doc9_char(ch) {
                out_of_set.insert(ch);
            }
        }
    }
    if out_of_set.is_empty() {
        return;
    }
    let list = out_of_set
        .iter()
        .map(|c| format!("{c} (U+{:04X})", *c as u32))
        .collect::<Vec<_>>()
        .join(", ");
    notes.push(
        Note::info(
            Code::ClosedCaptionCharset,
            format!(
                "Closed-caption text uses characters outside the ISDCF Doc 9 recommended set (ISO 8859-1 plus U+266A): {list}"
            ),
        )
        .with_file(cpl),
    );
}

fn isdcf_doc9_char(c: char) -> bool {
    let u = c as u32;
    matches!(u, 0x20..=0x7E | 0xA0..=0xFF | 0x266A) || c == '\n' || c == '\t'
}

// ─── Reel Duration (ST 429-7) ─────────────────────────────────────────────────

/// SMPTE ST 429-7: every reel shall be at least one second long. Uses the
/// picture track's Duration and EditRate; reels with no readable rate are
/// skipped (DoM #2723).
pub fn check_reel_duration(cpl_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    for (i, seconds) in reel_seconds(cpl_path) {
        if is_under_st_429_7_minimum(seconds) {
            notes.push(
                Note::error(
                    Code::ReelTooShort,
                    format!(
                        "Reel {} is {seconds:.2}s long, shorter than the SMPTE ST 429-7 minimum of 1s",
                        i + 1
                    ),
                )
                .with_file(cpl_path),
            );
        }
    }
    notes
}

pub fn check_reel_duration_for_doremi(cpl_path: &Path) -> Vec<Note> {
    reel_seconds(cpl_path)
        .into_iter()
        .filter(|(_, seconds)| !is_under_st_429_7_minimum(*seconds))
        .filter_map(|(i, seconds)| crate::server_compatibility::short_reel(i + 1, seconds))
        .map(|message| Note::warning(Code::ReelShortForDoremi, message).with_file(cpl_path))
        .collect()
}

fn is_under_st_429_7_minimum(seconds: f64) -> bool {
    seconds + 1e-6 < 1.0
}

fn reel_seconds(cpl_path: &Path) -> Vec<(usize, f64)> {
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return Vec::new();
    };
    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let mut reels = Vec::new();
    for (i, cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = cap.get(1).unwrap().as_str();
        let (Some(dur), Some((n, d))) = (reel_picture_duration(reel), reel_picture_edit_rate(reel))
        else {
            continue;
        };
        if n == 0 {
            continue;
        }
        reels.push((i, dur as f64 * d as f64 / n as f64));
    }
    reels
}

// ─── Sound Channel Configuration (Bv2.1 §10.3.1) ──────────────────────────────

/// Channel configuration of a reel's MainSound essence, read from the WAV
/// descriptor's ChannelAssignment UL. `None` when no readable sound essence is
/// available (XML-only validation).
fn sound_channel_format(
    block: &str,
    id_to_file: &HashMap<String, PathBuf>,
) -> Option<asdcplib::pcm::ChannelFormat> {
    let path = asset_file(block, id_to_file)?;
    let s = path.to_str()?;
    let mut reader = asdcplib::pcm::MxfReader::new();
    reader.open_read(s).ok()?;
    Some(reader.audio_descriptor().ok()?.channel_format)
}

/// SMPTE Bv2.1 (RDD 52) §10.3.1: sound track files shall use Static Container
/// Channel Configuration 4 (the "open" ChannelAssignment UL) together with
/// ST 377-4 MCA labels. A SMPTE sound asset declaring a legacy static
/// configuration (1/2/3/5) is flagged (DoM #1960). Read from the essence, so
/// XML-only validation is skipped; Interop is out of scope.
pub fn check_sound_channel_configuration(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
) -> Vec<Note> {
    use asdcplib::pcm::ChannelFormat;
    let mut notes = Vec::new();
    if standard != Standard::Smpte {
        return notes;
    }
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };
    let sound_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSound(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSound>",
    )
    .unwrap();
    for (i, cap) in sound_re.captures_iter(&content).enumerate() {
        let block = cap.get(1).unwrap().as_str();
        let Some(fmt) = sound_channel_format(block, id_to_file) else {
            continue;
        };
        // Configuration 4 (open) and the MCA form are compliant; None means the
        // descriptor carries no ChannelAssignment, handled by the MCA check.
        let legacy = match fmt {
            ChannelFormat::Cfg1 => Some(1),
            ChannelFormat::Cfg2 => Some(2),
            ChannelFormat::Cfg3 => Some(3),
            ChannelFormat::Cfg5 => Some(5),
            _ => None,
        };
        if let Some(cfg) = legacy {
            notes.push(
                Note::warning(
                    Code::SoundChannelConfigInvalid,
                    format!(
                        "Reel {} sound uses legacy Channel Configuration {cfg}; Bv2.1 §10.3.1 requires Configuration 4 with MCA labels",
                        i + 1
                    ),
                )
                .with_file(cpl_path),
            );
        }
    }
    notes
}

// ─── Subtitle Frame Rate (ST 428-7 §5.9) ──────────────────────────────────────

/// Integer frame rate declared by a subtitle document: the SMPTE `<TimeCodeRate>`
/// element or the Interop `TimeCodeRate` attribute.
fn subtitle_time_code_rate(xml: &str) -> Option<u64> {
    if let Some(v) = extract_ns_tag(xml, "TimeCodeRate")
        && let Ok(n) = v.trim().parse::<u64>()
    {
        return Some(n);
    }
    let attr = regex_lite::Regex::new(r#"TimeCodeRate\s*=\s*"(\d+)""#).unwrap();
    attr.captures(xml)?.get(1)?.as_str().parse().ok()
}

/// SMPTE ST 428-7 §5.9: a subtitle document's frame rate (TimeCodeRate, the
/// EditRate rounded to the nearest integer) should match the composition edit
/// rate; a mismatch makes players mistime the cues (DoM #2994). Assets whose
/// essence is missing/encrypted/unreadable, or that declare no rate, are skipped.
pub fn check_subtitle_frame_rate(
    cpl_path: &Path,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &crate::kdm::ContentKeys,
) -> Vec<Note> {
    let mut notes = Vec::new();
    let Ok(content) = std::fs::read_to_string(cpl_path) else {
        return notes;
    };
    let reel_re = regex_lite::Regex::new(r"<Reel>([\s\S]*?)</Reel>").unwrap();
    let sub_re = regex_lite::Regex::new(
        r"<(?:[\w-]+:)?MainSubtitle(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?MainSubtitle>",
    )
    .unwrap();
    for (i, reel_cap) in reel_re.captures_iter(&content).enumerate() {
        let reel = reel_cap.get(1).unwrap().as_str();
        let Some((n, d)) = reel_picture_edit_rate(reel) else {
            continue;
        };
        if d == 0 {
            continue;
        }
        // ST 428-7 §5.9: round to nearest, ties to the higher integer
        let expected = (n as f64 / d as f64).round() as u64;
        for cap in sub_re.captures_iter(reel) {
            let block = cap.get(1).unwrap().as_str();
            let TimedTextSource::Document(xml) = timed_text_source(block, id_to_file, keys) else {
                continue;
            };
            let Some(rate) = subtitle_time_code_rate(&xml) else {
                continue;
            };
            if rate != expected {
                notes.push(
                    Note::warning(
                        Code::SubtitleFrameRateMismatch,
                        format!(
                            "Reel {} subtitle frame rate {rate} does not match the composition edit rate {expected}",
                            i + 1
                        ),
                    )
                    .with_file(cpl_path),
                );
            }
        }
    }
    notes
}

// ─── Non-ASCII File Names ──────────────────────────────────────────────────────

/// Flag DCP folder, file, and sub-folder names that contain non-ASCII characters
/// (DoM #3016). Some ingest systems mishandle them, so this is a portability
/// warning, not a spec violation.
pub fn check_non_ascii_names(dcp_dir: &Path) -> Vec<Note> {
    let mut notes = Vec::new();

    if let Some(name) = dcp_dir.file_name().and_then(|n| n.to_str()) {
        if !name.is_ascii() {
            notes.push(
                Note::warning(
                    Code::NonAsciiFilename,
                    format!("DCP folder name contains non-ASCII characters: {name}"),
                )
                .with_file(dcp_dir),
            );
        } else if let Some(message) = crate::server_compatibility::unportable_dcp_folder_name(name)
        {
            notes.push(Note::warning(Code::UnportableFilename, message).with_file(dcp_dir));
        }
    }

    let mut stack = vec![dcp_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.is_ascii() {
                notes.push(
                    Note::warning(
                        Code::NonAsciiFilename,
                        format!("File or folder name contains non-ASCII characters: {name}"),
                    )
                    .with_file(&path),
                );
            } else if let Some(message) = crate::server_compatibility::unportable_name(&name) {
                notes.push(Note::warning(Code::UnportableFilename, message).with_file(&path));
            }
            if path.is_dir() {
                stack.push(path);
            }
        }
    }

    notes
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Extract the first `<Tag>` or `<ns:Tag>` element's trimmed text.
fn extract_ns_tag(xml: &str, tag: &str) -> Option<String> {
    let re = regex_lite::Regex::new(&format!(
        r"<(?:[\w-]+:)?{tag}(?:\s[^>]*)?>([\s\S]*?)</(?:[\w-]+:)?{tag}>"
    ))
    .ok()?;
    re.captures(xml)
        .map(|c| c.get(1).unwrap().as_str().trim().to_string())
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_string())
}

fn extract_u64(xml: &str, tag: &str) -> Option<u64> {
    extract_tag(xml, tag)?.parse().ok()
}

/// Parse a SMPTE rational tag like `<EditRate>24 1</EditRate>` into (num, den).
fn extract_rate(xml: &str, tag: &str) -> Option<(u64, u64)> {
    let v = extract_tag(xml, tag)?;
    let mut it = v.split_whitespace();
    let n = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    Some((n, d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // ─── CPL asset Id vs the MXF's own AssetUUID ──────────────────────────────

    /// Write a one-frame picture MXF that declares `asset_uuid` as its own id.
    fn picture_mxf_with_asset_uuid(path: &Path, asset_uuid: uuid::Uuid) {
        let info = asdcplib::WriterInfo {
            asset_uuid: *asset_uuid.as_bytes(),
            context_id: *uuid::Uuid::new_v4().as_bytes(),
            label_set: asdcplib::LabelSet::Smpte,
            ..Default::default()
        };
        let descriptor = asdcplib::jp2k::PictureDescriptor {
            edit_rate: asdcplib::Rational::new(24, 1),
            sample_rate: asdcplib::Rational::new(24, 1),
            stored_width: 2048,
            stored_height: 1080,
            aspect_ratio: asdcplib::Rational::new(2048, 1080),
            container_duration: 1,
            codestream: crate::codestream_fixtures::cinema_2k(),
        };
        let mut writer = asdcplib::jp2k::MxfWriter::new();
        writer
            .open_write(path.to_str().unwrap(), &info, &descriptor, 16384)
            .unwrap();
        writer.write_frame(&[0u8; 1024], None, None).unwrap();
        writer.finalize().unwrap();
    }

    /// A CPL naming one picture asset, plus the id -> file map the package would
    /// build from its ASSETMAP.
    fn cpl_referencing(
        dir: &Path,
        declared: uuid::Uuid,
        mxf: &Path,
    ) -> (PathBuf, HashMap<String, PathBuf>) {
        let cpl_path = dir.join("cpl.xml");
        std::fs::write(
            &cpl_path,
            format!(
                r#"<CompositionPlaylist>
  <Id>urn:uuid:11111111-1111-1111-1111-111111111111</Id>
  <ReelList><Reel><Id>urn:uuid:22222222-2222-2222-2222-222222222222</Id>
    <AssetList><MainPicture><Id>urn:uuid:{declared}</Id></MainPicture></AssetList>
  </Reel></ReelList>
</CompositionPlaylist>"#
            ),
        )
        .unwrap();
        let map = HashMap::from([(declared.hyphenated().to_string(), mxf.to_path_buf())]);
        (cpl_path, map)
    }

    #[test]
    fn asset_id_matching_the_essence_draws_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let asset_uuid = uuid::Uuid::new_v4();
        let mxf = dir.path().join("picture.mxf");
        picture_mxf_with_asset_uuid(&mxf, asset_uuid);

        let (cpl_path, id_to_file) = cpl_referencing(dir.path(), asset_uuid, &mxf);

        assert!(check_asset_id_matches_essence(&cpl_path, &id_to_file).is_empty());
    }

    #[test]
    fn asset_id_differing_from_the_essence_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let real_uuid = uuid::Uuid::new_v4();
        let declared = uuid::Uuid::new_v4();
        let mxf = dir.path().join("picture.mxf");
        picture_mxf_with_asset_uuid(&mxf, real_uuid);

        let (cpl_path, id_to_file) = cpl_referencing(dir.path(), declared, &mxf);

        let notes = check_asset_id_matches_essence(&cpl_path, &id_to_file);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].code, Code::MxfAssetIdMismatch);
        assert_eq!(notes[0].severity, Severity::Error);
        assert!(
            notes[0]
                .message
                .contains(&real_uuid.hyphenated().to_string())
                && notes[0]
                    .message
                    .contains(&declared.hyphenated().to_string()),
            "{}",
            notes[0].message
        );
    }

    // two-reel CPL; {enc0}/{enc1} inject a picture KeyId, {fr0}/{fr1} the frame rate
    fn two_reel_cpl(enc0: &str, enc1: &str, fr0: &str, fr1: &str) -> String {
        let reel = |enc: &str, fr: &str| {
            format!(
                r#"<Reel><Id>urn:uuid:{id}</Id><AssetList>
  <MainPicture>
    <Id>urn:uuid:{id}</Id>
    <EditRate>24 1</EditRate>
    <FrameRate>{fr}</FrameRate>
    <ScreenAspectRatio>2048 858</ScreenAspectRatio>
    {enc}
  </MainPicture>
  <MainSound>
    <Id>urn:uuid:{id}</Id>
    <EditRate>24 1</EditRate>
  </MainSound>
</AssetList></Reel>"#,
                id = "00000000-0000-0000-0000-000000000000",
                enc = enc,
                fr = fr,
            )
        };
        format!(
            "<CompositionPlaylist>{}{}</CompositionPlaylist>",
            reel(enc0, fr0),
            reel(enc1, fr1),
        )
    }

    // stereo (429-10) reel in the msp-cpl prefixed form dcpwizard emits
    fn stereo_cpl(edit_rate: &str, frame_rate: &str) -> String {
        format!(
            r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <msp-cpl:MainStereoscopicPicture xmlns:msp-cpl="http://www.smpte-ra.org/schemas/429-10/2008/Main-Stereo-Picture-CPL">
    <Id>urn:uuid:00000000-0000-0000-0000-000000000001</Id>
    <EditRate>{edit_rate}</EditRate>
    <IntrinsicDuration>48</IntrinsicDuration>
    <Duration>48</Duration>
    <FrameRate>{frame_rate}</FrameRate>
  </msp-cpl:MainStereoscopicPicture>
</AssetList></Reel></CompositionPlaylist>"#
        )
    }

    #[test]
    fn stereo_prefixed_form_with_doubled_framerate_passes() {
        let f = write_cpl(&stereo_cpl("24 1", "48 1"));
        // no id_to_file entry so essence probing is skipped (xml-only)
        assert!(check_stereo(f.path(), &HashMap::new()).is_empty());
    }

    #[test]
    fn stereo_framerate_not_doubled_flags_mismatch() {
        let f = write_cpl(&stereo_cpl("24 1", "24 1"));
        let notes = check_stereo(f.path(), &HashMap::new());
        assert!(
            notes.iter().any(|n| n.code == Code::StereoMismatch
                && n.message.contains("not twice EditRate")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn aux_data_axd_form_surfaces_atmos_info() {
        let cpl = r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <axd:AuxData xmlns:axd="http://www.dolby.com/schemas/2012/AD">
    <Id>urn:uuid:00000000-0000-0000-0000-0000000000a1</Id>
    <EditRate>24 1</EditRate>
    <Duration>48</Duration>
    <axd:DataType>urn:smpte:ul:060e2b34.04010105.0e090604.00000000</axd:DataType>
  </axd:AuxData>
</AssetList></Reel></CompositionPlaylist>"#;
        let f = write_cpl(cpl);
        let notes = check_aux_data(f.path(), &HashMap::new());
        assert!(
            notes.iter().any(|n| n.code == Code::AuxDataDetected
                && n.severity == Severity::Info
                && n.message.contains("Atmos")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn aux_data_duration_mismatch_errors() {
        let cpl = r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><Duration>48</Duration></MainPicture>
  <axd:AuxData xmlns:axd="http://www.dolby.com/schemas/2012/AD">
    <Id>urn:uuid:00000000-0000-0000-0000-0000000000a1</Id>
    <Duration>1</Duration>
    <axd:DataType>urn:smpte:ul:060e2b34.04010105.0e090604.00000000</axd:DataType>
  </axd:AuxData>
</AssetList></Reel></CompositionPlaylist>"#;
        let f = write_cpl(cpl);
        let notes = check_aux_data(f.path(), &HashMap::new());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CplMismatchedDurations && n.severity == Severity::Error),
            "got: {notes:?}"
        );
        // matching durations stay clean
        let ok = write_cpl(&cpl.replace("<Duration>1</Duration>", "<Duration>48</Duration>"));
        assert!(
            !check_aux_data(ok.path(), &HashMap::new())
                .iter()
                .any(|n| n.code == Code::CplMismatchedDurations)
        );
    }

    #[test]
    fn audio_channels_xml_only_falls_back_to_cpl_markers() {
        // no MXF available, so the CPL markers decide: labeled clears, bare fires
        let bare = write_cpl(
            r#"<CompositionPlaylist><MainSound><Id>urn:uuid:00000000-0000-0000-0000-000000000002</Id></MainSound></CompositionPlaylist>"#,
        );
        assert_eq!(check_audio_channels(bare.path(), &HashMap::new()).len(), 1);

        let labeled = write_cpl(
            r#"<CompositionPlaylist><MainSound><Id>urn:uuid:00000000-0000-0000-0000-000000000002</Id><MCALabelDictionaryId>urn:smpte:ul:x</MCALabelDictionaryId></MainSound></CompositionPlaylist>"#,
        );
        assert!(check_audio_channels(labeled.path(), &HashMap::new()).is_empty());
    }

    /// No KDM: the cases below use cleartext fixtures, so key resolution never
    /// comes into it.
    fn no_keys() -> crate::kdm::ContentKeys {
        crate::kdm::ContentKeys::none()
    }

    fn write_cpl(xml: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(xml.as_bytes()).unwrap();
        f
    }

    // ─── check_cross_references ────────────────────────────────────────────

    #[test]
    fn main_closed_caption_asset_id_is_cross_ref_checked() {
        let cpl = write_cpl(
            r#"<CompositionPlaylist><Reel><AssetList>
  <cc:MainClosedCaption xmlns:cc="http://www.digicine.com/PROTO-ASDCP-CC-CPL-20070926#">
    <Id>urn:uuid:11111111-2222-3333-4444-555555555555</Id>
  </cc:MainClosedCaption>
</AssetList></Reel></CompositionPlaylist>"#,
        );
        let paths = vec![cpl.path().to_path_buf()];
        let ov = HashSet::new();

        let notes = check_cross_references(&[], Some(&ov), &paths);
        assert!(
            notes.iter().any(|n| n.code == Code::CrossRefBroken),
            "unregistered MainClosedCaption asset id must break cross-refs"
        );

        let known = vec!["urn:uuid:11111111-2222-3333-4444-555555555555".to_string()];
        let notes = check_cross_references(&known, Some(&ov), &paths);
        assert!(
            notes.is_empty(),
            "registered caption asset must stay clean, got {notes:?}"
        );
    }

    // ─── check_dcp_signed (ClairMeta) ──────────────────────────────────────

    #[test]
    fn encrypted_unsigned_package_fires() {
        let cpl = write_cpl("<CompositionPlaylist><KeyId>k</KeyId></CompositionPlaylist>");
        let pkl = write_cpl("<PackingList></PackingList>");
        let notes = check_dcp_signed(&[cpl.path().to_path_buf()], &[pkl.path().to_path_buf()]);
        // both the encrypted CPL and the PKL lack a signature
        assert_eq!(
            notes
                .iter()
                .filter(|n| n.code == Code::DcpNotSigned)
                .count(),
            2,
            "unsigned CPL and PKL of an encrypted package must both fire"
        );
    }

    #[test]
    fn encrypted_signed_package_silent() {
        let cpl = write_cpl(
            "<CompositionPlaylist><KeyId>k</KeyId><Signature>x</Signature></CompositionPlaylist>",
        );
        let pkl = write_cpl("<PackingList><ds:Signature>x</ds:Signature></PackingList>");
        assert!(
            check_dcp_signed(&[cpl.path().to_path_buf()], &[pkl.path().to_path_buf()]).is_empty(),
            "signed encrypted package must be clean"
        );
    }

    #[test]
    fn unencrypted_unsigned_package_warns_under_its_own_code() {
        let cpl = write_cpl("<CompositionPlaylist></CompositionPlaylist>");
        let pkl = write_cpl("<PackingList></PackingList>");
        let notes = check_dcp_signed(&[cpl.path().to_path_buf()], &[pkl.path().to_path_buf()]);
        assert_eq!(
            notes
                .iter()
                .filter(
                    |n| n.code == Code::UnencryptedDcpNotSigned && n.severity == Severity::Warning
                )
                .count(),
            2,
            "unsigned CPL and PKL of an unencrypted package must warn, got {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.code == Code::DcpNotSigned),
            "dcp_not_signed stays reserved for encrypted packages, got {notes:?}"
        );
    }

    #[test]
    fn unencrypted_signed_package_silent() {
        let cpl = write_cpl("<CompositionPlaylist><Signature>x</Signature></CompositionPlaylist>");
        let pkl = write_cpl("<PackingList><ds:Signature>x</ds:Signature></PackingList>");
        assert!(
            check_dcp_signed(&[cpl.path().to_path_buf()], &[pkl.path().to_path_buf()]).is_empty(),
            "a signed unencrypted package must be clean"
        );
    }

    // ─── Reel EditRate beyond the picture (ST 429-2) ───────────────────────

    /// One reel with a 24 1 picture and a MainMarkers asset at `marker_rate`,
    /// the DCP-o-matic shape that went unreported.
    fn marker_reel_cpl(marker_rate: &str) -> String {
        format!(
            r#"<CompositionPlaylist><ReelList><Reel><Id>urn:uuid:00000000-0000-0000-0000-000000000001</Id><AssetList>
  <MainMarkers>
    <Id>urn:uuid:00000000-0000-0000-0000-000000000002</Id>
    <EditRate>{marker_rate}</EditRate>
    <IntrinsicDuration>48</IntrinsicDuration>
  </MainMarkers>
  <MainPicture>
    <Id>urn:uuid:00000000-0000-0000-0000-000000000003</Id>
    <EditRate>24 1</EditRate>
    <Duration>48</Duration>
  </MainPicture>
</AssetList></Reel></ReelList></CompositionPlaylist>"#
        )
    }

    #[test]
    fn marker_edit_rate_differing_from_the_picture_warns() {
        let f = write_cpl(&marker_reel_cpl("13 1"));
        let notes = check_reel_edit_rates(f.path());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::ReelEditRateMismatch);
        assert_eq!(notes[0].severity, Severity::Warning);
        assert!(
            notes[0].message.contains("MainMarkers")
                && notes[0].message.contains("13 1")
                && notes[0].message.contains("24 1"),
            "{}",
            notes[0].message
        );
    }

    #[test]
    fn marker_edit_rate_matching_the_picture_is_silent() {
        let f = write_cpl(&marker_reel_cpl("24 1"));
        assert!(
            check_reel_edit_rates(f.path()).is_empty(),
            "a marker asset at the picture rate must stay clean"
        );
    }

    #[test]
    fn subtitle_edit_rate_differing_from_the_picture_warns() {
        let xml = marker_reel_cpl("24 1").replace(
            "</AssetList>",
            r#"<MainSubtitle><Id>urn:uuid:00000000-0000-0000-0000-000000000004</Id><EditRate>25 1</EditRate></MainSubtitle></AssetList>"#,
        );
        let f = write_cpl(&xml);
        let notes = check_reel_edit_rates(f.path());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].message.contains("MainSubtitle"),
            "{}",
            notes[0].message
        );
    }

    // Sound and CompositionMetadataAsset carry their own "shall" and are handled
    // at ERROR by check_reel_coherence and check_composition_metadata_asset. The
    // warning check must not also claim them, or the same defect gets two
    // severities.
    #[test]
    fn sound_and_metadata_asset_are_left_to_their_own_rules() {
        let xml = marker_reel_cpl("24 1").replace(
            "</AssetList>",
            r#"<MainSound><Id>urn:uuid:00000000-0000-0000-0000-000000000005</Id><EditRate>48 1</EditRate></MainSound>
  <meta:CompositionMetadataAsset xmlns:meta="http://www.smpte-ra.org/schemas/429-16/2014/CPL-Metadata"><meta:EditRate>25 1</meta:EditRate></meta:CompositionMetadataAsset></AssetList>"#,
        );
        let f = write_cpl(&xml);
        assert!(
            check_reel_edit_rates(f.path()).is_empty(),
            "neither sound nor the metadata asset may be reported by this check"
        );
        assert!(
            check_composition_metadata_asset(f.path())
                .iter()
                .any(|n| n.code == Code::CompositionMetadataAssetMismatch
                    && n.severity == Severity::Error),
            "the metadata asset rate must be caught by its own ERROR check"
        );
    }

    // ─── CompositionMetadataAsset vs the picture (ST 429-16 §4.4.1) ────────

    /// One reel with a 24 1 / 48-frame picture and a metadata asset declaring
    /// `edit_rate` and `intrinsic_duration`.
    fn metadata_asset_cpl(edit_rate: &str, intrinsic_duration: &str) -> String {
        format!(
            r#"<CompositionPlaylist><ReelList><Reel><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-000000000003</Id><EditRate>24 1</EditRate><Duration>48</Duration></MainPicture>
  <meta:CompositionMetadataAsset xmlns:meta="http://www.smpte-ra.org/schemas/429-16/2014/CPL-Metadata">
    <meta:EditRate>{edit_rate}</meta:EditRate>
    <meta:IntrinsicDuration>{intrinsic_duration}</meta:IntrinsicDuration>
  </meta:CompositionMetadataAsset>
</AssetList></Reel></ReelList></CompositionPlaylist>"#
        )
    }

    #[test]
    fn metadata_asset_matching_the_picture_is_silent() {
        let f = write_cpl(&metadata_asset_cpl("24 1", "48"));
        assert!(
            check_composition_metadata_asset(f.path()).is_empty(),
            "a metadata asset mirroring the picture must stay clean"
        );
    }

    #[test]
    fn metadata_asset_edit_rate_mismatch_is_an_error() {
        let f = write_cpl(&metadata_asset_cpl("25 1", "48"));
        let notes = check_composition_metadata_asset(f.path());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].severity, Severity::Error);
        assert!(
            notes[0].message.contains("EditRate") && notes[0].message.contains("25 1"),
            "{}",
            notes[0].message
        );
    }

    #[test]
    fn metadata_asset_intrinsic_duration_mismatch_is_an_error() {
        let f = write_cpl(&metadata_asset_cpl("24 1", "47"));
        let notes = check_composition_metadata_asset(f.path());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].severity, Severity::Error);
        assert!(
            notes[0].message.contains("IntrinsicDuration") && notes[0].message.contains("47"),
            "{}",
            notes[0].message
        );
    }

    #[test]
    fn reel_without_a_metadata_asset_is_silent() {
        let f = write_cpl(&marker_reel_cpl("24 1"));
        assert!(
            check_composition_metadata_asset(f.path()).is_empty(),
            "the metadata asset is optional, so its absence says nothing"
        );
    }

    // ─── ST 429-2 §9.6.1 / §9.7.1 gaps in reel coherence ───────────────────

    /// Two reels carrying only the asset blocks under test.
    fn paired_reel_cpl(first: &str, second: &str) -> String {
        format!(
            "<CompositionPlaylist><ReelList><Reel><AssetList>{first}</AssetList></Reel><Reel><AssetList>{second}</AssetList></Reel></ReelList></CompositionPlaylist>"
        )
    }

    #[test]
    fn picture_element_name_changing_between_reels_is_incoherent() {
        // §9.6.1 lists the element name itself among the values that must be
        // identical, and the two spellings resolve to the same block otherwise
        let f = write_cpl(&paired_reel_cpl(
            "<MainPicture><EditRate>24 1</EditRate></MainPicture>",
            "<MainStereoscopicPicture><EditRate>24 1</EditRate></MainStereoscopicPicture>",
        ));
        let notes = check_reel_coherence(f.path());
        assert!(
            notes.iter().any(|n| n.code == Code::ReelIncoherent
                && n.severity == Severity::Error
                && n.message.contains("picture element name")),
            "mixing MainPicture and MainStereoscopicPicture must be incoherent, got: {notes:?}"
        );
    }

    #[test]
    fn sound_language_changing_between_reels_is_incoherent() {
        let f = write_cpl(&paired_reel_cpl(
            "<MainPicture><EditRate>24 1</EditRate></MainPicture><MainSound><EditRate>24 1</EditRate><Language>en</Language></MainSound>",
            "<MainPicture><EditRate>24 1</EditRate></MainPicture><MainSound><EditRate>24 1</EditRate><Language>fr</Language></MainSound>",
        ));
        let notes = check_reel_coherence(f.path());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ReelIncoherent && n.message.contains("sound language")),
            "§9.7.1 makes Language identical across sound assets, got: {notes:?}"
        );
    }

    #[test]
    fn consistent_reels_stay_coherent() {
        let reel = "<MainPicture><EditRate>24 1</EditRate></MainPicture><MainSound><EditRate>24 1</EditRate><Language>en</Language></MainSound>";
        let f = write_cpl(&paired_reel_cpl(reel, reel));
        assert!(
            check_reel_coherence(f.path()).is_empty(),
            "two identical reels must draw no coherence note"
        );
    }

    #[test]
    fn reel_without_a_picture_asset_is_silent() {
        let xml = r#"<CompositionPlaylist><ReelList><Reel><AssetList>
  <MainMarkers><Id>urn:uuid:00000000-0000-0000-0000-000000000002</Id><EditRate>13 1</EditRate></MainMarkers>
</AssetList></Reel></ReelList></CompositionPlaylist>"#;
        let f = write_cpl(xml);
        assert!(
            check_reel_edit_rates(f.path()).is_empty(),
            "with no picture rate to compare against there is nothing to say"
        );
    }

    // ─── ASSETMAP file name and chunk Length (ST 429-9) ────────────────────

    const SMPTE_AM_NAMESPACE: &str = "http://www.smpte-ra.org/schemas/429-9/2007/AM";
    const INTEROP_AM_NAMESPACE: &str = "http://www.digicine.com/PROTO-ASDCP-AM-20040311#";

    /// Write a package holding one asset file of `asset_bytes` bytes, with the
    /// asset map under `am_name` and declaring `length` for that asset.
    fn assetmap_package(
        am_name: &str,
        namespace: &str,
        length: Option<u64>,
        asset_bytes: usize,
    ) -> (tempfile::TempDir, PathBuf, AssetMap) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("asset.mxf"), vec![0u8; asset_bytes]).unwrap();
        let length_element = length
            .map(|n| format!("<Length>{n}</Length>"))
            .unwrap_or_default();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<AssetMap xmlns="{namespace}">
  <Id>urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee</Id>
  <AssetList>
    <Asset>
      <Id>urn:uuid:11111111-2222-3333-4444-555555555555</Id>
      <ChunkList>
        <Chunk><Path>asset.mxf</Path>{length_element}</Chunk>
      </ChunkList>
    </Asset>
  </AssetList>
</AssetMap>"#
        );
        let am_path = dir.path().join(am_name);
        std::fs::write(&am_path, &xml).unwrap();
        let assetmap = dcpdoctor_parse::parse_assetmap(&xml).unwrap();
        (dir, am_path, assetmap)
    }

    /// Runs the real derivation over the package rather than asserting against a
    /// hand-picked Standard, so the name check and detect_standard are exercised
    /// as the pair they are.
    fn assetmap_name_notes(am_name: &str, namespace: &str) -> Vec<Note> {
        let (dir, am_path, _) = assetmap_package(am_name, namespace, None, 16);
        check_assetmap_name(&am_path, crate::dcp::detect_standard(dir.path()))
    }

    #[test]
    fn smpte_assetmap_named_without_the_extension_is_an_error() {
        let notes = assetmap_name_notes("ASSETMAP", SMPTE_AM_NAMESPACE);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::AssetmapInvalidName);
        assert_eq!(notes[0].severity, Severity::Error);
    }

    #[test]
    fn smpte_assetmap_with_the_right_name_is_silent() {
        assert!(
            assetmap_name_notes("ASSETMAP.xml", SMPTE_AM_NAMESPACE).is_empty(),
            "a SMPTE package named ASSETMAP.xml must stay clean"
        );
    }

    #[test]
    fn interop_assetmap_with_the_smpte_name_warns() {
        let notes = assetmap_name_notes("ASSETMAP.xml", INTEROP_AM_NAMESPACE);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::AssetmapInvalidName);
        assert_eq!(notes[0].severity, Severity::Warning);
    }

    #[test]
    fn interop_assetmap_with_the_right_name_is_silent() {
        assert!(
            assetmap_name_notes("ASSETMAP", INTEROP_AM_NAMESPACE).is_empty(),
            "an Interop package named ASSETMAP must stay clean"
        );
    }

    #[test]
    fn assetmap_of_an_unrecognised_namespace_says_nothing_about_the_name() {
        assert!(
            assetmap_name_notes("ASSETMAP.xml", "http://example.invalid/AM").is_empty(),
            "with no standard established there is no right name to demand"
        );
    }

    #[test]
    fn assetmap_length_disagreeing_with_the_file_is_an_error() {
        let (dir, am_path, am) = assetmap_package("ASSETMAP.xml", SMPTE_AM_NAMESPACE, Some(99), 16);
        let notes = check_assetmap_chunk_size(dir.path(), &am_path, &am);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::AssetmapSizeMismatch);
        assert_eq!(notes[0].severity, Severity::Error);
        assert!(
            notes[0].message.contains("99") && notes[0].message.contains("16"),
            "{}",
            notes[0].message
        );
    }

    #[test]
    fn assetmap_length_matching_the_file_is_silent() {
        let (dir, am_path, am) = assetmap_package("ASSETMAP.xml", SMPTE_AM_NAMESPACE, Some(16), 16);
        assert!(
            check_assetmap_chunk_size(dir.path(), &am_path, &am).is_empty(),
            "a Length equal to the file size must stay clean"
        );
    }

    #[test]
    fn assetmap_without_a_length_element_is_silent() {
        // Length is minOccurs="0" in ST 429-9, and dcpwizard writes none at all
        let (dir, am_path, am) = assetmap_package("ASSETMAP.xml", SMPTE_AM_NAMESPACE, None, 16);
        assert!(
            check_assetmap_chunk_size(dir.path(), &am_path, &am).is_empty(),
            "an absent Length must never be reported"
        );
    }

    // ─── MainSoundConfiguration (ST 429-16) ────────────────────────────────

    fn msc_cpl(value: &str) -> String {
        format!(
            r#"<CompositionPlaylist><meta:CompositionMetadataAsset xmlns:meta="http://www.smpte-ra.org/schemas/429-16/2014/CPL-Metadata">
  <meta:MainSoundConfiguration>{value}</meta:MainSoundConfiguration>
</meta:CompositionMetadataAsset></CompositionPlaylist>"#
        )
    }

    #[test]
    fn valid_main_sound_configuration_passes() {
        let f = write_cpl(&msc_cpl("51/L,R,C,LFE,Ls,Rs"));
        assert!(
            check_main_sound_configuration(f.path(), Standard::Smpte, Some(6)).is_empty(),
            "valid 5.1 config with matching channel count must be clean"
        );
    }

    #[test]
    fn garbage_main_sound_configuration_is_error() {
        let f = write_cpl(&msc_cpl("None"));
        let notes = check_main_sound_configuration(f.path(), Standard::Smpte, None);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::MainSoundConfigInvalid && n.severity == Severity::Error),
            "\"None\" must be flagged as an error, got: {notes:?}"
        );
    }

    /// The ISDCF Bv2.1 reference packages declare DBOX2, and a closed label table
    /// rejected them.
    #[test]
    fn dbox2_is_a_known_channel_label() {
        let f = write_cpl(&msc_cpl(
            "71/L,R,C,LFE,Lss,Rss,Lrs,Rrs,HI,VI,-,-,-,DBOX2,-,-",
        ));
        let notes = check_main_sound_configuration(f.path(), Standard::Smpte, Some(16));
        assert!(
            notes.is_empty(),
            "DBOX2 is registered, so it draws neither an error nor a warning, got: {notes:?}"
        );
    }

    #[test]
    fn a_well_formed_label_outside_the_known_set_warns_rather_than_errors() {
        let f = write_cpl(&msc_cpl("51/L,R,C,LFE,Ls,XYZ"));
        let notes = check_main_sound_configuration(f.path(), Standard::Smpte, Some(6));
        assert_eq!(
            notes.len(),
            1,
            "one note for one unknown label, got: {notes:?}"
        );
        assert_eq!(notes[0].code, Code::MainSoundConfigInvalid);
        assert_eq!(notes[0].severity, Severity::Warning);
        assert!(
            notes[0].message.contains("XYZ") && notes[0].message.contains("ST 428-12"),
            "the warning must name the label and the register it is not in, got: {}",
            notes[0].message
        );
    }

    #[test]
    fn a_channel_token_outside_the_grammar_is_an_error() {
        for value in ["51/L,R,C,LFE,Ls,SEVENCH", "51/L,R,C,LFE,Ls,R s"] {
            let f = write_cpl(&msc_cpl(value));
            let notes = check_main_sound_configuration(f.path(), Standard::Smpte, None);
            assert!(
                notes.iter().any(
                    |n| n.code == Code::MainSoundConfigInvalid && n.severity == Severity::Error
                ),
                "'{value}' is outside the ST 429-16 channel grammar, got: {notes:?}"
            );
        }
    }

    #[test]
    fn main_sound_configuration_channel_count_mismatch_is_error() {
        let f = write_cpl(&msc_cpl("51/L,R,C,LFE,Ls,Rs"));
        // 6 channels declared, MXF reports 2
        let notes = check_main_sound_configuration(f.path(), Standard::Smpte, Some(2));
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SoundInvalidChannelCount
                    && n.severity == Severity::Error
                    && n.message.contains("6 channels but sound assets have 2")),
            "channel-count mismatch must be flagged, got: {notes:?}"
        );
    }

    #[test]
    fn missing_main_sound_configuration_warns_when_metadata_present() {
        let f = write_cpl(
            r#"<CompositionPlaylist><meta:CompositionMetadataAsset xmlns:meta="x"><meta:Other>1</meta:Other></meta:CompositionMetadataAsset></CompositionPlaylist>"#,
        );
        let notes = check_main_sound_configuration(f.path(), Standard::Smpte, None);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::MainSoundConfigInvalid && n.severity == Severity::Warning),
            "missing MainSoundConfiguration must warn, got: {notes:?}"
        );
    }

    #[test]
    fn interop_cpl_skips_main_sound_configuration() {
        let f = write_cpl(&msc_cpl("None"));
        assert!(
            check_main_sound_configuration(f.path(), Standard::Interop, None).is_empty(),
            "Interop CPLs carry no CompositionMetadataAsset"
        );
    }

    // ─── FFOC / LFOC marker offsets ────────────────────────────────────────

    fn marker_cpl(ffoc: u64, lfoc: u64, last_duration: u64) -> String {
        format!(
            r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainMarkers><Id>urn:uuid:00000000-0000-0000-0000-0000000000m0</Id>
    <MarkerList>
      <Marker><Label>FFOC</Label><Offset>{ffoc}</Offset></Marker>
      <Marker><Label>LFOC</Label><Offset>{lfoc}</Offset></Marker>
    </MarkerList>
  </MainMarkers>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><Duration>{last_duration}</Duration></MainPicture>
</AssetList></Reel></CompositionPlaylist>"#
        )
    }

    #[test]
    fn correct_ffoc_lfoc_offsets_pass() {
        // FFOC = 1, LFOC = duration - 1 = 99
        let f = write_cpl(&marker_cpl(1, 99, 100));
        let notes = check_markers(f.path(), false);
        assert!(
            !notes.iter().any(|n| n.code == Code::MarkerInvalid),
            "correct FFOC/LFOC offsets must not be flagged, got: {notes:?}"
        );
    }

    #[test]
    fn wrong_ffoc_offset_is_flagged() {
        let f = write_cpl(&marker_cpl(5, 99, 100));
        let notes = check_markers(f.path(), false);
        assert!(
            notes.iter().any(|n| n.code == Code::MarkerInvalid
                && n.message == "The FFOC marker is 5 instead of 1"),
            "got: {notes:?}"
        );
    }

    #[test]
    fn wrong_lfoc_offset_is_flagged() {
        // LFOC should be 99 (duration 100 - 1), but is 50
        let f = write_cpl(&marker_cpl(1, 50, 100));
        let notes = check_markers(f.path(), false);
        assert!(
            notes.iter().any(|n| n.code == Code::MarkerInvalid
                && n.message.contains("The LFOC marker is 50 instead of")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn strict_mode_flags_missing_ffoc_lfoc() {
        // a reel with only FFMC/LFMC markers: strict must warn FFOC and LFOC missing
        let cpl = r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainMarkers><Id>urn:uuid:00000000-0000-0000-0000-0000000000d0</Id>
    <MarkerList>
      <Marker><Label>FFMC</Label><Offset>0</Offset></Marker>
      <Marker><Label>LFMC</Label><Offset>99</Offset></Marker>
    </MarkerList>
  </MainMarkers>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><Duration>100</Duration></MainPicture>
</AssetList></Reel></CompositionPlaylist>"#;
        let f = write_cpl(cpl);
        let notes = check_markers(f.path(), true);
        for label in ["FFOC", "LFOC"] {
            assert!(
                notes.iter().any(|n| n.code == Code::MarkerMissing
                    && n.severity == Severity::Warning
                    && n.message.contains(label)),
                "strict must warn {label} missing, got: {notes:?}"
            );
        }
        // non-strict must not require presence
        assert!(
            !check_markers(f.path(), false)
                .iter()
                .any(|n| n.code == Code::MarkerMissing),
            "presence is strict-only"
        );
    }

    #[test]
    fn ffmc_ffec_required_in_features_only() {
        let kind_cpl = |kind: &str| {
            format!(
                r#"<CompositionPlaylist><ContentKind>{kind}</ContentKind><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainMarkers><Id>urn:uuid:00000000-0000-0000-0000-0000000000d0</Id>
    <MarkerList>
      <Marker><Label>FFOC</Label><Offset>1</Offset></Marker>
      <Marker><Label>LFOC</Label><Offset>99</Offset></Marker>
    </MarkerList>
  </MainMarkers>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><Duration>100</Duration></MainPicture>
</AssetList></Reel></CompositionPlaylist>"#
            )
        };
        let feature = write_cpl(&kind_cpl("feature"));
        let notes = check_markers(feature.path(), true);
        for label in ["FFMC", "FFEC"] {
            assert!(
                notes.iter().any(|n| n.code == Code::MarkerMissing
                    && n.severity == Severity::Error
                    && n.message.contains(label)),
                "a feature without {label} is an error, got: {notes:?}"
            );
        }
        let test_kind = write_cpl(&kind_cpl("test"));
        assert!(
            !check_markers(test_kind.path(), true)
                .iter()
                .any(|n| n.severity != Severity::Info && n.code == Code::MarkerMissing),
            "a test composition with FFOC/LFOC must draw no required-marker finding"
        );
    }

    // ─── First subtitle timing (Bv2.1, DCP-o-matic bug #2757) ──────────────

    const SUB_ID: &str = "aaaaaaaa-0000-0000-0000-000000005500";

    /// Write a subtitle XML file and build the CPL + id_to_file map that point a
    /// single first reel's MainSubtitle at it. `second_reel_sub` optionally adds a
    /// second reel with a subtitle starting at time 0.
    fn subtitle_case(
        sub_xml: &str,
        second_reel_sub: Option<&str>,
    ) -> (
        tempfile::NamedTempFile,
        tempfile::TempDir,
        HashMap<String, PathBuf>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let sub_path = dir.path().join("sub.xml");
        std::fs::write(&sub_path, sub_xml).unwrap();

        let mut id_to_file = HashMap::new();
        id_to_file.insert(SUB_ID.to_string(), sub_path);

        let reel = |sub_id: &str| {
            format!(
                r#"<Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><EditRate>24 1</EditRate><Duration>240</Duration></MainPicture>
  <MainSubtitle><Id>urn:uuid:{sub_id}</Id><EditRate>24 1</EditRate><Duration>240</Duration></MainSubtitle>
</AssetList></Reel>"#
            )
        };
        let mut reels = reel(SUB_ID);
        if let Some(second) = second_reel_sub {
            let second_path = dir.path().join("sub2.xml");
            std::fs::write(&second_path, second).unwrap();
            let second_id = "bbbbbbbb-0000-0000-0000-000000005502";
            id_to_file.insert(second_id.to_string(), second_path);
            reels.push_str(&reel(second_id));
        }
        let cpl = write_cpl(&format!(
            "<CompositionPlaylist>{reels}</CompositionPlaylist>"
        ));
        (cpl, dir, id_to_file)
    }

    fn smpte_sub(time_in: &str) -> String {
        format!(
            r#"<dcst:SubtitleReel xmlns:dcst="http://www.smpte-ra.org/schemas/428-7/2010/DCST">
  <dcst:SubtitleList><dcst:Subtitle SpotNumber="1" TimeIn="{time_in}" TimeOut="00:00:20:000"/></dcst:SubtitleList>
</dcst:SubtitleReel>"#
        )
    }

    const EMPTY_SUB: &str = r#"<dcst:SubtitleReel xmlns:dcst="http://www.smpte-ra.org/schemas/428-7/2010/DCST">
  <dcst:SubtitleList/>
</dcst:SubtitleReel>"#;

    #[test]
    fn first_subtitle_too_early_warns() {
        let (cpl, _dir, id_to_file) = subtitle_case(&smpte_sub("00:00:01:000"), None);
        let notes =
            check_first_subtitle_timing(cpl.path(), Standard::Smpte, &id_to_file, &no_keys());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleFirstEventEarly && n.severity == Severity::Warning),
            "1s subtitle must warn, got: {notes:?}"
        );
    }

    #[test]
    fn first_subtitle_after_four_seconds_passes() {
        let (cpl, _dir, id_to_file) = subtitle_case(&smpte_sub("00:00:05:000"), None);
        assert!(
            check_first_subtitle_timing(cpl.path(), Standard::Smpte, &id_to_file, &no_keys())
                .is_empty(),
            "5s subtitle must be clean"
        );
    }

    #[test]
    fn empty_first_reel_subtitle_never_warns_even_with_later_subtitles() {
        // first reel has an empty placeholder; a second reel starts a subtitle at 0.
        // bug #2757: only the first reel matters, empty placeholders are ignored.
        let (cpl, _dir, id_to_file) = subtitle_case(EMPTY_SUB, Some(&smpte_sub("00:00:00:000")));
        assert!(
            check_first_subtitle_timing(cpl.path(), Standard::Smpte, &id_to_file, &no_keys())
                .is_empty(),
            "empty first-reel subtitle must not warn regardless of later reels"
        );
    }

    // ─── Timed-text content (Bv2.1 §7.2.5-7.2.7) ───────────────────────────

    const TT_ID: &str = "cccccccc-0000-0000-0000-0000000000c1";

    /// Build a CPL whose single reel points `elem` (MainSubtitle or ClosedCaption)
    /// at the given reel XML on disk.
    fn tt_case(
        elem: &str,
        reel_xml: &str,
    ) -> (
        tempfile::NamedTempFile,
        tempfile::TempDir,
        HashMap<String, PathBuf>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tt.xml");
        std::fs::write(&path, reel_xml).unwrap();
        let mut id_to_file = HashMap::new();
        id_to_file.insert(TT_ID.to_string(), path);
        let cpl = write_cpl(&format!(
            r#"<CompositionPlaylist><Reel><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><EditRate>24 1</EditRate><Duration>240</Duration></MainPicture>
  <{elem}><Id>urn:uuid:{TT_ID}</Id><EditRate>24 1</EditRate><Duration>240</Duration></{elem}>
</AssetList></Reel></CompositionPlaylist>"#
        ));
        (cpl, dir, id_to_file)
    }

    fn cue(tin: &str, tout: &str, lines: &[&str]) -> String {
        let texts: String = lines
            .iter()
            .map(|l| format!("<dcst:Text>{l}</dcst:Text>"))
            .collect();
        format!(
            r#"<dcst:Subtitle SpotNumber="1" TimeIn="{tin}" TimeOut="{tout}">{texts}</dcst:Subtitle>"#
        )
    }

    fn reel_of(cues: &str) -> String {
        format!(
            r#"<dcst:SubtitleReel xmlns:dcst="http://www.smpte-ra.org/schemas/428-7/2010/DCST"><dcst:SubtitleList>{cues}</dcst:SubtitleList></dcst:SubtitleReel>"#
        )
    }

    fn content(cpl: &Path, id_to_file: &HashMap<String, PathBuf>) -> Vec<Note> {
        check_timed_text_content(cpl, Standard::Smpte, id_to_file, &no_keys())
    }

    #[test]
    fn clean_subtitle_has_no_findings() {
        let xml = reel_of(&cue(
            "00:00:05:000",
            "00:00:07:000",
            &["Hello there", "second line"],
        ));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(content(cpl.path(), &map).is_empty(), "expected clean");
    }

    fn top_aligned_reel() -> String {
        reel_of(
            r#"<dcst:Subtitle SpotNumber="1" TimeIn="00:00:05:000" TimeOut="00:00:07:000"><dcst:Text Valign="top" Vposition="10">Hi</dcst:Text></dcst:Subtitle>"#,
        )
    }

    #[test]
    fn top_aligned_subtitle_warns_once_with_its_time() {
        let (cpl, _d, map) = tt_case("MainSubtitle", &top_aligned_reel());
        let notes = content(cpl.path(), &map);
        let top_aligned: Vec<_> = notes
            .iter()
            .filter(|n| n.code == Code::SubtitleTopAligned)
            .collect();
        assert_eq!(top_aligned.len(), 1, "got: {notes:?}");
        assert!(
            top_aligned[0].message.starts_with("A subtitle at 5.000s"),
            "got: {}",
            top_aligned[0].message
        );
    }

    #[test]
    fn top_aligned_closed_caption_does_not_warn() {
        let (cpl, _d, map) = tt_case("ClosedCaption", &top_aligned_reel());
        assert!(
            !content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::SubtitleTopAligned),
            "the rule is for open subtitles only"
        );
    }

    #[test]
    fn subtitle_more_than_three_lines_warns() {
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &["a", "b", "c", "d"]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::SubtitleLineCount && n.severity == Severity::Warning)
        );
    }

    #[test]
    fn subtitle_line_over_recommended_warns() {
        let long = "a".repeat(60); // 60 > 52, <= 79
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&long]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        let notes = content(cpl.path(), &map);
        assert!(notes.iter().any(|n| n.code == Code::SubtitleLineLength
            && n.severity == Severity::Warning
            && n.message.contains("recommended")));
    }

    #[test]
    fn subtitle_line_over_max_warns() {
        let long = "a".repeat(85); // > 79
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&long]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        let notes = content(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleLineLength && n.message.contains("maximum"))
        );
    }

    #[test]
    fn closed_caption_line_over_32_errors() {
        let long = "a".repeat(40); // > 32
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&long]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLineLength && n.severity == Severity::Error)
        );
    }

    #[test]
    fn an_escaped_character_counts_as_one() {
        for (letters, too_long) in [(31, false), (32, true)] {
            for apostrophe in ["'", "&apos;", "&#39;"] {
                let line = format!("{apostrophe}{}", "a".repeat(letters));
                let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&line]));
                let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
                assert_eq!(
                    content(cpl.path(), &map)
                        .iter()
                        .any(|n| n.code == Code::ClosedCaptionLineLength),
                    too_long,
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn closed_caption_more_than_three_lines_errors() {
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &["a", "b", "c", "d"]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLineCount && n.severity == Severity::Error)
        );
    }

    // real Bv2.1 packages name the track MainClosedCaption, per the digicine
    // CC-CPL schema
    #[test]
    fn main_closed_caption_track_runs_the_caption_checks() {
        let long = "a".repeat(40); // > 32
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&long]));
        let (cpl, _d, map) = tt_case("MainClosedCaption", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLineLength && n.severity == Severity::Error),
            "expected the caption limits on a MainClosedCaption track"
        );
    }

    #[test]
    fn ccap_and_subtitle_apply_different_line_limits() {
        // 40 chars: fine for a 52-char subtitle line, over the 32-char caption limit.
        let line = "a".repeat(40);
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&line]));

        let (sub_cpl, _d1, sub_map) = tt_case("MainSubtitle", &xml);
        assert!(
            !content(sub_cpl.path(), &sub_map)
                .iter()
                .any(|n| n.code == Code::SubtitleLineLength),
            "40 chars is under the subtitle limit"
        );

        let (cc_cpl, _d2, cc_map) = tt_case("ClosedCaption", &xml);
        assert!(
            content(cc_cpl.path(), &cc_map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLineLength),
            "40 chars is over the caption limit"
        );
    }

    #[test]
    fn short_subtitle_duration_warns() {
        // 100 SMPTE ticks = 0.4s = 9.6 frames at 24fps, under the 15-frame minimum.
        let xml = reel_of(&cue("00:00:05:000", "00:00:05:100", &["hi"]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::SubtitleDuration)
        );
    }

    #[test]
    fn tight_subtitle_spacing_warns() {
        // first ends at 5.0s (frame 120); second starts at 5.04s (ceil frame 121),
        // a 1-frame gap, under the 2-frame minimum.
        let cues = format!(
            "{}{}",
            cue("00:00:04:000", "00:00:05:000", &["one"]),
            cue("00:00:05:010", "00:00:07:000", &["two"]),
        );
        let xml = reel_of(&cues);
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::SubtitleSpacing)
        );
    }

    #[test]
    fn line_length_counts_chars_not_bytes() {
        // 42 'a' + 10 '…' = 52 chars but 72 bytes. Char counting must not warn;
        // byte counting would (DoM bug #3097 counted '…' as 3).
        let line = format!("{}{}", "a".repeat(42), "…".repeat(10));
        assert_eq!(line.chars().count(), 52);
        assert_eq!(line.len(), 72);
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &[&line]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(
            !content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::SubtitleLineLength),
            "52 unicode chars is at the limit, not over it"
        );
    }

    #[test]
    fn ccap_charset_flags_out_of_set_but_allows_music_note() {
        // ♪ (U+266A) is in the ISDCF Doc 9 set; ★ (U+2605) is not.
        let xml = reel_of(&cue("00:00:05:000", "00:00:07:000", &["♪ music ★"]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        let notes = content(cpl.path(), &map);
        let charset = notes
            .iter()
            .find(|n| n.code == Code::ClosedCaptionCharset && n.severity == Severity::Info)
            .expect("expected charset info note");
        assert!(charset.message.contains("U+2605"), "should list ★");
        assert!(!charset.message.contains('♪'), "must not list ♪");
    }

    #[test]
    fn coherent_reels_pass() {
        let xml = two_reel_cpl("<KeyId>k</KeyId>", "<KeyId>k</KeyId>", "24 1", "24 1");
        let f = write_cpl(&xml);
        assert!(check_reel_coherence(f.path()).is_empty());
    }

    #[test]
    fn mixed_encryption_flags_incoherent() {
        // one encrypted picture reel, one clear: this is exactly ECL32
        let xml = two_reel_cpl("<KeyId>k</KeyId>", "", "24 1", "24 1");
        let f = write_cpl(&xml);
        let notes = check_reel_coherence(f.path());
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].code, Code::ReelIncoherent);
        assert_eq!(notes[0].severity, Severity::Error);
    }

    #[test]
    fn mixed_frame_rate_flags_incoherent() {
        let xml = two_reel_cpl("<KeyId>k</KeyId>", "<KeyId>k</KeyId>", "24 1", "48 1");
        let f = write_cpl(&xml);
        let notes = check_reel_coherence(f.path());
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].code, Code::ReelIncoherent);
    }

    #[test]
    fn cpl_missing_content_title_is_flagged() {
        let f = write_cpl(
            r#"<CompositionPlaylist><Id>x</Id><IssueDate>2020</IssueDate><ContentVersion>1</ContentVersion></CompositionPlaylist>"#,
        );
        let notes = check_cpl_metadata(f.path(), Standard::Smpte);
        assert!(
            notes.iter().any(|n| n.code == Code::MissingRequiredElement
                && n.message.contains("ContentTitleText")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn full_smpte_cpl_metadata_is_clean() {
        let f = write_cpl(
            r#"<CompositionPlaylist><Id>x</Id><ContentTitleText>Movie</ContentTitleText><IssueDate>2020</IssueDate><ContentVersion>1</ContentVersion></CompositionPlaylist>"#,
        );
        assert!(check_cpl_metadata(f.path(), Standard::Smpte).is_empty());
    }

    #[test]
    fn interop_cpl_without_content_version_is_not_flagged() {
        // Interop CPLs have no ContentVersion; the SMPTE-only check must not fire.
        let f = write_cpl(
            r#"<CompositionPlaylist><Id>x</Id><ContentTitleText>Movie</ContentTitleText><IssueDate>2020</IssueDate></CompositionPlaylist>"#,
        );
        let notes = check_cpl_metadata(f.path(), Standard::Interop);
        assert!(!notes.iter().any(|n| n.message.contains("ContentVersion")));
    }

    #[test]
    fn foreign_and_empty_files_are_flagged_referenced_are_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ASSETMAP.xml"), "x").unwrap();
        std::fs::write(dir.path().join("good.mxf"), "data").unwrap();
        std::fs::write(dir.path().join("stray.txt"), "junk").unwrap();
        std::fs::write(dir.path().join("empty.mxf"), "").unwrap();

        let notes = check_package_files(dir.path(), &["good.mxf".to_string()]);

        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ForeignFileInPackage && n.message.contains("stray.txt")),
            "unreferenced file must be flagged, got: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::EmptyFileInPackage && n.message.contains("empty.mxf")),
            "zero-byte file must be flagged, got: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.message.contains("good.mxf")),
            "referenced file must not be flagged"
        );
        assert!(
            !notes.iter().any(|n| n.message.ends_with(": ASSETMAP.xml")),
            "package descriptor must not be flagged"
        );
    }

    // ─── Reel duration (ST 429-7) ──────────────────────────────────────────

    fn reel_dur_cpl(frames: u64, edit_rate: &str) -> String {
        format!(
            r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><EditRate>{edit_rate}</EditRate><Duration>{frames}</Duration></MainPicture>
</AssetList></Reel></CompositionPlaylist>"#
        )
    }

    #[test]
    fn short_reel_flagged_long_reel_clean() {
        // 12 frames at 24 fps = 0.5 s -> too short
        let short = write_cpl(&reel_dur_cpl(12, "24 1"));
        assert!(
            check_reel_duration(short.path())
                .iter()
                .any(|n| n.code == Code::ReelTooShort),
            "half-second reel must be flagged"
        );
        // 48 frames at 24 fps = 2 s -> fine
        let ok = write_cpl(&reel_dur_cpl(48, "24 1"));
        assert!(
            check_reel_duration(ok.path()).is_empty(),
            "two-second reel must be clean"
        );
        // exactly one second is the boundary and passes
        let boundary = write_cpl(&reel_dur_cpl(24, "24 1"));
        assert!(check_reel_duration(boundary.path()).is_empty());
    }

    #[test]
    fn a_reel_under_five_seconds_warns_for_doremi_but_one_under_a_second_does_not() {
        // 72 frames at 24 fps = 3 s
        let three_seconds = write_cpl(&reel_dur_cpl(72, "24 1"));
        assert!(
            check_reel_duration_for_doremi(three_seconds.path())
                .iter()
                .any(|n| n.code == Code::ReelShortForDoremi
                    && n.message.starts_with("Reel 1 is 3.00s")),
            "a three-second reel must warn"
        );
        let half_second = write_cpl(&reel_dur_cpl(12, "24 1"));
        assert!(
            check_reel_duration_for_doremi(half_second.path()).is_empty(),
            "a reel under a second keeps only the ST 429-7 warning"
        );
    }

    // ─── Subtitle frame rate (ST 428-7 §5.9) ───────────────────────────────

    #[test]
    fn subtitle_frame_rate_mismatch_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let subid = "cccccccc-0000-0000-0000-000000000001";
        let sub_path = dir.path().join("sub.xml");
        let cpl = write_cpl(&format!(
            r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><EditRate>24 1</EditRate><Duration>48</Duration></MainPicture>
  <MainSubtitle><Id>urn:uuid:{subid}</Id></MainSubtitle>
</AssetList></Reel></CompositionPlaylist>"#
        ));
        let map: HashMap<String, PathBuf> = HashMap::from([(subid.to_string(), sub_path.clone())]);

        // 25 fps subtitle against a 24 fps composition -> mismatch
        std::fs::write(
            &sub_path,
            r#"<dcst:SubtitleReel xmlns:dcst="http://www.smpte-ra.org/schemas/428-7/2010/DCST"><dcst:TimeCodeRate>25</dcst:TimeCodeRate></dcst:SubtitleReel>"#,
        )
        .unwrap();
        assert!(
            check_subtitle_frame_rate(cpl.path(), &map, &no_keys())
                .iter()
                .any(|n| n.code == Code::SubtitleFrameRateMismatch),
            "25 vs 24 must be flagged"
        );

        // matching rate is clean
        std::fs::write(
            &sub_path,
            r#"<dcst:SubtitleReel xmlns:dcst="x"><dcst:TimeCodeRate>24</dcst:TimeCodeRate></dcst:SubtitleReel>"#,
        )
        .unwrap();
        assert!(
            check_subtitle_frame_rate(cpl.path(), &map, &no_keys()).is_empty(),
            "24 vs 24 must be clean"
        );
    }

    // ─── Non-ASCII names ────────────────────────────────────────────────────

    #[test]
    fn non_ascii_filename_flagged_ascii_clean() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("café.xml"), b"x").unwrap();
        std::fs::write(dir.path().join("plain.xml"), b"x").unwrap();
        let notes = check_non_ascii_names(dir.path());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::NonAsciiFilename && n.message.contains("café")),
            "non-ASCII file name must be flagged, got: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.message.contains("plain.xml")),
            "ASCII file name must not be flagged"
        );
    }

    #[test]
    fn a_name_with_a_space_is_unportable_and_a_non_ascii_name_is_only_non_ascii() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("my reel.mxf"), b"x").unwrap();
        std::fs::write(dir.path().join("café.xml"), b"x").unwrap();
        let notes = check_non_ascii_names(dir.path());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::UnportableFilename && n.message.ends_with(": my reel.mxf")),
            "a space must be flagged, got: {notes:?}"
        );
        assert!(
            !notes
                .iter()
                .any(|n| n.code == Code::UnportableFilename && n.message.contains("café")),
            "a non-ASCII name keeps only the non-ASCII warning, got: {notes:?}"
        );
    }

    // ─── Sound channel configuration (Bv2.1 §10.3.1) ───────────────────────

    #[test]
    fn legacy_channel_config_flagged_config4_clean() {
        use asdcplib::pcm::{AudioDescriptor, ChannelFormat, MxfWriter};
        use asdcplib::{Rational, WriterInfo};

        let dir = tempfile::tempdir().unwrap();
        let id = "aaaaaaaa-0000-0000-0000-000000000001";
        let write_mxf = |path: &Path, fmt: ChannelFormat| {
            let desc = AudioDescriptor {
                edit_rate: Rational::new(24, 1),
                audio_sampling_rate: Rational::new(48_000, 1),
                locked: true,
                channel_count: 6,
                quantization_bits: 24,
                block_align: 18,
                avg_bps: 864_000,
                linked_track_id: 0,
                container_duration: 1,
                channel_format: fmt,
            };
            let info = WriterInfo {
                asset_uuid: [2; 16],
                ..Default::default()
            };
            let frame = vec![0u8; 36_000];
            let mut w = MxfWriter::new();
            w.open_write(path.to_str().unwrap(), &info, &desc, 16_384)
                .unwrap();
            w.write_frame(&frame, None, None).unwrap();
            w.finalize().unwrap();
        };

        let cpl = write_cpl(&format!(
            r#"<CompositionPlaylist><Reel><Id>urn:uuid:00000000-0000-0000-0000-0000000000f0</Id><AssetList>
  <MainSound><Id>urn:uuid:{id}</Id></MainSound>
</AssetList></Reel></CompositionPlaylist>"#
        ));

        // legacy static configuration 1 (5.1) -> flagged
        let legacy = dir.path().join("legacy.mxf");
        write_mxf(&legacy, ChannelFormat::Cfg1);
        let map: HashMap<String, PathBuf> = HashMap::from([(id.to_string(), legacy)]);
        let notes = check_sound_channel_configuration(cpl.path(), Standard::Smpte, &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SoundChannelConfigInvalid),
            "legacy Configuration 1 must be flagged, got: {notes:?}"
        );

        // configuration 4 (open) -> clean
        let ok = dir.path().join("ok.mxf");
        write_mxf(&ok, ChannelFormat::Cfg4);
        let map2: HashMap<String, PathBuf> = HashMap::from([(id.to_string(), ok)]);
        assert!(
            check_sound_channel_configuration(cpl.path(), Standard::Smpte, &map2).is_empty(),
            "Configuration 4 must be clean"
        );

        // Interop is out of scope
        assert!(check_sound_channel_configuration(cpl.path(), Standard::Interop, &map2).is_empty());
    }

    // ─── CompositionMetadataAsset presence, active area, languages ─────────

    /// A SMPTE CPL whose single reel carries the metadata block `metadata`.
    fn cpl_with_metadata(metadata: &str) -> tempfile::NamedTempFile {
        write_cpl(&format!(
            r#"<?xml version="1.0"?>
<CompositionPlaylist xmlns="http://www.smpte-ra.org/schemas/429-7/2006/CPL">
  <Id>urn:uuid:cccccccc-0000-0000-0000-000000000000</Id>
  <ContentTitleText>t</ContentTitleText>
  <ReelList><Reel>
    <Id>urn:uuid:b353da2a-703e-4d3f-8fcd-659930713ece</Id>
    <AssetList>
      <MainPicture>
        <Id>urn:uuid:{PICTURE_ID}</Id>
        <EditRate>24 1</EditRate>
        <Duration>48</Duration>
      </MainPicture>
      {metadata}
    </AssetList>
  </Reel></ReelList>
</CompositionPlaylist>"#
        ))
    }

    const PICTURE_ID: &str = "f76deec8-ab85-4f05-973d-089b67a55e5f";

    /// A CompositionMetadataAsset with the given inner elements.
    fn metadata_block(inner: &str) -> String {
        format!(
            r#"<meta:CompositionMetadataAsset xmlns:meta="http://www.smpte-ra.org/schemas/429-16/2014/CPL-Metadata">
        <meta:Id>urn:uuid:11111111-0000-0000-0000-000000000000</meta:Id>
        <meta:EditRate>24 1</meta:EditRate>
        <meta:IntrinsicDuration>48</meta:IntrinsicDuration>
        {inner}
      </meta:CompositionMetadataAsset>"#
        )
    }

    const VERSION_NUMBER: &str = "<meta:VersionNumber>1</meta:VersionNumber>";

    #[test]
    fn a_smpte_cpl_without_composition_metadata_fires() {
        let f = cpl_with_metadata("");
        let notes = check_cpl_metadata_asset(f.path(), Standard::Smpte);
        assert!(
            notes.iter().any(|n| n.code == Code::MissingRequiredElement
                && n.message.contains("CompositionMetadataAsset")),
            "got: {notes:?}"
        );
        // the rule is a SMPTE one; Interop CPLs carry no such block
        assert!(check_cpl_metadata_asset(f.path(), Standard::Interop).is_empty());
    }

    #[test]
    fn composition_metadata_without_a_version_number_fires() {
        let f = cpl_with_metadata(&metadata_block(""));
        let notes = check_cpl_metadata_asset(f.path(), Standard::Smpte);
        assert!(
            notes.iter().any(|n| n.message.contains("VersionNumber")),
            "got: {notes:?}"
        );

        let complete = cpl_with_metadata(&metadata_block(VERSION_NUMBER));
        assert!(
            check_cpl_metadata_asset(complete.path(), Standard::Smpte).is_empty(),
            "a complete metadata block must stay silent"
        );
    }

    /// A MainPictureActiveArea of the given size.
    fn active_area(width: u32, height: u32) -> String {
        format!(
            "<meta:MainPictureActiveArea><meta:Width>{width}</meta:Width><meta:Height>{height}</meta:Height></meta:MainPictureActiveArea>"
        )
    }

    #[test]
    fn an_odd_active_area_edge_fires_and_an_even_one_does_not() {
        let odd = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}{}",
            active_area(1997, 1080)
        )));
        let notes = check_main_picture_active_area(odd.path(), &HashMap::new());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CplActiveAreaInvalid && n.message.contains("width 1997")),
            "an odd active-area width must fire, got: {notes:?}"
        );

        let even = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}{}",
            active_area(1998, 1080)
        )));
        assert!(
            check_main_picture_active_area(even.path(), &HashMap::new()).is_empty(),
            "an even active area with no essence to compare against must stay silent"
        );
    }

    /// Stored size of the fixture essence, which is also the ceiling the size half
    /// of the rule compares against.
    const FIXTURE_PICTURE_SIZE: (u32, u32) = (2048, 1080);

    #[test]
    fn an_active_area_bigger_than_the_picture_asset_fires() {
        let dir = tempfile::tempdir().unwrap();
        let mxf = dir.path().join("pic.mxf");
        let (fixture_width, fixture_height) = FIXTURE_PICTURE_SIZE;
        write_picture_mxf(&mxf, fixture_width, fixture_height);

        // the size half of the rule needs the essence dimensions, and a skipped
        // size check and a wrong message both otherwise surface as "no note", so
        // state the precondition separately and let it name its own failure
        assert_eq!(
            probe_picture_size(&mxf),
            Some(FIXTURE_PICTURE_SIZE),
            "the fixture essence's stored size must be readable, or the size half \
             of the rule skips and the assertions below prove nothing"
        );

        let map: HashMap<String, PathBuf> = HashMap::from([(PICTURE_ID.to_string(), mxf)]);

        let oversize = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}{}",
            active_area(fixture_width * 2, fixture_height)
        )));
        let notes = check_main_picture_active_area(oversize.path(), &map);
        assert!(
            notes.iter().any(|n| n.code == Code::CplActiveAreaInvalid
                && n.message.contains("bigger than the asset width")),
            "an active area wider than the essence must fire, got: {notes:?}"
        );

        let fitting = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}{}",
            active_area(fixture_width, fixture_height)
        )));
        assert!(
            check_main_picture_active_area(fitting.path(), &map).is_empty(),
            "an active area matching the essence must stay silent"
        );
    }

    /// A single-frame 2K picture MXF of the given stored size.
    fn write_picture_mxf(path: &Path, width: u32, height: u32) {
        use asdcplib::jp2k::{MxfWriter, PictureDescriptor};
        use asdcplib::{LabelSet, Rational, WriterInfo};

        let info = WriterInfo {
            asset_uuid: [9; 16],
            label_set: LabelSet::Smpte,
            ..Default::default()
        };
        let desc = PictureDescriptor {
            edit_rate: Rational::new(24, 1),
            sample_rate: Rational::new(24, 1),
            stored_width: width,
            stored_height: height,
            aspect_ratio: Rational::new(width as i32, height as i32),
            container_duration: 1,
            codestream: crate::codestream_fixtures::cinema_2k(),
        };
        let mut writer = MxfWriter::new();
        writer
            .open_write(path.to_str().unwrap(), &info, &desc, 16_384)
            .unwrap();
        // the stored size the rule compares against lives in the descriptor
        // written above, so the frame body only has to exist
        writer
            .write_frame(&[0xFF, 0x4F, 0xFF, 0x93, 0, 0, 0, 0], None, None)
            .unwrap();
        writer.finalize().unwrap();
    }

    #[test]
    fn invalid_language_tags_and_territories_fire() {
        let f = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}<meta:ReleaseTerritory>Freedonia</meta:ReleaseTerritory><meta:MainSubtitleLanguageList>en Deutsch</meta:MainSubtitleLanguageList>"
        )));
        let notes = check_cpl_languages(f.path(), Standard::Smpte);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CplInvalidLanguage && n.message.contains("Deutsch")),
            "a subtitle language that is not an RFC 5646 tag must fire, got: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CplInvalidLanguage && n.message.contains("Freedonia")),
            "a release territory that is not a region subtag must fire, got: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.message.contains("'en'")),
            "en is a valid tag, got: {notes:?}"
        );
        // Interop CPLs predate the rule
        assert!(check_cpl_languages(f.path(), Standard::Interop).is_empty());
    }

    // a UN M.49 territory is numeric, so measuring it against the RFC 5646
    // region grammar flags every conformant one
    #[test]
    fn a_unm49_scoped_territory_is_not_checked_as_a_region_subtag() {
        let scoped = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}<meta:ReleaseTerritory scope=\"{UNM49_SCOPE}\">826</meta:ReleaseTerritory>"
        )));
        assert!(
            check_cpl_languages(scoped.path(), Standard::Smpte).is_empty(),
            "826 under the UN M.49 scope is conformant"
        );
        // without that scope the value is a region subtag, and 826 is not one
        let bare = cpl_with_metadata(&metadata_block(&format!(
            "{VERSION_NUMBER}<meta:ReleaseTerritory>826</meta:ReleaseTerritory>"
        )));
        assert!(
            check_cpl_languages(bare.path(), Standard::Smpte)
                .iter()
                .any(|n| n.code == Code::CplInvalidLanguage),
            "an unscoped 826 is still measured as a region subtag"
        );
    }

    #[test]
    fn valid_language_tags_and_territories_stay_silent() {
        // subtags are case-insensitive, and real CPLs write the lowercase form
        for territory in ["US", "us", "GB", "001"] {
            let f = cpl_with_metadata(&metadata_block(&format!(
                "{VERSION_NUMBER}<meta:ReleaseTerritory>{territory}</meta:ReleaseTerritory>"
            )));
            assert!(
                check_cpl_languages(f.path(), Standard::Smpte).is_empty(),
                "{territory} is a valid RFC 5646 region subtag"
            );
        }
        let f = cpl_with_metadata(&format!(
            "<Language>en-US</Language>{}",
            metadata_block(&format!(
                "{VERSION_NUMBER}<meta:AdditionalSubtitleLanguageList>de fr-CA</meta:AdditionalSubtitleLanguageList>"
            ))
        ));
        assert!(
            check_cpl_languages(f.path(), Standard::Smpte).is_empty(),
            "well-formed tags must stay silent"
        );
    }

    // ─── Timed-text reel structure (Bv2.1 §8.3.2) ──────────────────────────

    /// One reel of a timed-text CPL: the subtitle document it carries (if any)
    /// and how many closed captions sit beside it.
    struct ReelSpec<'a> {
        subtitle: Option<&'a str>,
        captions: usize,
    }

    const REEL_FRAMES: u64 = 240; // 10s at 24fps

    /// Build a CPL over `reels`, writing each subtitle document to disk and
    /// mapping its id. `entry_point` is written into every timed-text block, or
    /// omitted entirely when `None`.
    fn reel_case(
        reels: &[ReelSpec],
        entry_point: Option<u64>,
    ) -> (
        tempfile::NamedTempFile,
        tempfile::TempDir,
        HashMap<String, PathBuf>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut id_to_file = HashMap::new();
        let entry = match entry_point {
            Some(e) => format!("<EntryPoint>{e}</EntryPoint>"),
            None => String::new(),
        };

        let mut body = String::new();
        for (index, spec) in reels.iter().enumerate() {
            let mut assets = format!(
                r#"<MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><EditRate>24 1</EditRate><Duration>{REEL_FRAMES}</Duration></MainPicture>"#
            );
            if let Some(doc) = spec.subtitle {
                let id = format!("aaaaaaaa-0000-0000-0000-00000000{index:04}");
                let path = dir.path().join(format!("sub{index}.xml"));
                std::fs::write(&path, doc).unwrap();
                id_to_file.insert(id.clone(), path);
                assets.push_str(&format!(
                    r#"<MainSubtitle><Id>urn:uuid:{id}</Id><EditRate>24 1</EditRate><Duration>{REEL_FRAMES}</Duration>{entry}</MainSubtitle>"#
                ));
            }
            for caption in 0..spec.captions {
                assets.push_str(&format!(
                    r#"<ClosedCaption><Id>urn:uuid:bbbbbbbb-0000-0000-0000-{index:04}{caption:04}</Id><EditRate>24 1</EditRate><Duration>{REEL_FRAMES}</Duration>{entry}</ClosedCaption>"#
                ));
            }
            body.push_str(&format!("<Reel><AssetList>{assets}</AssetList></Reel>"));
        }
        let cpl = write_cpl(&format!(
            "<CompositionPlaylist>{body}</CompositionPlaylist>"
        ));
        (cpl, dir, id_to_file)
    }

    /// A SMPTE document whose one cue runs from `tin` to `tout`, in `language`.
    fn reel_doc(language: &str, tin: &str, tout: &str) -> String {
        format!(
            r#"<dcst:SubtitleReel xmlns:dcst="http://www.smpte-ra.org/schemas/428-7/2010/DCST">
  <dcst:Language>{language}</dcst:Language>
  <dcst:SubtitleList><dcst:Subtitle SpotNumber="1" TimeIn="{tin}" TimeOut="{tout}"/></dcst:SubtitleList>
</dcst:SubtitleReel>"#
        )
    }

    fn reel_notes(cpl: &Path, id_to_file: &HashMap<String, PathBuf>) -> Vec<Note> {
        check_timed_text_reels(cpl, Standard::Smpte, id_to_file, &no_keys())
    }

    #[test]
    fn a_zero_entry_point_on_every_track_is_clean() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[
                ReelSpec {
                    subtitle: Some(&doc),
                    captions: 1,
                },
                ReelSpec {
                    subtitle: Some(&doc),
                    captions: 1,
                },
            ],
            Some(0),
        );
        assert!(
            reel_notes(cpl.path(), &map).is_empty(),
            "expected clean, got: {:?}",
            reel_notes(cpl.path(), &map)
        );
    }

    #[test]
    fn a_loose_subtitle_that_will_not_read_says_the_content_rules_did_not_run() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _dir, map) = reel_case(
            &[ReelSpec {
                subtitle: Some(&doc),
                captions: 0,
            }],
            Some(0),
        );
        // a directory in the document's place: it resolves, and reading it fails
        let path = map.values().next().unwrap().clone();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        let notes = check_timed_text_content(cpl.path(), Standard::Smpte, &map, &no_keys());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::MxfUnreadable && n.file.as_deref() == Some(&*path)),
            "an unreadable subtitle document must say so, got: {notes:?}"
        );
    }

    #[test]
    fn a_missing_entry_point_is_error() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[ReelSpec {
                subtitle: Some(&doc),
                captions: 1,
            }],
            None,
        );
        let notes = reel_notes(cpl.path(), &map);
        for code in [Code::SubtitleEntryPoint, Code::ClosedCaptionEntryPoint] {
            assert!(
                notes
                    .iter()
                    .any(|n| n.code == code && n.severity == Severity::Error),
                "{code} must fire, got: {notes:?}"
            );
        }
    }

    // a non-zero entry point drops the head of the document, which shows up as
    // missing subtitles rather than as anything the player complains about
    #[test]
    fn a_non_zero_entry_point_is_error() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[ReelSpec {
                subtitle: Some(&doc),
                captions: 0,
            }],
            Some(24),
        );
        let notes = reel_notes(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleEntryPoint && n.message.contains("is 24")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn a_cue_running_past_the_reel_is_error() {
        // the reel is 240 frames at 24fps, so 10s; this cue ends at 12s
        let doc = reel_doc("en", "00:00:09:000", "00:00:12:000");
        let (cpl, _d, map) = reel_case(
            &[ReelSpec {
                subtitle: Some(&doc),
                captions: 0,
            }],
            Some(0),
        );
        let notes = reel_notes(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleOverlapsReel && n.severity == Severity::Error),
            "got: {notes:?}"
        );
    }

    #[test]
    fn subtitles_on_only_some_reels_is_error() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[
                ReelSpec {
                    subtitle: Some(&doc),
                    captions: 0,
                },
                ReelSpec {
                    subtitle: None,
                    captions: 0,
                },
            ],
            Some(0),
        );
        let notes = reel_notes(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleMissingFromReel && n.severity == Severity::Error),
            "got: {notes:?}"
        );
    }

    #[test]
    fn differing_subtitle_languages_is_error() {
        let english = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let french = reel_doc("fr", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[
                ReelSpec {
                    subtitle: Some(&english),
                    captions: 0,
                },
                ReelSpec {
                    subtitle: Some(&french),
                    captions: 0,
                },
            ],
            Some(0),
        );
        let notes = reel_notes(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::SubtitleLanguageMismatch),
            "got: {notes:?}"
        );
    }

    #[test]
    fn differing_closed_caption_counts_is_error() {
        let doc = reel_doc("en", "00:00:01:000", "00:00:03:000");
        let (cpl, _d, map) = reel_case(
            &[
                ReelSpec {
                    subtitle: Some(&doc),
                    captions: 2,
                },
                ReelSpec {
                    subtitle: Some(&doc),
                    captions: 1,
                },
            ],
            Some(0),
        );
        let notes = reel_notes(cpl.path(), &map);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ClosedCaptionCountMismatch
                    && n.message.contains("between 1 and 2")),
            "got: {notes:?}"
        );
    }

    // ─── Closed-caption layout ─────────────────────────────────────────────

    /// One cue whose lines carry the (VAlign, VPosition) pairs given.
    fn placed_cue(placements: &[(&str, f64)]) -> String {
        let texts: String = placements
            .iter()
            .enumerate()
            .map(|(i, (valign, vpos))| {
                format!(r#"<dcst:Text VAlign="{valign}" VPosition="{vpos}">line {i}</dcst:Text>"#)
            })
            .collect();
        format!(
            r#"<dcst:Subtitle SpotNumber="1" TimeIn="00:00:05:000" TimeOut="00:00:07:000">{texts}</dcst:Subtitle>"#
        )
    }

    #[test]
    fn a_caption_mixing_vertical_alignments_is_error() {
        let xml = reel_of(&placed_cue(&[("top", 10.0), ("bottom", 10.0)]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLayout
                    && n.message.contains("mixes vertical alignments")),
            "got: {:?}",
            content(cpl.path(), &map)
        );
    }

    // top and centre alignments measure downward, so a later line must sit lower
    #[test]
    fn a_caption_listing_lines_out_of_order_is_error() {
        let xml = reel_of(&placed_cue(&[("top", 20.0), ("top", 10.0)]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLayout
                    && n.message.contains("out of the order")),
            "got: {:?}",
            content(cpl.path(), &map)
        );
    }

    // bottom alignment measures upward, so the same numbers are correct there
    #[test]
    fn bottom_aligned_captions_count_upward() {
        let xml = reel_of(&placed_cue(&[("bottom", 20.0), ("bottom", 10.0)]));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            !content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLayout),
            "got: {:?}",
            content(cpl.path(), &map)
        );
    }

    // the layout rule is a caption rule; subtitles place text freely
    #[test]
    fn subtitle_layout_is_not_checked() {
        let xml = reel_of(&placed_cue(&[("top", 10.0), ("bottom", 10.0)]));
        let (cpl, _d, map) = tt_case("MainSubtitle", &xml);
        assert!(
            !content(cpl.path(), &map)
                .iter()
                .any(|n| n.code == Code::ClosedCaptionLayout),
            "got: {:?}",
            content(cpl.path(), &map)
        );
    }

    // ─── Playback compatibility ────────────────────────────────────────────

    const COMPAT_PICTURE_ID: &str = "00000000-0000-0000-0000-0000000000b1";

    /// A one-reel CPL at the picture edit rate given, monoscopic or
    /// stereoscopic. It declares no picture size: the CPL schema has no element
    /// for one, so the size comes from the essence.
    fn compat_cpl(rate: &str, stereo: bool) -> tempfile::NamedTempFile {
        let element = if stereo {
            "MainStereoscopicPicture"
        } else {
            "MainPicture"
        };
        write_cpl(&format!(
            r#"<CompositionPlaylist><Reel><AssetList>
  <{element}><Id>urn:uuid:{COMPAT_PICTURE_ID}</Id><EditRate>{rate}</EditRate><Duration>240</Duration></{element}>
</AssetList></Reel></CompositionPlaylist>"#
        ))
    }

    fn compat_notes(cpl: &Path) -> Vec<Note> {
        check_playback_compatibility(cpl, Standard::Smpte, &HashMap::new())
    }

    /// A single edit unit of stereoscopic picture essence at the stored size
    /// given, mapped under the id `compat_cpl` references.
    fn stereo_essence(path: &Path, width: u32, height: u32) -> HashMap<String, PathBuf> {
        use asdcplib::jp2k::{PictureDescriptor, StereoMxfWriter, StereoscopicPhase};
        use asdcplib::{LabelSet, Rational, WriterInfo};

        let info = WriterInfo {
            asset_uuid: [9; 16],
            label_set: LabelSet::Smpte,
            ..Default::default()
        };
        let desc = PictureDescriptor {
            edit_rate: Rational::new(24, 1),
            sample_rate: Rational::new(48, 1),
            stored_width: width,
            stored_height: height,
            aspect_ratio: Rational::new(width as i32, height as i32),
            container_duration: 1,
            codestream: crate::codestream_fixtures::cinema_2k(),
        };
        let mut writer = StereoMxfWriter::new();
        writer
            .open_write(path.to_str().unwrap(), &info, &desc, 16_384)
            .unwrap();
        for eye in [StereoscopicPhase::Left, StereoscopicPhase::Right] {
            writer
                .write_frame(&[0xFF, 0x4F, 0xFF, 0x93, 0, 0, 0, 0], eye, None, None)
                .unwrap();
        }
        writer.finalize().unwrap();

        HashMap::from([(COMPAT_PICTURE_ID.to_string(), path.to_path_buf())])
    }

    #[test]
    fn frame_rates_projectors_struggle_with_warn_and_name_the_alternative() {
        for (rate, instead) in [
            ("25 1", "24"),
            ("48 1", "24"),
            ("50 1", "25"),
            ("60 1", "30"),
        ] {
            let cpl = compat_cpl(rate, false);
            let notes = compat_notes(cpl.path());
            assert!(
                notes
                    .iter()
                    .any(|n| n.code == Code::ProjectorFrameRateSupport
                        && n.severity == Severity::Warning
                        && n.message.contains(instead)),
                "{rate} must warn and suggest {instead}, got: {notes:?}"
            );
        }
    }

    // 30fps has no good alternative, so it warns without suggesting one
    #[test]
    fn thirty_fps_warns_without_an_alternative() {
        let cpl = compat_cpl("30 1", false);
        let notes = compat_notes(cpl.path());
        let note = notes
            .iter()
            .find(|n| n.code == Code::ProjectorFrameRateSupport)
            .expect("30fps must warn");
        assert!(!note.message.contains("instead"), "got: {}", note.message);
    }

    #[test]
    fn twenty_four_fps_is_silent() {
        let cpl = compat_cpl("24 1", false);
        assert!(
            !compat_notes(cpl.path())
                .iter()
                .any(|n| n.code == Code::ProjectorFrameRateSupport),
            "24fps is the universally supported rate"
        );
    }

    #[test]
    fn four_k_stereo_warns_but_two_k_stereo_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let cpl = compat_cpl("24 1", true);

        let four_k = stereo_essence(&dir.path().join("four_k.mxf"), 4096, 2160);
        let notes = check_playback_compatibility(cpl.path(), Standard::Smpte, &four_k);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ProjectorFourKStereoSupport),
            "4K 3D must warn, got: {notes:?}"
        );

        let two_k = stereo_essence(&dir.path().join("two_k.mxf"), 2048, 1080);
        let notes = check_playback_compatibility(cpl.path(), Standard::Smpte, &two_k);
        assert!(
            !notes
                .iter()
                .any(|n| n.code == Code::ProjectorFourKStereoSupport),
            "2K 3D is ordinary, got: {notes:?}"
        );
    }

    fn mono_essence(path: &Path, width: u32, height: u32) -> HashMap<String, PathBuf> {
        use asdcplib::jp2k::{MxfWriter, PictureDescriptor};
        use asdcplib::{LabelSet, Rational, WriterInfo};

        let info = WriterInfo {
            asset_uuid: [9; 16],
            label_set: LabelSet::Smpte,
            ..Default::default()
        };
        let desc = PictureDescriptor {
            edit_rate: Rational::new(24, 1),
            sample_rate: Rational::new(24, 1),
            stored_width: width,
            stored_height: height,
            aspect_ratio: Rational::new(width as i32, height as i32),
            container_duration: 1,
            codestream: crate::codestream_fixtures::cinema_2k(),
        };
        let mut writer = MxfWriter::new();
        writer
            .open_write(path.to_str().unwrap(), &info, &desc, 16_384)
            .unwrap();
        writer
            .write_frame(&[0xFF, 0x4F, 0xFF, 0x93, 0, 0, 0, 0], None, None)
            .unwrap();
        writer.finalize().unwrap();

        HashMap::from([(COMPAT_PICTURE_ID.to_string(), path.to_path_buf())])
    }

    #[test]
    fn flat_picture_at_25_fps_warns_for_the_gdc_server() {
        let dir = tempfile::tempdir().unwrap();
        let cpl = compat_cpl("25 1", false);
        let flat = mono_essence(&dir.path().join("flat.mxf"), 1998, 1080);
        let notes = check_playback_compatibility(cpl.path(), Standard::Smpte, &flat);
        assert!(
            notes.iter().any(
                |n| n.code == Code::ProjectorFlatAt25Support && n.severity == Severity::Warning
            ),
            "Flat at 25 fps must warn, got: {notes:?}"
        );
    }

    #[test]
    fn four_k_picture_above_30_fps_warns_for_the_doremi_server() {
        let dir = tempfile::tempdir().unwrap();
        let cpl = compat_cpl("48 1", false);
        let four_k = mono_essence(&dir.path().join("four_k.mxf"), 4096, 2160);
        let notes = check_playback_compatibility(cpl.path(), Standard::Smpte, &four_k);
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ProjectorFourKHighFrameRateSupport
                    && n.severity == Severity::Warning
                    && n.message.contains("48 fps")),
            "4K at 48 fps must warn, got: {notes:?}"
        );
    }

    #[test]
    fn picture_essence_that_will_not_read_at_25_fps_says_the_size_checks_did_not_run() {
        let notes = compat_notes(compat_cpl("25 1", false).path());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CheckSkipped && n.message.contains("Flat and 4K")),
            "an unreadable picture at 25 fps must say the size checks did not run, got: {notes:?}"
        );
        assert!(
            !compat_notes(compat_cpl("24 1", false).path())
                .iter()
                .any(|n| n.code == Code::CheckSkipped),
            "at 24 fps neither size check applies, so nothing was skipped"
        );
    }

    #[test]
    fn interop_at_25_fps_is_told_to_deliver_smpte() {
        let cpl = compat_cpl("25 1", false);
        let notes = check_playback_compatibility(cpl.path(), Standard::Interop, &HashMap::new());
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::ProjectorFrameRateSupport
                    && n.message.ends_with("so deliver it as SMPTE")),
            "Interop at 25 fps must be told to deliver SMPTE, got: {notes:?}"
        );
    }

    #[test]
    fn stereo_essence_that_will_not_read_says_the_check_did_not_run() {
        let cpl = compat_cpl("24 1", true);
        let notes = compat_notes(cpl.path());
        assert!(
            notes.iter().any(|n| n.code == Code::CheckSkipped
                && n.severity == Severity::Warning
                && n.message.contains("4K 3D")),
            "an unresolvable stereoscopic asset must say the check did not run, got: {notes:?}"
        );
    }

    // ─── Partial encryption ────────────────────────────────────────────────

    /// A one-reel CPL whose picture and sound each carry a KeyId or not.
    fn encryption_cpl(picture: bool, sound: bool) -> tempfile::NamedTempFile {
        let key = |on: bool| {
            if on {
                "<KeyId>urn:uuid:00000000-0000-0000-0000-0000000000e1</KeyId>"
            } else {
                ""
            }
        };
        write_cpl(&format!(
            r#"<CompositionPlaylist><Reel><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><Duration>240</Duration>{}</MainPicture>
  <MainSound><Id>urn:uuid:00000000-0000-0000-0000-0000000000b2</Id><Duration>240</Duration>{}</MainSound>
</AssetList></Reel></CompositionPlaylist>"#,
            key(picture),
            key(sound)
        ))
    }

    #[test]
    fn a_prefixed_key_id_counts_as_encrypted() {
        let package = tempfile::tempdir().unwrap();
        let cpl_path = package.path().join("CPL.xml");
        std::fs::write(
            &cpl_path,
            r#"<cpl:CompositionPlaylist xmlns:cpl="http://www.smpte-ra.org/schemas/429-7/2006/CPL">
  <cpl:ReelList><cpl:Reel><cpl:AssetList>
    <cpl:MainPicture><cpl:Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</cpl:Id><cpl:KeyId>urn:uuid:00000000-0000-0000-0000-0000000000e1</cpl:KeyId></cpl:MainPicture>
    <cpl:MainSound><cpl:Id>urn:uuid:00000000-0000-0000-0000-0000000000b2</cpl:Id><cpl:KeyId>urn:uuid:00000000-0000-0000-0000-0000000000e2</cpl:KeyId></cpl:MainSound>
  </cpl:AssetList></cpl:Reel></cpl:ReelList>
</cpl:CompositionPlaylist>"#,
        )
        .unwrap();
        let notes = check_encryption(package.path(), &[cpl_path], false);
        let detected = notes
            .iter()
            .find(|n| n.code == Code::EncryptionDetected)
            .unwrap_or_else(|| panic!("a prefixed KeyId must be detected, got: {notes:?}"));
        assert!(
            detected.message.contains("(2 encrypted assets)"),
            "{}",
            detected.message
        );
    }

    /// A KDM handed to the run counts as much as one lying in the package.
    #[test]
    fn a_supplied_kdm_satisfies_the_kdm_required_check() {
        // the package directory is scanned for a file named like a KDM, so it
        // has to be one this test owns rather than the shared temp directory
        let package = tempfile::tempdir().unwrap();
        let cpl = encryption_cpl(true, true);
        let cpl_path = package.path().join("CPL.xml");
        std::fs::copy(cpl.path(), &cpl_path).unwrap();
        let dir = package.path().to_path_buf();
        let paths = vec![cpl_path];
        let without = check_encryption(&dir, &paths, false);
        assert!(
            without.iter().any(|n| n.code == Code::KdmRequired),
            "no KDM anywhere must be reported, got: {without:?}"
        );
        let with = check_encryption(&dir, &paths, true);
        assert!(
            !with.iter().any(|n| n.code == Code::KdmRequired),
            "a supplied KDM must not be reported as missing, got: {with:?}"
        );
    }

    #[test]
    fn mixing_encrypted_and_clear_essence_is_error() {
        let cpl = encryption_cpl(true, false);
        let notes = check_partial_encryption(cpl.path());
        assert!(
            notes.iter().any(|n| n.code == Code::PartiallyEncrypted
                && n.severity == Severity::Error
                && n.message.contains("MainPicture")
                && n.message.contains("MainSound")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn wholly_encrypted_and_wholly_clear_are_both_silent() {
        for (picture, sound) in [(true, true), (false, false)] {
            let cpl = encryption_cpl(picture, sound);
            assert!(
                check_partial_encryption(cpl.path()).is_empty(),
                "a consistent composition must stay silent ({picture}, {sound})"
            );
        }
    }

    // markers carry no essence, so they must not read as the clear half
    #[test]
    fn a_marker_track_does_not_make_an_encrypted_dcp_look_partial() {
        let cpl = write_cpl(
            r#"<CompositionPlaylist><Reel><AssetList>
  <MainPicture><Id>urn:uuid:00000000-0000-0000-0000-0000000000b1</Id><KeyId>urn:uuid:00000000-0000-0000-0000-0000000000e1</KeyId></MainPicture>
  <MainMarkers><Id>urn:uuid:00000000-0000-0000-0000-0000000000b9</Id><Duration>240</Duration></MainMarkers>
</AssetList></Reel></CompositionPlaylist>"#,
        );
        assert!(
            check_partial_encryption(cpl.path()).is_empty(),
            "a marker track is not unencrypted essence"
        );
    }

    // ─── Interop closed-caption overlap ────────────────────────────────────

    #[test]
    fn overlapping_interop_captions_are_error_but_smpte_is_allowed() {
        let xml = reel_of(&format!(
            "{}{}",
            cue("00:00:05:000", "00:00:09:000", &["first"]),
            cue("00:00:07:000", "00:00:11:000", &["second"])
        ));
        let (cpl, _d, map) = tt_case("ClosedCaption", &xml);
        assert!(
            check_timed_text_content(cpl.path(), Standard::Interop, &map, &no_keys())
                .iter()
                .any(|n| n.code == Code::ClosedCaptionInteropOverlap),
            "Interop forbids overlapping captions"
        );
        assert!(
            !check_timed_text_content(cpl.path(), Standard::Smpte, &map, &no_keys())
                .iter()
                .any(|n| n.code == Code::ClosedCaptionInteropOverlap),
            "SMPTE allows them"
        );
    }
}
