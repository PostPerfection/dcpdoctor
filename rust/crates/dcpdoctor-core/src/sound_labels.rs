use crate::kdm::ContentKeys;
use crate::{Code, Note, Standard};
use asdcplib::pcm::{McaLabelKind, MxfReader};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const UNLABELLED: &str = "-";
const CHANNEL_TAG_PREFIX: &str = "ch";
const SOUNDFIELD_TAG_PREFIX: &str = "sg";

// ISDCF Doc 4 gives channels 13 to 15 to motion data, sync and sign language video, which are not sound
const LAST_SOUND_CHANNEL: usize = 12;

struct TrackLabels {
    label_by_channel_number: BTreeMap<usize, String>,
    soundfield: Option<String>,
}

fn read_track_labels(track: &Path) -> Result<TrackLabels, String> {
    let mut reader = MxfReader::new();
    reader
        .open_read(&track.to_string_lossy())
        .map_err(|e| e.to_string())?;
    let labels = reader
        .mca_label_subdescriptors()
        .map_err(|e| e.to_string())?;
    let mut label_by_channel_number = BTreeMap::new();
    let mut soundfield = None;
    for label in labels {
        match (label.kind, label.channel_id) {
            (McaLabelKind::AudioChannel, Some(channel)) => {
                label_by_channel_number.insert(
                    channel as usize,
                    without_prefix(&label.tag_symbol, CHANNEL_TAG_PREFIX).to_string(),
                );
            }
            (McaLabelKind::SoundfieldGroup, _) => {
                soundfield =
                    Some(without_prefix(&label.tag_symbol, SOUNDFIELD_TAG_PREFIX).to_string());
            }
            _ => {}
        }
    }
    Ok(TrackLabels {
        label_by_channel_number,
        soundfield,
    })
}

fn without_prefix<'a>(tag: &'a str, prefix: &str) -> &'a str {
    tag.strip_prefix(prefix).unwrap_or(tag)
}

fn channel_symbol(label: &str) -> &str {
    match label {
        // ISDCF packages write VI and VI-N for the ST 428-12 symbol VIN
        "VI" | "VI-N" => "VIN",
        other => other,
    }
}

pub fn check_sound_labels(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
) -> Vec<Note> {
    if standard != Standard::Smpte {
        return Vec::new();
    }
    let Ok(cpl) = std::fs::read_to_string(cpl_path) else {
        return Vec::new();
    };
    let configuration = crate::validators::main_sound_configuration(&cpl);
    let mut notes = Vec::new();
    for track in crate::validators::sound_track_files(&cpl, id_to_file) {
        let labels = match read_track_labels(&track) {
            Ok(labels) => labels,
            Err(error) => {
                notes.push(
                    Note::warning(
                        Code::CheckSkipped,
                        format!("sound channel labels were not checked: {error}"),
                    )
                    .with_file(&track),
                );
                continue;
            }
        };
        if labels.label_by_channel_number.is_empty() {
            continue;
        }
        notes.extend(moved_channel_note(&labels, &track));
        if let Some((soundfield, channels)) =
            configuration.as_deref().and_then(|c| c.split_once('/'))
        {
            let channels: Vec<&str> = channels.split(',').map(str::trim).collect();
            notes.extend(soundfield_note(&labels, soundfield.trim(), &track));
            notes.extend(channel_mismatch_notes(&labels, &channels, &track));
        }
    }
    notes
}

// ISDCF Doc 4, 16-Channel Audio Packaging Guide
const ISDCF_CHANNELS: [(&str, usize); 14] = [
    ("L", 1),
    ("R", 2),
    ("C", 3),
    ("LFE", 4),
    ("Ls", 5),
    ("Lss", 5),
    ("Rs", 6),
    ("Rss", 6),
    ("HI", 7),
    ("VIN", 8),
    ("Lc", 9),
    ("Rc", 10),
    ("Lrs", 11),
    ("Rrs", 12),
];

fn moved_channel_note(labels: &TrackLabels, track: &Path) -> Option<Note> {
    let moved: Vec<String> = labels
        .label_by_channel_number
        .iter()
        .filter_map(|(channel, label)| {
            let (_, expected) = ISDCF_CHANNELS
                .iter()
                .find(|(symbol, _)| *symbol == channel_symbol(label))?;
            (expected != channel)
                .then(|| format!("{label} is on channel {channel} instead of {expected}"))
        })
        .collect();
    if moved.is_empty() {
        return None;
    }
    Some(
        Note::warning(
            Code::SoundChannelNotIsdcf,
            format!(
                "sound channels are not in the ISDCF Doc 4 order, and a cinema that routes by \
                 channel number plays them on the wrong speakers: {}",
                moved.join(", ")
            ),
        )
        .with_file(track),
    )
}

fn soundfield_note(labels: &TrackLabels, cpl_soundfield: &str, track: &Path) -> Option<Note> {
    let track_soundfield = labels.soundfield.as_deref()?;
    if track_soundfield == cpl_soundfield {
        return None;
    }
    let message = format!(
        "the sound track is labelled {track_soundfield} and the CPL's MainSoundConfiguration says \
         {cpl_soundfield}"
    );
    let note = if cpl_soundfield == UNLABELLED {
        Note::warning(Code::SoundLabelMismatch, message)
    } else {
        Note::error(Code::SoundLabelMismatch, message)
    };
    Some(note.with_file(track))
}

const BED_CHANNELS: usize = 6;

fn channel_mismatch_notes(labels: &TrackLabels, cpl_channels: &[&str], track: &Path) -> Vec<Note> {
    let mut contradictions = Vec::new();
    let mut omissions = Vec::new();
    for (index, cpl_label) in cpl_channels.iter().take(LAST_SOUND_CHANNEL).enumerate() {
        let channel = index + 1;
        let track_label = labels
            .label_by_channel_number
            .get(&channel)
            .map_or(UNLABELLED, String::as_str);
        if channel_symbol(track_label) == channel_symbol(cpl_label) {
            continue;
        }
        let difference =
            format!("channel {channel} is {track_label} in the track and {cpl_label} in the CPL");
        if track_label != UNLABELLED && *cpl_label != UNLABELLED {
            contradictions.push(difference);
        } else if channel > BED_CHANNELS {
            // libdcp labels all six bed channels in the track, the CPL has only the ones in use
            omissions.push(difference);
        }
    }
    let message = |differences: &[String]| {
        format!(
            "the sound track's labels do not match the CPL's MainSoundConfiguration: {}",
            differences.join(", ")
        )
    };
    let mut notes = Vec::new();
    if !contradictions.is_empty() {
        notes
            .push(Note::error(Code::SoundLabelMismatch, message(&contradictions)).with_file(track));
    }
    if !omissions.is_empty() {
        notes.push(Note::warning(Code::SoundLabelMismatch, message(&omissions)).with_file(track));
    }
    notes
}

pub fn check_unlabelled_channels_are_silent(
    cpl_path: &Path,
    standard: Standard,
    id_to_file: &HashMap<String, PathBuf>,
    keys: &ContentKeys,
) -> Vec<Note> {
    if standard != Standard::Smpte {
        return Vec::new();
    }
    let Ok(cpl) = std::fs::read_to_string(cpl_path) else {
        return Vec::new();
    };
    let mut checked = HashSet::new();
    crate::validators::sound_track_files(&cpl, id_to_file)
        .into_iter()
        .filter(|track| checked.insert(track.clone()))
        .filter_map(|track| {
            unlabelled_sound_note(&track, keys).unwrap_or_else(|error| {
                Some(
                    Note::warning(
                        Code::CheckSkipped,
                        format!("unlabelled sound channels were not checked for silence: {error}"),
                    )
                    .with_file(&track),
                )
            })
        })
        .collect()
}

const SILENCE_CEILING_DBFS: f64 = -80.0;
const BYTES_PER_24_BIT_SAMPLE: usize = 3;
const FULL_SCALE_24_BIT: f64 = 8_388_608.0;

fn unlabelled_sound_note(track: &Path, keys: &ContentKeys) -> Result<Option<Note>, String> {
    let labels = read_track_labels(track)?;
    if labels.label_by_channel_number.is_empty() {
        return Ok(None);
    }
    let mut reader = MxfReader::new();
    reader
        .open_read(&track.to_string_lossy())
        .map_err(|e| e.to_string())?;
    let descriptor = reader.audio_descriptor().map_err(|e| e.to_string())?;
    let mut quiet: Vec<usize> = (1..=(descriptor.channel_count as usize).min(LAST_SOUND_CHANNEL))
        .filter(|channel| !labels.label_by_channel_number.contains_key(channel))
        .collect();
    if quiet.is_empty() {
        return Ok(None);
    }
    let info = reader.writer_info().map_err(|e| e.to_string())?;
    let essence = keys.resolve(&info);
    if essence.is_missing() {
        return Err("the sound is encrypted and no KDM has its key".to_string());
    }
    let frame_bytes = descriptor.block_align as usize;
    if frame_bytes != descriptor.channel_count as usize * BYTES_PER_24_BIT_SAMPLE {
        return Err(format!(
            "{}-bit samples are not read",
            descriptor.quantization_bits
        ));
    }

    let samples_per_frame =
        (descriptor.audio_sampling_rate.quotient() / descriptor.edit_rate.quotient()).ceil();
    let mut buffer = vec![0u8; (samples_per_frame as usize + 1) * frame_bytes];
    let ceiling = (FULL_SCALE_24_BIT * 10f64.powf(SILENCE_CEILING_DBFS / 20.0)).round() as u32;
    let mut contexts = essence.contexts()?;
    let mut sounding = Vec::new();
    for frame in 0..descriptor.container_duration {
        let (decrypt, hmac) = match contexts.as_mut() {
            Some(contexts) => (Some(&mut contexts.dec), Some(&mut contexts.hmac)),
            None => (None, None),
        };
        let size = reader
            .read_frame(frame, &mut buffer, decrypt, hmac)
            .map_err(|e| format!("frame {frame} would not read: {e}"))?;
        let samples = &buffer[..size];
        quiet.retain(|channel| {
            let offset = (channel - 1) * BYTES_PER_24_BIT_SAMPLE;
            let silent = samples.chunks_exact(frame_bytes).all(|sample_frame| {
                let sample = &sample_frame[offset..offset + BYTES_PER_24_BIT_SAMPLE];
                let value = i32::from_le_bytes([0, sample[0], sample[1], sample[2]]) >> 8;
                value.unsigned_abs() <= ceiling
            });
            if !silent {
                sounding.push(*channel);
            }
            silent
        });
        if quiet.is_empty() {
            break;
        }
    }
    if sounding.is_empty() {
        return Ok(None);
    }
    sounding.sort_unstable();
    let channels: Vec<String> = sounding.iter().map(usize::to_string).collect();
    Ok(Some(
        Note::warning(
            Code::SoundChannelUnlabelled,
            format!(
                "sound on channels with no label, so a cinema cannot tell what they are: {}",
                channels.join(", ")
            ),
        )
        .with_file(track),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track_fixtures::write_labelled_sound_track;

    const SOUND_ID: &str = "00000000-0000-0000-0000-000000000002";
    const LABELS_71: &str = "71(L,R,C,LFE,Lss,Rss),HI,VIN,-,-,(Lrs,Rrs),-,-,-,-";
    const CONFIGURATION_71: &str = "71/L,R,C,LFE,Lss,Rss,HI,VIN,-,-,Lrs,Rrs,-,-,-,-";

    struct Package {
        directory: tempfile::TempDir,
        id_to_file: HashMap<String, PathBuf>,
    }

    impl Package {
        fn new(mca_labels: &str, sounding_channels: &[usize], configuration: &str) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let track = directory.path().join("sound.mxf");
            write_labelled_sound_track(&track, 16, mca_labels, sounding_channels);
            std::fs::write(
                directory.path().join("cpl.xml"),
                format!(
                    r#"<CompositionPlaylist><Reel><MainSound><Id>urn:uuid:{SOUND_ID}</Id></MainSound></Reel><meta:CompositionMetadataAsset><meta:MainSoundConfiguration>{configuration}</meta:MainSoundConfiguration></meta:CompositionMetadataAsset></CompositionPlaylist>"#
                ),
            )
            .unwrap();
            Self {
                directory,
                id_to_file: HashMap::from([(SOUND_ID.to_string(), track)]),
            }
        }

        fn cpl(&self) -> PathBuf {
            self.directory.path().join("cpl.xml")
        }

        fn label_notes(&self) -> Vec<Note> {
            check_sound_labels(&self.cpl(), Standard::Smpte, &self.id_to_file)
        }

        fn silence_notes(&self) -> Vec<Note> {
            check_unlabelled_channels_are_silent(
                &self.cpl(),
                Standard::Smpte,
                &self.id_to_file,
                &ContentKeys::none(),
            )
        }
    }

    #[test]
    fn a_seven_one_track_with_hi_and_vi_in_the_isdcf_order_is_clean() {
        let package = Package::new(
            LABELS_71,
            &[1, 2, 3, 4, 5, 6, 7, 8, 11, 12],
            CONFIGURATION_71,
        );
        assert!(
            package.label_notes().is_empty(),
            "{:?}",
            package.label_notes()
        );
        assert!(package.silence_notes().is_empty());
    }

    #[test]
    fn a_cpl_that_leaves_out_unused_bed_channels_is_clean() {
        let package = Package::new(
            "51(L,R,C,LFE,Ls,Rs),HI,-,-,-,-,-,-,-,-,-",
            &[1, 2, 7],
            "51/L,R,-,-,-,-,HI,-,-,-,-,-,-,-,-,-",
        );
        assert!(
            package.label_notes().is_empty(),
            "{:?}",
            package.label_notes()
        );
    }

    #[test]
    fn a_seven_one_labelled_as_five_one_has_sound_on_unlabelled_channels() {
        let package = Package::new(
            "51(L,R,C,LFE,Ls,Rs),-,-,-,-,-,-,-,-,-,-",
            &[1, 2, 3, 4, 5, 6, 9, 10, 15],
            "51/L,R,C,LFE,Ls,Rs,-,-,-,-,-,-,-,-,-,-",
        );
        let notes = package.silence_notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::SoundChannelUnlabelled);
        assert!(
            notes[0].message.ends_with(": 9, 10"),
            "{}",
            notes[0].message
        );
    }

    #[test]
    fn a_track_and_a_cpl_with_different_labels_are_reported() {
        let package = Package::new(LABELS_71, &[1], "51/L,R,C,LFE,Ls,Rs,HI,VIN,-,-,-,-,-,-,-,-");
        let notes = package.label_notes();
        assert!(notes.iter().all(|n| n.code == Code::SoundLabelMismatch));
        let errors: Vec<&str> = notes
            .iter()
            .filter(|n| n.severity == crate::Severity::Error)
            .map(|n| n.message.as_str())
            .collect();
        assert_eq!(errors.len(), 2, "{notes:?}");
        assert!(errors[0].contains("labelled 71") && errors[0].contains("says 51"));
        assert!(errors[1].contains("channel 5 is Lss in the track and Ls in the CPL"));
        assert!(notes.iter().any(|n| {
            n.severity == crate::Severity::Warning
                && n.message
                    .contains("channel 11 is Lrs in the track and - in the CPL")
        }));
    }

    #[test]
    fn labels_off_the_isdcf_channels_are_reported() {
        let package = Package::new(
            "71(L,R,C,LFE,Lss,Rss,Lrs,Rrs),HI,VIN,-,-,-,-,-,-",
            &[1],
            "71/L,R,C,LFE,Lss,Rss,Lrs,Rrs,HI,VIN,-,-,-,-,-,-",
        );
        let notes = package.label_notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].code, Code::SoundChannelNotIsdcf);
        assert!(
            notes[0]
                .message
                .contains("Lrs is on channel 7 instead of 11")
        );
        assert!(notes[0].message.contains("HI is on channel 9 instead of 7"));
    }
}
