//! Display Set parsing and representation.

use super::{
    ObjectDefinitionSegment, PaletteDefinitionSegment, PresentationCompositionSegment, SegmentType,
    WindowDefinition, WindowDefinitionSegment,
};
use crate::utils::{BigEndianReader, ColorMatrix};

#[derive(Debug, Clone)]
pub enum DisplaySetParseAttempt {
    Complete(DisplaySet, usize),
    Incomplete,
    Invalid,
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

    pub fn try_parse(data: &[u8], include_header: bool) -> DisplaySetParseAttempt {
        let mut reader = BigEndianReader::new(data);
        let mut display_set = Self::new();

        loop {
            let pts: u32;
            let dts: u32;

            if include_header {
                if reader.remaining() < 13 {
                    return DisplaySetParseAttempt::Incomplete;
                }

                let Some(magic) = reader.read_u16() else {
                    return DisplaySetParseAttempt::Incomplete;
                };
                if magic != 0x5047 {
                    return DisplaySetParseAttempt::Invalid;
                }

                let Some(read_pts) = reader.read_u32() else {
                    return DisplaySetParseAttempt::Incomplete;
                };
                let Some(read_dts) = reader.read_u32() else {
                    return DisplaySetParseAttempt::Incomplete;
                };
                pts = read_pts;
                dts = read_dts;

                if display_set.pts == 0 {
                    display_set.pts = pts;
                    display_set.dts = dts;
                }
            } else {
                if reader.remaining() < 3 {
                    return DisplaySetParseAttempt::Incomplete;
                }
                pts = 0;
                dts = 0;
            }

            let Some(segment_type) = reader.read_u8() else {
                return DisplaySetParseAttempt::Incomplete;
            };
            let Some(segment_size_u16) = reader.read_u16() else {
                return DisplaySetParseAttempt::Incomplete;
            };
            let segment_size = segment_size_u16 as usize;

            if reader.remaining() < segment_size {
                return DisplaySetParseAttempt::Incomplete;
            }

            // Each segment parser gets a reader bounded to its declared size so a
            // short or malformed segment cannot read into the following segment.
            let start_pos = reader.position();
            let mut segment_reader =
                BigEndianReader::new(&data[start_pos..start_pos + segment_size]);

            match SegmentType::try_from(segment_type) {
                Ok(SegmentType::PaletteDefinition) => {
                    // The composition segment comes first in a display set
                    // and carries the screen size the colors depend on.
                    let matrix = ColorMatrix::for_height(
                        display_set
                            .composition
                            .as_ref()
                            .map_or(0, |composition| composition.height),
                    );
                    if let Some(palette) =
                        PaletteDefinitionSegment::parse(&mut segment_reader, segment_size, matrix)
                    {
                        display_set.palettes.push(palette);
                    }
                }
                Ok(SegmentType::ObjectDefinition) => {
                    if let Some(object) =
                        ObjectDefinitionSegment::parse(&mut segment_reader, segment_size)
                    {
                        display_set.objects.push(object);
                    }
                }
                Ok(SegmentType::PresentationComposition) => {
                    if let Some(composition) =
                        PresentationCompositionSegment::parse(&mut segment_reader, segment_size)
                    {
                        display_set.pts = pts;
                        display_set.dts = dts;
                        display_set.composition = Some(composition);
                    }
                }
                Ok(SegmentType::WindowDefinition) => {
                    if let Some(window) =
                        WindowDefinitionSegment::parse(&mut segment_reader, segment_size)
                    {
                        display_set.windows.push(window);
                    }
                }
                Ok(SegmentType::End) => {
                    // End of display set
                    break;
                }
                Err(_) => {
                    // Unknown segment type - skip
                }
            }

            reader.skip(segment_size);
        }

        DisplaySetParseAttempt::Complete(display_set, reader.position())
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
