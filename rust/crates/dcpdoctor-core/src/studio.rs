//! Studio-grade DCP validation: loudness, channels, color, reel durations,
//! encryption, content type, and resolution analysis.

use std::path::{Path, PathBuf};

use crate::{Code, Note, Severity};

// ════════════════════════════════════════════════════════════════════════════════
// 1. Audio Loudness (EBU R128 / SMPTE RP 2071)
// ════════════════════════════════════════════════════════════════════════════════

/// Result of an EBU R128 loudness measurement.
#[derive(Debug, Clone, Default)]
pub struct LoudnessResult {
    pub valid: bool,
    pub channels: u32,
    pub sample_rate: u32,
    pub integrated_lufs: f64,
    pub true_peak_dbtp: f64,
    pub momentary_max_lufs: f64,
    pub loudness_range_lu: f64,
    pub error: Option<String>,
}

/// Measure integrated loudness of a PCM MXF file using ffmpeg.
pub fn measure_loudness(mxf_path: &Path, max_frames: u32) -> LoudnessResult {
    let mut result = LoudnessResult::default();

    let mut ffmpeg = std::process::Command::new("ffmpeg");
    ffmpeg.args(["-hide_banner", "-nostats", "-i"]);
    ffmpeg.arg(ffmpeg_path_argument(mxf_path));
    let frames = max_frames.to_string();
    if max_frames > 0 {
        ffmpeg.args(["-frames:a", &frames]);
    }
    ffmpeg.args(["-af", "ebur128=peak=true", "-f", "null", "-"]);

    // the ebur128 numbers are log lines, so they arrive on stderr and -v quiet drops them
    let Ok(output) = ffmpeg.output() else {
        result.error = Some("Failed to measure loudness via ffmpeg".into());
        return result;
    };
    let report = String::from_utf8_lossy(&output.stderr);

    result.momentary_max_lufs = report
        .lines()
        .filter_map(|line| line.split_once(" M:"))
        .filter_map(|(_, rest)| first_number(rest))
        .max_by(f64::total_cmp)
        .unwrap_or_default();

    let Some((_, summary)) = report.split_once("Summary:") else {
        result.error = Some("ffmpeg printed no EBU R128 summary".into());
        return result;
    };

    for line in summary.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let Some(number) = first_number(value) else {
            continue;
        };
        match key {
            "I" => result.integrated_lufs = number,
            "LRA" => result.loudness_range_lu = number,
            "Peak" => result.true_peak_dbtp = number,
            _ => {}
        }
    }

    let probe = ffprobe_output(
        &[
            "-v",
            "quiet",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=channels,sample_rate",
            "-of",
            "default=noprint_wrappers=1",
        ],
        mxf_path,
    )
    .unwrap_or_default();
    result.channels = ffprobe_number(&probe, "channels").unwrap_or(0);
    result.sample_rate = ffprobe_number(&probe, "sample_rate").unwrap_or(0);

    result.valid = result.integrated_lufs != 0.0 || result.true_peak_dbtp != 0.0;
    result
}

/// Check loudness compliance against DCI/EBU norms.
pub fn check_loudness_compliance(result: &LoudnessResult, mxf_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !result.valid {
        return notes;
    }

    let file = Some(mxf_path.to_path_buf());

    // True peak should not exceed -1 dBTP
    if result.true_peak_dbtp > -1.0 {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::SoundTruePeakExceeded,
            message: format!(
                "True peak exceeds -1 dBTP limit: {:.1} dBTP",
                result.true_peak_dbtp
            ),
            file: file.clone(),
            line: 0,
        });
    }

    // Extremely quiet content warning
    if result.integrated_lufs < -40.0 {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::SoundLoudnessOutOfRange,
            message: format!(
                "Integrated loudness very low: {:.1} LUFS (expected around -31 LUFS)",
                result.integrated_lufs
            ),
            file: file.clone(),
            line: 0,
        });
    }

    // Extremely loud content
    if result.integrated_lufs > -20.0 {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::SoundLoudnessOutOfRange,
            message: format!(
                "Integrated loudness very high: {:.1} LUFS",
                result.integrated_lufs
            ),
            file,
            line: 0,
        });
    }

    notes
}

const LEQ_M_ADVERTISEMENT_DB: f64 = 82.0;
const LEQ_M_TRAILER_DB: f64 = 85.0;

pub fn check_leq_m_limit(leq_m_db: f64, content_type: ContentType, mxf_path: &Path) -> Vec<Note> {
    let limit = match content_type {
        ContentType::Advertisement => LEQ_M_ADVERTISEMENT_DB,
        ContentType::Trailer => LEQ_M_TRAILER_DB,
        _ => return Vec::new(),
    };
    if leq_m_db <= limit {
        return Vec::new();
    }
    let kind = match content_type {
        ContentType::Advertisement => "advertisement",
        ContentType::Trailer => "trailer",
        _ => unreachable!(),
    };
    vec![Note {
        severity: Severity::Error,
        code: Code::LoudnessExceedsLimit,
        message: format!("Leq(m) {leq_m_db:.1} dB exceeds the {limit:.0} dB {kind} limit"),
        file: Some(mxf_path.to_path_buf()),
        line: 0,
    }]
}

// ════════════════════════════════════════════════════════════════════════════════
// 2. Audio Channel Configuration
// ════════════════════════════════════════════════════════════════════════════════

/// Standard audio channel layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelLayout {
    #[default]
    Unknown,
    Mono,
    Stereo,
    Surround51,
    Surround71,
    /// A PCM bed of more channels than 7.1, up to the 16 ST 429-2 allows.
    MultichannelPcm,
    AtmosIab,
}

/// ST 429-2 caps a DCP sound track file at 16 channels.
const MAX_PCM_CHANNELS: u32 = 16;

/// Channel configuration info for a PCM MXF.
#[derive(Debug, Clone, Default)]
pub struct ChannelConfig {
    pub valid: bool,
    pub channel_count: u32,
    pub layout: ChannelLayout,
    pub labels: Vec<&'static str>,
    pub error: Option<String>,
}

/// Detect channel configuration of an audio MXF.
pub fn detect_channel_config(mxf_path: &Path) -> ChannelConfig {
    let mut config = ChannelConfig::default();

    // ffprobe lists no audio stream for Atmos or IAB essence, so the descriptor
    // is what tells immersive audio apart from a wide PCM bed
    let immersive = crate::premium::parse_atmos_iab(mxf_path);
    if immersive.detected() {
        config.valid = true;
        config.layout = ChannelLayout::AtmosIab;
        config.channel_count = immersive.channel_count.map_or(0, u32::from);
        return config;
    }

    let probe = match ffprobe_output(
        &[
            "-v",
            "quiet",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=channels",
            "-of",
            "default=noprint_wrappers=1",
        ],
        mxf_path,
    ) {
        Ok(probe) => probe,
        Err(reason) => {
            config.error = Some(reason);
            return config;
        }
    };
    let channels: u32 = ffprobe_number(&probe, "channels").unwrap_or(0);

    if channels == 0 {
        config.error = Some("Failed to detect channel count".into());
        return config;
    }

    config.channel_count = channels;
    config.valid = true;

    match channels {
        1 => {
            config.layout = ChannelLayout::Mono;
            config.labels = vec!["C"];
        }
        2 => {
            config.layout = ChannelLayout::Stereo;
            config.labels = vec!["L", "R"];
        }
        6 => {
            config.layout = ChannelLayout::Surround51;
            config.labels = vec!["L", "R", "C", "LFE", "Ls", "Rs"];
        }
        8 => {
            config.layout = ChannelLayout::Surround71;
            config.labels = vec!["L", "R", "C", "LFE", "Lss", "Rss", "Lrs", "Rrs"];
        }
        n if n > 8 && n <= MAX_PCM_CHANNELS => {
            config.layout = ChannelLayout::MultichannelPcm;
        }
        _ => {}
    }

    config
}

/// Check channel configuration against DCI requirements.
pub fn check_channel_compliance(config: &ChannelConfig, mxf_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !config.valid {
        return notes;
    }

    let file = Some(mxf_path.to_path_buf());

    if config.layout == ChannelLayout::Mono || config.layout == ChannelLayout::Stereo {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::SoundInvalidChannelCount,
            message: format!(
                "Audio is {} channel(s) - DCI theatrical requires minimum 5.1",
                config.channel_count
            ),
            file: file.clone(),
            line: 0,
        });
    }

    if config.layout == ChannelLayout::Unknown {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::SoundInvalidChannelCount,
            message: format!("Non-standard channel count: {}", config.channel_count),
            file,
            line: 0,
        });
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// 3. Color Space / Gamut Validation
// ════════════════════════════════════════════════════════════════════════════════

/// Detected color space of picture content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    #[default]
    Unknown,
    Xyz,
    Rec709,
    P3,
}

/// Color space info for a picture MXF.
#[derive(Debug, Clone, Default)]
pub struct ColorInfo {
    pub valid: bool,
    pub detected_space: ColorSpace,
    pub bit_depth: u8,
    /// What ffprobe decodes the picture to. Only `xyz12le` hands back the
    /// codestream's own X'Y'Z' codes; anything else is a converted picture.
    pub pixel_format: String,
    pub error: Option<String>,
}

/// Detect color space from picture MXF metadata.
pub fn detect_color_space(mxf_path: &Path) -> ColorInfo {
    let mut info = ColorInfo::default();

    let probe = match ffprobe_output(
        &[
            "-v",
            "quiet",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=bits_per_raw_sample,codec_tag_string,width,height,pix_fmt",
            // ffprobe emits the entries in its own order, so read them by key
            "-of",
            "default=noprint_wrappers=1",
        ],
        mxf_path,
    ) {
        Ok(probe) => probe,
        Err(reason) => {
            info.error = Some(reason);
            return info;
        }
    };
    if probe.trim().is_empty() {
        info.error = Some("Failed to probe picture MXF".into());
        return info;
    }

    info.bit_depth = ffprobe_number(&probe, "bits_per_raw_sample").unwrap_or(0);
    info.pixel_format = ffprobe_entry(&probe, "pix_fmt")
        .unwrap_or_default()
        .to_string();
    info.valid = true;
    info.detected_space = color_space_from_picture(&info.pixel_format, mxf_path, info.bit_depth);

    info
}

fn color_space_from_picture(pixel_format: &str, mxf_path: &Path, bit_depth: u8) -> ColorSpace {
    if let Some(primaries) = picture_color_primaries(mxf_path) {
        if primaries == asdcplib::jp2k::COLOR_PRIMARIES_BT709 {
            return ColorSpace::Rec709;
        }
        if primaries == asdcplib::jp2k::COLOR_PRIMARIES_P3D65 {
            return ColorSpace::P3;
        }
    }
    if pixel_format.starts_with("xyz") {
        return ColorSpace::Xyz;
    }
    if bit_depth == 8 {
        ColorSpace::Rec709
    } else if bit_depth >= 10 {
        ColorSpace::Xyz
    } else {
        ColorSpace::Unknown
    }
}

fn picture_color_primaries(mxf_path: &Path) -> Option<[u8; 16]> {
    use asdcplib::EssenceType;
    let path = mxf_path.to_str()?;
    match asdcplib::essence_type(path).ok()? {
        EssenceType::Jpeg2000 | EssenceType::Jpeg2000Stereo => dcp_picture_primaries(path),
        EssenceType::As02Jpeg2000 => as02_picture_primaries(path),
        _ => None,
    }
}

fn dcp_picture_primaries(path: &str) -> Option<[u8; 16]> {
    let mut reader = asdcplib::jp2k::MxfReader::new();
    reader.open_read(path).ok()?;
    let primaries = reader
        .hdr_metadata()
        .ok()
        .and_then(|hdr| hdr.color_primaries);
    let _ = reader.close();
    primaries
}

fn as02_picture_primaries(path: &str) -> Option<[u8; 16]> {
    let mut reader = asdcplib::as02::jp2k::MxfReader::new();
    reader.open_read(path).ok()?;
    let primaries = reader
        .hdr_metadata()
        .ok()
        .and_then(|hdr| hdr.color_primaries);
    let _ = reader.close();
    primaries
}

/// What a sample of decoded frames says about the picture's gamut.
#[derive(Debug, Clone, Default)]
pub struct GamutSample {
    pub frames_sampled: u32,
    pub samples: u64,
    pub outside_p3: u64,
    pub error: Option<String>,
}

impl GamutSample {
    pub fn share(&self) -> f64 {
        if self.samples == 0 {
            return 0.0;
        }
        self.outside_p3 as f64 / self.samples as f64
    }
}

/// Frames decoded per picture track, evenly spaced over its duration.
const SAMPLED_FRAMES_PER_TRACK: u32 = 12;
/// The pixel format a DCI codestream decodes to, and the only one whose samples
/// are the codestream's own X'Y'Z' codes rather than a conversion of them.
pub(crate) const XYZ_PIXEL_FORMAT: &str = "xyz12le";
const TWELVE_BIT_MAX: f64 = 4095.0;
/// SMPTE ST 428-1 stores X'Y'Z' with this gamma over a 52.37 cd/m² full scale.
const DCDM_GAMMA: f64 = 2.6;
const DCI_PEAK_LUMINANCE_NITS: f64 = 52.37;
/// Linear CIE XYZ to linear DCI-P3 RGB: the SMPTE RP 431-2 P3 primaries with the
/// DCI white, inverted.
const XYZ_TO_DCI_P3: [[f64; 3]; 3] = [
    [2.725_394_030_5, -1.018_003_006_2, -0.440_163_195_2],
    [-0.795_168_025_8, 1.689_732_054_8, 0.022_647_190_6],
    [0.041_241_891_4, -0.087_639_019_2, 1.100_929_378_6],
];
/// Three 12-bit code steps at peak white, so requantising alone never reads as
/// out of gamut.
const GAMUT_TOLERANCE_NITS: f64 = 0.1;
/// Share of sampled pixels outside P3 that turns the summary into a warning.
const OUT_OF_GAMUT_WARN_SHARE: f64 = 0.01;

/// Decode a spread of frames from a picture track and count the pixels whose
/// X'Y'Z' lands outside DCI-P3.
pub fn sample_gamut(mxf_path: &Path) -> GamutSample {
    let mut sample = GamutSample::default();
    let luminance = luminance_table();
    let walk = walk_sampled_frames(
        mxf_path,
        crate::j2k::PictureEssenceFamily::Cinema,
        |index, frame_path| {
            // a reduced decode lowpasses the extremes this counts into their neighbours
            let decoded = decode_frame(frame_path, XYZ_PIXEL_FORMAT, FULL_RESOLUTION)
                .map_err(|e| format!("frame {index} would not decode: {e}"))?;
            let (samples, outside) = count_outside_p3(&decoded, &luminance);
            sample.samples += samples;
            sample.outside_p3 += outside;
            Ok(())
        },
    );
    match walk {
        Ok(frames) => sample.frames_sampled = frames,
        Err(reason) => sample.error = Some(reason),
    }
    sample
}

pub(crate) fn walk_sampled_frames(
    mxf_path: &Path,
    family: crate::j2k::PictureEssenceFamily,
    mut visit: impl FnMut(u32, &Path) -> Result<(), String>,
) -> Result<u32, String> {
    let path_text = mxf_path
        .to_str()
        .ok_or_else(|| "the track file path is not UTF-8".to_string())?;
    let mut reader = crate::j2k::PictureEssenceReader::open(path_text, family)
        .ok_or_else(|| "asdcplib would not open the file as picture essence".to_string())?;
    let picture = reader
        .picture_descriptor()
        .map_err(|e| format!("the picture descriptor would not read: {e}"))?;
    let duration = picture.container_duration;
    if duration == 0 {
        return Err("the picture track holds no frames".into());
    }

    let scratch = tempfile::TempDir::new()
        .map_err(|e| format!("no scratch directory to decode into: {e}"))?;
    let frame_path = scratch.path().join("sample.j2c");

    let eye = reader.eyes()[0];
    let mut buffer =
        postkit::j2k::codestream_read_buffer(picture.stored_width, picture.stored_height);
    let wanted = duration.min(SAMPLED_FRAMES_PER_TRACK);
    for step in 0..wanted {
        let index = step * duration / wanted;
        let read = reader
            .read_frame(index, eye, &mut buffer, None, None)
            .map_err(|e| format!("frame {index} would not read: {e}"))?;
        std::fs::write(&frame_path, &buffer[..read])
            .map_err(|e| format!("frame {index} would not write to scratch: {e}"))?;
        visit(index, &frame_path)?;
    }
    Ok(wanted)
}

/// Every 12-bit code as the luminance ST 428-1 decodes it to, so the gamma is
/// paid 4096 times rather than once per sample.
fn luminance_table() -> Vec<f64> {
    (0..=TWELVE_BIT_MAX as u32)
        .map(|code| DCI_PEAK_LUMINANCE_NITS * (f64::from(code) / TWELVE_BIT_MAX).powf(DCDM_GAMMA))
        .collect()
}

pub(crate) const FULL_RESOLUTION: u8 = 0;

// the path goes in as its own argument, so a quote or a $(...) in it stays a filename
pub(crate) fn decode_frame(
    frame_path: &Path,
    pixel_format: &str,
    dropped_wavelet_levels: u8,
) -> Result<Vec<u8>, String> {
    let mut ffmpeg = std::process::Command::new("ffmpeg");
    ffmpeg.args(["-v", "error"]);
    let levels = dropped_wavelet_levels.to_string();
    if dropped_wavelet_levels > FULL_RESOLUTION {
        // -lowres only takes effect ahead of the input
        ffmpeg.args(["-lowres", &levels]);
    }
    let output = ffmpeg
        .arg("-i")
        .arg(ffmpeg_path_argument(frame_path))
        .args(["-pix_fmt", pixel_format, "-f", "rawvideo", "-"])
        .output()
        .map_err(|e| format!("cannot run ffmpeg: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    if output.stdout.is_empty() {
        return Err("ffmpeg decoded no samples".into());
    }
    Ok(output.stdout)
}

pub(crate) fn probe_pixel_format(frame_path: &Path) -> Result<String, String> {
    let probe = ffprobe_output(
        &[
            "-v",
            "quiet",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=pix_fmt",
            "-of",
            "default=noprint_wrappers=1",
        ],
        frame_path,
    )?;
    ffprobe_entry(&probe, "pix_fmt")
        .map(str::to_string)
        .ok_or_else(|| "ffprobe named no pixel format".to_string())
}

/// `xyz12le` holds X, Y then Z per pixel, each a little-endian 16-bit word
/// carrying its 12-bit code in the high bits.
fn count_outside_p3(frame: &[u8], luminance: &[f64]) -> (u64, u64) {
    const BYTES_PER_PIXEL: usize = 6;
    const XYZ12LE_SAMPLE_SHIFT: u32 = 4;
    let low = -GAMUT_TOLERANCE_NITS;
    let high = DCI_PEAK_LUMINANCE_NITS + GAMUT_TOLERANCE_NITS;

    let mut samples = 0u64;
    let mut outside = 0u64;
    for pixel in frame.as_chunks::<BYTES_PER_PIXEL>().0 {
        let mut xyz = [0.0f64; 3];
        for (component, word) in xyz.iter_mut().zip(pixel.as_chunks::<2>().0) {
            let code = u16::from_le_bytes(*word) >> XYZ12LE_SAMPLE_SHIFT;
            *component = luminance[usize::from(code).min(luminance.len() - 1)];
        }
        samples += 1;
        if XYZ_TO_DCI_P3.iter().any(|row| {
            let channel = row[0] * xyz[0] + row[1] * xyz[1] + row[2] * xyz[2];
            channel < low || channel > high
        }) {
            outside += 1;
        }
    }
    (samples, outside)
}

fn check_gamut(info: &ColorInfo, mxf_path: &Path) -> Vec<Note> {
    if info.pixel_format != XYZ_PIXEL_FORMAT {
        return vec![
            Note::warning(
                Code::CheckSkipped,
                format!(
                    "out-of-gamut sampling did not run: the picture decodes as {}, not the {XYZ_PIXEL_FORMAT} an X'Y'Z' codestream decodes to",
                    if info.pixel_format.is_empty() {
                        "no pixel format ffprobe would name"
                    } else {
                        &info.pixel_format
                    }
                ),
            )
            .with_file(mxf_path),
        ];
    }

    let sample = sample_gamut(mxf_path);
    if let Some(reason) = sample.error {
        return vec![
            Note::warning(
                Code::CheckSkipped,
                format!("out-of-gamut sampling did not run: {reason}"),
            )
            .with_file(mxf_path),
        ];
    }

    let percent = sample.share() * 100.0;
    let mut notes = vec![Note {
        severity: Severity::Info,
        code: Code::PictureOutOfGamut,
        message: format!(
            "out-of-gamut sampling: {percent:.3}% of {} samples over {} frames fall outside DCI-P3",
            sample.samples, sample.frames_sampled
        ),
        file: Some(mxf_path.to_path_buf()),
        line: 0,
    }];
    if sample.share() > OUT_OF_GAMUT_WARN_SHARE {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::PictureOutOfGamut,
            message: format!(
                "{percent:.3}% of the sampled picture is outside DCI-P3, over the {:.3}% this warns at",
                OUT_OF_GAMUT_WARN_SHARE * 100.0
            ),
            file: Some(mxf_path.to_path_buf()),
            line: 0,
        });
    }
    notes
}

/// Check color space compliance against DCI.
pub fn check_color_compliance(info: &ColorInfo, mxf_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    let file = Some(mxf_path.to_path_buf());
    let space = match info.detected_space {
        ColorSpace::Xyz => "CIE XYZ",
        ColorSpace::P3 => "DCI-P3",
        ColorSpace::Rec709 => "Rec.709",
        ColorSpace::Unknown => "",
    };
    let cinema_xyz = info.pixel_format.starts_with("xyz");
    if cinema_xyz
        && info.detected_space != ColorSpace::Xyz
        && info.detected_space != ColorSpace::Unknown
    {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::J2kInvalidProfile,
            message: "Non-XYZ color space detected - DCI requires CIE XYZ encoding".into(),
            file: file.clone(),
            line: 0,
        });
    }

    if info.bit_depth != 12 && info.detected_space != ColorSpace::Unknown {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::J2kInvalidProfile,
            message: format!(
                "Bit depth {} - DCI standard requires 12-bit {}",
                info.bit_depth, space
            ),
            file: file.clone(),
            line: 0,
        });
    }

    if info.detected_space == ColorSpace::Xyz {
        notes.extend(check_gamut(info, mxf_path));
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// 7. Encryption Consistency
// ════════════════════════════════════════════════════════════════════════════════

/// Encryption state of a DCP package.
#[derive(Debug, Clone, Default)]
pub struct EncryptionInfo {
    pub valid: bool,
    pub has_encrypted_assets: bool,
    pub has_unencrypted_assets: bool,
    pub encrypted_count: u32,
    pub unencrypted_count: u32,
    pub mixed_encryption: bool,
    pub kdm_required: bool,
    /// ffprobe was on PATH, so the counts below are measurements
    pub probe_available: bool,
    /// MXFs whose encryption state could not be read
    pub unknown_count: u32,
}

/// Check encryption consistency across MXFs in a DCP.
pub fn check_encryption(dcp_dir: &Path) -> EncryptionInfo {
    let mut info = EncryptionInfo {
        valid: true,
        ..Default::default()
    };

    if !ffprobe_available() {
        return info;
    }
    info.probe_available = true;

    let entries = match std::fs::read_dir(dcp_dir) {
        Ok(e) => e,
        Err(_) => return info,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("mxf") {
            continue;
        }

        // an encrypted MXF shows up as a codec_name ffprobe cannot decode or as
        // an error naming the encryption, so both streams are searched
        let output = ffprobe_output(
            &[
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "csv=p=0",
            ],
            &path,
        );
        let Ok(output) = output else {
            info.unknown_count += 1;
            continue;
        };

        if output.contains("encrypted") || output.contains("drm") || output.contains("Encrypted") {
            info.encrypted_count += 1;
            info.has_encrypted_assets = true;
        } else if !output.trim().is_empty() {
            info.unencrypted_count += 1;
            info.has_unencrypted_assets = true;
        } else {
            info.unknown_count += 1;
        }
    }

    info.mixed_encryption = info.has_encrypted_assets && info.has_unencrypted_assets;
    info.kdm_required = info.has_encrypted_assets;
    info
}

/// Check encryption compliance.
pub fn check_encryption_compliance(info: &EncryptionInfo, dcp_dir: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    if !info.probe_available {
        notes.push(
            Note::warning(
                Code::CheckSkipped,
                "encryption consistency not checked: ffprobe not found on PATH",
            )
            .with_file(dcp_dir),
        );
        return notes;
    }

    if info.unknown_count > 0 {
        notes.push(
            Note::warning(
                Code::CheckSkipped,
                format!(
                    "encryption state unreadable for {} MXF file(s), they are counted as neither encrypted nor unencrypted",
                    info.unknown_count
                ),
            )
            .with_file(dcp_dir),
        );
    }

    if info.mixed_encryption {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::MxfInvalidStructure,
            message: format!(
                "Mixed encryption: {} encrypted + {} unencrypted assets",
                info.encrypted_count, info.unencrypted_count
            ),
            file: Some(dcp_dir.to_path_buf()),
            line: 0,
        });
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// 8. Reel Duration Compliance
// ════════════════════════════════════════════════════════════════════════════════

/// Reel duration analysis result.
#[derive(Debug, Clone, Default)]
pub struct ReelDurationInfo {
    pub valid: bool,
    pub reel_count: u32,
    pub total_duration_frames: u64,
    pub total_duration_seconds: f64,
    pub longest_reel_frames: u64,
    pub longest_reel_seconds: f64,
    pub longest_reel_index: u32,
    pub frame_rate: f64,
    pub exceeds_max_reel_length: bool,
    pub error: Option<String>,
}

/// Analyze reel durations in a DCP.
pub fn analyze_reel_durations(dcp_dir: &Path) -> ReelDurationInfo {
    let mut info = ReelDurationInfo::default();

    let Some(cpl_path) = find_cpl(dcp_dir) else {
        info.error = Some("No CPL found".into());
        return info;
    };
    let Ok(content) = std::fs::read_to_string(&cpl_path) else {
        info.error = Some("Failed to read CPL".into());
        return info;
    };

    info.reel_count =
        content.matches("<Reel>").count() as u32 + content.matches("<Reel ").count() as u32;

    let intrinsic_duration =
        regex_lite::Regex::new(r"<IntrinsicDuration>(\d+)</IntrinsicDuration>").unwrap();
    let reel_durations: Vec<u64> = intrinsic_duration
        .captures_iter(&content)
        .filter_map(|cap| cap[1].parse::<u64>().ok())
        .collect();

    info.frame_rate = 24.0; // default

    // Get frame rate from first picture MXF
    if let Ok(entries) = std::fs::read_dir(dcp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("mxf") {
                continue;
            }
            let probe = ffprobe_output(
                &[
                    "-v",
                    "quiet",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=r_frame_rate",
                    "-of",
                    "default=noprint_wrappers=1",
                ],
                &path,
            )
            .unwrap_or_default();
            if let Some(fps) = ffprobe_entry(&probe, "r_frame_rate").and_then(parse_frame_rate) {
                info.frame_rate = fps;
                break;
            }
        }
    }

    let mut total: u64 = 0;
    for (i, &dur) in reel_durations.iter().enumerate() {
        total += dur;
        if dur > info.longest_reel_frames {
            info.longest_reel_frames = dur;
            info.longest_reel_index = i as u32;
        }
    }

    info.total_duration_frames = total;
    info.total_duration_seconds = total as f64 / info.frame_rate;
    info.longest_reel_seconds = info.longest_reel_frames as f64 / info.frame_rate;
    info.exceeds_max_reel_length = info.longest_reel_seconds > 2400.0; // 40 minutes
    info.valid = true;
    info
}

/// Check reel duration compliance.
pub fn check_duration_compliance(info: &ReelDurationInfo, dcp_dir: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    if info.exceeds_max_reel_length {
        let minutes = (info.longest_reel_seconds / 60.0) as u32;
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::CplInvalidDuration,
            message: format!(
                "Reel {} is {} minutes, over the 40 minute recommendation",
                info.longest_reel_index + 1,
                minutes
            ),
            file: Some(dcp_dir.to_path_buf()),
            line: 0,
        });
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// 9. DCI Content Type Detection
// ════════════════════════════════════════════════════════════════════════════════

/// Known DCI content types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentType {
    #[default]
    Unknown,
    Feature,
    Trailer,
    Advertisement,
    Test,
    ShortFilm,
    Transition,
}

/// Content type detection result.
#[derive(Debug, Clone, Default)]
pub struct ContentTypeInfo {
    pub valid: bool,
    pub has_content_kind: bool,
    pub content_kind: String,
    pub detected_type: ContentType,
    pub rating: String,
}

/// Detect content type from CPL ContentKind.
pub fn detect_content_type(dcp_dir: &Path) -> ContentTypeInfo {
    let mut info = ContentTypeInfo::default();

    // no CPL to read means no ContentKind verdict, not a missing element
    let Some(cpl_path) = find_cpl(dcp_dir) else {
        return info;
    };
    let Ok(content) = std::fs::read_to_string(&cpl_path) else {
        return info;
    };

    // Extract ContentKind
    let kind_re = regex_lite::Regex::new(r"<ContentKind>([^<]+)</ContentKind>").unwrap();
    if let Some(cap) = kind_re.captures(&content) {
        info.content_kind = cap[1].to_string();
        info.has_content_kind = true;

        let kind = info.content_kind.to_lowercase();
        info.detected_type = match kind.as_str() {
            "feature" => ContentType::Feature,
            "trailer" => ContentType::Trailer,
            "advertisement" => ContentType::Advertisement,
            "test" => ContentType::Test,
            "short" => ContentType::ShortFilm,
            "transitional" => ContentType::Transition,
            _ => ContentType::Unknown,
        };
    }

    // Extract rating if present
    let rating_re = regex_lite::Regex::new(r"<Value>([^<]+)</Value>").unwrap();
    if let Some(cap) = rating_re.captures(&content) {
        info.rating = cap[1].to_string();
    }

    info.valid = true;
    info
}

/// Check content type compliance.
pub fn check_content_type_compliance(info: &ContentTypeInfo, dcp_dir: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    let file = Some(dcp_dir.to_path_buf());

    if !info.has_content_kind {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::CplInvalidContentKind,
            message: "CPL missing ContentKind element".into(),
            file: file.clone(),
            line: 0,
        });
    }

    let kind = info.content_kind.to_lowercase();
    if info.has_content_kind && !crate::validate::VALID_CONTENT_KINDS.contains(&kind.as_str()) {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::CplInvalidContentKind,
            message: format!("Non-standard ContentKind value: {}", info.content_kind),
            file,
            line: 0,
        });
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// 10. Multi-CPL Validation
// ════════════════════════════════════════════════════════════════════════════════

/// Multi-CPL package info.
#[derive(Debug, Clone, Default)]
pub struct MultiCplInfo {
    pub valid: bool,
    pub cpl_count: u32,
    pub cpl_titles: Vec<String>,
    pub orphan_assets: Vec<String>,
}

/// Validate multi-CPL package.
pub fn validate_multi_cpl(dcp_dir: &Path) -> MultiCplInfo {
    let mut info = MultiCplInfo::default();

    let entries = match std::fs::read_dir(dcp_dir) {
        Ok(e) => e,
        Err(_) => {
            info.valid = true;
            return info;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("xml") {
            continue;
        }

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        if content.contains("CompositionPlaylist") {
            info.cpl_count += 1;
            let title_re =
                regex_lite::Regex::new(r"<ContentTitleText>([^<]+)</ContentTitleText>").unwrap();
            if let Some(cap) = title_re.captures(&content) {
                info.cpl_titles.push(cap[1].to_string());
            }
        }
    }

    info.valid = true;
    info
}

/// Check multi-CPL compliance.
pub fn check_multi_cpl_compliance(info: &MultiCplInfo, dcp_dir: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    let file = Some(dcp_dir.to_path_buf());

    if info.cpl_count == 0 {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::MissingCpl,
            message: "No Composition Playlist (CPL) found in package".into(),
            file: file.clone(),
            line: 0,
        });
    }

    if !info.orphan_assets.is_empty() {
        notes.push(Note {
            severity: Severity::Warning,
            code: Code::AssetNotFound,
            message: format!(
                "{} assets in PKL not referenced by any CPL",
                info.orphan_assets.len()
            ),
            file,
            line: 0,
        });
    }

    notes
}

// 12. Resolution & Aspect Ratio Validation
// ════════════════════════════════════════════════════════════════════════════════

/// DCI container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DciContainer {
    #[default]
    NonStandard,
    Flat2k,
    Scope2k,
    Full2k,
    Flat4k,
    Scope4k,
    Full4k,
    Mpeg2Hd,
}

/// Resolution info for picture content.
#[derive(Debug, Clone, Default)]
pub struct ResolutionInfo {
    pub valid: bool,
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: f64,
    pub container: DciContainer,
    pub is_2k: bool,
    pub is_4k: bool,
    pub matches_dci_container: bool,
    pub error: Option<String>,
}

/// Detect resolution from a picture MXF.
pub fn detect_resolution(mxf_path: &Path) -> ResolutionInfo {
    let mut info = ResolutionInfo::default();

    let probe = match ffprobe_output(
        &[
            "-v",
            "quiet",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ],
        mxf_path,
    ) {
        Ok(probe) => probe,
        Err(reason) => {
            info.error = Some(reason);
            return info;
        }
    };

    if probe.trim().is_empty() {
        info.error = Some("Failed to detect resolution".into());
        return info;
    }

    info.width = ffprobe_number(&probe, "width").unwrap_or(0);
    info.height = ffprobe_number(&probe, "height").unwrap_or(0);

    if info.width == 0 || info.height == 0 {
        info.error = Some("Invalid resolution".into());
        return info;
    }

    info.aspect_ratio = info.width as f64 / info.height as f64;
    info.valid = true;

    info.container = match (info.width, info.height) {
        (1998, 1080) => DciContainer::Flat2k,
        (2048, 858) => DciContainer::Scope2k,
        (2048, 1080) => DciContainer::Full2k,
        (3996, 2160) => DciContainer::Flat4k,
        (4096, 1716) => DciContainer::Scope4k,
        (4096, 2160) => DciContainer::Full4k,
        crate::validate::MPEG2_PICTURE_SIZE
            if ffprobe_entry(&probe, "codec_name") == Some(crate::mxf::MPEG2_CODEC_NAME) =>
        {
            DciContainer::Mpeg2Hd
        }
        _ => DciContainer::NonStandard,
    };

    info.is_2k = info.width >= 1920 && info.width <= 2048;
    info.is_4k = info.width >= 3840 && info.width <= 4096;
    info.matches_dci_container = info.container != DciContainer::NonStandard;
    info
}

/// Check resolution compliance.
pub fn check_resolution_compliance(info: &ResolutionInfo, mxf_path: &Path) -> Vec<Note> {
    let mut notes = Vec::new();
    if !info.valid {
        return notes;
    }

    let file = Some(mxf_path.to_path_buf());

    if !info.matches_dci_container {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::PictureInvalidResolution,
            message: format!(
                "Non-standard DCI resolution: {}x{} (expected 2K Flat/Scope/Full or 4K)",
                info.width, info.height
            ),
            file: file.clone(),
            line: 0,
        });
    }

    if info.is_4k && info.width != 4096 && info.width != 3996 {
        notes.push(Note {
            severity: Severity::Error,
            code: Code::PictureInvalidResolution,
            message: format!("4K content with non-standard width: {}", info.width),
            file,
            line: 0,
        });
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// Convenience: Run all studio checks
// ════════════════════════════════════════════════════════════════════════════════

/// Run all studio-grade checks on a DCP directory.
pub fn run_studio_checks(dcp_dir: &Path, deep: bool) -> Vec<Note> {
    let mut notes = Vec::new();

    if !ffprobe_available() {
        notes.push(
            Note::warning(
                Code::CheckSkipped,
                "ffprobe not found on PATH, so the studio checks that read essence did not run, only the CPL-declaration checks below ran",
            )
            .with_file(dcp_dir),
        );
    }

    // Content type
    let content_type = detect_content_type(dcp_dir);
    notes.extend(check_content_type_compliance(&content_type, dcp_dir));

    // Multi-CPL
    let multi_cpl = validate_multi_cpl(dcp_dir);
    notes.extend(check_multi_cpl_compliance(&multi_cpl, dcp_dir));

    // Encryption consistency
    let enc = check_encryption(dcp_dir);
    notes.extend(check_encryption_compliance(&enc, dcp_dir));

    // Reel duration
    let duration = analyze_reel_durations(dcp_dir);
    notes.extend(check_duration_compliance(&duration, dcp_dir));

    // Per-MXF checks (deep mode)
    let imf_package = crate::imf::is_imf_package(dcp_dir);
    if deep && let Ok(entries) = std::fs::read_dir(dcp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("mxf") {
                continue;
            }
            // subtitle and caption tracks have no picture or sound checks to skip
            if crate::mxf::is_timed_text_essence(&path) {
                continue;
            }

            // Try as picture
            let color = detect_color_space(&path);
            // the colour and resolution rules are DCI, an IMP's picture rules run in the imf pass
            if color.valid && imf_package {
                continue;
            }
            if color.valid {
                notes.extend(check_color_compliance(&color, &path));
                let res = detect_resolution(&path);
                if res.valid {
                    notes.extend(check_resolution_compliance(&res, &path));
                } else {
                    notes.push(
                        Note::warning(
                            Code::CheckSkipped,
                            format!(
                                "resolution check did not run: {}",
                                res.error.as_deref().unwrap_or("unknown reason")
                            ),
                        )
                        .with_file(&path),
                    );
                }
                continue;
            }

            // Try as audio
            let ch_config = detect_channel_config(&path);
            if ch_config.valid {
                notes.extend(check_channel_compliance(&ch_config, &path));
                // immersive essence carries no PCM samples for R128 to measure
                if ch_config.layout == ChannelLayout::AtmosIab {
                    continue;
                }
                if sound_essence_is_encrypted(&path) {
                    notes.push(
                        Note::warning(Code::CheckSkipped, ENCRYPTED_SOUND_SKIPPED_MESSAGE)
                            .with_file(&path),
                    );
                    continue;
                }
                notes.extend(silence_note(&path));
                let loudness = measure_loudness(&path, 1000);
                if loudness.valid {
                    notes.extend(check_loudness_compliance(&loudness, &path));
                } else {
                    notes.push(
                        Note::warning(
                            Code::CheckSkipped,
                            format!(
                                "loudness check did not run: {}",
                                loudness
                                    .error
                                    .as_deref()
                                    .unwrap_or("no measurement returned")
                            ),
                        )
                        .with_file(&path),
                    );
                }
                let leq = crate::loudness::measure_leq_m(&path);
                if leq.success {
                    notes.extend(check_leq_m_limit(
                        leq.leq_m_db,
                        content_type.detected_type,
                        &path,
                    ));
                } else {
                    notes.push(
                        Note::warning(
                            Code::CheckSkipped,
                            format!(
                                "Leq(m) check did not run: {}",
                                if leq.error.is_empty() {
                                    "no measurement returned"
                                } else {
                                    leq.error.as_str()
                                }
                            ),
                        )
                        .with_file(&path),
                    );
                }
            } else {
                notes.push(
                    Note::warning(
                        Code::CheckSkipped,
                        format!(
                            "essence checks did not run, neither probe read this MXF. picture: {}. audio: {}",
                            color.error.as_deref().unwrap_or("unknown reason"),
                            ch_config.error.as_deref().unwrap_or("unknown reason")
                        ),
                    )
                    .with_file(&path),
                );
            }
        }
    }

    notes
}

// ════════════════════════════════════════════════════════════════════════════════
// Internal helpers
// ════════════════════════════════════════════════════════════════════════════════

const ENCRYPTED_SOUND_SKIPPED_MESSAGE: &str =
    "loudness and Leq(m) checks did not run: the sound essence is encrypted";

fn silence_note(mxf_path: &Path) -> Option<Note> {
    let levels = match crate::audio::analyze_audio(mxf_path) {
        Ok(levels) => levels,
        Err(error) => {
            return Some(
                Note::warning(
                    Code::CheckSkipped,
                    format!("silence check did not run: {error}"),
                )
                .with_file(mxf_path),
            );
        }
    };
    if !levels.channels.iter().all(|channel| channel.silent) {
        return None;
    }
    let file_name = mxf_path.file_name().unwrap_or_default().to_string_lossy();
    Some(
        Note::warning(
            Code::SoundSilent,
            format!("sound track {file_name} is silent on every channel"),
        )
        .with_file(mxf_path),
    )
}

fn sound_essence_is_encrypted(mxf_path: &Path) -> bool {
    use asdcplib::EssenceType;
    let Some(path) = mxf_path.to_str() else {
        return false;
    };
    if !matches!(
        asdcplib::essence_type(path),
        Ok(EssenceType::Pcm24b48k | EssenceType::Pcm24b96k)
    ) {
        return false;
    }
    let mut reader = asdcplib::pcm::MxfReader::new();
    if reader.open_read(path).is_err() {
        return false;
    }
    let encrypted = reader
        .writer_info()
        .is_ok_and(|info| info.encrypted_essence);
    let _ = reader.close();
    encrypted
}

/// Is ffprobe on PATH? Every essence-level check here and in the premium
/// delivery checks needs it, and without it they can only report a skip.
pub fn ffprobe_available() -> bool {
    std::process::Command::new("ffprobe")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ffmpeg and ffprobe read a leading dash as an option, and an absolute path never starts with one
pub(crate) fn ffmpeg_path_argument(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Run ffprobe and return stdout plus stderr, or the reason it could not run.
// the path goes in as its own argument, so a quote or a $(...) in it stays a filename
pub(crate) fn ffprobe_output(args: &[&str], path: &Path) -> Result<String, String> {
    let output = std::process::Command::new("ffprobe")
        .args(args)
        .arg(ffmpeg_path_argument(path))
        .output()
        .map_err(|e| format!("cannot run ffprobe: {e}"))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(text)
}

pub(crate) fn ffprobe_entry<'a>(probe: &'a str, key: &str) -> Option<&'a str> {
    probe.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name == key).then_some(value.trim())
    })
}

pub(crate) fn ffprobe_number<T: std::str::FromStr>(probe: &str, key: &str) -> Option<T> {
    ffprobe_entry(probe, key)?.parse().ok()
}

// ffmpeg prints the true peak of digital silence as -inf
fn first_number(text: &str) -> Option<f64> {
    text.split_whitespace()
        .find_map(|token| token.parse::<f64>().ok())
        .filter(|number| !number.is_nan())
}

fn find_cpl(dcp_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dcp_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("xml") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path)
            && content.contains("CompositionPlaylist")
        {
            return Some(path);
        }
    }
    None
}

pub(crate) fn parse_frame_rate(output: &str) -> Option<f64> {
    let trimmed = output.trim();
    if let Some((num, den)) = trimmed.split_once('/') {
        let n: f64 = num.parse().ok()?;
        let d: f64 = den.parse().ok()?;
        if d > 0.0 {
            return Some(n / d);
        }
    }
    trimmed.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track_fixtures::{
        ReelTiming, SoundStretch, write_iab_track, write_picture_track, write_reel_cpl,
        write_sound_track, write_sound_track_channels,
    };
    #[cfg(unix)]
    use crate::track_fixtures::{assert_the_path_was_not_run, shell_injection_name};

    const TONE_SECONDS: f64 = 2.0;
    const LOUD_AMPLITUDE: f64 = 0.5;
    const QUIET_AMPLITUDE: f64 = 0.05;
    const SILENCE_AMPLITUDE: f64 = 0.0;
    const DECIBELS_BETWEEN_AMPLITUDES: f64 = 20.0;
    const SOUND_TRACK_CHANNELS: u32 = 2;
    const SOUND_TRACK_SAMPLE_RATE: u32 = 48_000;
    const PICTURE_FRAMES: u32 = 2;
    const CODESTREAM_SIZE: u32 = 64;
    const CINEMA_BIT_DEPTH: u8 = 12;
    const CINEMA_FRAME_RATE: f64 = 24.0;
    const SIXTEEN_CHANNEL_BED: u32 = 16;
    const IAB_FRAMES: u32 = 2;

    fn tone_track(path: &Path, amplitude: f64) {
        write_sound_track(
            path,
            &[SoundStretch {
                seconds: TONE_SECONDS,
                amplitude,
            }],
        );
    }

    #[test]
    fn a_tone_ten_times_quieter_measures_twenty_lu_lower() {
        let directory = tempfile::tempdir().unwrap();
        let loud_path = directory.path().join("loud.mxf");
        let quiet_path = directory.path().join("quiet.mxf");
        tone_track(&loud_path, LOUD_AMPLITUDE);
        tone_track(&quiet_path, QUIET_AMPLITUDE);

        let loud = measure_loudness(&loud_path, 0);
        let quiet = measure_loudness(&quiet_path, 0);

        assert!(loud.valid, "{loud:?}");
        assert!(quiet.valid, "{quiet:?}");
        let difference = loud.integrated_lufs - quiet.integrated_lufs;
        assert!(
            (difference - DECIBELS_BETWEEN_AMPLITUDES).abs() < 1.0,
            "{} LUFS against {} LUFS",
            loud.integrated_lufs,
            quiet.integrated_lufs
        );
        // a steady tone never moves, so its momentary maximum is its integrated value
        assert!(
            (loud.momentary_max_lufs - loud.integrated_lufs).abs() < 1.0,
            "{loud:?}"
        );
        assert!(loud.true_peak_dbtp < 0.0, "{loud:?}");
    }

    fn write_encrypted_silent_sound_track(path: &Path) {
        use asdcplib::crypto::{AesEncContext, HmacContext};
        use asdcplib::{LabelSet, Rational, WriterInfo};
        const FRAME_RATE: u32 = 24;
        const SAMPLE_RATE: u32 = 48_000;
        const CHANNELS: u32 = 2;
        const BYTES_PER_SAMPLE: u32 = 3;
        const CONTENT_KEY: [u8; 16] = [7; 16];
        const HEADER_BYTES: u32 = 16_384;

        let frames = (TONE_SECONDS * FRAME_RATE as f64) as u32;
        let block_align = CHANNELS * BYTES_PER_SAMPLE;
        let descriptor = asdcplib::pcm::AudioDescriptor {
            edit_rate: Rational::new(FRAME_RATE as i32, 1),
            audio_sampling_rate: Rational::new(SAMPLE_RATE as i32, 1),
            locked: true,
            channel_count: CHANNELS,
            quantization_bits: BYTES_PER_SAMPLE * 8,
            block_align,
            avg_bps: SAMPLE_RATE * block_align,
            linked_track_id: 0,
            container_duration: frames,
            channel_format: asdcplib::pcm::ChannelFormat::None,
        };
        let info = WriterInfo {
            asset_uuid: *uuid::Uuid::new_v4().as_bytes(),
            context_id: *uuid::Uuid::new_v4().as_bytes(),
            cryptographic_key_id: *uuid::Uuid::new_v4().as_bytes(),
            encrypted_essence: true,
            uses_hmac: true,
            label_set: LabelSet::Smpte,
            ..Default::default()
        };
        let mut encryption = AesEncContext::new();
        encryption.init_key(&CONTENT_KEY).unwrap();
        let mut hmac = HmacContext::new();
        hmac.init_key(&CONTENT_KEY, LabelSet::Smpte).unwrap();

        let mut writer = asdcplib::pcm::MxfWriter::new();
        writer
            .open_write(path.to_str().unwrap(), &info, &descriptor, HEADER_BYTES)
            .unwrap();
        let silence = vec![0u8; (SAMPLE_RATE / FRAME_RATE * block_align) as usize];
        for _ in 0..frames {
            writer
                .write_frame(&silence, Some(&mut encryption), Some(&mut hmac))
                .unwrap();
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn encrypted_sound_is_not_measured_for_loudness() {
        let directory = tempfile::tempdir().unwrap();
        write_encrypted_silent_sound_track(&directory.path().join("sound.mxf"));

        let notes = run_studio_checks(directory.path(), true);

        let measurement_codes = [
            Code::SoundTruePeakExceeded,
            Code::SoundLoudnessOutOfRange,
            Code::SoundSilent,
        ];
        assert!(
            !notes.iter().any(|n| measurement_codes.contains(&n.code)),
            "ciphertext measured as sound: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.code == Code::CheckSkipped
                    && n.message == ENCRYPTED_SOUND_SKIPPED_MESSAGE),
            "got: {notes:?}"
        );
    }

    #[test]
    fn a_silent_sound_track_is_reported_as_silent() {
        let directory = tempfile::tempdir().unwrap();
        tone_track(&directory.path().join("silence.mxf"), SILENCE_AMPLITUDE);

        let notes = run_studio_checks(directory.path(), true);

        assert!(
            notes.iter().any(|n| n.code == Code::SoundSilent
                && n.severity == Severity::Warning
                && n.message.contains("silence.mxf")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn a_sound_track_carrying_a_tone_is_not_reported_as_silent() {
        let directory = tempfile::tempdir().unwrap();
        tone_track(&directory.path().join("tone.mxf"), QUIET_AMPLITUDE);

        let notes = run_studio_checks(directory.path(), true);

        assert!(
            !notes.iter().any(|n| n.code == Code::SoundSilent),
            "got: {notes:?}"
        );
        assert!(
            !notes
                .iter()
                .any(|n| n.code == Code::CheckSkipped && n.message.contains("silence")),
            "got: {notes:?}"
        );
    }

    #[test]
    fn a_silent_track_has_no_true_peak_and_passes_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("silence.mxf");
        tone_track(&path, SILENCE_AMPLITUDE);

        let measured = measure_loudness(&path, 0);

        assert!(measured.valid, "{measured:?}");
        assert_eq!(measured.true_peak_dbtp, f64::NEG_INFINITY, "{measured:?}");
        let notes = check_loudness_compliance(&measured, &path);
        assert!(
            !notes.iter().any(|n| n.code == Code::SoundTruePeakExceeded),
            "got: {notes:?}"
        );
    }

    #[test]
    fn a_true_peak_over_the_limit_is_a_true_peak_error() {
        const PEAK_OVER_LIMIT_DBTP: f64 = -0.5;
        const FEATURE_LOUDNESS_LUFS: f64 = -27.0;
        let measured = LoudnessResult {
            valid: true,
            true_peak_dbtp: PEAK_OVER_LIMIT_DBTP,
            integrated_lufs: FEATURE_LOUDNESS_LUFS,
            ..LoudnessResult::default()
        };

        let notes = check_loudness_compliance(&measured, Path::new("sound.mxf"));

        assert_eq!(notes.len(), 1, "got: {notes:?}");
        assert_eq!(notes[0].code, Code::SoundTruePeakExceeded);
        assert_eq!(notes[0].severity, Severity::Error);
        assert!(notes[0].message.contains("-0.5 dBTP"), "got: {notes:?}");
    }

    #[test]
    fn a_sound_track_reports_its_channel_count_and_not_its_sample_rate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sound.mxf");
        tone_track(&path, LOUD_AMPLITUDE);

        let measured = measure_loudness(&path, 0);
        let config = detect_channel_config(&path);

        assert_eq!(measured.channels, SOUND_TRACK_CHANNELS);
        assert_eq!(measured.sample_rate, SOUND_TRACK_SAMPLE_RATE);
        assert!(config.valid, "{config:?}");
        assert_eq!(config.channel_count, SOUND_TRACK_CHANNELS);
        assert_eq!(config.layout, ChannelLayout::Stereo);
    }

    #[test]
    fn a_cinema_picture_track_reports_twelve_bit_xyz_and_its_stored_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picture.mxf");
        write_picture_track(&path, PICTURE_FRAMES, None);

        let color = detect_color_space(&path);
        let resolution = detect_resolution(&path);

        assert!(color.valid, "{color:?}");
        assert_eq!(color.bit_depth, CINEMA_BIT_DEPTH);
        assert_eq!(color.detected_space, ColorSpace::Xyz);
        assert!(resolution.valid, "{resolution:?}");
        assert_eq!(resolution.width, CODESTREAM_SIZE);
        assert_eq!(resolution.height, CODESTREAM_SIZE);
    }

    #[test]
    fn only_an_mpeg2_picture_can_be_1920_by_1080() {
        let directory = tempfile::tempdir().unwrap();
        for (codec, accepted) in [("mpeg2video", true), ("jpeg2000", false)] {
            let path = directory.path().join(format!("{codec}.mxf"));
            let written = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("color=black:size=1920x1080:rate=24")
                .args(["-frames:v", "2", "-c:v", codec])
                .arg(&path)
                .status()
                .unwrap();
            assert!(written.success());
            let notes = check_resolution_compliance(&detect_resolution(&path), &path);
            assert_eq!(notes.is_empty(), accepted, "{codec}: {notes:?}");
            assert!(notes.iter().all(|note| note.severity == Severity::Error));
        }
    }

    #[test]
    fn an_app2e_track_with_bt709_primaries_is_rec709() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picture.mxf");
        crate::app2e_fixtures::write_picture(
            &path,
            crate::codestream_fixtures::imf_4k(),
            &crate::codestream_fixtures::imf_4k_bytes(),
            PICTURE_FRAMES,
            Some(crate::app2e_fixtures::bt709()),
        );

        let color = detect_color_space(&path);
        assert_eq!(color.detected_space, ColorSpace::Rec709, "{color:?}");
        let notes = check_color_compliance(&color, &path);
        assert!(
            !notes.iter().any(|n| n.message.contains("Non-XYZ")),
            "Rec.709 is legal for App 2E, got: {notes:?}"
        );
    }

    #[test]
    fn an_app2e_track_with_p3_primaries_is_p3() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picture.mxf");
        crate::app2e_fixtures::write_picture(
            &path,
            crate::codestream_fixtures::imf_4k(),
            &crate::codestream_fixtures::imf_4k_bytes(),
            PICTURE_FRAMES,
            Some(asdcplib::jp2k::HdrMetadata {
                color_primaries: Some(asdcplib::jp2k::COLOR_PRIMARIES_P3D65),
                transfer_characteristic: Some(asdcplib::jp2k::TRANSFER_CHARACTERISTIC_BT709),
                ..Default::default()
            }),
        );

        let color = detect_color_space(&path);
        assert_eq!(color.detected_space, ColorSpace::P3, "{color:?}");
    }

    #[test]
    fn an_advertisement_over_82_db_leq_m_fails_and_a_feature_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sound.mxf");
        tone_track(&path, LOUD_AMPLITUDE);
        let leq = crate::loudness::measure_leq_m(&path);
        assert!(leq.success, "{leq:?}");
        assert!(
            leq.leq_m_db > LEQ_M_ADVERTISEMENT_DB,
            "the loud fixture must sit above the advertisement limit, got {}",
            leq.leq_m_db
        );

        let advertisement = check_leq_m_limit(leq.leq_m_db, ContentType::Advertisement, &path);
        assert!(
            advertisement.iter().any(|n| {
                n.code == Code::LoudnessExceedsLimit
                    && n.severity == Severity::Error
                    && n.message.contains("82")
                    && n.message.contains("advertisement")
            }),
            "got: {advertisement:?}"
        );

        let feature = check_leq_m_limit(leq.leq_m_db, ContentType::Feature, &path);
        assert!(
            feature.is_empty(),
            "features have no Leq(m) limit, got: {feature:?}"
        );
    }

    #[test]
    fn a_sixteen_channel_pcm_track_is_a_bed_and_the_iab_track_file_is_iab() {
        let directory = tempfile::tempdir().unwrap();
        let bed_path = directory.path().join("bed.mxf");
        write_sound_track_channels(
            &bed_path,
            SIXTEEN_CHANNEL_BED,
            &[SoundStretch {
                seconds: TONE_SECONDS,
                amplitude: LOUD_AMPLITUDE,
            }],
        );
        let iab_path = directory.path().join("iab.mxf");
        write_iab_track(&iab_path, IAB_FRAMES);

        let bed = detect_channel_config(&bed_path);
        assert!(bed.valid, "{bed:?}");
        assert_eq!(bed.channel_count, SIXTEEN_CHANNEL_BED);
        assert_eq!(bed.layout, ChannelLayout::MultichannelPcm);
        assert!(
            check_channel_compliance(&bed, &bed_path).is_empty(),
            "a 16-channel bed is what ST 429-2 allows: {bed:?}"
        );

        let iab = detect_channel_config(&iab_path);
        assert_eq!(
            iab.layout,
            ChannelLayout::AtmosIab,
            "the IAB descriptor must still read as IAB: {iab:?}"
        );
    }

    #[test]
    fn the_gamut_sample_decodes_every_frame_of_a_real_cinema_track() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picture.mxf");
        write_picture_track(&path, PICTURE_FRAMES, None);

        let sample = sample_gamut(&path);

        assert!(sample.error.is_none(), "{sample:?}");
        assert_eq!(sample.frames_sampled, PICTURE_FRAMES);
        assert_eq!(
            sample.samples,
            u64::from(CODESTREAM_SIZE * CODESTREAM_SIZE * PICTURE_FRAMES)
        );
        assert!(sample.share() <= 1.0, "{sample:?}");
    }

    #[test]
    fn the_reel_durations_read_their_frame_rate_from_the_picture_track() {
        let directory = tempfile::tempdir().unwrap();
        write_picture_track(&directory.path().join("picture.mxf"), PICTURE_FRAMES, None);
        write_reel_cpl(
            &directory.path().join("CPL.xml"),
            &[ReelTiming {
                picture_entry: 0,
                picture_duration: 48,
                sound_entry: 0,
                sound_duration: 48,
            }],
        );

        let durations = analyze_reel_durations(directory.path());

        assert!(durations.valid, "{durations:?}");
        assert_eq!(durations.reel_count, 1);
        assert_eq!(durations.frame_rate, CINEMA_FRAME_RATE);
    }

    #[cfg(unix)]
    #[test]
    fn a_sound_path_holding_shell_text_is_probed_instead_of_run() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(shell_injection_name("mxf"));
        tone_track(&path, LOUD_AMPLITUDE);

        let measured = measure_loudness(&path, 0);
        let config = detect_channel_config(&path);

        assert_the_path_was_not_run();
        assert!(measured.valid, "{measured:?}");
        assert_eq!(measured.channels, SOUND_TRACK_CHANNELS);
        assert_eq!(config.channel_count, SOUND_TRACK_CHANNELS);
    }

    #[cfg(unix)]
    #[test]
    fn a_picture_path_holding_shell_text_is_probed_instead_of_run() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(shell_injection_name("mxf"));
        write_picture_track(&path, PICTURE_FRAMES, None);

        let color = detect_color_space(&path);
        let resolution = detect_resolution(&path);

        assert_the_path_was_not_run();
        assert_eq!(color.bit_depth, CINEMA_BIT_DEPTH);
        assert_eq!(resolution.width, CODESTREAM_SIZE);
    }

    #[test]
    fn a_sound_path_starting_with_a_dash_is_probed_as_a_file_not_an_option() {
        let directory = tempfile::tempdir().unwrap();
        let plain_path = directory.path().join("sound.mxf");
        tone_track(&plain_path, LOUD_AMPLITUDE);

        // only a name relative to the working directory can start with the dash
        let dash_file = tempfile::Builder::new()
            .prefix("-dash")
            .suffix(".mxf")
            .tempfile_in(".")
            .unwrap();
        std::fs::copy(&plain_path, dash_file.path()).unwrap();
        let dash_path = Path::new(dash_file.path().file_name().unwrap());

        let dash_config = detect_channel_config(dash_path);
        let plain_config = detect_channel_config(&plain_path);

        assert_eq!(dash_config.channel_count, plain_config.channel_count);
        assert_eq!(dash_config.channel_count, SOUND_TRACK_CHANNELS);
    }
}
