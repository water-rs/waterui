//! Video, the camera preview and the map.

use std::path::PathBuf;

use waterui::map::{Annotation, Coordinate, Map, Region};
use waterui::media::camera::{CameraSession, camera_preview};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;
use waterui::video::{Url, video, video_player};

/// `avcC` (`AVCDecoderConfigurationRecord`) for 16x16 Baseline profile 8-bit 4:2:0 H.264.
#[cfg(any(not(target_os = "linux"), test))]
const SAMPLE_AVC_CONFIG: [u8; 38] = [
    1, 66, 192, 30, 255, 225, 0, 22, 103, 66, 192, 30, 217, 30, 192, 68, 0, 0, 3, 0, 4, 0, 0, 3, 0,
    240, 60, 88, 185, 32, 1, 0, 5, 104, 203, 131, 203, 32,
];
/// 1-frame 16x16 bright-green (`#52c41a`) H.264 IDR keyframe in AVCC length-prefixed format.
#[cfg(any(not(target_os = "linux"), test))]
const SAMPLE_AVC_FRAME: [u8; 23] = [
    0, 0, 0, 19, 101, 136, 132, 9, 241, 24, 160, 0, 32, 129, 28, 0, 4, 84, 99, 128, 0, 134, 142,
];
/// `av1C` (`AV1CodecConfigurationRecord`) for 16x16 Main profile 8-bit 4:2:0 AV1.
#[cfg(any(target_os = "linux", test))]
const SAMPLE_AV1_CONFIG: [u8; 12] = [129, 0, 12, 0, 10, 6, 24, 12, 255, 251, 0, 128];
/// 1-frame 16x16 bright-green (`Y=149, Cb=43, Cr=21`) AV1 OBU keyframe (sequence header + frame).
#[cfg(any(target_os = "linux", test))]
const SAMPLE_AV1_FRAME: [u8; 30] = [
    10, 6, 24, 12, 255, 251, 0, 128, 50, 20, 18, 128, 0, 0, 64, 0, 0, 0, 0, 87, 174, 45, 13, 186,
    255, 219, 127, 31, 218, 176,
];
/// Unity 3x3 transformation matrix in ISO BMFF fixed-point representation.
const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

struct SampleCodecSpec {
    brand: [u8; 4],
    entry_box: [u8; 4],
    config_box: [u8; 4],
    config: &'static [u8],
    frame: &'static [u8],
    file_name: &'static str,
}

#[cfg(any(not(target_os = "linux"), test))]
const SAMPLE_AVC_SPEC: SampleCodecSpec = SampleCodecSpec {
    brand: *b"avc1",
    entry_box: *b"avc1",
    config_box: *b"avcC",
    config: &SAMPLE_AVC_CONFIG,
    frame: &SAMPLE_AVC_FRAME,
    file_name: "waterui-catalog-sample-avc-v2.mp4",
};

#[cfg(any(target_os = "linux", test))]
const SAMPLE_AV1_SPEC: SampleCodecSpec = SampleCodecSpec {
    brand: *b"av01",
    entry_box: *b"av01",
    config_box: *b"av1C",
    config: &SAMPLE_AV1_CONFIG,
    frame: &SAMPLE_AV1_FRAME,
    file_name: "waterui-catalog-sample-av1-v2.mp4",
};

const fn host_sample_spec() -> &'static SampleCodecSpec {
    // On Linux `waterkit-codec` enables software AV1 (`rav1d`) without a
    // hardware H.264 decoder; on Apple (`AVPlayer`), Windows, and Android,
    // Baseline H.264 decodes universally across every GPU/CPU generation.
    #[cfg(target_os = "linux")]
    {
        &SAMPLE_AV1_SPEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        &SAMPLE_AVC_SPEC
    }
}

fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + body.len()).expect("catalog sample MP4 box fits in u32");
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    out
}

fn full_box(kind: [u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + body.len());
    full.push(version);
    full.extend_from_slice(&flags.to_be_bytes()[1..]);
    full.extend_from_slice(body);
    mp4_box(kind, &full)
}

fn synthetic_sample_table(spec: &SampleCodecSpec, sample_size: u32, sample_offset: u32) -> Vec<u8> {
    let codec_config_box = mp4_box(spec.config_box, spec.config);

    let mut visual_entry_bytes = Vec::with_capacity(78 + codec_config_box.len());
    visual_entry_bytes.extend_from_slice(&[0_u8; 6]);
    visual_entry_bytes.extend_from_slice(&1_u16.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&[0_u8; 16]);
    visual_entry_bytes.extend_from_slice(&16_u16.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&16_u16.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&0_u32.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&1_u16.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&[0_u8; 32]);
    visual_entry_bytes.extend_from_slice(&0x0018_u16.to_be_bytes());
    visual_entry_bytes.extend_from_slice(&(-1_i16).to_be_bytes());
    visual_entry_bytes.extend_from_slice(&codec_config_box);
    let visual_entry_box = mp4_box(spec.entry_box, &visual_entry_bytes);

    let mut description_bytes = Vec::with_capacity(4 + visual_entry_box.len());
    description_bytes.extend_from_slice(&1_u32.to_be_bytes());
    description_bytes.extend_from_slice(&visual_entry_box);
    let sample_descriptions = full_box(*b"stsd", 0, 0, &description_bytes);
    let time_to_sample = full_box(*b"stts", 0, 0, &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
    let sync_samples = full_box(*b"stss", 0, 0, &[0, 0, 0, 1, 0, 0, 0, 1]);
    let sample_to_chunk = full_box(
        *b"stsc",
        0,
        0,
        &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1],
    );
    let mut size_table_bytes = Vec::with_capacity(12);
    size_table_bytes.extend_from_slice(&0_u32.to_be_bytes());
    size_table_bytes.extend_from_slice(&1_u32.to_be_bytes());
    size_table_bytes.extend_from_slice(&sample_size.to_be_bytes());
    let sample_sizes = full_box(*b"stsz", 0, 0, &size_table_bytes);

    let mut chunk_offset_bytes = Vec::with_capacity(8);
    chunk_offset_bytes.extend_from_slice(&1_u32.to_be_bytes());
    chunk_offset_bytes.extend_from_slice(&sample_offset.to_be_bytes());
    let chunk_offsets = full_box(*b"stco", 0, 0, &chunk_offset_bytes);

    let mut table_body = Vec::new();
    for atom in [
        &sample_descriptions,
        &time_to_sample,
        &sync_samples,
        &sample_to_chunk,
        &sample_sizes,
        &chunk_offsets,
    ] {
        table_body.extend_from_slice(atom);
    }
    mp4_box(*b"stbl", &table_body)
}

/// Synthesizes a valid 1-frame 16x16 MP4 at runtime so catalog previews decode
/// everywhere without external network video URLs or committed binary fixtures.
fn synthetic_sample_mp4(spec: &SampleCodecSpec) -> Vec<u8> {
    let mut ftyp_body = Vec::with_capacity(24);
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&0x0000_0200_u32.to_be_bytes());
    for brand in [*b"isom", *b"iso2", spec.brand, *b"mp41"] {
        ftyp_body.extend_from_slice(&brand);
    }
    let ftyp = mp4_box(*b"ftyp", &ftyp_body);
    let sample_offset = u32::try_from(ftyp.len() + 8).expect("sample offset fits in u32");
    let sample_size = u32::try_from(spec.frame.len()).expect("sample size fits in u32");
    let mdat = mp4_box(*b"mdat", spec.frame);

    let mut movie_header_bytes = Vec::with_capacity(96);
    movie_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    movie_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    movie_header_bytes.extend_from_slice(&30_u32.to_be_bytes());
    movie_header_bytes.extend_from_slice(&1_u32.to_be_bytes());
    movie_header_bytes.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    movie_header_bytes.extend_from_slice(&0x0100_u16.to_be_bytes());
    movie_header_bytes.extend_from_slice(&[0_u8; 10]);
    for entry in UNITY_MATRIX {
        movie_header_bytes.extend_from_slice(&entry.to_be_bytes());
    }
    movie_header_bytes.extend_from_slice(&[0_u8; 24]);
    movie_header_bytes.extend_from_slice(&2_u32.to_be_bytes());
    let movie_header = full_box(*b"mvhd", 0, 0, &movie_header_bytes);

    let mut track_header_bytes = Vec::with_capacity(80);
    track_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    track_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    track_header_bytes.extend_from_slice(&1_u32.to_be_bytes());
    track_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    track_header_bytes.extend_from_slice(&1_u32.to_be_bytes());
    track_header_bytes.extend_from_slice(&[0_u8; 8]);
    track_header_bytes.extend_from_slice(&0_u16.to_be_bytes());
    track_header_bytes.extend_from_slice(&0_u16.to_be_bytes());
    track_header_bytes.extend_from_slice(&0_u16.to_be_bytes());
    track_header_bytes.extend_from_slice(&0_u16.to_be_bytes());
    for entry in UNITY_MATRIX {
        track_header_bytes.extend_from_slice(&entry.to_be_bytes());
    }
    track_header_bytes.extend_from_slice(&(16_u32 << 16).to_be_bytes());
    track_header_bytes.extend_from_slice(&(16_u32 << 16).to_be_bytes());
    let track_header = full_box(*b"tkhd", 0, 3, &track_header_bytes);

    let mut media_header_bytes = Vec::with_capacity(20);
    media_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    media_header_bytes.extend_from_slice(&0_u32.to_be_bytes());
    media_header_bytes.extend_from_slice(&30_u32.to_be_bytes());
    media_header_bytes.extend_from_slice(&1_u32.to_be_bytes());
    media_header_bytes.extend_from_slice(&0x55C4_u16.to_be_bytes());
    media_header_bytes.extend_from_slice(&0_u16.to_be_bytes());
    let media_header = full_box(*b"mdhd", 0, 0, &media_header_bytes);

    let mut handler_bytes = Vec::with_capacity(33);
    handler_bytes.extend_from_slice(&0_u32.to_be_bytes());
    handler_bytes.extend_from_slice(b"vide");
    handler_bytes.extend_from_slice(&[0_u8; 12]);
    handler_bytes.extend_from_slice(b"VideoHandler\0");
    let handler = full_box(*b"hdlr", 0, 0, &handler_bytes);

    let video_media_header = full_box(*b"vmhd", 0, 1, &[0_u8; 8]);
    let url_entry = full_box(*b"url ", 0, 1, &[]);
    let mut dref_bytes = Vec::with_capacity(4 + url_entry.len());
    dref_bytes.extend_from_slice(&1_u32.to_be_bytes());
    dref_bytes.extend_from_slice(&url_entry);
    let data_info = mp4_box(*b"dinf", &full_box(*b"dref", 0, 0, &dref_bytes));
    let sample_table = synthetic_sample_table(spec, sample_size, sample_offset);

    let mut minf_body = Vec::new();
    for atom in [&video_media_header, &data_info, &sample_table] {
        minf_body.extend_from_slice(atom);
    }
    let media_info = mp4_box(*b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    for atom in [&media_header, &handler, &media_info] {
        mdia_body.extend_from_slice(atom);
    }
    let media = mp4_box(*b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&track_header);
    trak_body.extend_from_slice(&media);
    let track = mp4_box(*b"trak", &trak_body);

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&movie_header);
    moov_body.extend_from_slice(&track);
    let moov = mp4_box(*b"moov", &moov_body);

    let mut mp4 = Vec::with_capacity(ftyp.len() + mdat.len() + moov.len());
    mp4.extend_from_slice(&ftyp);
    mp4.extend_from_slice(&mdat);
    mp4.extend_from_slice(&moov);
    mp4
}

fn sample_video_url() -> Url {
    let spec = host_sample_spec();
    let path: PathBuf = std::env::temp_dir().join(spec.file_name);
    if !path.is_file() {
        let staging =
            std::env::temp_dir().join(format!("{}-{}.tmp", spec.file_name, std::process::id()));
        std::fs::write(&staging, synthetic_sample_mp4(spec)).expect("write catalog sample MP4");
        let _ = std::fs::rename(&staging, &path);
    }
    Url::from_file_path_str(path.to_string_lossy().into_owned())
}

/// The `video` case `sample`.
#[preview(component = waterui::catalog::video, variant = "sample")]
pub fn video_sample() -> impl View {
    video(sample_video_url()).size(320.0, 180.0)
}

/// The `video_player` case `sample`.
#[preview(component = waterui::catalog::video_player, variant = "sample")]
pub fn video_player_sample() -> impl View {
    video_player(sample_video_url()).size(320.0, 180.0)
}

/// The `camera_preview` case `front`.
#[preview(component = waterui::catalog::camera_preview, variant = "front")]
pub fn camera_preview_front() -> impl View {
    camera_preview(CameraSession::front()).size(240.0, 320.0)
}

/// The `map` case `annotated`.
///
/// # Panics
/// Never: Lisbon's coordinate is in range.
#[preview(component = waterui::catalog::map, variant = "annotated")]
pub fn map_annotated() -> impl View {
    let lisbon = Coordinate::from_degrees(38.7223, -9.1393).expect("Lisbon is a valid coordinate");
    Map::new(&binding(Region::new(lisbon, 0.1, 0.1)))
        .annotations(vec![Annotation::new("lisbon", lisbon, "Lisboa")])
        .size(320.0, 240.0)
}

#[cfg(test)]
mod tests {
    use super::{SAMPLE_AV1_SPEC, SAMPLE_AVC_SPEC, SampleCodecSpec, synthetic_sample_mp4};

    fn assert_valid_single_frame_mp4(spec: &SampleCodecSpec) {
        let bytes = synthetic_sample_mp4(spec);
        let mut cursor = 0;
        let mut top_boxes = Vec::new();
        while cursor < bytes.len() {
            let size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = bytes[cursor + 4..cursor + 8].try_into().unwrap();
            assert!(size >= 8 && cursor + size <= bytes.len());
            if &kind == b"mdat" {
                assert_eq!(&bytes[cursor + 8..cursor + size], spec.frame);
            }
            top_boxes.push(kind);
            cursor += size;
        }
        assert_eq!(cursor, bytes.len());
        assert_eq!(top_boxes, vec![*b"ftyp", *b"mdat", *b"moov"]);
        assert!(bytes.windows(4).any(|window| window == spec.entry_box));
        assert!(bytes.windows(4).any(|window| window == spec.config_box));
    }

    #[test]
    fn synthesizes_valid_avc_and_av1_sample_mp4s() {
        assert_valid_single_frame_mp4(&SAMPLE_AVC_SPEC);
        assert_valid_single_frame_mp4(&SAMPLE_AV1_SPEC);
    }
}
