use memchr::memchr;
use std::ops::Range;

use super::{MAX_VOBSUB_IMAGE_PIXELS, VobSubPalette};

pub(crate) const MAX_CUE_SCAN_BYTES: usize = 262_144;

/// One horizontal `PX_CTLI` color/contrast override inside a DVD `CHG_COLCON` (`0x07`) band.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VobSubColconSegment {
    /// Starting display column (absolute screen X, inclusive).
    pub start_col: u16,
    /// Replacement 4 color indices into the 16-color `.idx` palette for pixel values `[0, 1, 2, 3]`.
    pub color_indices: [u8; 4],
    /// Replacement 4 alpha values (`0..=15`) for pixel values `[0, 1, 2, 3]`.
    pub alpha_values: [u8; 4],
}

/// One vertical `LN_CTLI` band inside a DVD `CHG_COLCON` (`0x07`) command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VobSubColconBand {
    /// Starting display line (absolute screen Y, inclusive).
    pub start_line: u16,
    /// Ending display line (absolute screen Y, inclusive).
    pub end_line: u16,
    /// Horizontal column segments sorted ascending by `start_col`.
    pub segments: Vec<VobSubColconSegment>,
}

#[derive(Debug, Clone)]
pub enum SubtitlePacketData {
    SharedRange {
        start: usize,
        end: usize,
    },
    Owned(Vec<u8>),
    SharedRangeWithColcon {
        start: usize,
        end: usize,
        colcon: Box<Vec<VobSubColconBand>>,
    },
    OwnedWithColcon {
        data: Vec<u8>,
        colcon: Box<Vec<VobSubColconBand>>,
    },
}

/// Parsed subtitle packet from the SUB file.
#[derive(Debug, Clone)]
pub struct SubtitlePacket {
    /// Timestamp in milliseconds (from PTS)
    pub timestamp_ms: u32,
    /// Duration in milliseconds
    pub duration_ms: u32,
    /// X position
    pub x: u16,
    /// Y position
    pub y: u16,
    /// Width
    pub width: u16,
    /// Height
    pub height: u16,
    /// 4 color indices into the 16-color palette
    pub color_indices: [u8; 4],
    /// 4 alpha values (0-15, where 0 is transparent, 15 is opaque)
    pub alpha_values: [u8; 4],
    pub(crate) packet_data: SubtitlePacketData,
    pub(crate) even_field_range: Range<usize>,
    pub(crate) odd_field_range: Range<usize>,
}

impl SubtitlePacket {
    fn packet_slice<'a>(&'a self, sub_data: &'a [u8]) -> &'a [u8] {
        match &self.packet_data {
            SubtitlePacketData::SharedRange { start, end }
            | SubtitlePacketData::SharedRangeWithColcon { start, end, .. } => {
                &sub_data[*start..*end]
            }
            SubtitlePacketData::Owned(data) | SubtitlePacketData::OwnedWithColcon { data, .. } => {
                data
            }
        }
    }

    pub fn even_field_data<'a>(&'a self, sub_data: &'a [u8]) -> &'a [u8] {
        let packet = self.packet_slice(sub_data);
        &packet[self.even_field_range.clone()]
    }

    pub fn odd_field_data<'a>(&'a self, sub_data: &'a [u8]) -> &'a [u8] {
        let packet = self.packet_slice(sub_data);
        &packet[self.odd_field_range.clone()]
    }

    /// Parsed DVD `CHG_COLCON` (`0x07`) color/contrast override bands, if any.
    pub fn colcon_bands(&self) -> &[VobSubColconBand] {
        match &self.packet_data {
            SubtitlePacketData::SharedRangeWithColcon { colcon, .. }
            | SubtitlePacketData::OwnedWithColcon { colcon, .. } => colcon.as_slice(),
            SubtitlePacketData::SharedRange { .. } | SubtitlePacketData::Owned(_) => &[],
        }
    }

    pub(crate) fn into_owned(mut self, source_data: &[u8]) -> Self {
        self.packet_data = match self.packet_data {
            SubtitlePacketData::SharedRange { start, end } => {
                SubtitlePacketData::Owned(source_data[start..end].to_vec())
            }
            SubtitlePacketData::SharedRangeWithColcon { start, end, colcon } => {
                SubtitlePacketData::OwnedWithColcon {
                    data: source_data[start..end].to_vec(),
                    colcon,
                }
            }
            owned => owned,
        };
        self
    }
}

/// Parse a subtitle packet from the SUB file at the given position.
pub fn parse_subtitle_packet(
    data: &[u8],
    start_offset: usize,
    _palette: &VobSubPalette,
) -> Option<(SubtitlePacket, usize)> {
    match scan_subtitle_packet(data, start_offset) {
        (Some(packet), end) => Some((packet, end)),
        (None, _) => None,
    }
}

pub(crate) fn scan_subtitle_packet(
    data: &[u8],
    start_offset: usize,
) -> (Option<SubtitlePacket>, usize) {
    let (packet, end, _truncated) = scan_subtitle_packet_checked(data, start_offset);
    (packet, end)
}

pub(crate) fn scan_subtitle_packet_checked(
    data: &[u8],
    start_offset: usize,
) -> (Option<SubtitlePacket>, usize, bool) {
    let mut offset = start_offset;
    let data_len = data.len();

    if start_offset >= data_len {
        return (None, start_offset, true);
    }

    let max_scan = start_offset
        .saturating_add(MAX_CUE_SCAN_BYTES)
        .min(data_len);

    let mut pts: u32 = 0;
    let mut data_chunks: Vec<(usize, usize)> = Vec::new();
    let mut expected_size: usize = 0;
    let mut collected_size: usize = 0;
    let mut hit_eof = false;

    while offset < max_scan.saturating_sub(4) {
        if let Some(pos) = memchr(0x00, &data[offset..max_scan.saturating_sub(3)]) {
            let candidate = offset + pos;

            if data[candidate + 1] != 0x00 || data[candidate + 2] != 0x01 {
                offset = candidate + 1;
                continue;
            }
            offset = candidate;
        } else {
            break;
        }

        let stream_id = data[offset + 3];

        if stream_id == 0xBA {
            offset += 4;

            if offset < data_len && (data[offset] & 0xC0) == 0x40 {
                offset += 9;
                if offset < data_len {
                    let stuffing = (data[offset] & 0x07) as usize;
                    offset += 1 + stuffing;
                    if offset > data_len {
                        hit_eof = true;
                        break;
                    }
                } else {
                    hit_eof = true;
                    break;
                }
            } else {
                offset += 8;
                if offset > data_len {
                    hit_eof = true;
                    break;
                }
            }
            continue;
        }

        if stream_id == 0xBD {
            offset += 4;

            if offset + 2 > data_len {
                hit_eof = true;
                break;
            }

            let pes_length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2;

            let packet_end = match offset.checked_add(pes_length) {
                Some(packet_end) if packet_end <= data_len => packet_end,
                Some(_) => {
                    hit_eof = true;
                    break;
                }
                None => break,
            };

            if offset + 3 > packet_end {
                break;
            }

            let pes_flags = data[offset + 1];
            let header_data_length = data[offset + 2] as usize;
            offset += 3;

            if offset + header_data_length > packet_end {
                break;
            }

            if (pes_flags & 0x80) != 0 && pts == 0 && offset + 5 <= packet_end {
                pts = extract_pts(data, offset);
            }

            offset += header_data_length;

            if offset + 1 > packet_end {
                break;
            }
            offset += 1;

            let payload_length = packet_end.saturating_sub(offset);

            if payload_length > 0 {
                if expected_size == 0 && payload_length >= 2 {
                    expected_size = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
                }

                data_chunks.push((offset, offset + payload_length));
                collected_size += payload_length;
                offset += payload_length;

                if expected_size > 0 && collected_size >= expected_size {
                    break;
                }
            }
            continue;
        }

        if stream_id == 0xBE {
            offset += 4;
            if offset + 2 > data_len {
                hit_eof = true;
                break;
            }
            let length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2 + length;
            if offset > data_len {
                hit_eof = true;
                break;
            }
            continue;
        }

        if stream_id >= 0xBC {
            if !data_chunks.is_empty() {
                break;
            }
            offset += 4;
            if offset + 2 > data_len {
                hit_eof = true;
                break;
            }
            let length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2 + length;
            continue;
        }

        offset += 1;
    }

    let truncated = hit_eof || (expected_size > 0 && collected_size < expected_size);

    if data_chunks.is_empty() {
        return (None, offset, truncated);
    }

    if data_chunks.len() == 1 {
        let (start, end) = data_chunks.into_iter().next().unwrap();
        let trimmed_end = if expected_size > 0 {
            start + expected_size.min(end - start)
        } else {
            end
        };
        let packet_source = SubtitlePacketData::SharedRange {
            start,
            end: trimmed_end,
        };
        let subtitle_data = &data[start..trimmed_end];
        if subtitle_data.len() < 4 {
            return (None, offset, truncated);
        }

        (
            parse_subtitle_data(packet_source, data, pts),
            offset,
            truncated,
        )
    } else {
        let final_size = if expected_size > 0 {
            expected_size.min(collected_size)
        } else {
            collected_size
        };
        let mut merged = Vec::with_capacity(final_size);
        for (start, end) in data_chunks {
            if merged.len() >= final_size {
                break;
            }

            let remaining = final_size - merged.len();
            let chunk = &data[start..end];
            let take = remaining.min(chunk.len());
            merged.extend_from_slice(&chunk[..take]);
        }

        if merged.len() < 4 {
            return (None, offset, truncated);
        }

        (
            parse_subtitle_data(SubtitlePacketData::Owned(merged), data, pts),
            offset,
            truncated,
        )
    }
}

fn extract_pts(data: &[u8], offset: usize) -> u32 {
    if offset + 5 > data.len() {
        return 0;
    }

    let pts32_30 = ((data[offset] >> 1) & 0x07) as u64;
    let pts29_15 = ((data[offset + 1] as u64) << 7) | ((data[offset + 2] >> 1) as u64);
    let pts14_0 = ((data[offset + 3] as u64) << 7) | ((data[offset + 4] >> 1) as u64);

    let pts = (pts32_30 << 30) | (pts29_15 << 15) | pts14_0;

    (pts / 90) as u32
}

pub(crate) fn scan_subtitle_duration(
    data: &[u8],
    start_offset: usize,
    scratch: &mut Vec<u8>,
) -> Option<u32> {
    let mut offset = start_offset;
    let data_len = data.len();
    let max_scan = start_offset
        .saturating_add(MAX_CUE_SCAN_BYTES)
        .min(data_len);

    let mut first_chunk: Option<(usize, usize)> = None;
    let mut expected_size: usize = 0;
    let mut collected_size: usize = 0;
    let mut using_scratch = false;

    while offset < max_scan.saturating_sub(4) {
        if let Some(pos) = memchr(0x00, &data[offset..max_scan.saturating_sub(3)]) {
            let candidate = offset + pos;
            if data[candidate + 1] != 0x00 || data[candidate + 2] != 0x01 {
                offset = candidate + 1;
                continue;
            }
            offset = candidate;
        } else {
            break;
        }

        let stream_id = data[offset + 3];

        if stream_id == 0xBA {
            offset += 4;
            if offset < data_len && (data[offset] & 0xC0) == 0x40 {
                offset += 9;
                if offset < data_len {
                    let stuffing = (data[offset] & 0x07) as usize;
                    offset += 1 + stuffing;
                }
            } else {
                offset += 8;
            }
            continue;
        }

        if stream_id == 0xBD {
            offset += 4;
            if offset + 2 > data_len {
                break;
            }
            let pes_length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2;
            let packet_end = match offset.checked_add(pes_length) {
                Some(packet_end) if packet_end <= data_len => packet_end,
                _ => break,
            };
            if offset + 3 > packet_end {
                break;
            }
            let header_data_length = data[offset + 2] as usize;
            offset += 3;
            if offset + header_data_length > packet_end {
                break;
            }
            offset += header_data_length;
            if offset + 1 > packet_end {
                break;
            }
            offset += 1;

            let payload_length = packet_end.saturating_sub(offset);
            if payload_length > 0 {
                if expected_size == 0 && payload_length >= 2 {
                    expected_size = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
                }

                if first_chunk.is_none() && !using_scratch {
                    first_chunk = Some((offset, offset + payload_length));
                } else {
                    if !using_scratch {
                        using_scratch = true;
                        scratch.clear();
                        if expected_size > 0 {
                            scratch.reserve(expected_size.min(65536));
                        }
                        if let Some((s, e)) = first_chunk.take() {
                            let take = if expected_size > 0 {
                                expected_size.min(e - s)
                            } else {
                                e - s
                            };
                            scratch.extend_from_slice(&data[s..s + take]);
                        }
                    }
                    let take = if expected_size > 0 {
                        expected_size
                            .saturating_sub(scratch.len())
                            .min(payload_length)
                    } else {
                        payload_length
                    };
                    if take > 0 {
                        scratch.extend_from_slice(&data[offset..offset + take]);
                    }
                }

                collected_size += payload_length;
                offset += payload_length;

                if expected_size > 0 && collected_size >= expected_size {
                    break;
                }
            }
            continue;
        }

        if stream_id == 0xBE {
            offset += 4;
            if offset + 2 > data_len {
                break;
            }
            let length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2 + length;
            continue;
        }

        if stream_id >= 0xBC {
            if first_chunk.is_some() || using_scratch {
                break;
            }
            offset += 4;
            if offset + 2 > data_len {
                break;
            }
            let length = ((data[offset] as usize) << 8) | (data[offset + 1] as usize);
            offset += 2 + length;
            continue;
        }

        offset += 1;
    }

    let spu = if using_scratch {
        scratch.as_slice()
    } else if let Some((start, end)) = first_chunk {
        let trimmed_end = if expected_size > 0 {
            start + expected_size.min(end - start)
        } else {
            end
        };
        &data[start..trimmed_end]
    } else {
        return None;
    };

    parse_subtitle_duration_from_spu(spu)
}

pub(crate) fn parse_subtitle_duration_from_spu(data: &[u8]) -> Option<u32> {
    if data.len() < 4 {
        return None;
    }
    let end_offset = data.len();
    let dcsq_offset = ((data[2] as usize) << 8) | (data[3] as usize);
    if dcsq_offset < 4 || dcsq_offset > end_offset {
        return None;
    }

    let mut duration: u32 = 0;
    let mut found_stop = false;
    let mut ctrl_offset = dcsq_offset;
    let mut iterations = 0usize;
    const MAX_ITERATIONS: usize = 1000;

    while ctrl_offset < end_offset && iterations < MAX_ITERATIONS && !found_stop {
        iterations += 1;
        let block_start = ctrl_offset;
        if ctrl_offset + 4 > end_offset {
            break;
        }
        let delay = ((data[ctrl_offset] as u32) << 8) | (data[ctrl_offset + 1] as u32);
        ctrl_offset += 2;
        let next_ctrl_offset =
            ((data[ctrl_offset] as usize) << 8) | (data[ctrl_offset + 1] as usize);
        ctrl_offset += 2;

        while ctrl_offset < end_offset {
            let cmd = data[ctrl_offset];
            ctrl_offset += 1;

            match cmd {
                0x00 | 0x01 => {}
                0x02 => {
                    duration = (delay * 1024) / 90;
                    found_stop = true;
                }
                0x03 | 0x04 => {
                    if ctrl_offset + 2 > end_offset {
                        break;
                    }
                    ctrl_offset += 2;
                }
                0x05 => {
                    if ctrl_offset + 6 > end_offset {
                        break;
                    }
                    let x1 =
                        ((data[ctrl_offset] as u16) << 4) | ((data[ctrl_offset + 1] >> 4) as u16);
                    let x2 = (((data[ctrl_offset + 1] & 0x0F) as u16) << 8)
                        | (data[ctrl_offset + 2] as u16);
                    let y1 = ((data[ctrl_offset + 3] as u16) << 4)
                        | ((data[ctrl_offset + 4] >> 4) as u16);
                    let y2 = (((data[ctrl_offset + 4] & 0x0F) as u16) << 8)
                        | (data[ctrl_offset + 5] as u16);
                    if x2 < x1 || y2 < y1 {
                        return None;
                    }
                    let width_usize = (x2 - x1) as usize + 1;
                    let height_usize = (y2 - y1) as usize + 1;
                    if width_usize.checked_mul(height_usize)? > MAX_VOBSUB_IMAGE_PIXELS {
                        return None;
                    }
                    ctrl_offset += 6;
                }
                0x06 => {
                    if ctrl_offset + 4 > end_offset {
                        break;
                    }
                    ctrl_offset += 4;
                }
                0x07 => {
                    if ctrl_offset + 2 > end_offset {
                        break;
                    }
                    let param_size =
                        ((data[ctrl_offset] as usize) << 8) | (data[ctrl_offset + 1] as usize);
                    ctrl_offset = if param_size >= 2 {
                        ctrl_offset.saturating_add(param_size).min(end_offset)
                    } else {
                        (ctrl_offset + 2).min(end_offset)
                    };
                }
                0xFF => break,
                _ => {}
            }

            if cmd == 0xFF || cmd == 0x02 {
                break;
            }
        }

        if next_ctrl_offset < dcsq_offset || next_ctrl_offset <= block_start {
            break;
        }
        ctrl_offset = next_ctrl_offset;
    }

    Some(if duration > 0 { duration } else { 5000 })
}

pub(crate) fn parse_subtitle_data(
    packet_data: SubtitlePacketData,
    source_data: &[u8],
    pts: u32,
) -> Option<SubtitlePacket> {
    let data = match &packet_data {
        SubtitlePacketData::SharedRange { start, end }
        | SubtitlePacketData::SharedRangeWithColcon { start, end, .. } => {
            &source_data[*start..*end]
        }
        SubtitlePacketData::Owned(data) | SubtitlePacketData::OwnedWithColcon { data, .. } => {
            data.as_slice()
        }
    };

    if data.len() < 4 {
        return None;
    }

    let packet_start = 0;
    let end_offset = data.len();

    let dcsq_offset = ((data[2] as usize) << 8) | (data[3] as usize);
    if dcsq_offset < 4 || dcsq_offset > end_offset {
        return None;
    }

    let mut x: u16 = 0;
    let mut y: u16 = 0;
    let mut width: u16 = 0;
    let mut height: u16 = 0;
    let mut duration: u32 = 0;
    let mut found_stop: bool = false;
    let mut color_indices = [0u8, 1, 2, 3];
    let mut alpha_values = [0u8, 15, 15, 15];
    let mut colcon_bands: Vec<VobSubColconBand> = Vec::new();
    let mut top_field_offset: usize = 0;
    let mut bottom_field_offset: usize = 0;

    let mut ctrl_offset = packet_start + dcsq_offset;
    let mut iterations = 0;
    const MAX_ITERATIONS: usize = 1000;

    while ctrl_offset < end_offset && iterations < MAX_ITERATIONS && !found_stop {
        iterations += 1;

        let block_start = ctrl_offset;

        if ctrl_offset + 4 > end_offset {
            break;
        }

        let delay = ((data[ctrl_offset] as u32) << 8) | (data[ctrl_offset + 1] as u32);
        ctrl_offset += 2;

        let next_ctrl_offset =
            ((data[ctrl_offset] as usize) << 8) | (data[ctrl_offset + 1] as usize);
        ctrl_offset += 2;

        while ctrl_offset < end_offset {
            let cmd = data[ctrl_offset];
            ctrl_offset += 1;

            match cmd {
                0x00 | 0x01 => {}
                0x02 => {
                    // Stop display - delay is when to stop (duration in 1024/90000 sec units)
                    duration = (delay * 1024) / 90;
                    found_stop = true;
                }
                0x03 => {
                    if ctrl_offset + 2 > end_offset {
                        break;
                    }
                    color_indices[3] = (data[ctrl_offset] >> 4) & 0x0F;
                    color_indices[2] = data[ctrl_offset] & 0x0F;
                    color_indices[1] = (data[ctrl_offset + 1] >> 4) & 0x0F;
                    color_indices[0] = data[ctrl_offset + 1] & 0x0F;
                    ctrl_offset += 2;
                }
                0x04 => {
                    if ctrl_offset + 2 > end_offset {
                        break;
                    }
                    alpha_values[3] = (data[ctrl_offset] >> 4) & 0x0F;
                    alpha_values[2] = data[ctrl_offset] & 0x0F;
                    alpha_values[1] = (data[ctrl_offset + 1] >> 4) & 0x0F;
                    alpha_values[0] = data[ctrl_offset + 1] & 0x0F;
                    ctrl_offset += 2;
                }
                0x05 => {
                    if ctrl_offset + 6 > end_offset {
                        break;
                    }
                    let x1 =
                        ((data[ctrl_offset] as u16) << 4) | ((data[ctrl_offset + 1] >> 4) as u16);
                    let x2 = (((data[ctrl_offset + 1] & 0x0F) as u16) << 8)
                        | (data[ctrl_offset + 2] as u16);
                    let y1 = ((data[ctrl_offset + 3] as u16) << 4)
                        | ((data[ctrl_offset + 4] >> 4) as u16);
                    let y2 = (((data[ctrl_offset + 4] & 0x0F) as u16) << 8)
                        | (data[ctrl_offset + 5] as u16);
                    if x2 < x1 || y2 < y1 {
                        return None;
                    }

                    let width_usize = (x2 - x1) as usize + 1;
                    let height_usize = (y2 - y1) as usize + 1;
                    if width_usize.checked_mul(height_usize)? > MAX_VOBSUB_IMAGE_PIXELS {
                        return None;
                    }

                    x = x1;
                    y = y1;
                    width = width_usize as u16;
                    height = height_usize as u16;
                    ctrl_offset += 6;
                }
                0x06 => {
                    if ctrl_offset + 4 > end_offset {
                        break;
                    }
                    top_field_offset =
                        ((data[ctrl_offset] as usize) << 8) | (data[ctrl_offset + 1] as usize);
                    bottom_field_offset =
                        ((data[ctrl_offset + 2] as usize) << 8) | (data[ctrl_offset + 3] as usize);
                    ctrl_offset += 4;
                }
                0x07 => {
                    // CHG_COLCON: 2-byte BE parameter area size (inclusive of the 2-byte size
                    // field itself) followed by LN_CTLI / PX_CTLI entries terminated by 0x0FFFFFFF.
                    if ctrl_offset + 2 > end_offset {
                        break;
                    }
                    let param_size =
                        ((data[ctrl_offset] as usize) << 8) | (data[ctrl_offset + 1] as usize);
                    let param_end = if param_size >= 2 {
                        ctrl_offset.saturating_add(param_size).min(end_offset)
                    } else {
                        (ctrl_offset + 2).min(end_offset)
                    };
                    if param_end > ctrl_offset + 2 {
                        colcon_bands = parse_chg_colcon(&data[ctrl_offset + 2..param_end]);
                    } else {
                        colcon_bands.clear();
                    }
                    ctrl_offset = param_end;
                }
                0xFF => break,
                _ => {}
            }

            if cmd == 0xFF || cmd == 0x02 {
                break;
            }
        }

        // Check if this is the last control block
        // The end of the chain is indicated by next_ctrl_offset pointing to the current block or earlier
        let next_block_abs = packet_start + next_ctrl_offset;

        if next_ctrl_offset < dcsq_offset || next_block_abs <= block_start {
            break;
        }

        ctrl_offset = next_block_abs;
    }

    let even_start = if top_field_offset > 0 {
        top_field_offset
    } else {
        4
    };
    let odd_start = if bottom_field_offset > 0 {
        bottom_field_offset
    } else {
        even_start
    };

    let field_data_end = (packet_start + dcsq_offset).min(end_offset);
    let even_field_end = if odd_start > even_start {
        odd_start.min(field_data_end)
    } else {
        field_data_end
    };

    let even_field_range = if even_start < even_field_end {
        even_start..even_field_end
    } else {
        0..0
    };

    let odd_field_range = if odd_start < field_data_end {
        odd_start..field_data_end
    } else {
        0..0
    };

    let packet_data = if colcon_bands.is_empty() {
        packet_data
    } else {
        match packet_data {
            SubtitlePacketData::SharedRange { start, end }
            | SubtitlePacketData::SharedRangeWithColcon { start, end, .. } => {
                SubtitlePacketData::SharedRangeWithColcon {
                    start,
                    end,
                    colcon: Box::new(colcon_bands),
                }
            }
            SubtitlePacketData::Owned(data) | SubtitlePacketData::OwnedWithColcon { data, .. } => {
                SubtitlePacketData::OwnedWithColcon {
                    data,
                    colcon: Box::new(colcon_bands),
                }
            }
        }
    };

    Some(SubtitlePacket {
        timestamp_ms: pts,
        duration_ms: if duration > 0 { duration } else { 5000 },
        x,
        y,
        width,
        height,
        color_indices,
        alpha_values,
        packet_data,
        even_field_range,
        odd_field_range,
    })
}

fn parse_chg_colcon(params: &[u8]) -> Vec<VobSubColconBand> {
    const MAX_COLCON_BANDS: usize = 256;
    let mut bands = Vec::new();
    let mut pos = 0usize;

    while pos + 4 <= params.len() && bands.len() < MAX_COLCON_BANDS {
        let ln_ctli = u32::from_be_bytes([
            params[pos],
            params[pos + 1],
            params[pos + 2],
            params[pos + 3],
        ]);
        pos += 4;

        if ln_ctli == 0x0FFF_FFFF {
            break;
        }

        // DVD LN_CTLI layout (4 bytes BE):
        // bits 31..28: 0 (reserved)
        // bits 27..16: csln (12-bit inclusive starting display line)
        // bits 15..12: n (4-bit count of following PX_CTLI entries, 1..=15)
        // bits 11..0:  ctln (12-bit inclusive ending display line)
        let start_line = ((ln_ctli >> 16) & 0x0FFF) as u16;
        let num_changes = ((ln_ctli >> 12) & 0x0F) as usize;
        let end_line = (ln_ctli & 0x0FFF) as u16;

        let px_bytes = num_changes.saturating_mul(6);
        if num_changes == 0 || pos.saturating_add(px_bytes) > params.len() {
            break;
        }

        let mut segments = Vec::with_capacity(num_changes);
        for _ in 0..num_changes {
            // DVD PX_CTLI layout (6 bytes):
            // bytes 0..2: u16 BE starting column (12-bit pxcl)
            // bytes 2..4: SET_COLOR mapping [(c3<<4)|c2, (c1<<4)|c0]
            // bytes 4..6: SET_CONTR mapping [(a3<<4)|a2, (a1<<4)|a0]
            let start_col = u16::from_be_bytes([params[pos], params[pos + 1]]) & 0x0FFF;
            let color_indices = [
                params[pos + 3] & 0x0F,
                (params[pos + 3] >> 4) & 0x0F,
                params[pos + 2] & 0x0F,
                (params[pos + 2] >> 4) & 0x0F,
            ];
            let alpha_values = [
                params[pos + 5] & 0x0F,
                (params[pos + 5] >> 4) & 0x0F,
                params[pos + 4] & 0x0F,
                (params[pos + 4] >> 4) & 0x0F,
            ];
            pos += 6;

            segments.push(VobSubColconSegment {
                start_col,
                color_indices,
                alpha_values,
            });
        }

        if end_line >= start_line && !segments.is_empty() {
            segments.sort_by_key(|seg| seg.start_col);
            bands.push(VobSubColconBand {
                start_line,
                end_line,
                segments,
            });
        }
    }

    bands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_subtitle_packet_rejects_short_pes_header() {
        let data = [0x00, 0x00, 0x01, 0xBD, 0x00, 0x01, 0x00];

        assert!(parse_subtitle_packet(&data, 0, &VobSubPalette::default()).is_none());
    }

    #[test]
    fn test_parse_subtitle_packet_rejects_invalid_control_offset() {
        let data = [0x00, 0x08, 0x00, 0x09, 0x11, 0x22, 0x33, 0x44];

        assert!(parse_subtitle_data(SubtitlePacketData::Owned(data.to_vec()), &data, 0).is_none());
    }

    #[test]
    fn test_parse_style_commands_use_dvd_nibble_order() {
        let data = [
            0x00, 0x10, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x03, 0xfd, 0x3b, 0x04, 0xdf, 0xd0,
            0x01, 0xff,
        ];

        let packet =
            parse_subtitle_data(SubtitlePacketData::Owned(data.to_vec()), &data, 0).unwrap();

        assert_eq!(packet.color_indices, [11, 3, 13, 15]);
        assert_eq!(packet.alpha_values, [0, 13, 15, 13]);
    }

    #[test]
    fn test_parse_chg_colcon_and_following_commands() {
        let mut spu = vec![0x00, 0x00, 0x00, 0x04];
        let dcsq1_start = spu.len();
        spu.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        spu.extend_from_slice(&[0x03, 0x32, 0x10]);
        spu.extend_from_slice(&[0x04, 0xFF, 0xF0]);
        spu.push(0x07);
        spu.extend_from_slice(&22u16.to_be_bytes());
        let ln_ctli: u32 = (100u32 << 16) | (2u32 << 12) | 103u32;
        spu.extend_from_slice(&ln_ctli.to_be_bytes());
        spu.extend_from_slice(&50u16.to_be_bytes());
        spu.extend_from_slice(&[0x65, 0x40, 0xFF, 0xF0]);
        spu.extend_from_slice(&70u16.to_be_bytes());
        spu.extend_from_slice(&[0x98, 0x70, 0x8C, 0xF0]);
        spu.extend_from_slice(&0x0FFF_FFFFu32.to_be_bytes());
        let (x1, x2, y1, y2) = (50u16, 89u16, 100u16, 107u16);
        spu.extend_from_slice(&[
            0x05,
            (x1 >> 4) as u8,
            (((x1 & 0xF) << 4) | (x2 >> 8)) as u8,
            (x2 & 0xFF) as u8,
            (y1 >> 4) as u8,
            (((y1 & 0xF) << 4) | (y2 >> 8)) as u8,
            (y2 & 0xFF) as u8,
        ]);
        spu.extend_from_slice(&[0x01, 0xFF]);
        let dcsq2_start = spu.len();
        spu[dcsq1_start + 2..dcsq1_start + 4].copy_from_slice(&(dcsq2_start as u16).to_be_bytes());
        spu.extend_from_slice(&88u16.to_be_bytes());
        spu.extend_from_slice(&(dcsq2_start as u16).to_be_bytes());
        spu.extend_from_slice(&[0x02, 0xFF]);
        let total = spu.len() as u16;
        spu[0..2].copy_from_slice(&total.to_be_bytes());

        let packet = parse_subtitle_data(SubtitlePacketData::Owned(spu.clone()), &spu, 1000)
            .expect("packet should parse");
        assert_eq!(packet.x, 50);
        assert_eq!(packet.y, 100);
        assert_eq!(packet.width, 40);
        assert_eq!(packet.height, 8);
        assert_eq!(packet.duration_ms, (88 * 1024) / 90);
        assert_eq!(packet.colcon_bands().len(), 1);
        let band = &packet.colcon_bands()[0];
        assert_eq!(band.start_line, 100);
        assert_eq!(band.end_line, 103);
        assert_eq!(band.segments.len(), 2);
        assert_eq!(band.segments[0].start_col, 50);
        assert_eq!(band.segments[0].color_indices, [0, 4, 5, 6]);
        assert_eq!(band.segments[1].start_col, 70);
        assert_eq!(band.segments[1].color_indices, [0, 7, 8, 9]);
        assert_eq!(band.segments[1].alpha_values, [0, 15, 12, 8]);
    }

    #[test]
    fn test_parse_malformed_chg_colcon_skips_safely() {
        let mut spu = vec![
            0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x07, 0x00, 0x06, 0x12, 0x34, 0x56,
            0x78, 0x03, 0xBA, 0x98, 0x01, 0xFF,
        ];
        let total = spu.len() as u16;
        spu[0..2].copy_from_slice(&total.to_be_bytes());

        let packet = parse_subtitle_data(SubtitlePacketData::Owned(spu.clone()), &spu, 0)
            .expect("packet with malformed CHG_COLCON should still parse");
        assert_eq!(packet.color_indices, [8, 9, 10, 11]);
        assert!(packet.colcon_bands().is_empty());
    }

    fn build_pes_0xbd(payload: &[u8]) -> Vec<u8> {
        let pes_length = (4 + payload.len()) as u16;
        let mut out = vec![0x00, 0x00, 0x01, 0xBD];
        out.extend_from_slice(&pes_length.to_be_bytes());
        out.extend_from_slice(&[0x80, 0x00, 0x00, 0x20]);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn test_zero_payload_0xbd_pes_does_not_corrupt_scan_or_truncate_reassembly() {
        let spu = [
            0x00u8, 0x10, 0x00, 0x04, 0x00, 0x2C, 0x00, 0x04, 0x03, 0x32, 0x10, 0x04, 0xFF, 0xF0,
            0x02, 0xFF,
        ];
        let expected_dur = (0x2Cu32 * 1024) / 90;

        let mut leading_empty = build_pes_0xbd(&[]);
        leading_empty.extend_from_slice(&build_pes_0xbd(&spu));
        let (pkt, _) = parse_subtitle_packet(&leading_empty, 0, &VobSubPalette::default())
            .expect("leading zero-payload 0xBD should not corrupt following PES");
        assert_eq!(pkt.duration_ms, expected_dur);
        let mut scratch = Vec::new();
        assert_eq!(
            scan_subtitle_duration(&leading_empty, 0, &mut scratch),
            Some(expected_dur)
        );

        let mut mid_empty = build_pes_0xbd(&spu[..8]);
        mid_empty.extend_from_slice(&build_pes_0xbd(&[]));
        mid_empty.extend_from_slice(&build_pes_0xbd(&spu[8..]));
        let (pkt2, _) = parse_subtitle_packet(&mid_empty, 0, &VobSubPalette::default())
            .expect("mid-stream zero-payload 0xBD should not truncate reassembly");
        assert_eq!(pkt2.duration_ms, expected_dur);
        assert_eq!(
            scan_subtitle_duration(&mid_empty, 0, &mut scratch),
            Some(expected_dur)
        );
    }

    #[test]
    fn test_even_field_range_handles_zero_shared_reversed_and_past_dcsq_offsets() {
        let make_spu = |top: u16, bottom: u16| -> Vec<u8> {
            let mut spu = vec![0x00, 0x00, 0x00, 0x10];
            spu.extend_from_slice(&[
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC,
            ]);
            spu.extend_from_slice(&[0x00, 0x00, 0x00, 0x10]);
            spu.push(0x06);
            spu.extend_from_slice(&top.to_be_bytes());
            spu.extend_from_slice(&bottom.to_be_bytes());
            spu.extend_from_slice(&[0x01, 0xFF]);
            let total = spu.len() as u16;
            spu[0..2].copy_from_slice(&total.to_be_bytes());
            spu
        };

        let p_zero =
            parse_subtitle_data(SubtitlePacketData::Owned(make_spu(4, 0)), &[], 0).unwrap();
        assert_eq!(p_zero.even_field_range, 4..16);
        assert_eq!(p_zero.odd_field_range, 4..16);

        let p_same =
            parse_subtitle_data(SubtitlePacketData::Owned(make_spu(4, 4)), &[], 0).unwrap();
        assert_eq!(p_same.even_field_range, 4..16);
        assert_eq!(p_same.odd_field_range, 4..16);

        let p_rev =
            parse_subtitle_data(SubtitlePacketData::Owned(make_spu(10, 4)), &[], 0).unwrap();
        assert_eq!(p_rev.even_field_range, 10..16);
        assert_eq!(p_rev.odd_field_range, 4..16);

        let p_past =
            parse_subtitle_data(SubtitlePacketData::Owned(make_spu(4, 20)), &[], 0).unwrap();
        assert_eq!(p_past.even_field_range, 4..16);
        assert_eq!(p_past.odd_field_range, 0..0);
    }

    #[test]
    fn test_truncated_fixed_length_spu_commands_do_not_execute_operands_as_opcodes() {
        for (cmd, operands) in [
            (0x03u8, &[0x02u8][..]),
            (0x04u8, &[0x02u8][..]),
            (0x05u8, &[0x02u8, 0x03, 0x00][..]),
            (0x06u8, &[0x02u8, 0x04, 0x00][..]),
        ] {
            let mut spu = vec![0x00, 0x00, 0x00, 0x04, 0x00, 0x50, 0x00, 0x04, cmd];
            spu.extend_from_slice(operands);
            let total = spu.len() as u16;
            spu[0..2].copy_from_slice(&total.to_be_bytes());

            let pkt = parse_subtitle_data(SubtitlePacketData::Owned(spu.clone()), &spu, 0)
                .expect("truncated command packet should parse without reading operand as 0x02");
            assert_eq!(pkt.duration_ms, 5000, "cmd 0x{cmd:02X} leaked 0x02 operand");
            assert_eq!(pkt.color_indices, [0, 1, 2, 3]);
            assert_eq!(pkt.alpha_values, [0, 15, 15, 15]);
            assert_eq!(
                parse_subtitle_duration_from_spu(&spu),
                Some(5000),
                "duration parser leaked 0x02 operand for cmd 0x{cmd:02X}"
            );
        }
    }
}
