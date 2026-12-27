use super::MAX_PGS_OBJECT_DATA_LEN;
use crate::utils::BigEndianReader;

/// Object Definition Segment contains RLE-encoded bitmap data.
#[derive(Debug, Clone)]
pub struct ObjectDefinitionSegment {
    /// Object ID (16-bit)
    pub id: u16,
    /// Version number
    pub version: u8,
    /// Sequence flags (bit 7 = first, bit 6 = last)
    pub sequence_flag: u8,
    /// Total data length (only valid for first segment)
    pub data_length: u32,
    /// Object width in pixels (only valid for first segment)
    pub width: u16,
    /// Object height in pixels (only valid for first segment)
    pub height: u16,
    /// RLE-encoded pixel data fragment
    pub data: Vec<u8>,
}

struct OdsHeader {
    id: u16,
    version: u8,
    sequence_flag: u8,
    data_length: u32,
    width: u16,
    height: u16,
    data_offset: usize,
}

#[inline]
fn parse_ods_header(payload: &[u8]) -> Option<OdsHeader> {
    if payload.len() < 4 {
        return None;
    }

    let id = u16::from_be_bytes([payload[0], payload[1]]);
    let version = payload[2];
    let sequence_flag = payload[3];
    let is_first = (sequence_flag & 0x80) != 0;

    let (data_length, width, height, data_offset) = if is_first {
        if payload.len() < 11 {
            return None;
        }
        let data_length =
            ((payload[4] as u32) << 16) | ((payload[5] as u32) << 8) | (payload[6] as u32);
        if data_length == 0 {
            return None;
        }
        let width = u16::from_be_bytes([payload[7], payload[8]]);
        let height = u16::from_be_bytes([payload[9], payload[10]]);
        (data_length, width, height, 11usize)
    } else {
        (0, 0, 0, 4usize)
    };

    Some(OdsHeader {
        id,
        version,
        sequence_flag,
        data_length,
        width,
        height,
        data_offset,
    })
}

impl ObjectDefinitionSegment {
    /// Parse an object definition segment from binary data.
    pub fn parse(reader: &mut BigEndianReader, length: usize) -> Option<Self> {
        if length < 4 {
            return None;
        }
        let mut payload = reader.read_bytes(length)?;
        let header = parse_ods_header(&payload)?;
        payload.drain(..header.data_offset);

        Some(Self {
            id: header.id,
            version: header.version,
            sequence_flag: header.sequence_flag,
            data_length: header.data_length,
            width: header.width,
            height: header.height,
            data: payload,
        })
    }

    /// Check if this is the first segment in a sequence.
    #[inline]
    pub fn is_first_in_sequence(&self) -> bool {
        (self.sequence_flag & 0x80) != 0
    }

    /// Check if this is the last segment in a sequence.
    #[inline]
    pub fn is_last_in_sequence(&self) -> bool {
        (self.sequence_flag & 0x40) != 0
    }
}

#[derive(Debug, Clone)]
pub(crate) enum OdsData {
    Range(usize, usize),
    Owned(Vec<u8>),
}

impl OdsData {
    #[inline]
    pub fn as_slice<'a>(&'a self, backing: &'a [u8]) -> &'a [u8] {
        match self {
            Self::Range(start, end) => backing.get(*start..*end).unwrap_or(&[]),
            Self::Owned(vec) => vec.as_slice(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Range(start, end) => end.saturating_sub(*start),
            Self::Owned(vec) => vec.len(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedObjectSegment {
    pub id: u16,
    pub version: u8,
    pub sequence_flag: u8,
    pub data_length: u32,
    pub width: u16,
    pub height: u16,
    pub data: OdsData,
}

impl IndexedObjectSegment {
    #[inline]
    pub fn parse_from_buffer(
        buf: &[u8],
        payload_start: usize,
        length: usize,
        zero_copy: bool,
    ) -> Option<Self> {
        let payload_end = payload_start.checked_add(length)?;
        let payload = buf.get(payload_start..payload_end)?;
        let header = parse_ods_header(payload)?;

        let data = if zero_copy {
            OdsData::Range(payload_start + header.data_offset, payload_end)
        } else {
            OdsData::Owned(payload[header.data_offset..].to_vec())
        };

        Some(Self {
            id: header.id,
            version: header.version,
            sequence_flag: header.sequence_flag,
            data_length: header.data_length,
            width: header.width,
            height: header.height,
            data,
        })
    }

    #[cfg(test)]
    pub fn from_owned(seg: ObjectDefinitionSegment) -> Self {
        Self {
            id: seg.id,
            version: seg.version,
            sequence_flag: seg.sequence_flag,
            data_length: seg.data_length,
            width: seg.width,
            height: seg.height,
            data: OdsData::Owned(seg.data),
        }
    }

    #[inline]
    pub fn is_first_in_sequence(&self) -> bool {
        (self.sequence_flag & 0x80) != 0
    }

    #[inline]
    pub fn is_last_in_sequence(&self) -> bool {
        (self.sequence_flag & 0x40) != 0
    }
}

/// Assembled object from one or more ObjectDefinitionSegments.
#[derive(Debug, Clone)]
pub struct AssembledObject {
    /// Object ID
    pub id: u16,
    /// Object version
    pub version: u8,
    /// Width in pixels
    pub width: u16,
    /// Height in pixels
    pub height: u16,
    /// Complete RLE-encoded data
    pub data: Vec<u8>,
}

impl AssembledObject {
    /// Create from a list of object definition segments (must be in order).
    pub fn from_segments(segments: &[ObjectDefinitionSegment]) -> Option<Self> {
        if segments.is_empty() {
            return None;
        }

        let first = &segments[0];
        if !first.is_first_in_sequence() {
            return None;
        }

        let id = first.id;
        let version = first.version;
        let width = first.width;
        let height = first.height;

        if width == 0 || height == 0 {
            return None;
        }

        let declared_size = first.data_length as usize;
        if declared_size == 0 || declared_size > MAX_PGS_OBJECT_DATA_LEN {
            return None;
        }

        // data_length in the ODS includes 4 bytes for width (u16) + height (u16),
        // but those were already parsed above — `data` only contains the RLE payload.
        let payload_size = declared_size.saturating_sub(4);

        let total_size = segments
            .iter()
            .try_fold(0usize, |acc, segment| acc.checked_add(segment.data.len()))?;
        if total_size == 0 || total_size > payload_size {
            return None;
        }

        let mut data = Vec::with_capacity(total_size);

        for segment in segments {
            data.extend_from_slice(&segment.data);
        }

        if data.len() != payload_size {
            return None;
        }

        Some(Self {
            id,
            version,
            width,
            height,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_first_segment_rejects_short_length() {
        let data = [0x00, 0x01, 0x00, 0x80, 0x00];
        let mut reader = BigEndianReader::new(&data);

        assert!(ObjectDefinitionSegment::parse(&mut reader, 5).is_none());
        assert!(IndexedObjectSegment::parse_from_buffer(&data, 0, 5, true).is_none());
    }

    #[test]
    fn test_parse_handles_first_continuation_and_invalid_ods() {
        let first_bytes = [
            0x00, 0x07, 0x02, 0xC0, 0x00, 0x00, 0x07, 0x00, 0x20, 0x00, 0x10, 0xAA, 0xBB, 0xCC,
        ];
        let mut reader = BigEndianReader::new(&first_bytes);
        let seg = ObjectDefinitionSegment::parse(&mut reader, first_bytes.len()).expect("first");
        assert_eq!(reader.position(), first_bytes.len());
        assert_eq!(
            (
                seg.id,
                seg.version,
                seg.sequence_flag,
                seg.data_length,
                seg.width,
                seg.height
            ),
            (7, 2, 0xC0, 7, 32, 16)
        );
        assert_eq!(seg.data, vec![0xAA, 0xBB, 0xCC]);

        let indexed =
            IndexedObjectSegment::parse_from_buffer(&first_bytes, 0, first_bytes.len(), true)
                .expect("indexed first");
        assert_eq!(indexed.data.as_slice(&first_bytes), &[0xAA, 0xBB, 0xCC]);

        let cont_bytes = [0x00, 0x07, 0x02, 0x40, 0xDD, 0xEE];
        let mut reader = BigEndianReader::new(&cont_bytes);
        let cont = ObjectDefinitionSegment::parse(&mut reader, cont_bytes.len()).expect("cont");
        assert_eq!(reader.position(), cont_bytes.len());
        assert_eq!((cont.data_length, cont.width, cont.height), (0, 0, 0));
        assert_eq!(cont.data, vec![0xDD, 0xEE]);

        let zero_len = [
            0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01,
        ];
        let mut reader = BigEndianReader::new(&zero_len);
        assert!(ObjectDefinitionSegment::parse(&mut reader, zero_len.len()).is_none());
        assert!(
            IndexedObjectSegment::parse_from_buffer(&zero_len, 0, zero_len.len(), false).is_none()
        );

        let mut reader = BigEndianReader::new(&[0x00, 0x01, 0x00]);
        assert!(ObjectDefinitionSegment::parse(&mut reader, 3).is_none());
    }

    #[test]
    fn test_from_segments_rejects_declared_length_mismatch() {
        let segment = ObjectDefinitionSegment {
            id: 1,
            version: 0,
            sequence_flag: 0xC0,
            data_length: 2,
            width: 32,
            height: 32,
            data: vec![1, 2, 3],
        };

        assert!(AssembledObject::from_segments(&[segment]).is_none());
    }

    #[test]
    fn test_from_segments_accepts_matching_payload() {
        let segment = ObjectDefinitionSegment {
            id: 1,
            version: 0,
            sequence_flag: 0xC0,
            data_length: 7,
            width: 32,
            height: 32,
            data: vec![1, 2, 3],
        };

        let obj = AssembledObject::from_segments(&[segment]).expect("should assemble");
        assert_eq!(obj.data, vec![1, 2, 3]);
        assert_eq!(obj.width, 32);
        assert_eq!(obj.height, 32);
    }
}
