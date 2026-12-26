//! Display Set parsing and representation.

use super::{
    IndexedObjectSegment, ObjectDefinitionSegment, PaletteDefinitionSegment,
    PresentationCompositionSegment, SegmentType, WindowDefinition, WindowDefinitionSegment,
};
use crate::utils::BigEndianReader;

#[derive(Debug, Clone)]
pub enum DisplaySetParseAttempt {
    Complete(DisplaySet, usize),
    Incomplete,
    Invalid,
}

/// Result of feeding a single PGS segment into a display set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentFeedAttempt {
    /// Parsed a non-END segment; advance input cursor by `usize` bytes.
    Segment(usize),
    /// Parsed an END segment (0x80), completing the display set; advance by `usize` bytes.
    End(usize),
    /// Not enough bytes in the buffer to parse the next complete segment.
    Incomplete,
    /// Invalid magic bytes at the start of the segment.
    Invalid,
}

#[inline]
fn parse_segment_header(
    data: &[u8],
    include_header: bool,
) -> Result<(u32, u32, u8, usize, usize), SegmentFeedAttempt> {
    if include_header {
        if data.len() < 13 {
            return Err(SegmentFeedAttempt::Incomplete);
        }
        if data[0] != 0x50 || data[1] != 0x47 {
            return Err(SegmentFeedAttempt::Invalid);
        }
        let pts = u32::from_be_bytes([data[2], data[3], data[4], data[5]]);
        let dts = u32::from_be_bytes([data[6], data[7], data[8], data[9]]);
        let segment_type = data[10];
        let segment_size = u16::from_be_bytes([data[11], data[12]]) as usize;
        let total = 13 + segment_size;
        if data.len() < total {
            return Err(SegmentFeedAttempt::Incomplete);
        }
        Ok((pts, dts, segment_type, 13, segment_size))
    } else {
        if data.len() < 3 {
            return Err(SegmentFeedAttempt::Incomplete);
        }
        let segment_type = data[0];
        let segment_size = u16::from_be_bytes([data[1], data[2]]) as usize;
        let total = 3 + segment_size;
        if data.len() < total {
            return Err(SegmentFeedAttempt::Incomplete);
        }
        Ok((0, 0, segment_type, 3, segment_size))
    }
}

/// A display set contains all segments for a single subtitle update.
#[derive(Debug, Clone)]
pub struct DisplaySet {
    /// Presentation timestamp in 90kHz units
    pub pts: u32,
    /// Decoding timestamp in 90kHz units
    pub dts: u32,
    /// Presentation composition segment (defines what to render)
    pub composition: Option<PresentationCompositionSegment>,
    /// Palette definitions in this display set
    pub palettes: Vec<PaletteDefinitionSegment>,
    /// Object definitions in this display set
    pub objects: Vec<ObjectDefinitionSegment>,
    /// Window definitions in this display set
    pub windows: Vec<WindowDefinitionSegment>,
}

impl DisplaySet {
    /// Create a new empty display set.
    pub fn new() -> Self {
        Self {
            pts: 0,
            dts: 0,
            composition: None,
            palettes: Vec::new(),
            objects: Vec::new(),
            windows: Vec::new(),
        }
    }

    /// Parse a display set from binary data.
    /// Returns the display set and the number of bytes consumed.
    pub fn parse(data: &[u8], include_header: bool) -> Option<(Self, usize)> {
        match Self::try_parse(data, include_header) {
            DisplaySetParseAttempt::Complete(display_set, consumed) => {
                Some((display_set, consumed))
            }
            DisplaySetParseAttempt::Incomplete | DisplaySetParseAttempt::Invalid => None,
        }
    }

    /// Parse and absorb a single complete PGS segment from the front of `data`.
    pub fn feed_segment(&mut self, data: &[u8], include_header: bool) -> SegmentFeedAttempt {
        let (pts, dts, segment_type, header_len, segment_size) =
            match parse_segment_header(data, include_header) {
                Ok(parsed) => parsed,
                Err(attempt) => return attempt,
            };

        if include_header && self.pts == 0 {
            self.pts = pts;
            self.dts = dts;
        }

        let total = header_len + segment_size;
        let payload = &data[header_len..total];
        let mut segment_reader = BigEndianReader::new(payload);

        match SegmentType::try_from(segment_type) {
            Ok(SegmentType::PaletteDefinition) => {
                if let Some(palette) =
                    PaletteDefinitionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.palettes.push(palette);
                }
            }
            Ok(SegmentType::ObjectDefinition) => {
                if let Some(object) =
                    ObjectDefinitionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.objects.push(object);
                }
            }
            Ok(SegmentType::PresentationComposition) => {
                if let Some(composition) =
                    PresentationCompositionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.pts = pts;
                    self.dts = dts;
                    self.composition = Some(composition);
                }
            }
            Ok(SegmentType::WindowDefinition) => {
                if let Some(window) =
                    WindowDefinitionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.windows.push(window);
                }
            }
            Ok(SegmentType::End) => {
                return SegmentFeedAttempt::End(total);
            }
            Err(_) => {
                // Unknown segment type - skip
            }
        }

        SegmentFeedAttempt::Segment(total)
    }

    pub fn try_parse(data: &[u8], include_header: bool) -> DisplaySetParseAttempt {
        let mut display_set = Self::new();
        let mut offset = 0usize;

        loop {
            match display_set.feed_segment(&data[offset..], include_header) {
                SegmentFeedAttempt::Segment(consumed) => {
                    offset += consumed;
                }
                SegmentFeedAttempt::End(consumed) => {
                    offset += consumed;
                    return DisplaySetParseAttempt::Complete(display_set, offset);
                }
                SegmentFeedAttempt::Incomplete => return DisplaySetParseAttempt::Incomplete,
                SegmentFeedAttempt::Invalid => return DisplaySetParseAttempt::Invalid,
            }
        }
    }

    /// Get the presentation timestamp in milliseconds.
    #[inline]
    pub fn pts_ms(&self) -> u32 {
        self.pts / 90
    }

    /// Find a window definition by ID.
    pub fn find_window(&self, id: u8) -> Option<&WindowDefinition> {
        for wds in &self.windows {
            for window in &wds.windows {
                if window.id == id {
                    return Some(window);
                }
            }
        }
        None
    }

    /// Find a palette by ID.
    pub fn find_palette(&self, id: u8) -> Option<&PaletteDefinitionSegment> {
        self.palettes.iter().find(|p| p.id == id)
    }
}

impl Default for DisplaySet {
    fn default() -> Self {
        Self::new()
    }
}

/// Internal display set used by `PgsParser`, storing zero-copy ODS byte ranges
/// when parsed from an owned buffer.
#[derive(Debug, Clone)]
pub(crate) struct IndexedDisplaySet {
    pub pts: u32,
    pub dts: u32,
    pub composition: Option<PresentationCompositionSegment>,
    pub palettes: Vec<PaletteDefinitionSegment>,
    pub objects: Vec<IndexedObjectSegment>,
    pub windows: Vec<WindowDefinitionSegment>,
}

impl IndexedDisplaySet {
    #[inline]
    pub fn new() -> Self {
        Self {
            pts: 0,
            dts: 0,
            composition: None,
            palettes: Vec::new(),
            objects: Vec::new(),
            windows: Vec::new(),
        }
    }

    #[inline]
    pub fn pts_ms(&self) -> u32 {
        self.pts / 90
    }

    #[inline]
    pub fn feed_segment(
        &mut self,
        buf: &[u8],
        base_offset: usize,
        include_header: bool,
        zero_copy: bool,
    ) -> SegmentFeedAttempt {
        let slice = &buf[base_offset..];
        let (pts, dts, segment_type, header_len, segment_size) =
            match parse_segment_header(slice, include_header) {
                Ok(parsed) => parsed,
                Err(attempt) => return attempt,
            };

        if include_header && self.pts == 0 {
            self.pts = pts;
            self.dts = dts;
        }

        let payload_start = base_offset + header_len;
        let total = header_len + segment_size;

        match SegmentType::try_from(segment_type) {
            Ok(SegmentType::PaletteDefinition) => {
                let mut segment_reader =
                    BigEndianReader::new(&buf[payload_start..payload_start + segment_size]);
                if let Some(palette) =
                    PaletteDefinitionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.palettes.push(palette);
                }
            }
            Ok(SegmentType::ObjectDefinition) => {
                if let Some(object) = IndexedObjectSegment::parse_from_buffer(
                    buf,
                    payload_start,
                    segment_size,
                    zero_copy,
                ) {
                    self.objects.push(object);
                }
            }
            Ok(SegmentType::PresentationComposition) => {
                let mut segment_reader =
                    BigEndianReader::new(&buf[payload_start..payload_start + segment_size]);
                if let Some(composition) =
                    PresentationCompositionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.pts = pts;
                    self.dts = dts;
                    self.composition = Some(composition);
                }
            }
            Ok(SegmentType::WindowDefinition) => {
                let mut segment_reader =
                    BigEndianReader::new(&buf[payload_start..payload_start + segment_size]);
                if let Some(window) =
                    WindowDefinitionSegment::parse(&mut segment_reader, segment_size)
                {
                    self.windows.push(window);
                }
            }
            Ok(SegmentType::End) => {
                return SegmentFeedAttempt::End(total);
            }
            Err(_) => {
                // Unknown segment type - skip
            }
        }

        SegmentFeedAttempt::Segment(total)
    }
}
