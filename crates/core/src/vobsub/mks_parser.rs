use miniz_oxide::inflate::{TINFLStatus, decompress_to_vec_zlib_with_limit};
use std::fmt::Write;
use std::ops::Range;

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_SEEK_HEAD: u32 = 0x114D_9B74;
const EBML_ID_SEGMENT_INFO: u32 = 0x1549_A966;
const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_CUES: u32 = 0x1C53_BB6B;
const EBML_ID_ATTACHMENTS: u32 = 0x1941_A469;
const EBML_ID_CHAPTERS: u32 = 0x1043_A770;
const EBML_ID_TAGS: u32 = 0x1254_C367;
const EBML_ID_TRACK_ENTRY: u32 = 0xAE;
const EBML_ID_TRACK_NUMBER: u32 = 0xD7;
const EBML_ID_TRACK_TYPE: u32 = 0x83;
const EBML_ID_CODEC_ID: u32 = 0x86;
const EBML_ID_CODEC_PRIVATE: u32 = 0x63A2;
const EBML_ID_LANGUAGE: u32 = 0x0022_B59C;
const EBML_ID_LANGUAGE_IETF: u32 = 0x0022_B59D;
const EBML_ID_NAME: u32 = 0x536E;
const EBML_ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const EBML_ID_CONTENT_ENCODING: u32 = 0x6240;
const EBML_ID_CONTENT_COMPRESSION: u32 = 0x5034;
const EBML_ID_CONTENT_COMP_ALGO: u32 = 0x4254;
const EBML_ID_CONTENT_COMP_SETTINGS: u32 = 0x4255;
const EBML_ID_TIMECODE_SCALE: u32 = 0x002A_D7B1;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const EBML_ID_BLOCK_GROUP: u32 = 0xA0;
const EBML_ID_BLOCK: u32 = 0xA1;
const EBML_ID_BLOCK_DURATION: u32 = 0x9B;
const EBML_ID_SIMPLE_BLOCK: u32 = 0xA3;

const MATROSKA_SUBTITLE_TRACK_TYPE: u64 = 0x11;
const MAX_CODEC_PRIVATE_SIZE: usize = 1 << 16;
const MAX_BLOCK_PAYLOAD_SIZE: usize = 1 << 20;
const MAX_TRACK_FRAMES: usize = 65_536;
const MAX_EXTRACTED_SUB_SIZE: usize = 128 << 20;
const MAX_CONTENT_COMP_SETTINGS_SIZE: usize = 1 << 12;
const MPEG_PACK_HEADER: [u8; 14] = [
    0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x00, 0x00, 0x03, 0xF8,
];

#[derive(Debug, Clone)]
pub struct ExtractedVobSub {
    pub idx_content: String,
    pub sub_data: Vec<u8>,
    pub language: Option<String>,
    pub track_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ParsedTrack {
    track_num: u64,
    codec_id: String,
    language: Option<String>,
    name: Option<String>,
    codec_private: Option<Range<usize>>,
    compression: TrackCompression,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum TrackCompression {
    #[default]
    None,
    Zlib,
    HeaderStrip(Range<usize>),
}

#[derive(Debug, Clone)]
pub(crate) struct MksCue {
    pub(crate) timestamp_ms: u32,
    pub(crate) duration_ms: Option<u32>,
    pub(crate) range: Range<usize>,
    pub(crate) header_strip_range: Range<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct MksIndex {
    pub(crate) idx_header: String,
    pub(crate) language: Option<String>,
    pub(crate) track_id: Option<String>,
    pub(crate) compression: TrackCompression,
    pub(crate) cues: Vec<MksCue>,
}

#[derive(Debug, Clone)]
struct RawMksCue {
    timestamp_ticks: u64,
    duration_ticks: Option<u64>,
    range: Range<usize>,
    header_strip_range: Range<usize>,
}

#[derive(Debug, Default)]
struct RawMksCues {
    cues: Vec<RawMksCue>,
    raw_bytes: usize,
}

impl RawMksCues {
    fn push(&mut self, cue: RawMksCue) -> Result<(), String> {
        if self.cues.len() >= MAX_TRACK_FRAMES {
            return Err("Matroska subtitle track exceeds supported frame count".to_string());
        }
        self.raw_bytes = self
            .raw_bytes
            .saturating_add(cue.header_strip_range.len())
            .saturating_add(cue.range.len());
        if self.raw_bytes > MAX_EXTRACTED_SUB_SIZE {
            return Err("Extracted VobSub output exceeds supported size limit".to_string());
        }
        self.cues.push(cue);
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum TrackPayload {
    BorrowedRange(Range<usize>),
    Owned(Vec<u8>),
}

impl TrackPayload {
    fn as_slice<'a>(&'a self, data: &'a [u8]) -> &'a [u8] {
        match self {
            TrackPayload::BorrowedRange(range) => &data[range.clone()],
            TrackPayload::Owned(payload) => payload,
        }
    }

    fn len(&self) -> usize {
        match self {
            TrackPayload::BorrowedRange(range) => range.len(),
            TrackPayload::Owned(payload) => payload.len(),
        }
    }
}

#[derive(Debug, Clone)]
struct TrackFrame {
    timestamp_ms: u32,
    payload: TrackPayload,
}

#[derive(Debug, Default)]
struct TrackFrames {
    frames: Vec<TrackFrame>,
    payload_bytes: usize,
}

impl TrackFrames {
    fn push(&mut self, frame: TrackFrame) -> Result<(), String> {
        if self.frames.len() >= MAX_TRACK_FRAMES {
            return Err("Matroska subtitle track exceeds supported frame count".to_string());
        }
        self.payload_bytes = self.payload_bytes.saturating_add(frame.payload.len());
        if self.payload_bytes > MAX_EXTRACTED_SUB_SIZE {
            return Err("Extracted VobSub output exceeds supported size limit".to_string());
        }
        self.frames.push(frame);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct SegmentBounds {
    data_start: usize,
    data_end: usize,
    is_unknown_size: bool,
}

fn is_segment_or_top_level_id(id: u32) -> bool {
    matches!(
        id,
        EBML_ID_HEADER
            | EBML_ID_SEGMENT
            | EBML_ID_SEEK_HEAD
            | EBML_ID_SEGMENT_INFO
            | EBML_ID_TRACKS
            | EBML_ID_CLUSTER
            | EBML_ID_CUES
            | EBML_ID_ATTACHMENTS
            | EBML_ID_CHAPTERS
            | EBML_ID_TAGS
    )
}

pub(crate) fn index_vobsub_mks(data: &[u8]) -> Result<MksIndex, String> {
    let segment = find_segment(data)?;
    let mut timescale_ns = 1_000_000u64;
    let mut selected_track: Option<ParsedTrack> = None;
    let mut raw_cues = RawMksCues::default();
    let mut deferred_clusters: Vec<(Range<usize>, bool)> = Vec::new();

    let mut pos = segment.data_start;
    while pos < segment.data_end {
        if segment.is_unknown_size
            && let Some((next_id, _)) = read_element_id(&data[..segment.data_end], pos)
            && matches!(next_id, EBML_ID_HEADER | EBML_ID_SEGMENT)
        {
            break;
        }
        let (id, data_start, data_end, is_unknown_size) =
            next_element(data, pos, segment.data_end)?;
        match id {
            EBML_ID_SEGMENT_INFO => {
                parse_segment_info(data, data_start, data_end, &mut timescale_ns)?;
                pos = data_end;
            }
            EBML_ID_TRACKS if selected_track.is_none() => {
                selected_track = parse_tracks_first_vobsub(data, data_start, data_end)?;
                pos = data_end;
            }
            EBML_ID_CLUSTER => {
                if let Some(track) = selected_track.as_ref() {
                    pos = index_cluster(
                        data,
                        data_start,
                        data_end,
                        is_unknown_size,
                        track,
                        &mut raw_cues,
                    )?;
                } else {
                    let cluster_end = if is_unknown_size {
                        find_unknown_cluster_end(data, data_start, data_end)?
                    } else {
                        data_end
                    };
                    deferred_clusters.push((data_start..cluster_end, false));
                    pos = cluster_end;
                }
            }
            _ => {
                pos = data_end;
            }
        }
    }

    let selected_track = selected_track
        .ok_or_else(|| "No S_VOBSUB track found in Matroska subtitle container".to_string())?;

    let codec_private = selected_track
        .codec_private
        .clone()
        .ok_or_else(|| "Selected S_VOBSUB track is missing CodecPrivate metadata".to_string())?;
    if codec_private.is_empty() {
        return Err("Selected S_VOBSUB track is missing CodecPrivate metadata".to_string());
    }

    let idx_header = normalize_idx_header(&data[codec_private]);
    if idx_header.trim().is_empty() {
        return Err(
            "Selected S_VOBSUB track has an empty or invalid CodecPrivate header".to_string(),
        );
    }

    for (cluster, is_unknown) in deferred_clusters {
        index_cluster(
            data,
            cluster.start,
            cluster.end,
            is_unknown,
            &selected_track,
            &mut raw_cues,
        )?;
    }

    if raw_cues.cues.is_empty() {
        return Err("Selected S_VOBSUB track contained no subtitle blocks".to_string());
    }

    let mut cues = Vec::with_capacity(raw_cues.cues.len());
    for raw in raw_cues.cues {
        let timestamp_ms = timestamp_to_ms(raw.timestamp_ticks, timescale_ns)?;
        let duration_ms = match raw.duration_ticks {
            Some(ticks) if ticks > 0 => {
                let ms = timestamp_to_ms(ticks, timescale_ns)?;
                if ms > 0 { Some(ms) } else { None }
            }
            _ => None,
        };
        cues.push(MksCue {
            timestamp_ms,
            duration_ms,
            range: raw.range,
            header_strip_range: raw.header_strip_range,
        });
    }

    cues.sort_by_key(|cue| cue.timestamp_ms);

    Ok(MksIndex {
        idx_header,
        language: selected_track.language.filter(|value| !value.is_empty()),
        track_id: Some(
            selected_track
                .name
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| selected_track.track_num.to_string()),
        ),
        compression: selected_track.compression,
        cues,
    })
}

pub(crate) fn decode_mks_cue_packet(
    mks_data: &[u8],
    compression: &TrackCompression,
    cue: &MksCue,
) -> Option<super::SubtitlePacket> {
    let payload = mks_data.get(cue.range.clone())?;
    match compression {
        TrackCompression::None => super::parse_subtitle_data(
            super::SubtitlePacketData::SharedRange {
                start: cue.range.start,
                end: cue.range.end,
            },
            mks_data,
            cue.timestamp_ms,
        ),
        TrackCompression::Zlib => {
            let inflated =
                decompress_to_vec_zlib_with_limit(payload, MAX_BLOCK_PAYLOAD_SIZE).ok()?;
            let ranges = split_vobsub_packets(&inflated).ok()?;
            if ranges.len() == 1 && ranges[0].start == 0 && ranges[0].end == inflated.len() {
                super::parse_subtitle_data(
                    super::SubtitlePacketData::Owned(inflated),
                    &[],
                    cue.timestamp_ms,
                )
            } else {
                select_trailing_complete_spu(&inflated, &ranges, cue.timestamp_ms)
            }
        }
        TrackCompression::HeaderStrip(_) => {
            if cue.header_strip_range.is_empty() {
                return super::parse_subtitle_data(
                    super::SubtitlePacketData::SharedRange {
                        start: cue.range.start,
                        end: cue.range.end,
                    },
                    mks_data,
                    cue.timestamp_ms,
                );
            }
            if cue.range.is_empty() {
                return super::parse_subtitle_data(
                    super::SubtitlePacketData::SharedRange {
                        start: cue.header_strip_range.start,
                        end: cue.header_strip_range.end,
                    },
                    mks_data,
                    cue.timestamp_ms,
                );
            }
            let prefix_slice = mks_data.get(cue.header_strip_range.clone())?;
            let total_len = prefix_slice.len().checked_add(payload.len())?;
            if total_len > MAX_BLOCK_PAYLOAD_SIZE {
                return None;
            }
            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(prefix_slice);
            out.extend_from_slice(payload);
            super::parse_subtitle_data(super::SubtitlePacketData::Owned(out), &[], cue.timestamp_ms)
        }
    }
}

fn select_trailing_complete_spu(
    inflated: &[u8],
    ranges: &[Range<usize>],
    timestamp_ms: u32,
) -> Option<super::SubtitlePacket> {
    let mut fallback = None;
    for range in ranges.iter().rev() {
        let sub_pkt = super::parse_subtitle_data(
            super::SubtitlePacketData::Owned(inflated[range.clone()].to_vec()),
            &[],
            timestamp_ms,
        );
        if let Some(pkt) = sub_pkt {
            if pkt.width > 0 && pkt.height > 0 {
                return Some(pkt);
            }
            if fallback.is_none() {
                fallback = Some(pkt);
            }
        }
    }
    fallback
}

pub fn extract_vobsub_from_mks(data: &[u8]) -> Result<ExtractedVobSub, String> {
    let segment = find_segment(data)?;
    let mut timescale_ns = 1_000_000u64;
    let mut selected_track: Option<ParsedTrack> = None;
    let mut raw_cues = RawMksCues::default();
    let mut deferred_clusters: Vec<(Range<usize>, bool)> = Vec::new();

    let mut pos = segment.data_start;
    while pos < segment.data_end {
        if segment.is_unknown_size
            && let Some((next_id, _)) = read_element_id(&data[..segment.data_end], pos)
            && matches!(next_id, EBML_ID_HEADER | EBML_ID_SEGMENT)
        {
            break;
        }
        let (id, data_start, data_end, is_unknown_size) =
            next_element(data, pos, segment.data_end)?;
        match id {
            EBML_ID_SEGMENT_INFO => {
                parse_segment_info(data, data_start, data_end, &mut timescale_ns)?;
                pos = data_end;
            }
            EBML_ID_TRACKS if selected_track.is_none() => {
                selected_track = parse_tracks_first_vobsub(data, data_start, data_end)?;
                pos = data_end;
            }
            EBML_ID_CLUSTER => {
                if let Some(track) = selected_track.as_ref() {
                    pos = index_cluster(
                        data,
                        data_start,
                        data_end,
                        is_unknown_size,
                        track,
                        &mut raw_cues,
                    )?;
                } else {
                    let cluster_end = if is_unknown_size {
                        find_unknown_cluster_end(data, data_start, data_end)?
                    } else {
                        data_end
                    };
                    deferred_clusters.push((data_start..cluster_end, false));
                    pos = cluster_end;
                }
            }
            _ => {
                pos = data_end;
            }
        }
    }

    let selected_track = selected_track
        .ok_or_else(|| "No S_VOBSUB track found in Matroska subtitle container".to_string())?;

    let codec_private = selected_track
        .codec_private
        .clone()
        .ok_or_else(|| "Selected S_VOBSUB track is missing CodecPrivate metadata".to_string())?;
    if codec_private.is_empty() {
        return Err("Selected S_VOBSUB track is missing CodecPrivate metadata".to_string());
    }

    let idx_header = normalize_idx_header(&data[codec_private]);
    if idx_header.trim().is_empty() {
        return Err(
            "Selected S_VOBSUB track has an empty or invalid CodecPrivate header".to_string(),
        );
    }

    for (cluster, is_unknown) in deferred_clusters {
        index_cluster(
            data,
            cluster.start,
            cluster.end,
            is_unknown,
            &selected_track,
            &mut raw_cues,
        )?;
    }

    if raw_cues.cues.is_empty() {
        return Err("Selected S_VOBSUB track contained no subtitle blocks".to_string());
    }

    let mut frames = TrackFrames::default();
    frames.frames.reserve(raw_cues.cues.len());
    for raw in raw_cues.cues {
        let timestamp_ms = timestamp_to_ms(raw.timestamp_ticks, timescale_ns)?;
        let decoded = decode_raw_cue_payload(&raw, data, &selected_track.compression)?;
        let ranges = split_vobsub_packets(decoded.as_slice(data))?;
        if ranges.len() == 1 {
            let range = &ranges[0];
            let payload = match decoded {
                TrackPayload::BorrowedRange(base) => {
                    TrackPayload::BorrowedRange(base.start + range.start..base.start + range.end)
                }
                TrackPayload::Owned(bytes) => {
                    if range.start == 0 && range.end == bytes.len() {
                        TrackPayload::Owned(bytes)
                    } else {
                        TrackPayload::Owned(bytes[range.clone()].to_vec())
                    }
                }
            };
            frames.push(TrackFrame {
                timestamp_ms,
                payload,
            })?;
        } else {
            for range in ranges {
                let payload = match &decoded {
                    TrackPayload::BorrowedRange(base) => TrackPayload::BorrowedRange(
                        base.start + range.start..base.start + range.end,
                    ),
                    TrackPayload::Owned(bytes) => TrackPayload::Owned(bytes[range].to_vec()),
                };
                frames.push(TrackFrame {
                    timestamp_ms,
                    payload,
                })?;
            }
        }
    }

    frames.frames.sort_by_key(|frame| frame.timestamp_ms);

    const PS_PES_OVERHEAD_PER_FRAME: usize = 29;
    let estimated_sub = frames
        .payload_bytes
        .saturating_add(
            frames
                .frames
                .len()
                .saturating_mul(PS_PES_OVERHEAD_PER_FRAME),
        )
        .min(MAX_EXTRACTED_SUB_SIZE);
    let mut sub_data = Vec::with_capacity(estimated_sub);
    let mut idx_content =
        String::with_capacity(idx_header.len() + frames.frames.len().saturating_mul(44));
    idx_content.push_str(&idx_header);

    for frame in &frames.frames {
        if sub_data.len() >= MAX_EXTRACTED_SUB_SIZE {
            return Err("Extracted VobSub output exceeds supported size limit".to_string());
        }
        let file_position = sub_data.len() as u64;
        append_ps_pes_packet(
            &mut sub_data,
            frame.timestamp_ms,
            0x20,
            frame.payload.as_slice(data),
        )?;
        if sub_data.len() > MAX_EXTRACTED_SUB_SIZE {
            return Err("Extracted VobSub output exceeds supported size limit".to_string());
        }
        let _ = writeln!(
            idx_content,
            "timestamp: {}, filepos: {:08X}",
            format_timestamp(frame.timestamp_ms),
            file_position
        );
    }

    Ok(ExtractedVobSub {
        idx_content,
        sub_data,
        language: selected_track.language.filter(|value| !value.is_empty()),
        track_id: Some(
            selected_track
                .name
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| selected_track.track_num.to_string()),
        ),
    })
}

fn find_segment(data: &[u8]) -> Result<SegmentBounds, String> {
    let mut pos = 0usize;

    while pos < data.len() {
        let (id, id_len) =
            read_element_id(data, pos).ok_or_else(|| "Invalid EBML element ID".to_string())?;
        let size_pos = pos + id_len;
        let (size, size_len) = read_size_vint(data, size_pos)
            .ok_or_else(|| "Invalid EBML element size".to_string())?;
        let data_start = size_pos + size_len;
        let data_end = match size {
            Some(size) => usize::try_from(size)
                .ok()
                .and_then(|size| data_start.checked_add(size))
                .filter(|end| *end <= data.len())
                .ok_or_else(|| "Truncated Matroska element payload".to_string())?,
            None => data.len(),
        };

        if id == EBML_ID_SEGMENT {
            return Ok(SegmentBounds {
                data_start,
                data_end,
                is_unknown_size: size.is_none(),
            });
        }

        pos = data_end;
    }

    Err("Matroska Segment element not found".to_string())
}

fn find_unknown_cluster_end(data: &[u8], start: usize, end: usize) -> Result<usize, String> {
    let mut pos = start;
    while pos < end {
        if let Some((next_id, _)) = read_element_id(&data[..end], pos)
            && is_segment_or_top_level_id(next_id)
        {
            break;
        }
        let (_, _, data_end, _) = next_element(data, pos, end)?;
        pos = data_end;
    }
    Ok(pos)
}

fn parse_segment_info(
    data: &[u8],
    start: usize,
    end: usize,
    timescale_ns: &mut u64,
) -> Result<(), String> {
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        if id == EBML_ID_TIMECODE_SCALE {
            *timescale_ns = read_uint(data, data_start, data_end)?;
        }
        pos = data_end;
    }

    Ok(())
}

fn parse_tracks_first_vobsub(
    data: &[u8],
    start: usize,
    end: usize,
) -> Result<Option<ParsedTrack>, String> {
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        if id == EBML_ID_TRACK_ENTRY {
            let track = parse_track_entry(data, data_start, data_end)?;
            if track.codec_id == "S_VOBSUB" {
                return Ok(Some(track));
            }
        }
        pos = data_end;
    }

    Ok(None)
}

fn parse_track_entry(data: &[u8], start: usize, end: usize) -> Result<ParsedTrack, String> {
    let mut track = ParsedTrack::default();
    let mut track_type = 0u64;
    let mut language: Option<String> = None;
    let mut language_ietf: Option<String> = None;
    let mut content_encodings_range: Option<Range<usize>> = None;
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;

        match id {
            EBML_ID_TRACK_NUMBER => track.track_num = read_uint(data, data_start, data_end)?,
            EBML_ID_TRACK_TYPE => track_type = read_uint(data, data_start, data_end)?,
            EBML_ID_CODEC_ID => track.codec_id = read_string(data, data_start, data_end),
            EBML_ID_CODEC_PRIVATE => {
                track.codec_private = Some(data_start..data_end);
            }
            EBML_ID_LANGUAGE => language = Some(read_string(data, data_start, data_end)),
            EBML_ID_LANGUAGE_IETF => language_ietf = Some(read_string(data, data_start, data_end)),
            EBML_ID_NAME => track.name = Some(read_string(data, data_start, data_end)),
            EBML_ID_CONTENT_ENCODINGS => {
                content_encodings_range = Some(data_start..data_end);
            }
            _ => {}
        }

        pos = data_end;
    }

    // Per Matroska RFC 9559 Section 5.1.4.1.24, LanguageBCP47/LanguageIETF
    // supersedes legacy Language regardless of element order.
    track.language = language_ietf.or(language);

    if track_type != MATROSKA_SUBTITLE_TRACK_TYPE
        || track.track_num == 0
        || track.codec_id != "S_VOBSUB"
    {
        return Ok(ParsedTrack::default());
    }

    if let Some(cp) = track.codec_private.as_ref()
        && cp.len() > MAX_CODEC_PRIVATE_SIZE
    {
        return Err("Matroska CodecPrivate exceeds supported size limit".to_string());
    }
    if let Some(range) = content_encodings_range {
        track.compression = parse_content_encodings(data, range.start, range.end)?;
    }

    Ok(track)
}

fn index_cluster(
    data: &[u8],
    start: usize,
    end: usize,
    unknown_size: bool,
    selected_track: &ParsedTrack,
    cues: &mut RawMksCues,
) -> Result<usize, String> {
    let mut cluster_timestamp = 0u64;
    let mut pos = start;

    while pos < end {
        if unknown_size
            && let Some((next_id, _)) = read_element_id(&data[..end], pos)
            && is_segment_or_top_level_id(next_id)
        {
            break;
        }
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;

        match id {
            EBML_ID_CLUSTER_TIMESTAMP => {
                cluster_timestamp = read_uint(data, data_start, data_end)?;
            }
            EBML_ID_SIMPLE_BLOCK => {
                index_block(
                    data,
                    data_start,
                    data_end,
                    selected_track,
                    cluster_timestamp,
                    None,
                    cues,
                )?;
            }
            EBML_ID_BLOCK_GROUP => {
                index_block_group(
                    data,
                    data_start,
                    data_end,
                    selected_track,
                    cluster_timestamp,
                    cues,
                )?;
            }
            _ => {}
        }

        pos = data_end;
    }

    Ok(pos)
}

fn index_block_group(
    data: &[u8],
    start: usize,
    end: usize,
    selected_track: &ParsedTrack,
    cluster_timestamp: u64,
    cues: &mut RawMksCues,
) -> Result<(), String> {
    let mut block_range: Option<Range<usize>> = None;
    let mut block_duration_ticks: Option<u64> = None;
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        match id {
            EBML_ID_BLOCK => {
                block_range = Some(data_start..data_end);
            }
            EBML_ID_BLOCK_DURATION => {
                block_duration_ticks = Some(read_uint(data, data_start, data_end)?);
            }
            _ => {}
        }
        pos = data_end;
    }

    if let Some(range) = block_range {
        index_block(
            data,
            range.start,
            range.end,
            selected_track,
            cluster_timestamp,
            block_duration_ticks,
            cues,
        )?;
    }

    Ok(())
}

fn index_block(
    source_data: &[u8],
    start: usize,
    end: usize,
    selected_track: &ParsedTrack,
    cluster_timestamp: u64,
    duration_ticks: Option<u64>,
    cues: &mut RawMksCues,
) -> Result<(), String> {
    let data = &source_data[start..end];
    let (track_num, track_num_len) =
        read_vint(data, 0).ok_or_else(|| "Invalid Matroska block track number".to_string())?;

    if track_num != selected_track.track_num {
        return Ok(());
    }

    if data.len() < track_num_len + 3 {
        return Err("Truncated Matroska block header".to_string());
    }

    let relative_timestamp =
        i16::from_be_bytes([data[track_num_len], data[track_num_len + 1]]) as i128;
    let flags = data[track_num_len + 2];
    if (flags & 0x06) != 0 {
        return Err("Laced Matroska VobSub blocks are not supported".to_string());
    }

    let payload_start = start + track_num_len + 3;
    let payload_end = end;
    let payload = &data[track_num_len + 3..];
    if payload.is_empty() {
        return Ok(());
    }
    if payload.len() > MAX_BLOCK_PAYLOAD_SIZE {
        return Err("Matroska subtitle block exceeds supported size limit".to_string());
    }

    let absolute_ticks = (cluster_timestamp as i128) + relative_timestamp;
    if absolute_ticks < 0 {
        return Err("Matroska subtitle block timestamp underflowed before zero".to_string());
    }
    let timestamp_ticks = u64::try_from(absolute_ticks)
        .map_err(|_| "Matroska subtitle timestamp overflowed".to_string())?;

    match &selected_track.compression {
        TrackCompression::Zlib => {
            cues.push(RawMksCue {
                timestamp_ticks,
                duration_ticks,
                range: payload_start..payload_end,
                header_strip_range: 0..0,
            })?;
        }
        TrackCompression::None => {
            if payload.len() >= 4 {
                let packet_size = u16::from_be_bytes([payload[0], payload[1]]) as usize;
                let dcsq_offset = u16::from_be_bytes([payload[2], payload[3]]) as usize;
                if packet_size == payload.len() && (4..=packet_size).contains(&dcsq_offset) {
                    cues.push(RawMksCue {
                        timestamp_ticks,
                        duration_ticks,
                        range: payload_start..payload_end,
                        header_strip_range: 0..0,
                    })?;
                    return Ok(());
                }
            }
            for range in split_vobsub_packets(payload)? {
                cues.push(RawMksCue {
                    timestamp_ticks,
                    duration_ticks,
                    range: payload_start + range.start..payload_start + range.end,
                    header_strip_range: 0..0,
                })?;
            }
        }
        TrackCompression::HeaderStrip(prefix) => {
            let prefix_slice = &source_data[prefix.clone()];
            let prefix_len = prefix_slice.len();
            let total_len = prefix_len.saturating_add(payload.len());
            if total_len > MAX_BLOCK_PAYLOAD_SIZE {
                return Err(
                    "Header-stripped Matroska subtitle block exceeds supported size limit"
                        .to_string(),
                );
            }
            if total_len < 4 {
                return Err(
                    "Matroska subtitle block is too short to contain a VobSub packet".to_string(),
                );
            }
            let byte_at = |i: usize| -> u8 {
                if i < prefix_len {
                    prefix_slice[i]
                } else {
                    payload[i - prefix_len]
                }
            };
            let first_size = u16::from_be_bytes([byte_at(0), byte_at(1)]) as usize;
            let first_dcsq = u16::from_be_bytes([byte_at(2), byte_at(3)]) as usize;
            if first_size == total_len && (4..=first_size).contains(&first_dcsq) {
                cues.push(RawMksCue {
                    timestamp_ticks,
                    duration_ticks,
                    range: payload_start..payload_end,
                    header_strip_range: prefix.clone(),
                })?;
                return Ok(());
            }
            let mut combined = Vec::with_capacity(total_len);
            combined.extend_from_slice(prefix_slice);
            combined.extend_from_slice(payload);
            let ranges = split_vobsub_packets(&combined)?;
            for range in ranges {
                let hs_start = range.start.min(prefix_len);
                let hs_end = range.end.min(prefix_len);
                let header_strip_range = if hs_start < hs_end {
                    prefix.start + hs_start..prefix.start + hs_end
                } else {
                    0..0
                };
                let sub_start = payload_start + range.start.saturating_sub(prefix_len);
                let sub_end = payload_start + range.end.saturating_sub(prefix_len);
                cues.push(RawMksCue {
                    timestamp_ticks,
                    duration_ticks,
                    range: sub_start..sub_end,
                    header_strip_range,
                })?;
            }
        }
    }

    Ok(())
}

fn parse_content_encodings(
    data: &[u8],
    start: usize,
    end: usize,
) -> Result<TrackCompression, String> {
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        if id == EBML_ID_CONTENT_ENCODING {
            let compression = parse_content_encoding(data, data_start, data_end)?;
            if !matches!(compression, TrackCompression::None) {
                return Ok(compression);
            }
        }
        pos = data_end;
    }

    Ok(TrackCompression::None)
}

fn parse_content_encoding(
    data: &[u8],
    start: usize,
    end: usize,
) -> Result<TrackCompression, String> {
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        if id == EBML_ID_CONTENT_COMPRESSION {
            return parse_content_compression(data, data_start, data_end);
        }
        pos = data_end;
    }

    Ok(TrackCompression::None)
}

fn parse_content_compression(
    data: &[u8],
    start: usize,
    end: usize,
) -> Result<TrackCompression, String> {
    if start == end {
        return Ok(TrackCompression::Zlib);
    }

    let mut algo = 0u64;
    let mut settings = None;
    let mut pos = start;

    while pos < end {
        let (id, data_start, data_end, _) = next_element(data, pos, end)?;
        match id {
            EBML_ID_CONTENT_COMP_ALGO => algo = read_uint(data, data_start, data_end)?,
            EBML_ID_CONTENT_COMP_SETTINGS => {
                let settings_len = data_end - data_start;
                if settings_len > MAX_CONTENT_COMP_SETTINGS_SIZE {
                    return Err(
                        "Matroska content compression settings exceed supported size limit"
                            .to_string(),
                    );
                }
                settings = Some(data_start..data_end);
            }
            _ => {}
        }
        pos = data_end;
    }

    match algo {
        0 => Ok(TrackCompression::Zlib),
        3 => Ok(TrackCompression::HeaderStrip(settings.unwrap_or(0..0))),
        other => Err(format!(
            "Unsupported Matroska content compression algorithm: {other}"
        )),
    }
}

fn decode_raw_cue_payload(
    raw: &RawMksCue,
    source_data: &[u8],
    compression: &TrackCompression,
) -> Result<TrackPayload, String> {
    let decoded = match compression {
        TrackCompression::None => TrackPayload::BorrowedRange(raw.range.clone()),
        TrackCompression::Zlib => {
            let payload = &source_data[raw.range.clone()];
            decompress_to_vec_zlib_with_limit(payload, MAX_BLOCK_PAYLOAD_SIZE)
                .map_err(|error| match error.status {
                    TINFLStatus::HasMoreOutput => {
                        "Inflated Matroska subtitle block exceeds supported size limit".to_string()
                    }
                    TINFLStatus::Adler32Mismatch => {
                        "Matroska subtitle block failed checksum verification".to_string()
                    }
                    _ => "Failed to inflate zlib-compressed Matroska subtitle block".to_string(),
                })
                .map(TrackPayload::Owned)?
        }
        TrackCompression::HeaderStrip(_) => {
            if raw.header_strip_range.is_empty() {
                TrackPayload::BorrowedRange(raw.range.clone())
            } else if raw.range.is_empty() {
                TrackPayload::BorrowedRange(raw.header_strip_range.clone())
            } else {
                let prefix_slice = &source_data[raw.header_strip_range.clone()];
                let payload = &source_data[raw.range.clone()];
                if prefix_slice.len().saturating_add(payload.len()) > MAX_BLOCK_PAYLOAD_SIZE {
                    return Err(
                        "Header-stripped Matroska subtitle block exceeds supported size limit"
                            .to_string(),
                    );
                }
                let mut out = Vec::with_capacity(prefix_slice.len() + payload.len());
                out.extend_from_slice(prefix_slice);
                out.extend_from_slice(payload);
                TrackPayload::Owned(out)
            }
        }
    };

    Ok(decoded)
}

fn normalize_idx_header(codec_private: &[u8]) -> String {
    let mut header = String::new();
    let text = String::from_utf8_lossy(codec_private)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    for line in text.lines() {
        let trimmed = line.trim_matches(char::from(0)).trim();
        if trimmed.is_empty() || trimmed.starts_with("timestamp:") {
            continue;
        }
        header.push_str(trimmed);
        header.push('\n');
    }

    header
}

fn append_ps_pes_packet(
    out: &mut Vec<u8>,
    timestamp_ms: u32,
    sub_stream_id: u8,
    payload: &[u8],
) -> Result<(), String> {
    if out.len() >= MAX_EXTRACTED_SUB_SIZE {
        return Err("Extracted VobSub output exceeds supported size limit".to_string());
    }

    let pes_length = payload
        .len()
        .checked_add(9)
        .ok_or_else(|| "VobSub PES payload length overflowed".to_string())?;
    if pes_length > u16::MAX as usize {
        return Err("VobSub payload exceeds maximum PES packet length".to_string());
    }

    let packet_size = MPEG_PACK_HEADER
        .len()
        .checked_add(6)
        .and_then(|size| size.checked_add(pes_length))
        .ok_or_else(|| "VobSub PES packet size overflowed".to_string())?;
    if out.len().saturating_add(packet_size) > MAX_EXTRACTED_SUB_SIZE {
        return Err("Extracted VobSub output exceeds supported size limit".to_string());
    }

    out.extend_from_slice(&MPEG_PACK_HEADER);
    out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBD]);
    out.extend_from_slice(&(pes_length as u16).to_be_bytes());
    out.extend_from_slice(&[0x80, 0x80, 0x05]);
    out.extend_from_slice(&encode_pts(timestamp_ms as u64 * 90));
    out.push(sub_stream_id);
    out.extend_from_slice(payload);
    Ok(())
}

fn encode_pts(pts: u64) -> [u8; 5] {
    let pts = pts & 0x1FFF_FFFFF;
    [
        (((pts >> 30) as u8 & 0x07) << 1) | 0x21,
        ((pts >> 22) & 0xFF) as u8,
        ((((pts >> 15) & 0x7F) as u8) << 1) | 0x01,
        ((pts >> 7) & 0xFF) as u8,
        (((pts & 0x7F) as u8) << 1) | 0x01,
    ]
}

fn timestamp_to_ms(timestamp_ticks: u64, timescale_ns: u64) -> Result<u32, String> {
    let value = (timestamp_ticks as u128)
        .checked_mul(timescale_ns as u128)
        .ok_or_else(|| "Matroska subtitle timestamp overflowed".to_string())?
        / 1_000_000u128;
    Ok(value.min(u32::MAX as u128) as u32)
}

fn format_timestamp(timestamp_ms: u32) -> String {
    let hours = timestamp_ms / 3_600_000;
    let minutes = (timestamp_ms % 3_600_000) / 60_000;
    let seconds = (timestamp_ms % 60_000) / 1_000;
    let millis = timestamp_ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}:{millis:03}")
}

fn split_vobsub_packets(payload: &[u8]) -> Result<Vec<Range<usize>>, String> {
    if payload.len() < 4 {
        return Err("Matroska subtitle block is too short to contain a VobSub packet".to_string());
    }
    let mut packets = Vec::new();
    let mut offset = 0usize;
    while offset < payload.len() {
        let rest = &payload[offset..];
        if rest.len() < 4 {
            return Err(
                "Matroska subtitle block size does not match declared VobSub packet length"
                    .to_string(),
            );
        }
        let packet_size = u16::from_be_bytes([rest[0], rest[1]]) as usize;
        let dcsq_offset = u16::from_be_bytes([rest[2], rest[3]]) as usize;
        if !(4..=MAX_BLOCK_PAYLOAD_SIZE).contains(&packet_size) {
            return Err(
                "Matroska subtitle block declares an invalid VobSub packet size".to_string(),
            );
        }
        if packet_size > rest.len() {
            return Err(
                "Matroska subtitle block size does not match declared VobSub packet length"
                    .to_string(),
            );
        }
        if dcsq_offset < 4 || dcsq_offset > packet_size {
            return Err(
                "Matroska subtitle block declares an invalid VobSub control offset".to_string(),
            );
        }
        packets.push(offset..offset + packet_size);
        offset += packet_size;
    }
    Ok(packets)
}

fn next_element(
    data: &[u8],
    pos: usize,
    limit: usize,
) -> Result<(u32, usize, usize, bool), String> {
    let bounded = &data[..limit];
    let (id, id_len) =
        read_element_id(bounded, pos).ok_or_else(|| "Invalid EBML element ID".to_string())?;
    let size_pos = pos + id_len;
    let (size, size_len) =
        read_size_vint(bounded, size_pos).ok_or_else(|| "Invalid EBML element size".to_string())?;
    let data_start = size_pos + size_len;
    let (data_end, is_unknown_size) = match size {
        Some(size) => (
            usize::try_from(size)
                .ok()
                .and_then(|size| data_start.checked_add(size))
                .filter(|end| *end <= limit)
                .ok_or_else(|| "Truncated Matroska element payload".to_string())?,
            false,
        ),
        None => (limit, true),
    };
    Ok((id, data_start, data_end, is_unknown_size))
}

fn read_uint(data: &[u8], start: usize, end: usize) -> Result<u64, String> {
    let size = end.saturating_sub(start);
    if size > 8 {
        return Err("Unsupported EBML integer size".to_string());
    }

    let mut value = 0u64;
    for &byte in &data[start..end] {
        value = (value << 8) | byte as u64;
    }
    Ok(value)
}

fn read_string(data: &[u8], start: usize, end: usize) -> String {
    String::from_utf8_lossy(&data[start..end])
        .trim_matches(char::from(0))
        .trim()
        .to_string()
}

fn read_element_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    let width = vint_width(first)?;
    if width > 4 || pos + width > data.len() {
        return None;
    }

    let mut value = first as u32;
    for &byte in &data[pos + 1..pos + width] {
        value = (value << 8) | byte as u32;
    }

    Some((value, width))
}

fn read_size_vint(data: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let (value, width) = read_vint(data, pos)?;
    let unknown_value = if width == 8 {
        u64::MAX >> 8
    } else {
        (1u64 << (width * 7)) - 1
    };

    if value == unknown_value {
        Some((None, width))
    } else {
        Some((Some(value), width))
    }
}

fn read_vint(data: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *data.get(pos)?;
    let width = vint_width(first)?;
    if pos + width > data.len() {
        return None;
    }

    let mask = if width == 8 {
        0
    } else {
        (1u8 << (8 - width)) - 1
    };
    let mut value = (first & mask) as u64;
    for &byte in &data[pos + 1..pos + width] {
        value = (value << 8) | byte as u64;
    }

    Some((value, width))
}

fn vint_width(first: u8) -> Option<usize> {
    if first & 0x80 != 0 {
        Some(1)
    } else if first & 0x40 != 0 {
        Some(2)
    } else if first & 0x20 != 0 {
        Some(3)
    } else if first & 0x10 != 0 {
        Some(4)
    } else if first & 0x08 != 0 {
        Some(5)
    } else if first & 0x04 != 0 {
        Some(6)
    } else if first & 0x02 != 0 {
        Some(7)
    } else if first & 0x01 != 0 {
        Some(8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vobsub::{VobSubParser, parse_idx, parse_subtitle_packet};
    use memchr::memchr;
    use miniz_oxide::deflate::compress_to_vec_zlib;

    #[test]
    fn track_frames_reject_payloads_beyond_output_cap() {
        let mut frames = TrackFrames::default();
        let frame = TrackFrame {
            timestamp_ms: 0,
            payload: TrackPayload::BorrowedRange(0..65_000),
        };
        let fits = MAX_EXTRACTED_SUB_SIZE / 65_000;
        for _ in 0..fits {
            frames.push(frame.clone()).expect("within budget");
        }

        assert!(frames.push(frame).is_err());
        assert_eq!(frames.frames.len(), fits);
    }

    #[test]
    fn splits_concatenated_spu_packets_in_one_block() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let mut payload = vec![0x00, 0x0A, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x02, 0xFF];
        payload.extend_from_slice(&extract_first_spu_payload(sub_data));
        let mks = build_test_mks(&idx_header, &payload, 1_000, "eng", 1);

        let mut parser = VobSubParser::new();
        parser
            .load_from_mks(&mks)
            .expect("expected concatenated SPU block to load");

        assert_eq!(parser.count(), 2);
        assert_eq!(parser.get_cue_start_time(1), 1000.0);
        assert_eq!(parser.find_index_at_timestamp(1_500.0), 1);

        let frame = parser
            .render_at_index(1)
            .expect("expected visible SPU to decode");
        assert!(frame.width() > 0);
        assert!(frame.height() > 0);
    }

    #[test]
    fn extracts_embedded_vobsub_track_from_mks() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let payload = extract_first_spu_payload(sub_data);
        let mks = build_test_mks(&idx_header, &payload, 1_000, "eng", 1);

        let extracted = extract_vobsub_from_mks(&mks).expect("expected embedded VobSub track");
        let idx = parse_idx(&extracted.idx_content);

        assert_eq!(idx.timestamps.len(), 1);
        assert_eq!(idx.timestamps[0].timestamp_ms, 1_000);
        assert_eq!(extracted.language.as_deref(), Some("eng"));
        assert_eq!(extracted.track_id.as_deref(), Some("1"));

        let packet = parse_subtitle_packet(
            &extracted.sub_data,
            idx.timestamps[0].file_position as usize,
            &idx.palette,
        )
        .expect("expected extracted .sub packet to parse");

        assert!(packet.0.width > 0);
        assert!(packet.0.height > 0);
    }

    #[test]
    fn loads_mks_via_vobsub_parser() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let payload = extract_first_spu_payload(sub_data);
        let mks = build_test_mks(&idx_header, &payload, 2_500, "eng", 1);

        let mut parser = VobSubParser::new();
        parser
            .load_from_mks(&mks)
            .expect("expected MKS parsing to succeed");

        assert_eq!(parser.count(), 1);
        assert_eq!(parser.language(), "eng");
        assert_eq!(parser.track_id(), "1");
        assert!(parser.has_idx_metadata());
        assert_eq!(parser.get_cue_start_time(0), 2500.0);

        let frame = parser
            .render_at_index(0)
            .expect("expected decoded VobSub frame");
        assert!(frame.width() > 0);
        assert!(frame.height() > 0);
    }

    #[test]
    fn parses_real_mks_fixture() {
        let mks_data = include_bytes!("../testfiles/vobsub.mks");

        let extracted =
            extract_vobsub_from_mks(mks_data).expect("expected real MKS fixture to extract");
        let idx = parse_idx(&extracted.idx_content);

        assert!(!idx.timestamps.is_empty());
        assert!(!extracted.sub_data.is_empty());
        assert!(idx.metadata.width > 0);
        assert!(idx.metadata.height > 0);

        let first_packet = parse_subtitle_packet(
            &extracted.sub_data,
            idx.timestamps[0].file_position as usize,
            &idx.palette,
        )
        .expect("expected first extracted packet from real fixture to parse");

        assert!(first_packet.0.width > 0);
        assert!(first_packet.0.height > 0);

        let mut parser = VobSubParser::new();
        parser
            .load_from_mks(mks_data)
            .expect("expected real MKS fixture to load through VobSubParser");

        assert_eq!(parser.count(), idx.timestamps.len());
        assert_eq!(
            parser.get_cue_start_time(0),
            idx.timestamps[0].timestamp_ms as f64
        );

        let frame = parser
            .render_at_index(0)
            .expect("expected first cue from real MKS fixture to render");
        assert!(frame.width() > 0);
        assert!(frame.height() > 0);
    }

    #[test]
    fn lazy_mks_matches_eager_extract_across_all_294_real_cues() {
        let mks_data = include_bytes!("../testfiles/vobsub.mks");
        let extracted = extract_vobsub_from_mks(mks_data).expect("eager extract");

        let mut eager_parser = VobSubParser::new();
        eager_parser.load_from_data(&extracted.idx_content, extracted.sub_data);

        let mut lazy_parser = VobSubParser::new();
        lazy_parser
            .load_from_mks(mks_data)
            .expect("lazy load_from_mks");

        assert_eq!(lazy_parser.count(), eager_parser.count());
        assert_eq!(lazy_parser.screen_width(), eager_parser.screen_width());
        assert_eq!(lazy_parser.screen_height(), eager_parser.screen_height());
        assert!(lazy_parser.has_sub_data());
        assert_eq!(lazy_parser.get_timestamps(), eager_parser.get_timestamps());

        let lazy_ends = lazy_parser.get_cue_end_times();
        let eager_ends = eager_parser.get_cue_end_times();
        assert_eq!(lazy_ends.len(), eager_ends.len());
        for i in 0..lazy_ends.len() {
            // BlockDuration in mkvmerge rounds delay*1024/90 vs floor truncation (+/-1ms).
            assert!(
                (lazy_ends[i] - eager_ends[i]).abs() <= 1.0,
                "cue {i} end time mismatch: lazy={} vs eager={}",
                lazy_ends[i],
                eager_ends[i]
            );
            assert_eq!(lazy_ends[i], lazy_parser.get_cue_end_time(i));
            assert_eq!(eager_ends[i], eager_parser.get_cue_end_time(i));
        }

        for i in 0..lazy_parser.count() {
            let lf = lazy_parser.render_at_index(i).expect("lazy render");
            let ef = eager_parser.render_at_index(i).expect("eager render");
            assert_eq!(
                (
                    lf.screen_width,
                    lf.screen_height,
                    lf.x,
                    lf.y,
                    lf.width,
                    lf.height
                ),
                (
                    ef.screen_width,
                    ef.screen_height,
                    ef.x,
                    ef.y,
                    ef.width,
                    ef.height
                ),
                "geometry mismatch at cue {i}"
            );
            assert_eq!(lf.rgba, ef.rgba, "RGBA mismatch at cue {i}");
        }
    }

    #[test]
    fn lazy_mks_supports_zlib_uncompressed_header_strip_multitrack_and_missing_duration() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let ref_mks = build_test_mks(&idx_header, &spu, 1_500, "eng", 1);
        let mut ref_parser = VobSubParser::new();
        let ref_ext = extract_vobsub_from_mks(&ref_mks).unwrap();
        ref_parser.load_from_data(&ref_ext.idx_content, ref_ext.sub_data);
        let ref_frame = ref_parser.render_at_index(0).unwrap();
        let ref_end = ref_parser.get_cue_end_time(0);

        let zlib_payload = compress_to_vec_zlib(&spu, 6);
        let mks_zlib = build_test_mks_with_compression(
            &idx_header,
            &zlib_payload,
            TrackCompression::Zlib,
            1_500,
            "eng",
            1,
        );
        let mut p_zlib = VobSubParser::new();
        p_zlib.load_from_mks(&mks_zlib).expect("zlib mks");
        assert_eq!(p_zlib.get_cue_end_times(), vec![ref_end]);
        assert_eq!(p_zlib.render_at_index(0).unwrap().rgba, ref_frame.rgba);

        let mut concat = vec![0x00, 0x0A, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x02, 0xFF];
        concat.extend_from_slice(&spu);
        let concat_zlib = compress_to_vec_zlib(&concat, 6);
        let mks_concat_zlib = build_test_mks_with_compression(
            &idx_header,
            &concat_zlib,
            TrackCompression::Zlib,
            1_500,
            "eng",
            1,
        );
        let mut p_cz = VobSubParser::new();
        p_cz.load_from_mks(&mks_concat_zlib)
            .expect("concat zlib mks");
        assert_eq!(p_cz.render_at_index(0).unwrap().rgba, ref_frame.rgba);

        let prefix = &spu[..2];
        let stripped = &spu[2..];
        let ebml_header = element(0x1A45_DFA3, &element(0x4286, &[0x01]));
        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );
        let track1 = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[1]),
                element(EBML_ID_TRACK_TYPE, &[1]),
                element(EBML_ID_CODEC_ID, b"V_MPEG4/ISO/AVC"),
            ]
            .concat(),
        );
        let comp_body = [
            element(EBML_ID_CONTENT_COMP_ALGO, &[3]),
            element(EBML_ID_CONTENT_COMP_SETTINGS, prefix),
        ]
        .concat();
        let track2 = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[2]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                element(EBML_ID_LANGUAGE, b"fra"),
                element(EBML_ID_NAME, b"French"),
                element(
                    EBML_ID_CONTENT_ENCODINGS,
                    &element(
                        EBML_ID_CONTENT_ENCODING,
                        &element(EBML_ID_CONTENT_COMPRESSION, &comp_body),
                    ),
                ),
            ]
            .concat(),
        );
        let tracks = element(EBML_ID_TRACKS, &[track1, track2].concat());
        let bg = [
            element(EBML_ID_BLOCK_DURATION, &encode_uint(2_345)),
            element(EBML_ID_BLOCK, &build_simple_block(2, 0, stripped)),
        ]
        .concat();
        let cluster = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_500)),
                element(
                    EBML_ID_SIMPLE_BLOCK,
                    &build_simple_block(1, 0, &[0xAA, 0xBB]),
                ),
                element(EBML_ID_BLOCK_GROUP, &bg),
            ]
            .concat(),
        );
        let mks_hs = [
            ebml_header,
            element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
        ]
        .concat();

        let mut p_hs = VobSubParser::new();
        p_hs.load_from_mks(&mks_hs).expect("header-strip mks");
        assert_eq!(p_hs.count(), 1);
        assert_eq!(p_hs.language(), "fra");
        assert_eq!(p_hs.track_id(), "French");
        assert_eq!(p_hs.get_cue_end_times(), vec![1_500.0 + 2_345.0]);
        assert_eq!(p_hs.render_at_index(0).unwrap().rgba, ref_frame.rgba);

        let ext_hs = extract_vobsub_from_mks(&mks_hs).expect("eager header-strip");
        let mut p_ext_hs = VobSubParser::new();
        p_ext_hs.load_from_data(&ext_hs.idx_content, ext_hs.sub_data);
        assert_eq!(p_ext_hs.render_at_index(0).unwrap().rgba, ref_frame.rgba);
    }

    #[test]
    fn unknown_size_segment_and_multiple_unknown_size_clusters_match_extract() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );
        let track_entry = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[1]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                element(EBML_ID_LANGUAGE, b"eng"),
            ]
            .concat(),
        );
        let tracks = element(EBML_ID_TRACKS, &track_entry);

        let unknown_vint = [0x01u8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let unknown_element = |id: u32, payload: &[u8]| -> Vec<u8> {
            let mut out = encode_element_id(id);
            out.extend_from_slice(&unknown_vint);
            out.extend_from_slice(payload);
            out
        };

        let c1 = unknown_element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 0, &spu)),
            ]
            .concat(),
        );
        let c2 = unknown_element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(5_000)),
                element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 0, &spu)),
            ]
            .concat(),
        );
        let trailing_cues = element(EBML_ID_CUES, &[0xBB, 0x80]);

        let seg_normal = unknown_element(
            EBML_ID_SEGMENT,
            &[
                info.clone(),
                tracks.clone(),
                c1.clone(),
                c2.clone(),
                trailing_cues.clone(),
            ]
            .concat(),
        );
        let mks_normal = [ebml_header.clone(), seg_normal].concat();

        let ext = extract_vobsub_from_mks(&mks_normal).expect("extract unknown-size MKS");
        let mut p_eager = VobSubParser::new();
        p_eager.load_from_data(&ext.idx_content, ext.sub_data);

        let mut p_lazy = VobSubParser::new();
        p_lazy
            .load_from_mks(&mks_normal)
            .expect("lazy unknown-size MKS");

        assert_eq!(p_lazy.count(), 2);
        assert_eq!(p_lazy.get_timestamps(), vec![1_000.0, 5_000.0]);
        assert_eq!(p_lazy.get_timestamps(), p_eager.get_timestamps());
        assert_eq!(p_lazy.get_cue_end_times(), p_eager.get_cue_end_times());
        for i in 0..2 {
            assert_eq!(
                p_lazy.render_at_index(i).unwrap().rgba,
                p_eager.render_at_index(i).unwrap().rgba
            );
        }

        let seg_deferred = unknown_element(
            EBML_ID_SEGMENT,
            &[c1, tracks, info, c2, trailing_cues].concat(),
        );
        let mks_deferred = [ebml_header, seg_deferred].concat();
        let mut p_def = VobSubParser::new();
        p_def
            .load_from_mks(&mks_deferred)
            .expect("lazy deferred unknown-size MKS");
        assert_eq!(p_def.count(), 2);
        assert_eq!(p_def.get_timestamps(), vec![1_000.0, 5_000.0]);
    }

    #[test]
    fn laced_blocks_xiph_fixed_and_ebml_rejected_consistently() {
        let idx_header = "size: 720x480\npalette: 000000, ffffff, 808080, 404040\n";
        let spu = extract_first_spu_payload(include_bytes!("../testfiles/vobsub.sub"));

        for flags in [0x02u8, 0x04, 0x06, 0x82, 0x84, 0x86] {
            let mut block = encode_track_number(1);
            block.extend_from_slice(&0i16.to_be_bytes());
            block.push(flags);
            block.extend_from_slice(&spu);

            let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
            let info = element(
                EBML_ID_SEGMENT_INFO,
                &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
            );
            let tracks = element(
                EBML_ID_TRACKS,
                &element(
                    EBML_ID_TRACK_ENTRY,
                    &[
                        element(EBML_ID_TRACK_NUMBER, &[1]),
                        element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                        element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                        element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                    ]
                    .concat(),
                ),
            );
            let cluster = element(
                EBML_ID_CLUSTER,
                &[
                    element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                    element(EBML_ID_SIMPLE_BLOCK, &block),
                ]
                .concat(),
            );
            let mks = [
                ebml_header,
                element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
            ]
            .concat();

            let err_extract =
                extract_vobsub_from_mks(&mks).expect_err("extract must reject lacing");
            let mut parser = VobSubParser::new();
            let err_lazy = parser
                .load_from_mks(&mks)
                .expect_err("lazy must reject lacing");
            assert_eq!(err_lazy, err_extract);
            assert!(err_lazy.contains("Laced"));
        }
    }

    #[test]
    fn non_1ms_timecode_scale_and_deferred_segment_info_match_extract() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        for (scale_ns, cluster_ticks, dur_ticks, expected_start_ms, expected_dur_ms) in [
            (500_000u64, 4_000u64, 3_000u64, 2_000.0, 1_500.0),
            (2_000_000u64, 1_500u64, 1_250u64, 3_000.0, 2_500.0),
        ] {
            let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
            let info = element(
                EBML_ID_SEGMENT_INFO,
                &element(EBML_ID_TIMECODE_SCALE, &encode_uint(scale_ns)),
            );
            let tracks = element(
                EBML_ID_TRACKS,
                &element(
                    EBML_ID_TRACK_ENTRY,
                    &[
                        element(EBML_ID_TRACK_NUMBER, &[1]),
                        element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                        element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                        element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                    ]
                    .concat(),
                ),
            );
            let bg = [
                element(EBML_ID_BLOCK, &build_simple_block(1, 0, &spu)),
                element(EBML_ID_BLOCK_DURATION, &encode_uint(dur_ticks)),
            ]
            .concat();
            let cluster = element(
                EBML_ID_CLUSTER,
                &[
                    element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(cluster_ticks)),
                    element(EBML_ID_BLOCK_GROUP, &bg),
                ]
                .concat(),
            );
            let mks = [
                ebml_header,
                element(EBML_ID_SEGMENT, &[tracks, cluster, info].concat()),
            ]
            .concat();

            let ext = extract_vobsub_from_mks(&mks).expect("extract non-1ms scale");
            let mut p_eager = VobSubParser::new();
            p_eager.load_from_data(&ext.idx_content, ext.sub_data);

            let mut p_lazy = VobSubParser::new();
            p_lazy.load_from_mks(&mks).expect("lazy non-1ms scale");

            assert_eq!(p_lazy.get_timestamps(), vec![expected_start_ms]);
            assert_eq!(p_lazy.get_timestamps(), p_eager.get_timestamps());
            assert_eq!(
                p_lazy.get_cue_end_times(),
                vec![expected_start_ms + expected_dur_ms]
            );
            assert_eq!(
                p_lazy.render_at_index(0).unwrap().rgba,
                p_eager.render_at_index(0).unwrap().rgba
            );
        }
    }

    #[test]
    fn negative_relative_block_timestamps_and_high_bit_cluster_ts_match_extract() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let build = |cluster_ts: u64, rels: &[i16]| -> Vec<u8> {
            let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
            let info = element(
                EBML_ID_SEGMENT_INFO,
                &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
            );
            let tracks = element(
                EBML_ID_TRACKS,
                &element(
                    EBML_ID_TRACK_ENTRY,
                    &[
                        element(EBML_ID_TRACK_NUMBER, &[1]),
                        element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                        element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                        element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                    ]
                    .concat(),
                ),
            );
            let mut cluster_body = element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(cluster_ts));
            for &rel in rels {
                cluster_body.extend_from_slice(&element(
                    EBML_ID_SIMPLE_BLOCK,
                    &build_simple_block(1, rel, &spu),
                ));
            }
            let cluster = element(EBML_ID_CLUSTER, &cluster_body);
            [
                ebml_header,
                element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
            ]
            .concat()
        };

        let mks_valid = build(2_000, &[250, -500]);
        let ext = extract_vobsub_from_mks(&mks_valid).expect("extract valid negative rel");
        let mut p_eager = VobSubParser::new();
        p_eager.load_from_data(&ext.idx_content, ext.sub_data);
        let mut p_lazy = VobSubParser::new();
        p_lazy
            .load_from_mks(&mks_valid)
            .expect("lazy valid negative rel");
        assert_eq!(p_lazy.get_timestamps(), vec![1_500.0, 2_250.0]);
        assert_eq!(p_lazy.get_timestamps(), p_eager.get_timestamps());

        let mks_underflow = build(100, &[-500]);
        let err_e = extract_vobsub_from_mks(&mks_underflow).expect_err("extract underflow");
        let mut p_u = VobSubParser::new();
        let err_l = p_u
            .load_from_mks(&mks_underflow)
            .expect_err("lazy underflow");
        assert_eq!(err_l, err_e);
        assert!(err_l.contains("underflowed"));

        let mks_high = build(1u64 << 63, &[-10]);
        let mut p_hi = VobSubParser::new();
        p_hi.load_from_mks(&mks_high)
            .expect("high-bit cluster ts must not wrap negative");
        assert_eq!(p_hi.count(), 1);
        assert_eq!(p_hi.get_cue_start_time(0), u32::MAX as f64);
    }

    #[test]
    fn block_duration_semantics_clamping_mismatch_and_fallback() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let ref_mks = build_test_mks(&idx_header, &spu, 1_000, "eng", 1);
        let ref_ext = extract_vobsub_from_mks(&ref_mks).unwrap();
        let mut ref_parser = VobSubParser::new();
        ref_parser.load_from_data(&ref_ext.idx_content, ref_ext.sub_data);
        let spu_dur_ms = (ref_parser.get_cue_end_time(0) - 1_000.0) as u64;
        assert!(spu_dur_ms > 500 && spu_dur_ms != 5000);

        let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );
        let tracks = element(
            EBML_ID_TRACKS,
            &element(
                EBML_ID_TRACK_ENTRY,
                &[
                    element(EBML_ID_TRACK_NUMBER, &[1]),
                    element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                    element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                    element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                ]
                .concat(),
            ),
        );

        let bg0 = element(
            EBML_ID_BLOCK_GROUP,
            &[
                element(EBML_ID_BLOCK, &build_simple_block(1, 0, &spu)),
                element(EBML_ID_BLOCK_DURATION, &encode_uint(10_000)),
            ]
            .concat(),
        );
        let bg1 = element(
            EBML_ID_BLOCK_GROUP,
            &[
                element(EBML_ID_BLOCK, &build_simple_block(1, 2_000, &spu)),
                element(EBML_ID_BLOCK_DURATION, &encode_uint(1_234)),
            ]
            .concat(),
        );
        let bg2 = element(
            EBML_ID_BLOCK_GROUP,
            &[
                element(EBML_ID_BLOCK, &build_simple_block(1, 7_000, &spu)),
                element(EBML_ID_BLOCK_DURATION, &encode_uint(0)),
            ]
            .concat(),
        );
        let sb3 = element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 14_000, &spu));
        let bg4 = element(
            EBML_ID_BLOCK_GROUP,
            &[
                element(EBML_ID_BLOCK, &build_simple_block(1, 24_000, &spu)),
                element(EBML_ID_BLOCK_DURATION, &encode_uint(5_000)),
            ]
            .concat(),
        );

        let cluster = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                bg0,
                bg1,
                bg2,
                sb3,
                bg4,
            ]
            .concat(),
        );
        let mks = [
            ebml_header,
            element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
        ]
        .concat();

        let mut parser = VobSubParser::new();
        parser.load_from_mks(&mks).expect("load duration test mks");

        let expected_ends = vec![
            3_000.0,
            3_000.0 + 1_234.0,
            8_000.0 + spu_dur_ms as f64,
            15_000.0 + spu_dur_ms as f64,
            25_000.0 + 5_000.0,
        ];

        assert_eq!(parser.get_cue_end_times(), expected_ends);
        for (i, &exp) in expected_ends.iter().enumerate() {
            assert_eq!(parser.get_cue_end_time(i), exp);
        }
        assert_eq!(parser.find_index_at_timestamp(2_999.0), 0);
        assert_eq!(parser.find_index_at_timestamp(3_000.0), 1);
        assert_eq!(parser.find_index_at_timestamp(4_233.0), 1);
        assert_eq!(parser.find_index_at_timestamp(4_234.0), -1);

        for i in 0..5 {
            assert!(parser.render_at_index(i).is_some());
        }
        assert_eq!(parser.get_cue_end_times(), expected_ends);
        for (i, &exp) in expected_ends.iter().enumerate() {
            assert_eq!(parser.get_cue_end_time(i), exp);
        }
    }

    #[test]
    fn content_comp_algo_edge_cases_and_non_vobsub_track_isolation() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );

        let bad_comp = element(
            EBML_ID_CONTENT_ENCODINGS,
            &element(
                EBML_ID_CONTENT_ENCODING,
                &element(
                    EBML_ID_CONTENT_COMPRESSION,
                    &element(EBML_ID_CONTENT_COMP_ALGO, &[2]),
                ),
            ),
        );
        let bad_track = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[1]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                bad_comp.clone(),
            ]
            .concat(),
        );
        let cluster1 = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 0, &spu)),
            ]
            .concat(),
        );
        let bad_mks = [
            ebml_header.clone(),
            element(
                EBML_ID_SEGMENT,
                &[info.clone(), element(EBML_ID_TRACKS, &bad_track), cluster1].concat(),
            ),
        ]
        .concat();
        let err_e = extract_vobsub_from_mks(&bad_mks).expect_err("extract unsupported algo");
        let mut p_bad = VobSubParser::new();
        let err_l = p_bad
            .load_from_mks(&bad_mks)
            .expect_err("lazy unsupported algo");
        assert_eq!(err_l, err_e);
        assert!(err_l.contains("Unsupported Matroska content compression algorithm"));

        let huge_video_private = vec![0x42u8; MAX_CODEC_PRIVATE_SIZE + 128];
        let video_track = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[1]),
                element(EBML_ID_TRACK_TYPE, &[1]),
                element(EBML_ID_CODEC_ID, b"V_MPEG4/ISO/AVC"),
                element(EBML_ID_CODEC_PRIVATE, &huge_video_private),
                bad_comp,
            ]
            .concat(),
        );
        let empty_hs_comp = element(
            EBML_ID_CONTENT_ENCODINGS,
            &element(
                EBML_ID_CONTENT_ENCODING,
                &element(
                    EBML_ID_CONTENT_COMPRESSION,
                    &element(EBML_ID_CONTENT_COMP_ALGO, &[3]),
                ),
            ),
        );
        let vobsub_track2 = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[2]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                element(EBML_ID_LANGUAGE, b"eng"),
                element(EBML_ID_NAME, b"Primary"),
                empty_hs_comp,
            ]
            .concat(),
        );
        let vobsub_track3 = element(
            EBML_ID_TRACK_ENTRY,
            &[
                element(EBML_ID_TRACK_NUMBER, &[3]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                element(EBML_ID_LANGUAGE, b"spa"),
                element(EBML_ID_NAME, b"Secondary"),
            ]
            .concat(),
        );
        let multi_cluster = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(2_000)),
                element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(2, 0, &spu)),
                element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(3, 500, &spu)),
            ]
            .concat(),
        );
        let multi_mks = [
            ebml_header,
            element(
                EBML_ID_SEGMENT,
                &[
                    info,
                    element(
                        EBML_ID_TRACKS,
                        &[video_track, vobsub_track2, vobsub_track3].concat(),
                    ),
                    multi_cluster,
                ]
                .concat(),
            ),
        ]
        .concat();

        let ext_multi = extract_vobsub_from_mks(&multi_mks).expect("extract multi-track");
        let mut p_multi = VobSubParser::new();
        p_multi.load_from_mks(&multi_mks).expect("lazy multi-track");
        assert_eq!(p_multi.count(), 1);
        assert_eq!(p_multi.language(), "eng");
        assert_eq!(p_multi.track_id(), "Primary");
        assert_eq!(ext_multi.language.as_deref(), Some("eng"));
        assert_eq!(ext_multi.track_id.as_deref(), Some("Primary"));
        assert_eq!(p_multi.get_timestamps(), vec![2_000.0]);
        assert!(p_multi.render_at_index(0).is_some());
    }

    #[test]
    fn truncated_and_corrupted_ebml_never_panics() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);
        let valid = build_test_mks(&idx_header, &spu, 1_000, "eng", 1);

        for cut in 0..valid.len() {
            let slice = &valid[..cut];
            let _ = extract_vobsub_from_mks(slice);
            let mut p = VobSubParser::new();
            let _ = p.load_from_mks(slice);
        }

        let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
        let bad_seg_body = vec![0x15, 0x49, 0xA9, 0x66, 0x81, 0x63, 0xA2, 0xFF, 0x00];
        let crafted = [ebml_header, element(EBML_ID_SEGMENT, &bad_seg_body)].concat();
        assert!(extract_vobsub_from_mks(&crafted).is_err());
        let mut p = VobSubParser::new();
        assert!(p.load_from_mks(&crafted).is_err());
    }

    #[test]
    fn rejects_corrupt_vobsub_payload_size_mismatch() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let mut payload = extract_first_spu_payload(sub_data);
        let overrun = (payload.len() + 1) as u16;
        payload[..2].copy_from_slice(&overrun.to_be_bytes());

        let mks = build_test_mks(&idx_header, &payload, 1_000, "eng", 1);
        let error =
            extract_vobsub_from_mks(&mks).expect_err("expected corrupt payload to be rejected");

        assert!(error.contains("declared VobSub packet length"));
    }

    #[test]
    fn rejects_oversized_inflated_payload() {
        let idx_header = "size: 720x480\npalette: 000000, ffffff, 808080, 404040\n";
        let payload = vec![0u8; MAX_BLOCK_PAYLOAD_SIZE + 1];
        let compressed = compress_to_vec_zlib(&payload, 6);
        let mks = build_test_mks_with_compression(
            idx_header,
            &compressed,
            TrackCompression::Zlib,
            1_000,
            "eng",
            1,
        );

        let error =
            extract_vobsub_from_mks(&mks).expect_err("expected oversized inflation to be rejected");
        assert!(error.contains("supported size limit"));
    }

    #[test]
    fn rejects_64bit_ebml_sizes_without_truncation() {
        let header_with_4gib_size = [0x1A, 0x45, 0xDF, 0xA3, 0x09, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            find_segment(&header_with_4gib_size).unwrap_err(),
            "Truncated Matroska element payload"
        );
        assert_eq!(
            next_element(&header_with_4gib_size, 0, header_with_4gib_size.len()).unwrap_err(),
            "Truncated Matroska element payload"
        );
    }

    #[test]
    fn accepts_zero_length_ebml_unsigned_integers() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);
        let zlib_payload = compress_to_vec_zlib(&spu, 6);

        let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );
        let comp = element(
            EBML_ID_CONTENT_ENCODINGS,
            &element(
                EBML_ID_CONTENT_ENCODING,
                &element(
                    EBML_ID_CONTENT_COMPRESSION,
                    &element(EBML_ID_CONTENT_COMP_ALGO, &[]),
                ),
            ),
        );
        let tracks = element(
            EBML_ID_TRACKS,
            &element(
                EBML_ID_TRACK_ENTRY,
                &[
                    element(EBML_ID_TRACK_NUMBER, &[1]),
                    element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                    element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                    element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                    comp,
                ]
                .concat(),
            ),
        );
        let bg = [
            element(EBML_ID_BLOCK, &build_simple_block(1, 0, &zlib_payload)),
            element(EBML_ID_BLOCK_DURATION, &[]),
        ]
        .concat();
        let cluster = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &[]),
                element(EBML_ID_BLOCK_GROUP, &bg),
            ]
            .concat(),
        );
        let mks = [
            ebml_header,
            element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
        ]
        .concat();

        let ext = extract_vobsub_from_mks(&mks).expect("0-byte uints should extract");
        let mut p = VobSubParser::new();
        p.load_from_mks(&mks).expect("0-byte uints should load");
        assert_eq!(p.count(), 1);
        assert_eq!(p.get_cue_start_time(0), 0.0);
        assert!(!ext.sub_data.is_empty());
        assert!(p.render_at_index(0).is_some());
    }

    #[test]
    fn language_ietf_precedes_legacy_language_regardless_of_order() {
        let idx_header = "size: 720x480\npalette: 000000, ffffff, 808080, 404040\n";
        let spu = extract_first_spu_payload(include_bytes!("../testfiles/vobsub.sub"));

        for ietf_first in [true, false] {
            let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
            let info = element(
                EBML_ID_SEGMENT_INFO,
                &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
            );
            let mut fields = vec![
                element(EBML_ID_TRACK_NUMBER, &[1]),
                element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
            ];
            if ietf_first {
                fields.push(element(EBML_ID_LANGUAGE_IETF, b"pt-BR"));
                fields.push(element(EBML_ID_LANGUAGE, b"por"));
            } else {
                fields.push(element(EBML_ID_LANGUAGE, b"por"));
                fields.push(element(EBML_ID_LANGUAGE_IETF, b"pt-BR"));
            }
            let tracks = element(
                EBML_ID_TRACKS,
                &element(EBML_ID_TRACK_ENTRY, &fields.concat()),
            );
            let cluster = element(
                EBML_ID_CLUSTER,
                &[
                    element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                    element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 0, &spu)),
                ]
                .concat(),
            );
            let mks = [
                ebml_header,
                element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
            ]
            .concat();

            let ext = extract_vobsub_from_mks(&mks).expect("extract language test");
            assert_eq!(ext.language.as_deref(), Some("pt-BR"));
            let mut p = VobSubParser::new();
            p.load_from_mks(&mks).expect("load language test");
            assert_eq!(p.language(), "pt-BR");
        }
    }

    #[test]
    fn header_strip_multi_spu_handles_prefix_spanning_into_second_packet() {
        let idx_content = include_str!("../testfiles/vobsub.idx");
        let sub_data = include_bytes!("../testfiles/vobsub.sub");
        let idx_header = extract_idx_header(idx_content);
        let spu = extract_first_spu_payload(sub_data);

        let ref_mks = build_test_mks(&idx_header, &spu, 1_000, "eng", 1);
        let mut ref_parser = VobSubParser::new();
        ref_parser.load_from_mks(&ref_mks).unwrap();
        let ref_frame = ref_parser.render_at_index(0).unwrap();

        let dummy_spu = vec![0x00, 0x0A, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x02, 0xFF];
        let mut combined = dummy_spu.clone();
        combined.extend_from_slice(&spu);

        for prefix_len in [2usize, dummy_spu.len(), dummy_spu.len() + 6] {
            let prefix = &combined[..prefix_len];
            let stripped = &combined[prefix_len..];

            let ebml_header = element(EBML_ID_HEADER, &element(0x4286, &[0x01]));
            let info = element(
                EBML_ID_SEGMENT_INFO,
                &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
            );
            let comp_body = [
                element(EBML_ID_CONTENT_COMP_ALGO, &[3]),
                element(EBML_ID_CONTENT_COMP_SETTINGS, prefix),
            ]
            .concat();
            let tracks = element(
                EBML_ID_TRACKS,
                &element(
                    EBML_ID_TRACK_ENTRY,
                    &[
                        element(EBML_ID_TRACK_NUMBER, &[1]),
                        element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
                        element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
                        element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
                        element(
                            EBML_ID_CONTENT_ENCODINGS,
                            &element(
                                EBML_ID_CONTENT_ENCODING,
                                &element(EBML_ID_CONTENT_COMPRESSION, &comp_body),
                            ),
                        ),
                    ]
                    .concat(),
                ),
            );
            let cluster = element(
                EBML_ID_CLUSTER,
                &[
                    element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(1_000)),
                    element(EBML_ID_SIMPLE_BLOCK, &build_simple_block(1, 0, stripped)),
                ]
                .concat(),
            );
            let mks = [
                ebml_header,
                element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat()),
            ]
            .concat();

            let ext = extract_vobsub_from_mks(&mks).unwrap_or_else(|e| {
                panic!("extract failed for prefix_len={prefix_len}: {e}");
            });
            let mut p_eager = VobSubParser::new();
            p_eager.load_from_data(&ext.idx_content, ext.sub_data);
            assert_eq!(p_eager.count(), 2);
            assert_eq!(p_eager.render_at_index(1).unwrap().rgba, ref_frame.rgba);

            let mut p_lazy = VobSubParser::new();
            p_lazy.load_from_mks(&mks).unwrap_or_else(|e| {
                panic!("lazy load failed for prefix_len={prefix_len}: {e}");
            });
            assert_eq!(p_lazy.count(), 2);
            let f0 = p_lazy.render_at_index(0).expect("dummy cue 0");
            assert_eq!((f0.width, f0.height), (0, 0));
            let f1 = p_lazy.render_at_index(1).expect("visible cue 1");
            assert_eq!(f1.rgba, ref_frame.rgba);
        }
    }

    fn extract_idx_header(idx_content: &str) -> String {
        let mut header = String::new();
        for line in idx_content.lines() {
            if line.trim_start().starts_with("timestamp:") {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            header.push_str(line);
            header.push('\n');
        }
        header
    }

    fn extract_first_spu_payload(sub_data: &[u8]) -> Vec<u8> {
        let mut offset = 0usize;
        let len = sub_data.len();
        let mut chunks = Vec::new();
        let mut expected_size = 0usize;
        let mut collected = 0usize;

        while offset < len.saturating_sub(4) {
            let Some(pos) = memchr(0x00, &sub_data[offset..]) else {
                break;
            };
            let candidate = offset + pos;
            if candidate + 3 >= len
                || sub_data[candidate + 1] != 0x00
                || sub_data[candidate + 2] != 0x01
            {
                offset = candidate + 1;
                continue;
            }

            let stream_id = sub_data[candidate + 3];
            offset = candidate + 4;

            if stream_id == 0xBA {
                if offset < len && (sub_data[offset] & 0xC0) == 0x40 {
                    offset += 9;
                    let stuffing = sub_data[offset] as usize & 0x07;
                    offset += 1 + stuffing;
                } else {
                    offset += 8;
                }
                continue;
            }

            if stream_id != 0xBD {
                if offset + 2 > len {
                    break;
                }
                let packet_len =
                    u16::from_be_bytes([sub_data[offset], sub_data[offset + 1]]) as usize;
                offset += 2 + packet_len;
                continue;
            }

            if offset + 2 > len {
                break;
            }
            let packet_len = u16::from_be_bytes([sub_data[offset], sub_data[offset + 1]]) as usize;
            offset += 2;
            let packet_end = offset + packet_len;

            let header_data_len = sub_data[offset + 2] as usize;
            offset += 3 + header_data_len;
            offset += 1;

            let payload = &sub_data[offset..packet_end];
            if expected_size == 0 && payload.len() >= 2 {
                expected_size = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            }
            collected += payload.len();
            chunks.extend_from_slice(payload);

            if expected_size > 0 && collected >= expected_size {
                chunks.truncate(expected_size);
                return chunks;
            }

            offset = packet_end;
        }

        panic!("failed to extract raw VobSub payload from test fixture")
    }

    fn build_test_mks(
        idx_header: &str,
        payload: &[u8],
        timestamp_ms: u64,
        language: &str,
        track_num: u64,
    ) -> Vec<u8> {
        build_test_mks_with_compression(
            idx_header,
            payload,
            TrackCompression::None,
            timestamp_ms,
            language,
            track_num,
        )
    }

    fn build_test_mks_with_compression(
        idx_header: &str,
        payload: &[u8],
        compression: TrackCompression,
        timestamp_ms: u64,
        language: &str,
        track_num: u64,
    ) -> Vec<u8> {
        let ebml_header = element(0x1A45_DFA3, &element(0x4286, &[0x01]));

        let info = element(
            EBML_ID_SEGMENT_INFO,
            &element(EBML_ID_TIMECODE_SCALE, &[0x0F, 0x42, 0x40]),
        );

        let mut track_children = vec![
            element(EBML_ID_TRACK_NUMBER, &[track_num as u8]),
            element(EBML_ID_TRACK_TYPE, &[MATROSKA_SUBTITLE_TRACK_TYPE as u8]),
            element(EBML_ID_CODEC_ID, b"S_VOBSUB"),
            element(EBML_ID_CODEC_PRIVATE, idx_header.as_bytes()),
            element(EBML_ID_LANGUAGE, language.as_bytes()),
        ];

        if !matches!(compression, TrackCompression::None) {
            let compression_payload = match compression {
                TrackCompression::Zlib => Vec::new(),
                TrackCompression::HeaderStrip(_) => panic!(
                    "header-strip test helper is not implemented for borrowed range compression state"
                ),
                TrackCompression::None => Vec::new(),
            };

            track_children.push(element(
                EBML_ID_CONTENT_ENCODINGS,
                &element(
                    EBML_ID_CONTENT_ENCODING,
                    &element(EBML_ID_CONTENT_COMPRESSION, &compression_payload),
                ),
            ));
        }

        let track_entry = element(EBML_ID_TRACK_ENTRY, &track_children.concat());
        let tracks = element(EBML_ID_TRACKS, &track_entry);

        let cluster = element(
            EBML_ID_CLUSTER,
            &[
                element(EBML_ID_CLUSTER_TIMESTAMP, &encode_uint(timestamp_ms)),
                element(
                    EBML_ID_SIMPLE_BLOCK,
                    &build_simple_block(track_num, 0, payload),
                ),
            ]
            .concat(),
        );

        let segment = element(EBML_ID_SEGMENT, &[info, tracks, cluster].concat());
        [ebml_header, segment].concat()
    }

    fn build_simple_block(track_num: u64, relative_timestamp: i16, payload: &[u8]) -> Vec<u8> {
        let mut block = encode_track_number(track_num);
        block.extend_from_slice(&relative_timestamp.to_be_bytes());
        block.push(0x80);
        block.extend_from_slice(payload);
        block
    }

    fn element(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = encode_element_id(id);
        out.extend_from_slice(&encode_size(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn encode_element_id(id: u32) -> Vec<u8> {
        if id > 0x00FF_FFFF {
            vec![
                ((id >> 24) & 0xFF) as u8,
                ((id >> 16) & 0xFF) as u8,
                ((id >> 8) & 0xFF) as u8,
                (id & 0xFF) as u8,
            ]
        } else if id > 0x0000_FFFF {
            vec![
                ((id >> 16) & 0xFF) as u8,
                ((id >> 8) & 0xFF) as u8,
                (id & 0xFF) as u8,
            ]
        } else if id > 0x0000_00FF {
            vec![((id >> 8) & 0xFF) as u8, (id & 0xFF) as u8]
        } else {
            vec![id as u8]
        }
    }

    fn encode_size(value: u64) -> Vec<u8> {
        for width in 1..=8 {
            let max_value = if width == 8 {
                u64::MAX >> 8
            } else {
                (1u64 << (width * 7)) - 2
            };
            if value <= max_value {
                let mut bytes = vec![0u8; width];
                let mut temp = value;
                for index in (0..width).rev() {
                    bytes[index] = (temp & 0xFF) as u8;
                    temp >>= 8;
                }
                bytes[0] |= 1 << (8 - width);
                return bytes;
            }
        }

        panic!("size too large for EBML vint encoding")
    }

    fn encode_track_number(track_num: u64) -> Vec<u8> {
        if track_num == 0 || track_num >= 0x7F {
            panic!("test track number must fit in a one-byte block vint")
        }
        vec![0x80 | track_num as u8]
    }

    fn encode_uint(value: u64) -> Vec<u8> {
        if value == 0 {
            return vec![0];
        }

        let bytes = value.to_be_bytes();
        let first_non_zero = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len() - 1);
        bytes[first_non_zero..].to_vec()
    }
}
