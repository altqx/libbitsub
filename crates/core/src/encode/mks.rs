//! Matroska `.mks` (`S_VOBSUB`) standalone container encoder.
//!
//! Writes RFC 9559 / CELLAR-compliant Matroska subtitle containers with single or
//! multiple `S_VOBSUB` tracks, optional per-block RFC 1950 zlib compression
//! (`ContentCompAlgo = 0`), `BlockGroup` + `Block` + `BlockDuration`, and automatic
//! cluster splitting when relative timestamps exceed `i16::MAX` (32,767 ms).

use std::borrow::Cow;

use miniz_oxide::deflate::compress_to_vec_zlib;

use super::{EncodeCue, EncodeError, RawVobSubTrack, VobSubEncodeOptions, encode_vobsub_raw_track};

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_VERSION: u32 = 0x4286;
const EBML_ID_READ_VERSION: u32 = 0x42F7;
const EBML_ID_MAX_ID_LENGTH: u32 = 0x42F2;
const EBML_ID_MAX_SIZE_LENGTH: u32 = 0x42F3;
const EBML_ID_DOC_TYPE: u32 = 0x4282;
const EBML_ID_DOC_TYPE_VERSION: u32 = 0x4287;
const EBML_ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;

const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_INFO: u32 = 0x1549_A966;
const EBML_ID_TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const EBML_ID_MUXING_APP: u32 = 0x4D80;
const EBML_ID_WRITING_APP: u32 = 0x5741;
const EBML_ID_DURATION: u32 = 0x4489;

const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_TRACK_ENTRY: u32 = 0xAE;
const EBML_ID_TRACK_NUMBER: u32 = 0xD7;
const EBML_ID_TRACK_UID: u32 = 0x73C5;
const EBML_ID_TRACK_TYPE: u32 = 0x83;
const EBML_ID_FLAG_DEFAULT: u32 = 0x88;
const EBML_ID_FLAG_FORCED: u32 = 0x55AA;
const EBML_ID_FLAG_LACING: u32 = 0x9C;
const EBML_ID_LANGUAGE: u32 = 0x22_B59C;
const EBML_ID_LANGUAGE_BCP47: u32 = 0x22_B59D;
const EBML_ID_NAME: u32 = 0x536E;
const EBML_ID_CODEC_ID: u32 = 0x86;
const EBML_ID_CODEC_PRIVATE: u32 = 0x63A2;

const EBML_ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const EBML_ID_CONTENT_ENCODING: u32 = 0x6240;
const EBML_ID_CONTENT_COMPRESSION: u32 = 0x5034;
const EBML_ID_CONTENT_COMP_ALGO: u32 = 0x4254;

const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const EBML_ID_BLOCK_GROUP: u32 = 0xA0;
const EBML_ID_BLOCK: u32 = 0xA1;
const EBML_ID_BLOCK_DURATION: u32 = 0x9B;

const MATROSKA_TRACK_TYPE_SUBTITLE: u64 = 0x11;
const TIMESTAMP_SCALE_NS: u64 = 1_000_000;
const MAX_CLUSTER_BYTES: usize = 4 * 1024 * 1024;
const ZLIB_COMPRESSION_LEVEL: u8 = 6;

/// Per-block content compression for `S_VOBSUB` tracks in `.mks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MksCompression {
    /// RFC 1950 zlib compression per block (`ContentCompAlgo = 0`, MKVToolNix default).
    #[default]
    Zlib,
    /// Uncompressed raw SPU blocks (`ContentEncodings` omitted).
    None,
}

/// Definition of one subtitle track to mux into a Matroska `.mks` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MksTrackInput {
    pub cues: Vec<EncodeCue>,
    pub options: VobSubEncodeOptions,
    pub track_name: Option<String>,
    pub language_bcp47: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub compression: MksCompression,
}

/// Container-level options for Matroska `.mks` encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MksEncodeOptions {
    pub muxing_app: String,
    pub writing_app: String,
    /// Deprecated and ignored by [`MksEncoder`] and [`encode_vobsub_mks_multi`]
    /// (per-track [`MksTrackInput::compression`] is always used). Retained for
    /// `libbitsub-core` 2.x source compatibility.
    pub default_compression: MksCompression,
}

impl Default for MksEncodeOptions {
    fn default() -> Self {
        let app = format!("libbitsub {}", env!("CARGO_PKG_VERSION"));
        Self {
            muxing_app: app.clone(),
            writing_app: app,
            default_compression: MksCompression::Zlib,
        }
    }
}

#[derive(Debug, Clone)]
struct PreparedTrack {
    raw: RawVobSubTrack,
    track_name: Option<String>,
    language_bcp47: Option<String>,
    is_default: bool,
    is_forced: bool,
    compression: MksCompression,
}

/// Stateful Matroska `.mks` (`S_VOBSUB`) container writer.
#[derive(Debug, Clone)]
pub struct MksEncoder {
    options: MksEncodeOptions,
    tracks: Vec<PreparedTrack>,
}

impl MksEncoder {
    /// Create a new `.mks` encoder with the specified container metadata options.
    pub fn new(options: MksEncodeOptions) -> Self {
        Self {
            options,
            tracks: Vec::new(),
        }
    }

    /// Quantize/encode cues into a raw `S_VOBSUB` track and add it to the `.mks` container.
    pub fn add_track(&mut self, track: MksTrackInput) -> Result<(), EncodeError> {
        let raw = encode_vobsub_raw_track(&track.cues, track.options)?;
        self.add_raw_track(
            raw,
            track.track_name,
            track.language_bcp47,
            track.is_default,
            track.is_forced,
            track.compression,
        )
    }

    /// Add a pre-encoded `RawVobSubTrack` directly to the `.mks` container.
    pub fn add_raw_track(
        &mut self,
        track: RawVobSubTrack,
        track_name: Option<String>,
        language_bcp47: Option<String>,
        is_default: bool,
        is_forced: bool,
        compression: MksCompression,
    ) -> Result<(), EncodeError> {
        if track.codec_private.trim().is_empty() {
            return Err(EncodeError::InvalidConfig(
                "S_VOBSUB track requires non-empty CodecPrivate metadata".to_string(),
            ));
        }
        for (idx, pkt) in track.packets.iter().enumerate() {
            if pkt.spu.len() < 4 {
                return Err(EncodeError::InvalidConfig(format!(
                    "S_VOBSUB packet {idx} is too short ({} bytes)",
                    pkt.spu.len()
                )));
            }
            let declared_size = u16::from_be_bytes([pkt.spu[0], pkt.spu[1]]) as usize;
            if declared_size != pkt.spu.len() {
                return Err(EncodeError::InvalidConfig(format!(
                    "S_VOBSUB packet {idx} declared size {declared_size} does not match buffer length {}",
                    pkt.spu.len()
                )));
            }
        }

        self.tracks.push(PreparedTrack {
            raw: track,
            track_name,
            language_bcp47,
            is_default,
            is_forced,
            compression,
        });
        Ok(())
    }

    /// Finalize and serialize the complete Matroska `.mks` binary container.
    pub fn finish(self) -> Result<Vec<u8>, EncodeError> {
        if self.tracks.is_empty() {
            return Err(EncodeError::InvalidConfig(
                "at least one S_VOBSUB track is required to build an .mks container".to_string(),
            ));
        }

        let max_end_ms: u64 = self
            .tracks
            .iter()
            .flat_map(|t| t.raw.packets.iter())
            .map(|p| p.start_ms as u64 + p.duration_ms.max(1) as u64)
            .max()
            .unwrap_or(0);

        let mut segment_body = Vec::new();
        write_info_element(&mut segment_body, &self.options, max_end_ms);
        write_tracks_element(&mut segment_body, &self.tracks);
        write_clusters(&mut segment_body, &self.tracks);

        let mut out = Vec::with_capacity(64 + segment_body.len());
        write_ebml_header(&mut out);
        write_elem(&mut out, EBML_ID_SEGMENT, &segment_body);
        Ok(out)
    }
}

/// Convenience encoder: write a single-track `.mks` (`S_VOBSUB`) with zlib compression.
pub fn encode_vobsub_mks(
    cues: &[EncodeCue],
    options: VobSubEncodeOptions,
) -> Result<Vec<u8>, EncodeError> {
    let raw = encode_vobsub_raw_track(cues, options)?;
    let mut encoder = MksEncoder::new(MksEncodeOptions::default());
    encoder.add_raw_track(raw, None, None, true, false, MksCompression::Zlib)?;
    encoder.finish()
}

/// Write a multi-track `.mks` (`S_VOBSUB`) container with interleaved clusters.
pub fn encode_vobsub_mks_multi(
    tracks: &[MksTrackInput],
    options: MksEncodeOptions,
) -> Result<Vec<u8>, EncodeError> {
    let mut encoder = MksEncoder::new(options);
    for track in tracks {
        let raw = encode_vobsub_raw_track(&track.cues, track.options.clone())?;
        encoder.add_raw_track(
            raw,
            track.track_name.clone(),
            track.language_bcp47.clone(),
            track.is_default,
            track.is_forced,
            track.compression,
        )?;
    }
    encoder.finish()
}

fn write_ebml_header(out: &mut Vec<u8>) {
    let mut header = Vec::with_capacity(48);
    write_uint_elem(&mut header, EBML_ID_VERSION, 1);
    write_uint_elem(&mut header, EBML_ID_READ_VERSION, 1);
    write_uint_elem(&mut header, EBML_ID_MAX_ID_LENGTH, 4);
    write_uint_elem(&mut header, EBML_ID_MAX_SIZE_LENGTH, 8);
    write_str_elem(&mut header, EBML_ID_DOC_TYPE, "matroska");
    write_uint_elem(&mut header, EBML_ID_DOC_TYPE_VERSION, 4);
    write_uint_elem(&mut header, EBML_ID_DOC_TYPE_READ_VERSION, 2);
    write_elem(out, EBML_ID_HEADER, &header);
}

fn write_info_element(out: &mut Vec<u8>, options: &MksEncodeOptions, duration_ms: u64) {
    let mut info = Vec::with_capacity(96);
    write_uint_elem(&mut info, EBML_ID_TIMESTAMP_SCALE, TIMESTAMP_SCALE_NS);
    if !options.muxing_app.is_empty() {
        write_str_elem(&mut info, EBML_ID_MUXING_APP, &options.muxing_app);
    }
    if !options.writing_app.is_empty() {
        write_str_elem(&mut info, EBML_ID_WRITING_APP, &options.writing_app);
    }
    if duration_ms > 0 {
        write_elem(
            &mut info,
            EBML_ID_DURATION,
            &(duration_ms as f64).to_be_bytes(),
        );
    }
    write_elem(out, EBML_ID_INFO, &info);
}

fn write_tracks_element(out: &mut Vec<u8>, tracks: &[PreparedTrack]) {
    let mut tracks_body = Vec::with_capacity(tracks.len() * 384);

    for (i, track) in tracks.iter().enumerate() {
        let track_num = (i + 1) as u64;
        // Deterministic non-zero TrackUID (RFC 9559 requires TrackUID >= 1).
        let track_uid = 0x4C42_5300_0000_0001u64.wrapping_add(i as u64);

        let mut entry = Vec::with_capacity(384);
        write_uint_elem(&mut entry, EBML_ID_TRACK_NUMBER, track_num);
        write_uint_elem(&mut entry, EBML_ID_TRACK_UID, track_uid);
        write_uint_elem(&mut entry, EBML_ID_TRACK_TYPE, MATROSKA_TRACK_TYPE_SUBTITLE);
        write_uint_elem(
            &mut entry,
            EBML_ID_FLAG_DEFAULT,
            u64::from(track.is_default),
        );
        write_uint_elem(&mut entry, EBML_ID_FLAG_FORCED, u64::from(track.is_forced));
        write_uint_elem(&mut entry, EBML_ID_FLAG_LACING, 0);

        let lang3 = iso639_1_to_iso639_2(&track.raw.language);
        write_str_elem(&mut entry, EBML_ID_LANGUAGE, &lang3);

        if let Some(bcp47) = track.language_bcp47.as_deref().map(str::trim) {
            if !bcp47.is_empty() {
                write_str_elem(&mut entry, EBML_ID_LANGUAGE_BCP47, bcp47);
            }
        }
        if let Some(name) = track.track_name.as_deref().map(str::trim) {
            if !name.is_empty() {
                write_str_elem(&mut entry, EBML_ID_NAME, name);
            }
        }

        write_str_elem(&mut entry, EBML_ID_CODEC_ID, "S_VOBSUB");
        write_elem(
            &mut entry,
            EBML_ID_CODEC_PRIVATE,
            track.raw.codec_private.as_bytes(),
        );

        if track.compression == MksCompression::Zlib {
            let mut comp = Vec::with_capacity(8);
            write_uint_elem(&mut comp, EBML_ID_CONTENT_COMP_ALGO, 0);
            let mut encoding = Vec::with_capacity(16);
            write_elem(&mut encoding, EBML_ID_CONTENT_COMPRESSION, &comp);
            let mut encodings = Vec::with_capacity(24);
            write_elem(&mut encodings, EBML_ID_CONTENT_ENCODING, &encoding);
            write_elem(&mut entry, EBML_ID_CONTENT_ENCODINGS, &encodings);
        }

        write_elem(&mut tracks_body, EBML_ID_TRACK_ENTRY, &entry);
    }

    write_elem(out, EBML_ID_TRACKS, &tracks_body);
}

fn write_clusters(out: &mut Vec<u8>, tracks: &[PreparedTrack]) {
    let mut events: Vec<(u32, usize, usize)> = Vec::new();
    for (track_idx, track) in tracks.iter().enumerate() {
        for (pkt_idx, pkt) in track.raw.packets.iter().enumerate() {
            events.push((pkt.start_ms, track_idx, pkt_idx));
        }
    }
    events.sort_by_key(|&(ts, track_idx, pkt_idx)| (ts, track_idx, pkt_idx));

    if events.is_empty() {
        return;
    }

    let mut cluster_ts: u64 = events[0].0 as u64;
    let mut cluster_body = Vec::new();
    write_uint_elem(&mut cluster_body, EBML_ID_CLUSTER_TIMESTAMP, cluster_ts);

    for (start_ms, track_idx, pkt_idx) in events {
        let track = &tracks[track_idx];
        let pkt = &track.raw.packets[pkt_idx];
        let track_num = (track_idx + 1) as u64;

        let rel_i64 = (start_ms as i64) - (cluster_ts as i64);
        if rel_i64 > i16::MAX as i64 || cluster_body.len() >= MAX_CLUSTER_BYTES {
            write_elem(out, EBML_ID_CLUSTER, &cluster_body);
            cluster_body.clear();
            cluster_ts = start_ms as u64;
            write_uint_elem(&mut cluster_body, EBML_ID_CLUSTER_TIMESTAMP, cluster_ts);
        }

        let rel_ts = ((start_ms as i64) - (cluster_ts as i64)) as i16;
        let payload_cow: std::borrow::Cow<'_, [u8]> = match track.compression {
            MksCompression::Zlib => {
                std::borrow::Cow::Owned(compress_to_vec_zlib(&pkt.spu, ZLIB_COMPRESSION_LEVEL))
            }
            MksCompression::None => std::borrow::Cow::Borrowed(&pkt.spu),
        };

        let mut block = Vec::with_capacity(4 + payload_cow.len());
        write_vint_value(&mut block, track_num);
        block.extend_from_slice(&rel_ts.to_be_bytes());
        block.push(0x00);
        block.extend_from_slice(&payload_cow);

        let mut block_group = Vec::with_capacity(block.len() + 16);
        write_elem(&mut block_group, EBML_ID_BLOCK, &block);
        write_uint_elem(
            &mut block_group,
            EBML_ID_BLOCK_DURATION,
            pkt.duration_ms.max(1) as u64,
        );
        write_elem(&mut cluster_body, EBML_ID_BLOCK_GROUP, &block_group);
    }

    write_elem(out, EBML_ID_CLUSTER, &cluster_body);
}

#[inline]
fn write_element_id(out: &mut Vec<u8>, id: u32) {
    if id <= 0xFF {
        out.push(id as u8);
    } else if id <= 0xFFFF {
        out.extend_from_slice(&(id as u16).to_be_bytes());
    } else if id <= 0x00FF_FFFF {
        out.push((id >> 16) as u8);
        out.push((id >> 8) as u8);
        out.push(id as u8);
    } else {
        out.extend_from_slice(&id.to_be_bytes());
    }
}

/// Write an EBML VINT known data size or Block TrackNumber (1..=8 bytes, never colliding
/// with the all-1s "unknown size" sentinel).
#[inline]
fn write_vint_value(out: &mut Vec<u8>, value: u64) {
    for width in 1..=8usize {
        let max_known = (1u64 << (7 * width)) - 2;
        if value <= max_known {
            let marker = 1u64 << (7 * width);
            let encoded = marker | value;
            let bytes = encoded.to_be_bytes();
            out.extend_from_slice(&bytes[8 - width..]);
            return;
        }
    }
    out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]);
}

#[inline]
fn write_elem(out: &mut Vec<u8>, id: u32, payload: &[u8]) {
    write_element_id(out, id);
    write_vint_value(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

#[inline]
fn write_str_elem(out: &mut Vec<u8>, id: u32, s: &str) {
    write_elem(out, id, s.as_bytes());
}

#[inline]
fn write_uint_elem(out: &mut Vec<u8>, id: u32, value: u64) {
    let bytes = value.to_be_bytes();
    let first_non_zero = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    write_elem(out, id, &bytes[first_non_zero..]);
}

fn iso639_1_to_iso639_2(lang: &str) -> Cow<'static, str> {
    let trimmed = lang.trim();
    let primary = trimmed.split(['-', '_']).next().unwrap_or("");
    if primary.is_empty() {
        return Cow::Borrowed("und");
    }
    let lower = primary.to_ascii_lowercase();
    if lower.len() == 3 && lower.bytes().all(|b| b.is_ascii_lowercase()) {
        return match lower.as_str() {
            "sqi" => Cow::Borrowed("alb"),
            "hye" => Cow::Borrowed("arm"),
            "eus" => Cow::Borrowed("baq"),
            "mya" => Cow::Borrowed("bur"),
            "zho" => Cow::Borrowed("chi"),
            "ces" => Cow::Borrowed("cze"),
            "nld" => Cow::Borrowed("dut"),
            "fra" => Cow::Borrowed("fre"),
            "kat" => Cow::Borrowed("geo"),
            "deu" => Cow::Borrowed("ger"),
            "ell" => Cow::Borrowed("gre"),
            "isl" => Cow::Borrowed("ice"),
            "mkd" => Cow::Borrowed("mac"),
            "mri" => Cow::Borrowed("mao"),
            "msa" => Cow::Borrowed("may"),
            "fas" => Cow::Borrowed("per"),
            "ron" => Cow::Borrowed("rum"),
            "slk" => Cow::Borrowed("slo"),
            "bod" => Cow::Borrowed("tib"),
            "cym" => Cow::Borrowed("wel"),
            _ => Cow::Owned(lower),
        };
    }
    Cow::Borrowed(match lower.as_str() {
        "en" => "eng",
        "ja" => "jpn",
        "fr" => "fre",
        "de" => "ger",
        "es" => "spa",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "zh" => "chi",
        "ko" => "kor",
        "ar" => "ara",
        "hi" => "hin",
        "nl" => "dut",
        "pl" => "pol",
        "sv" => "swe",
        "no" | "nb" | "nn" => "nor",
        "da" => "dan",
        "fi" => "fin",
        "cs" => "cze",
        "tr" => "tur",
        "el" => "gre",
        "he" => "heb",
        "th" => "tha",
        "vi" => "vie",
        "id" => "ind",
        "ms" => "may",
        "uk" => "ukr",
        "ro" => "rum",
        "hu" => "hun",
        "bg" => "bul",
        "hr" => "hrv",
        "sr" => "srp",
        "sk" => "slo",
        "sl" => "slv",
        "ca" => "cat",
        "eu" => "baq",
        "fa" => "per",
        "tl" => "tgl",
        "bn" => "ben",
        "ta" => "tam",
        "te" => "tel",
        "ur" => "urd",
        "sq" => "alb",
        "hy" => "arm",
        "my" => "bur",
        "ka" => "geo",
        "is" => "ice",
        "mk" => "mac",
        "mi" => "mao",
        "bo" => "tib",
        "cy" => "wel",
        "be" => "bel",
        "bs" => "bos",
        "et" => "est",
        "gl" => "glg",
        "gu" => "guj",
        "kn" => "kan",
        "kk" => "kaz",
        "km" => "khm",
        "lo" => "lao",
        "lv" => "lav",
        "lt" => "lit",
        "ml" => "mal",
        "mr" => "mar",
        "mn" => "mon",
        "ne" => "nep",
        "pa" => "pan",
        "si" => "sin",
        "sw" => "swa",
        "af" => "afr",
        "az" => "aze",
        "ga" => "gle",
        "ku" => "kur",
        "la" => "lat",
        "mt" => "mlt",
        "uz" => "uzb",
        _ => "und",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::{EncodeRegion, solid_rgba};
    use crate::vobsub::VobSubParser;
    use std::collections::HashSet;

    #[test]
    fn roundtrip_single_track_mks_zlib_and_uncompressed() {
        let rgba1 = solid_rgba(32, 16, [255, 255, 255, 255]);
        let rgba2 = solid_rgba(24, 12, [0, 200, 255, 255]);

        let cues = vec![
            EncodeCue::new(
                1_000,
                3_500,
                vec![EncodeRegion::from_rgba(80, 360, 32, 16, rgba1.clone())],
            ),
            EncodeCue::new(
                45_000,
                48_000,
                vec![EncodeRegion::from_rgba(120, 380, 24, 12, rgba2.clone())],
            ),
        ];

        for compression in [MksCompression::Zlib, MksCompression::None] {
            let mut enc = MksEncoder::new(MksEncodeOptions::default());
            enc.add_track(MksTrackInput {
                cues: cues.clone(),
                options: VobSubEncodeOptions {
                    language: "en".to_string(),
                    ..Default::default()
                },
                track_name: Some("English Main".to_string()),
                language_bcp47: Some("en-US".to_string()),
                is_default: true,
                is_forced: false,
                compression,
            })
            .expect("add_track");
            let mks = enc.finish().expect("finish mks");

            let mut parser = VobSubParser::new();
            parser
                .load_from_mks(&mks)
                .expect("load_from_mks should succeed");
            parser.set_deband_enabled(false);

            assert_eq!(parser.count(), 2);
            assert_eq!(parser.screen_width(), 720);
            assert_eq!(parser.screen_height(), 480);
            assert_eq!(parser.language(), "en-US");
            assert_eq!(parser.track_id(), "English Main");
            assert_eq!(parser.get_cue_start_time(0), 1_000.0);
            assert!((parser.get_cue_end_time(0) - 3_500.0).abs() <= 15.0);
            assert_eq!(parser.get_cue_start_time(1), 45_000.0);
            assert!((parser.get_cue_end_time(1) - 48_000.0).abs() <= 15.0);

            let f0 = parser.render_at_index(0).expect("render cue 0");
            assert_eq!((f0.x, f0.y, f0.width, f0.height), (80, 360, 32, 16));
            assert_eq!(f0.rgba, rgba1);

            let f1 = parser.render_at_index(1).expect("render cue 1");
            assert_eq!((f1.x, f1.y, f1.width, f1.height), (120, 380, 24, 12));
            assert_eq!(f1.rgba, rgba2);
        }
    }

    #[test]
    fn roundtrip_mks_with_chg_colcon_preserves_six_colors() {
        let (w, h) = (24u16, 16u16);
        let top = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let bot = [[255, 255, 0, 255], [0, 255, 255, 255], [255, 0, 255, 255]];
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            let pal = if y < 8 { &top } else { &bot };
            for x in 0..w as usize {
                rgba.extend_from_slice(&pal[(x / 8) % 3]);
            }
        }

        let cue = EncodeCue::new(
            500,
            2500,
            vec![EncodeRegion::from_rgba(32, 64, w, h, rgba.clone())],
        );
        let mks =
            encode_vobsub_mks(&[cue], VobSubEncodeOptions::default()).expect("encode_vobsub_mks");

        let mut parser = VobSubParser::new();
        parser.load_from_mks(&mks).expect("load_from_mks");
        parser.set_deband_enabled(false);
        let frame = parser.render_at_index(0).expect("render");

        let distinct: HashSet<[u8; 4]> = frame
            .rgba
            .chunks_exact(4)
            .map(|c| [c[0], c[1], c[2], c[3]])
            .collect();
        assert_eq!(distinct.len(), 6);
        assert_eq!(frame.rgba, rgba);
    }

    #[test]
    fn multi_track_mks_interleaves_tracks_and_validates_with_external_tools() {
        let track_en = MksTrackInput {
            cues: vec![
                EncodeCue::new(
                    1_000,
                    3_000,
                    vec![EncodeRegion::from_rgba(
                        100,
                        380,
                        40,
                        16,
                        solid_rgba(40, 16, [255, 255, 255, 255]),
                    )],
                ),
                EncodeCue::new(
                    40_000,
                    43_000,
                    vec![EncodeRegion::from_rgba(
                        100,
                        380,
                        40,
                        16,
                        solid_rgba(40, 16, [255, 255, 0, 255]),
                    )],
                ),
            ],
            options: VobSubEncodeOptions {
                language: "en".to_string(),
                ..Default::default()
            },
            track_name: Some("English".to_string()),
            language_bcp47: Some("en".to_string()),
            is_default: true,
            is_forced: false,
            compression: MksCompression::Zlib,
        };

        let track_ja = MksTrackInput {
            cues: vec![EncodeCue::new(
                2_000,
                4_500,
                vec![EncodeRegion::from_rgba(
                    120,
                    400,
                    32,
                    16,
                    solid_rgba(32, 16, [0, 255, 128, 255]),
                )],
            )],
            options: VobSubEncodeOptions {
                language: "ja".to_string(),
                track_index: 1,
                ..Default::default()
            },
            track_name: Some("Japanese".to_string()),
            language_bcp47: Some("ja".to_string()),
            is_default: false,
            is_forced: false,
            compression: MksCompression::None,
        };

        let mks = encode_vobsub_mks_multi(&[track_en, track_ja], MksEncodeOptions::default())
            .expect("multi-track mks encode");

        let mut parser = VobSubParser::new();
        parser.load_from_mks(&mks).expect("load_from_mks");
        assert_eq!(parser.count(), 2);
        assert_eq!(parser.language(), "en");
        assert_eq!(parser.track_id(), "English");

        fn read_vint(data: &[u8], pos: &mut usize) -> u64 {
            let b0 = data[*pos];
            let width = b0.leading_zeros() as usize + 1;
            let mask = if width < 8 {
                (1u8 << (8 - width)) - 1
            } else {
                0
            };
            let mut val = (b0 & mask) as u64;
            for &b in &data[*pos + 1..*pos + width] {
                val = (val << 8) | (b as u64);
            }
            *pos += width;
            val
        }

        fn parse_ebml_children(data: &[u8]) -> Vec<(u32, &[u8])> {
            let mut out = Vec::new();
            let mut pos = 0;
            while pos < data.len() {
                let id_width = data[pos].leading_zeros() as usize + 1;
                let mut id = 0u32;
                for &b in &data[pos..pos + id_width] {
                    id = (id << 8) | (b as u32);
                }
                pos += id_width;
                let size = read_vint(data, &mut pos) as usize;
                let payload = &data[pos..pos + size];
                pos += size;
                out.push((id, payload));
            }
            assert_eq!(pos, data.len());
            out
        }

        fn read_uint(bytes: &[u8]) -> u64 {
            bytes.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
        }

        let top = parse_ebml_children(&mks);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, EBML_ID_HEADER);
        assert_eq!(top[1].0, EBML_ID_SEGMENT);

        let segment_children = parse_ebml_children(top[1].1);
        let tracks_payload = segment_children
            .iter()
            .find(|(id, _)| *id == EBML_ID_TRACKS)
            .expect("Segment missing Tracks")
            .1;
        let track_entries: Vec<&[u8]> = parse_ebml_children(tracks_payload)
            .into_iter()
            .filter_map(|(id, p)| (id == EBML_ID_TRACK_ENTRY).then_some(p))
            .collect();
        assert_eq!(track_entries.len(), 2);

        type TrackSummary<'a> = (
            Option<u64>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            Option<u64>,
            bool,
        );

        fn inspect_track(entry: &[u8]) -> TrackSummary<'_> {
            let elems = parse_ebml_children(entry);
            let num = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_TRACK_NUMBER)
                .map(|(_, p)| read_uint(p));
            let name = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_NAME)
                .map(|(_, p)| std::str::from_utf8(p).unwrap());
            let lang = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_LANGUAGE)
                .map(|(_, p)| std::str::from_utf8(p).unwrap());
            let bcp47 = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_LANGUAGE_BCP47)
                .map(|(_, p)| std::str::from_utf8(p).unwrap());
            let codec = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_CODEC_ID)
                .map(|(_, p)| std::str::from_utf8(p).unwrap());
            let is_default = elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_FLAG_DEFAULT)
                .map(|(_, p)| read_uint(p));
            let has_encodings = elems.iter().any(|(id, _)| *id == EBML_ID_CONTENT_ENCODINGS);
            (num, name, lang, bcp47, codec, is_default, has_encodings)
        }

        assert_eq!(
            inspect_track(track_entries[0]),
            (
                Some(1),
                Some("English"),
                Some("eng"),
                Some("en"),
                Some("S_VOBSUB"),
                Some(1),
                true,
            )
        );
        assert_eq!(
            inspect_track(track_entries[1]),
            (
                Some(2),
                Some("Japanese"),
                Some("jpn"),
                Some("ja"),
                Some("S_VOBSUB"),
                Some(0),
                false,
            )
        );

        let clusters: Vec<&[u8]> = segment_children
            .iter()
            .filter_map(|(id, p)| (*id == EBML_ID_CLUSTER).then_some(*p))
            .collect();
        assert_eq!(
            clusters.len(),
            2,
            "expected cluster split when gap exceeds i16::MAX"
        );

        let mut blocks = Vec::new();
        for cluster in clusters {
            let c_elems = parse_ebml_children(cluster);
            let cluster_ts = c_elems
                .iter()
                .find(|(id, _)| *id == EBML_ID_CLUSTER_TIMESTAMP)
                .map(|(_, p)| read_uint(p))
                .expect("Cluster missing Timestamp");
            for &(id, bg) in &c_elems {
                if id != EBML_ID_BLOCK_GROUP {
                    continue;
                }
                let bg_elems = parse_ebml_children(bg);
                let block = bg_elems
                    .iter()
                    .find(|(eid, _)| *eid == EBML_ID_BLOCK)
                    .expect("BlockGroup missing Block")
                    .1;
                let duration = bg_elems
                    .iter()
                    .find(|(eid, _)| *eid == EBML_ID_BLOCK_DURATION)
                    .map(|(_, p)| read_uint(p))
                    .expect("BlockGroup missing BlockDuration");
                let mut bpos = 0;
                let track_num = read_vint(block, &mut bpos);
                let rel_ts = i16::from_be_bytes([block[bpos], block[bpos + 1]]);
                bpos += 3;
                blocks.push((cluster_ts, track_num, rel_ts, duration, &block[bpos..]));
            }
        }

        assert_eq!(blocks.len(), 3);
        assert_eq!(
            (blocks[0].0, blocks[0].1, blocks[0].2, blocks[0].3),
            (1_000, 1, 0, 2_000)
        );
        assert_eq!(
            (blocks[1].0, blocks[1].1, blocks[1].2, blocks[1].3),
            (1_000, 2, 1_000, 2_500)
        );
        assert_eq!(
            (blocks[2].0, blocks[2].1, blocks[2].2, blocks[2].3),
            (40_000, 1, 0, 3_000)
        );

        let track2_spu = blocks[1].4;
        assert!(track2_spu.len() >= 4);
        assert_eq!(
            u16::from_be_bytes([track2_spu[0], track2_spu[1]]) as usize,
            track2_spu.len(),
            "Track 2 uncompressed SPU declared size must match block payload"
        );
    }

    #[test]
    fn vint_avoids_unknown_size_sentinel_at_127() {
        let mut buf = Vec::new();
        write_vint_value(&mut buf, 126);
        assert_eq!(buf, [0xFE]);

        buf.clear();
        write_vint_value(&mut buf, 127);
        assert_eq!(buf, [0x40, 0x7F]);

        buf.clear();
        write_vint_value(&mut buf, 16_382);
        assert_eq!(buf, [0x7F, 0xFE]);

        buf.clear();
        write_vint_value(&mut buf, 16_383);
        assert_eq!(buf, [0x20, 0x3F, 0xFF]);
    }

    #[test]
    fn rejects_empty_tracks_in_mks_encoder() {
        let err = MksEncoder::new(MksEncodeOptions::default())
            .finish()
            .unwrap_err();
        assert!(matches!(err, EncodeError::InvalidConfig(_)));
    }

    #[test]
    fn add_raw_track_roundtrips_through_mks_encoder() {
        let rgba = solid_rgba(20, 10, [255, 128, 0, 255]);
        let mut vob_enc = super::super::VobSubEncoder::new(VobSubEncodeOptions {
            language: "fr".to_string(),
            ..Default::default()
        });
        vob_enc.add_cue(EncodeCue::new(
            2500,
            5000,
            vec![EncodeRegion::from_rgba(50, 300, 20, 10, rgba.clone())],
        ));
        let raw_track = vob_enc.finish_raw_track().expect("finish_raw_track");

        let mut mks_enc = MksEncoder::new(MksEncodeOptions::default());
        mks_enc
            .add_raw_track(
                raw_track,
                Some("French Forced".to_string()),
                Some("fr-FR".to_string()),
                false,
                true,
                MksCompression::Zlib,
            )
            .expect("add_raw_track");
        let mks = mks_enc.finish().expect("finish");

        let mut parser = VobSubParser::new();
        parser.load_from_mks(&mks).expect("load_from_mks");
        parser.set_deband_enabled(false);
        assert_eq!(parser.count(), 1);
        assert_eq!(parser.language(), "fr-FR");
        assert_eq!(parser.track_id(), "French Forced");
        assert_eq!(parser.get_cue_start_time(0), 2500.0);
        let frame = parser.render_at_index(0).expect("render");
        assert_eq!(frame.rgba, rgba);
    }

    #[test]
    fn iso639_emits_rfc9559_bibliographic_codes_and_preserves_3letter_codes() {
        let bibliographic_pairs = [
            ("fr", "fre"),
            ("de", "ger"),
            ("zh", "chi"),
            ("nl", "dut"),
            ("cs", "cze"),
            ("el", "gre"),
            ("ms", "may"),
            ("ro", "rum"),
            ("sk", "slo"),
            ("eu", "baq"),
            ("fa", "per"),
        ];
        for (input, expected) in bibliographic_pairs {
            assert_eq!(iso639_1_to_iso639_2(input).as_ref(), expected);
        }

        assert_eq!(iso639_1_to_iso639_2("ENG").as_ref(), "eng");
        assert_eq!(iso639_1_to_iso639_2("Fre").as_ref(), "fre");
        assert_eq!(iso639_1_to_iso639_2("FRA").as_ref(), "fre");
        assert_eq!(iso639_1_to_iso639_2("slk").as_ref(), "slo");
        assert_eq!(iso639_1_to_iso639_2("bul").as_ref(), "bul");
        assert_eq!(iso639_1_to_iso639_2("ben").as_ref(), "ben");
        assert_eq!(iso639_1_to_iso639_2("fil").as_ref(), "fil");

        let rgba = solid_rgba(16, 8, [255, 255, 255, 255]);
        let cue = EncodeCue::new(
            1000,
            2000,
            vec![EncodeRegion::from_rgba(16, 16, 16, 8, rgba)],
        );
        for (lang_opt, expected_mks_lang) in [
            ("fr", "fre"),
            ("slk", "slo"),
            ("bul", "bul"),
            ("ben", "ben"),
            ("rum", "rum"),
            ("arm", "arm"),
            ("ind", "ind"),
            ("fil", "fil"),
        ] {
            let mks = encode_vobsub_mks(
                std::slice::from_ref(&cue),
                VobSubEncodeOptions {
                    language: lang_opt.to_string(),
                    ..Default::default()
                },
            )
            .expect("encode_vobsub_mks");
            let mut parser = VobSubParser::new();
            parser.load_from_mks(&mks).expect("load_from_mks");
            assert_eq!(
                parser.language(),
                expected_mks_lang,
                "unexpected MKS language for input {lang_opt:?}"
            );
        }
    }
}
