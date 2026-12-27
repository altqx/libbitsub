use std::collections::{HashMap, hash_map::Entry};
use std::sync::Arc;

use super::clut::Clut;
use super::pes::normalize_es_payload;
use super::rle::{ObjectField, decode_object_field};
use super::segment::{
    CLUT_DEFINITION, DISPLAY_DEFINITION, DisplayDefinition, END_OF_DISPLAY_SET, OBJECT_DATA,
    PAGE_COMPOSITION, PAGE_STATE_ACQUISITION, PAGE_STATE_MODE_CHANGE, PageComposition,
    REGION_COMPOSITION, RegionComposition, STUFFING, Segment,
};
use super::{DEFAULT_SCREEN_HEIGHT, DEFAULT_SCREEN_WIDTH, MAX_DVB_BITMAP_PIXELS};
use crate::utils::{palette_alpha_nonzero_table, scan_indexed_opaque_bounds};

const MAX_REGION_OBJECTS: usize = 256;
const MAX_OBJECT_PLACEMENTS: usize = 256;
const MAX_SCRATCH_BUFFERS: usize = 4;
const MAX_SCRATCH_BUFFER_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_FRAME_PIXELS: usize = 16_777_216;
pub(crate) const MAX_FRAME_COMPOSITIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegionObjectPlacement {
    object_id: u16,
    x: u16,
    y: u16,
}

#[derive(Debug, Clone)]
struct Region {
    version: i8,
    width: u16,
    height: u16,
    depth: u8,
    clut_id: u8,
    bgcolor: u8,
    pixels: Arc<Vec<u8>>,
    objects: Vec<RegionObjectPlacement>,
}

#[derive(Debug, Clone)]
struct ObjectPlacement {
    region_id: u8,
    x: u16,
    y: u16,
}

#[derive(Debug, Clone)]
pub struct DvbComposition {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct DvbFrame {
    pub width: u16,
    pub height: u16,
    pub compositions: Vec<DvbComposition>,
}

#[derive(Debug, Clone)]
struct RegionSnapshot {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    pixels: Arc<Vec<u8>>,
    palette: Vec<u32>,
}

#[inline]
fn expand_indexed_to_rgba(pixels: &[u8], palette: &[u32]) -> Vec<u8> {
    let mut lut = [0u32; 256];
    let copy_len = palette.len().min(256);
    lut[..copy_len].copy_from_slice(&palette[..copy_len]);

    let mut rgba = vec![0u8; pixels.len() * 4];
    let mut dst_chunks = rgba.chunks_exact_mut(16);
    let mut src_chunks = pixels.chunks_exact(4);

    for (dst, src) in dst_chunks.by_ref().zip(src_chunks.by_ref()) {
        dst[0..4].copy_from_slice(&lut[src[0] as usize].to_le_bytes());
        dst[4..8].copy_from_slice(&lut[src[1] as usize].to_le_bytes());
        dst[8..12].copy_from_slice(&lut[src[2] as usize].to_le_bytes());
        dst[12..16].copy_from_slice(&lut[src[3] as usize].to_le_bytes());
    }

    for (dst, &code) in dst_chunks
        .into_remainder()
        .chunks_exact_mut(4)
        .zip(src_chunks.remainder())
    {
        dst.copy_from_slice(&lut[code as usize].to_le_bytes());
    }

    rgba
}

#[inline]
fn expand_indexed_cropped_to_rgba(
    pixels: &[u8],
    stride: usize,
    palette: &[u32],
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
) -> Vec<u8> {
    let mut lut = [0u32; 256];
    let copy_len = palette.len().min(256);
    lut[..copy_len].copy_from_slice(&palette[..copy_len]);

    let mut rgba = vec![0u8; crop_w * crop_h * 4];
    let dst_row_bytes = crop_w * 4;

    for row in 0..crop_h {
        let src_start = (crop_y + row) * stride + crop_x;
        let src_row = &pixels[src_start..src_start + crop_w];
        let dst_row = &mut rgba[row * dst_row_bytes..(row + 1) * dst_row_bytes];
        for (dest, &code) in dst_row.chunks_exact_mut(4).zip(src_row.iter()) {
            dest.copy_from_slice(&lut[code as usize].to_le_bytes());
        }
    }

    rgba
}

/// Indexed snapshot of the page at a cue. Region planes are shared with the
/// context and other cues until modified; RGBA is produced on demand.
#[derive(Debug, Clone)]
pub struct CueSnapshot {
    width: u16,
    height: u16,
    regions: Vec<RegionSnapshot>,
}

impl CueSnapshot {
    pub fn composition_count(&self) -> usize {
        self.regions.len()
    }

    pub fn compose(&self) -> DvbFrame {
        let compositions = self
            .regions
            .iter()
            .map(|region| {
                let rgba = expand_indexed_to_rgba(&region.pixels, &region.palette);
                DvbComposition {
                    x: region.x,
                    y: region.y,
                    width: region.width,
                    height: region.height,
                    rgba,
                }
            })
            .collect();

        DvbFrame {
            width: self.width,
            height: self.height,
            compositions,
        }
    }

    /// Compose this cue into RGBA while tightly cropping transparent margins
    /// directly on each region's 1-byte indexed plane before RGBA expansion.
    pub fn compose_cropped(&self) -> DvbFrame {
        let mut compositions = Vec::with_capacity(self.regions.len());

        for region in &self.regions {
            let opaque = palette_alpha_nonzero_table(&region.palette);
            let Some((cx, cy, cw, ch)) = scan_indexed_opaque_bounds(
                &region.pixels,
                region.width as usize,
                region.height as usize,
                None,
                &opaque,
            ) else {
                continue;
            };

            let rgba = expand_indexed_cropped_to_rgba(
                &region.pixels,
                region.width as usize,
                &region.palette,
                cx as usize,
                cy as usize,
                cw as usize,
                ch as usize,
            );

            compositions.push(DvbComposition {
                x: region.x.saturating_add(cx),
                y: region.y.saturating_add(cy),
                width: cw,
                height: ch,
                rgba,
            });
        }

        DvbFrame {
            width: self.width,
            height: self.height,
            compositions,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DisplayCue {
    pub pts_ms: u32,
    pub timeout_ms: u32,
    pub page_state: u8,
    pub region_count: u32,
    pub screen_width: u16,
    pub screen_height: u16,
    /// Snapshot of the page at this cue (None = clear screen).
    pub frame: Option<CueSnapshot>,
    /// Bytes this cue newly retains (overhead plus region planes not already
    /// held by an earlier cue).
    pub retained_bytes: usize,
}

pub struct DvbContext {
    regions: HashMap<u8, Region>,
    cluts: HashMap<u8, Clut>,
    object_placements: HashMap<u16, Vec<ObjectPlacement>>,
    page: Option<PageComposition>,
    display_definition: Option<DisplayDefinition>,
    scratch_buffers: Vec<Vec<u8>>,
}

impl DvbContext {
    pub fn new() -> Self {
        Self {
            regions: HashMap::new(),
            cluts: HashMap::new(),
            object_placements: HashMap::new(),
            page: None,
            display_definition: None,
            scratch_buffers: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.regions.clear();
        self.cluts.clear();
        self.object_placements.clear();
        self.page = None;
        self.display_definition = None;
        self.scratch_buffers.clear();
    }

    pub(crate) fn reset_keeping_scratch(&mut self) {
        self.recycle_regions();
        self.cluts.clear();
        self.object_placements.clear();
        self.page = None;
        self.display_definition = None;
    }

    pub(crate) fn set_display_definition(&mut self, dds: Option<DisplayDefinition>) {
        self.display_definition = dds;
    }

    fn recycle_regions(&mut self) {
        for (_, region) in self.regions.drain() {
            Self::push_scratch_buffer(&mut self.scratch_buffers, region.pixels);
        }
    }

    fn push_scratch_buffer(scratch: &mut Vec<Vec<u8>>, pixels: Arc<Vec<u8>>) {
        if scratch.len() >= MAX_SCRATCH_BUFFERS {
            return;
        }
        if let Ok(mut buf) = Arc::try_unwrap(pixels) {
            if buf.capacity() <= MAX_SCRATCH_BUFFER_BYTES {
                buf.clear();
                scratch.push(buf);
            }
        }
    }

    fn recycle_pixel_arc(&mut self, pixels: Arc<Vec<u8>>) {
        Self::push_scratch_buffer(&mut self.scratch_buffers, pixels);
    }

    fn alloc_pixel_buffer(&mut self, pixels_needed: usize, bgcolor: u8) -> Arc<Vec<u8>> {
        if let Some(pos) = self
            .scratch_buffers
            .iter()
            .position(|buf| buf.capacity() >= pixels_needed)
            .or_else(|| (!self.scratch_buffers.is_empty()).then_some(0))
        {
            let mut buf = self.scratch_buffers.swap_remove(pos);
            buf.clear();
            buf.resize(pixels_needed, bgcolor);
            return Arc::new(buf);
        }
        Arc::new(vec![bgcolor; pixels_needed])
    }

    pub fn screen_size(&self) -> (u16, u16) {
        self.display_definition
            .as_ref()
            .map(|dds| (dds.width, dds.height))
            .unwrap_or((DEFAULT_SCREEN_WIDTH, DEFAULT_SCREEN_HEIGHT))
    }

    /// Apply one timed ES/PES payload and snapshot only a complete display set.
    pub fn apply_payload(&mut self, pts_ms: u32, payload: &[u8]) -> Option<DisplayCue> {
        let saw_eds = self.apply_payload_segments(payload);
        saw_eds.then(|| self.compose_cue(pts_ms))
    }

    pub(crate) fn apply_payload_segments(&mut self, payload: &[u8]) -> bool {
        let data = normalize_es_payload(payload);
        let mut offset = 0usize;
        let mut saw_eds = false;

        while offset < data.len() {
            if data[offset] == STUFFING {
                break;
            }

            let Some((segment, consumed)) = Segment::parse(&data[offset..]) else {
                break;
            };
            offset += consumed;

            match segment.segment_type {
                PAGE_COMPOSITION => {
                    if let Some(page) = PageComposition::parse(segment.data) {
                        if matches!(page.state, PAGE_STATE_ACQUISITION | PAGE_STATE_MODE_CHANGE) {
                            self.recycle_regions();
                            self.cluts.clear();
                            self.object_placements.clear();
                        }
                        self.page = Some(page);
                    }
                }
                REGION_COMPOSITION => {
                    if let Some(rcs) = RegionComposition::parse(segment.data) {
                        self.apply_region(rcs);
                    }
                }
                CLUT_DEFINITION => {
                    if segment.data.is_empty() {
                        continue;
                    }
                    let clut_id = segment.data[0];
                    let clut = self
                        .cluts
                        .entry(clut_id)
                        .or_insert_with(|| Clut::default_clut(clut_id));
                    clut.apply_definition(segment.data);
                }
                OBJECT_DATA => {
                    self.apply_object(segment.data);
                }
                DISPLAY_DEFINITION => {
                    if let Some(dds) = DisplayDefinition::parse(segment.data) {
                        self.display_definition = Some(dds);
                    }
                }
                END_OF_DISPLAY_SET => {
                    saw_eds = true;
                    break;
                }
                _ => {}
            }
        }

        saw_eds
    }

    pub(crate) fn compose_frame(&self) -> Option<DvbFrame> {
        let page = self.page.as_ref()?;
        if page.regions.is_empty() {
            return None;
        }

        let (screen_width, screen_height) = self.screen_size();
        let (window_x, window_y) = self
            .display_definition
            .as_ref()
            .map(|dds| (dds.window_x, dds.window_y))
            .unwrap_or((0, 0));

        let mut compositions = Vec::with_capacity(page.regions.len().min(MAX_FRAME_COMPOSITIONS));
        let mut total_pixels = 0usize;

        for region_ref in &page.regions {
            if compositions.len() >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(region) = self.regions.get(&region_ref.region_id) else {
                continue;
            };

            let Some(pixel_count) = (region.width as usize).checked_mul(region.height as usize)
            else {
                continue;
            };
            if pixel_count == 0 || region.pixels.len() < pixel_count {
                continue;
            }
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_FRAME_PIXELS => total,
                _ => break,
            };

            let palette = match self.cluts.get(&region.clut_id) {
                Some(clut) => clut.entries_for_depth(region.depth),
                None => Clut::default_entries_for_depth(region.depth),
            };

            let rgba = expand_indexed_to_rgba(&region.pixels[..pixel_count], palette);

            compositions.push(DvbComposition {
                x: region_ref.x.saturating_add(window_x),
                y: region_ref.y.saturating_add(window_y),
                width: region.width,
                height: region.height,
                rgba,
            });
        }

        if compositions.is_empty() {
            None
        } else {
            Some(DvbFrame {
                width: screen_width,
                height: screen_height,
                compositions,
            })
        }
    }

    pub(crate) fn compose_frame_cropped(&self) -> Option<DvbFrame> {
        let page = self.page.as_ref()?;
        if page.regions.is_empty() {
            return None;
        }

        let (screen_width, screen_height) = self.screen_size();
        let (window_x, window_y) = self
            .display_definition
            .as_ref()
            .map(|dds| (dds.window_x, dds.window_y))
            .unwrap_or((0, 0));

        let mut compositions = Vec::with_capacity(page.regions.len().min(MAX_FRAME_COMPOSITIONS));
        let mut total_pixels = 0usize;
        let mut valid_regions = 0usize;

        for region_ref in &page.regions {
            if valid_regions >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(region) = self.regions.get(&region_ref.region_id) else {
                continue;
            };

            let Some(pixel_count) = (region.width as usize).checked_mul(region.height as usize)
            else {
                continue;
            };
            if pixel_count == 0 || region.pixels.len() < pixel_count {
                continue;
            }
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_FRAME_PIXELS => total,
                _ => break,
            };
            valid_regions += 1;

            let palette = match self.cluts.get(&region.clut_id) {
                Some(clut) => clut.entries_for_depth(region.depth),
                None => Clut::default_entries_for_depth(region.depth),
            };
            let opaque = palette_alpha_nonzero_table(palette);
            let Some((cx, cy, cw, ch)) = scan_indexed_opaque_bounds(
                &region.pixels[..pixel_count],
                region.width as usize,
                region.height as usize,
                None,
                &opaque,
            ) else {
                continue;
            };

            let rgba = expand_indexed_cropped_to_rgba(
                &region.pixels[..pixel_count],
                region.width as usize,
                palette,
                cx as usize,
                cy as usize,
                cw as usize,
                ch as usize,
            );

            compositions.push(DvbComposition {
                x: region_ref.x.saturating_add(window_x).saturating_add(cx),
                y: region_ref.y.saturating_add(window_y).saturating_add(cy),
                width: cw,
                height: ch,
                rgba,
            });
        }

        if valid_regions == 0 {
            None
        } else {
            Some(DvbFrame {
                width: screen_width,
                height: screen_height,
                compositions,
            })
        }
    }

    #[cfg(feature = "encode")]
    pub(crate) fn compose_indexed(&self) -> Option<Vec<crate::encode::EncodeRegion>> {
        let page = self.page.as_ref()?;
        if page.regions.is_empty() {
            return None;
        }

        let (window_x, window_y) = self
            .display_definition
            .as_ref()
            .map(|dds| (dds.window_x, dds.window_y))
            .unwrap_or((0, 0));

        let mut regions = Vec::with_capacity(page.regions.len().min(MAX_FRAME_COMPOSITIONS));
        let mut total_pixels = 0usize;

        for region_ref in &page.regions {
            if regions.len() >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(region) = self.regions.get(&region_ref.region_id) else {
                continue;
            };

            let Some(pixel_count) = (region.width as usize).checked_mul(region.height as usize)
            else {
                continue;
            };
            if pixel_count == 0 || region.pixels.len() < pixel_count {
                continue;
            }
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_FRAME_PIXELS => total,
                _ => break,
            };

            let clut_entries = match self.cluts.get(&region.clut_id) {
                Some(clut) => clut.entries_for_depth(region.depth),
                None => Clut::default_entries_for_depth(region.depth),
            };
            if clut_entries.is_empty() {
                continue;
            }
            let pal_len = clut_entries.len();
            let palette: Vec<[u8; 4]> = clut_entries.iter().map(|&c| c.to_le_bytes()).collect();
            let src = &region.pixels[..pixel_count];
            let indices = if pal_len >= 256 {
                src.to_vec()
            } else {
                let max_valid = (pal_len - 1) as u8;
                if src.iter().all(|&i| i <= max_valid) {
                    src.to_vec()
                } else {
                    src.iter()
                        .map(|&i| if i <= max_valid { i } else { 0 })
                        .collect()
                }
            };

            regions.push(crate::encode::EncodeRegion::from_indexed(
                region_ref.x.saturating_add(window_x),
                region_ref.y.saturating_add(window_y),
                region.width,
                region.height,
                indices,
                palette,
            ));
        }

        if regions.is_empty() {
            None
        } else {
            Some(regions)
        }
    }

    fn apply_region(&mut self, rcs: RegionComposition) {
        let pixels_needed = (rcs.width as usize).saturating_mul(rcs.height as usize);
        if pixels_needed == 0 || pixels_needed > MAX_DVB_BITMAP_PIXELS {
            return;
        }

        let other_pixels: usize = self
            .regions
            .iter()
            .filter(|(id, _)| **id != rcs.region_id)
            .map(|(_, region)| region.pixels.len())
            .sum();
        if other_pixels + pixels_needed > MAX_DVB_BITMAP_PIXELS {
            return;
        }

        let depth = match rcs.depth {
            1 => 2,
            2 => 4,
            3 => 8,
            other => other,
        };
        let bgcolor = rcs.bgcolor();

        let is_new = !self.regions.contains_key(&rcs.region_id);
        if is_new {
            let pixels = self.alloc_pixel_buffer(pixels_needed, bgcolor);
            self.regions.insert(
                rcs.region_id,
                Region {
                    version: -1,
                    width: rcs.width,
                    height: rcs.height,
                    depth,
                    clut_id: rcs.clut_id,
                    bgcolor,
                    pixels,
                    objects: Vec::new(),
                },
            );
        }

        let needs_new_buf = !is_new && {
            let region = self.regions.get(&rcs.region_id).unwrap();
            region.width != rcs.width
                || region.height != rcs.height
                || region.pixels.len() != pixels_needed
        };
        let replacement_buf = if needs_new_buf {
            Some(self.alloc_pixel_buffer(pixels_needed, bgcolor))
        } else {
            None
        };

        let region = self.regions.get_mut(&rcs.region_id).unwrap();

        for placed in &region.objects {
            if let Entry::Occupied(mut entry) = self.object_placements.entry(placed.object_id) {
                entry
                    .get_mut()
                    .retain(|existing| existing.region_id != rcs.region_id);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }

        let version = rcs.version as i8;
        let old_pixels = if let Some(new_pixels) = replacement_buf {
            region.width = rcs.width;
            region.height = rcs.height;
            Some(std::mem::replace(&mut region.pixels, new_pixels))
        } else {
            if !is_new && rcs.fill_flag {
                Arc::make_mut(&mut region.pixels).fill(bgcolor);
            }
            None
        };

        region.version = version;
        region.depth = depth;
        region.clut_id = rcs.clut_id;
        region.bgcolor = bgcolor;
        region.objects.clear();

        for object in rcs.objects {
            if region.objects.len() >= MAX_REGION_OBJECTS {
                break;
            }
            let placement = RegionObjectPlacement {
                object_id: object.object_id,
                x: object.x,
                y: object.y,
            };
            if region.objects.contains(&placement) {
                continue;
            }
            region.objects.push(placement);
            let placements = self
                .object_placements
                .entry(placement.object_id)
                .or_default();
            if placements.len() < MAX_OBJECT_PLACEMENTS {
                placements.push(ObjectPlacement {
                    region_id: rcs.region_id,
                    x: placement.x,
                    y: placement.y,
                });
            }
        }

        if let Some(old) = old_pixels {
            self.recycle_pixel_arc(old);
        }
    }

    fn apply_object(&mut self, data: &[u8]) {
        if data.len() < 7 {
            return;
        }

        let object_id = u16::from_be_bytes([data[0], data[1]]);
        let coding_method = (data[2] >> 2) & 0x03;
        let non_mod = ((data[2] >> 1) & 0x01) != 0;

        if coding_method != 0 {
            return;
        }

        let top_field_len = u16::from_be_bytes([data[3], data[4]]) as usize;
        let bottom_field_len = u16::from_be_bytes([data[5], data[6]]) as usize;
        if 7 + top_field_len + bottom_field_len > data.len() {
            return;
        }

        let top_field = &data[7..7 + top_field_len];
        let bottom_field = if bottom_field_len > 0 {
            &data[7 + top_field_len..7 + top_field_len + bottom_field_len]
        } else {
            top_field
        };

        let Some(placements) = self.object_placements.get(&object_id) else {
            return;
        };

        for placement in placements {
            let Some(region) = self.regions.get_mut(&placement.region_id) else {
                continue;
            };
            let pixels = Arc::make_mut(&mut region.pixels);

            decode_object_field(
                pixels,
                region.width as usize,
                region.height as usize,
                ObjectField {
                    depth: region.depth,
                    x: placement.x as usize,
                    y: placement.y as usize,
                    data: top_field,
                    field_index: 0,
                    non_modifying: non_mod,
                },
            );

            let bottom = if bottom_field_len > 0 {
                bottom_field
            } else {
                top_field
            };
            decode_object_field(
                pixels,
                region.width as usize,
                region.height as usize,
                ObjectField {
                    depth: region.depth,
                    x: placement.x as usize,
                    y: placement.y as usize,
                    data: bottom,
                    field_index: 1,
                    non_modifying: non_mod,
                },
            );
        }
    }

    fn compose_cue(&self, pts_ms: u32) -> DisplayCue {
        let (screen_width, screen_height) = self.screen_size();
        let Some(page) = self.page.as_ref() else {
            return DisplayCue {
                pts_ms,
                timeout_ms: 5000,
                page_state: 0,
                region_count: 0,
                screen_width,
                screen_height,
                frame: None,
                retained_bytes: size_of::<DisplayCue>(),
            };
        };

        let timeout_ms = (page.timeout_seconds as u32).saturating_mul(1000);

        if page.regions.is_empty() {
            return DisplayCue {
                pts_ms,
                timeout_ms,
                page_state: page.state,
                region_count: 0,
                screen_width,
                screen_height,
                frame: None,
                retained_bytes: size_of::<DisplayCue>(),
            };
        }

        let mut regions = Vec::new();
        let mut total_pixels = 0usize;
        let mut retained_bytes = size_of::<DisplayCue>();
        for region_ref in &page.regions {
            if regions.len() >= MAX_FRAME_COMPOSITIONS {
                break;
            }
            let Some(region) = self.regions.get(&region_ref.region_id) else {
                continue;
            };

            let palette = match self.cluts.get(&region.clut_id) {
                Some(clut) => clut.entries_for_depth(region.depth).to_vec(),
                None => Clut::default_entries_for_depth(region.depth).to_vec(),
            };

            let Some(pixel_count) = (region.width as usize).checked_mul(region.height as usize)
            else {
                continue;
            };
            if pixel_count == 0 || region.pixels.len() < pixel_count {
                continue;
            }
            total_pixels = match total_pixels.checked_add(pixel_count) {
                Some(total) if total <= MAX_FRAME_PIXELS => total,
                _ => break,
            };

            if Arc::strong_count(&region.pixels) == 1 {
                retained_bytes += region.pixels.len();
            }
            retained_bytes += size_of::<RegionSnapshot>() + palette.len() * size_of::<u32>();

            let x = region_ref.x.saturating_add(
                self.display_definition
                    .as_ref()
                    .map(|dds| dds.window_x)
                    .unwrap_or(0),
            );
            let y = region_ref.y.saturating_add(
                self.display_definition
                    .as_ref()
                    .map(|dds| dds.window_y)
                    .unwrap_or(0),
            );

            regions.push(RegionSnapshot {
                x,
                y,
                width: region.width,
                height: region.height,
                pixels: Arc::clone(&region.pixels),
                palette,
            });
        }

        let frame = if regions.is_empty() {
            None
        } else {
            Some(CueSnapshot {
                width: screen_width,
                height: screen_height,
                regions,
            })
        };

        DisplayCue {
            pts_ms,
            timeout_ms,
            page_state: page.state,
            region_count: page.regions.len() as u32,
            screen_width,
            screen_height,
            frame,
            retained_bytes,
        }
    }
}

impl Default for DvbContext {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvb::segment::{PageRegionRef, RegionObjectRef};

    fn region(
        region_id: u8,
        width: u16,
        height: u16,
        objects: Vec<RegionObjectRef>,
    ) -> RegionComposition {
        RegionComposition {
            region_id,
            version: 0,
            fill_flag: false,
            width,
            height,
            depth: 3,
            clut_id: 0,
            region_level_8: 0,
            region_level_4: 0,
            region_level_2: 0,
            objects,
        }
    }

    fn object_ref(object_id: u16, x: u16, y: u16) -> RegionObjectRef {
        RegionObjectRef {
            object_id,
            object_type: 0,
            provider_flag: 0,
            x,
            y,
            foreground: 0,
            background: 0,
        }
    }

    fn show_region(context: &mut DvbContext, region_id: u8) {
        context.page = Some(PageComposition {
            timeout_seconds: 5,
            version: 0,
            state: 0,
            regions: vec![PageRegionRef {
                region_id,
                x: 0,
                y: 0,
            }],
        });
    }

    #[test]
    fn region_pixels_share_one_budget() {
        let mut context = DvbContext::new();
        context.apply_region(region(1, 4096, 4096, Vec::new()));
        context.apply_region(region(2, 1, 1, Vec::new()));

        assert!(context.regions.contains_key(&1));
        assert!(!context.regions.contains_key(&2));

        context.apply_region(region(1, 4096, 4095, Vec::new()));
        assert_eq!(context.regions[&1].pixels.len(), 4096 * 4095);
    }

    #[test]
    fn duplicate_object_references_are_coalesced_and_capped() {
        let mut context = DvbContext::new();
        let duplicates = vec![object_ref(7, 0, 0); 10_000];
        context.apply_region(region(1, 16, 16, duplicates));
        assert_eq!(context.regions[&1].objects.len(), 1);
        assert_eq!(context.object_placements[&7].len(), 1);

        let distinct = (0..1000).map(|x| object_ref(8, x, 0)).collect();
        context.apply_region(region(2, 16, 16, distinct));
        assert_eq!(context.regions[&2].objects.len(), MAX_REGION_OBJECTS);
        assert_eq!(context.object_placements[&8].len(), MAX_OBJECT_PLACEMENTS);
    }

    #[test]
    fn unchanged_regions_are_shared_between_cues() {
        let mut context = DvbContext::new();
        context.apply_region(region(1, 1024, 1024, Vec::new()));
        show_region(&mut context, 1);

        let first = context.compose_cue(0);
        assert!(first.retained_bytes > 1024 * 1024);

        let repeat = context.compose_cue(1000);
        assert!(repeat.retained_bytes < 4096);
        assert_eq!(Arc::strong_count(&context.regions[&1].pixels), 3);

        let mut fill = region(1, 1024, 1024, Vec::new());
        fill.fill_flag = true;
        fill.region_level_8 = 5;
        context.apply_region(fill);
        let changed = context.compose_cue(2000);
        assert!(changed.retained_bytes > 1024 * 1024);

        let old = first.frame.expect("first frame").compose();
        let new = changed.frame.expect("changed frame").compose();
        assert_ne!(old.compositions[0].rgba, new.compositions[0].rgba);
    }

    #[test]
    fn compose_cropped_matches_full_compose_across_edge_cases() {
        let mut palette = vec![0u32; 256];
        palette[0] = crate::utils::rgb_to_rgba(0, 0, 0, 0);
        palette[1] = crate::utils::rgb_to_rgba(255, 128, 64, 255);
        palette[2] = crate::utils::rgb_to_rgba(32, 64, 255, 180);

        let composite = |frame: &DvbFrame| -> Vec<u8> {
            let sw = frame.width as usize;
            let sh = frame.height as usize;
            let mut out = vec![0u8; sw * sh * 4];
            for comp in &frame.compositions {
                for py in 0..comp.height as usize {
                    for px in 0..comp.width as usize {
                        let s = (py * comp.width as usize + px) * 4;
                        if comp.rgba[s + 3] == 0 {
                            continue;
                        }
                        let d = ((comp.y as usize + py) * sw + (comp.x as usize + px)) * 4;
                        out[d..d + 4].copy_from_slice(&comp.rgba[s..s + 4]);
                    }
                }
            }
            out
        };

        let w = 97usize;
        let h = 43usize;
        let cases: Vec<(&str, Vec<u8>, Option<(u16, u16, u16, u16)>)> = vec![
            ("empty", vec![0u8; w * h], None),
            (
                "corner_0_0",
                {
                    let mut p = vec![0u8; w * h];
                    p[0] = 1;
                    p
                },
                Some((0, 0, 1, 1)),
            ),
            (
                "corner_max",
                {
                    let mut p = vec![0u8; w * h];
                    p[w * h - 1] = 2;
                    p
                },
                Some(((w - 1) as u16, (h - 1) as u16, 1, 1)),
            ),
            (
                "interior_padded",
                {
                    let mut p = vec![0u8; w * h];
                    for y in 13..29 {
                        for x in 19..73 {
                            p[y * w + x] = if (x + y) % 3 == 0 { 1 } else { 2 };
                        }
                    }
                    p
                },
                Some((19, 13, 54, 16)),
            ),
        ];

        for (label, pixels, expected) in cases {
            let snap = CueSnapshot {
                width: 160,
                height: 80,
                regions: vec![RegionSnapshot {
                    x: 10,
                    y: 12,
                    width: w as u16,
                    height: h as u16,
                    pixels: Arc::new(pixels),
                    palette: palette.clone(),
                }],
            };
            let full = snap.compose();
            let cropped = snap.compose_cropped();
            assert_eq!(composite(&cropped), composite(&full), "{label}");
            match expected {
                None => assert!(cropped.compositions.is_empty(), "{label}"),
                Some((bx, by, bw, bh)) => {
                    assert_eq!(cropped.compositions.len(), 1, "{label}");
                    let c = &cropped.compositions[0];
                    assert_eq!(
                        (c.x, c.y, c.width, c.height),
                        (10 + bx, 12 + by, bw, bh),
                        "{label}"
                    );
                }
            }
        }
    }

    #[test]
    fn compose_frame_cropped_caps_transparent_regions_at_max_frame_compositions() {
        let mut context = DvbContext::new();
        let mut transparent = region(1, 4, 4, Vec::new());
        transparent.region_level_8 = 0;
        context.apply_region(transparent);

        let mut opaque = region(2, 4, 4, Vec::new());
        opaque.region_level_8 = 1;
        context.apply_region(opaque);

        let mut page_regions = vec![
            PageRegionRef {
                region_id: 1,
                x: 0,
                y: 0,
            };
            MAX_FRAME_COMPOSITIONS
        ];
        page_regions.push(PageRegionRef {
            region_id: 2,
            x: 10,
            y: 10,
        });
        context.page = Some(PageComposition {
            timeout_seconds: 5,
            version: 0,
            state: 0,
            regions: page_regions,
        });

        let cropped = context.compose_frame_cropped().expect("cropped frame");
        assert!(cropped.compositions.is_empty());

        let snapshot_cropped = context
            .compose_cue(0)
            .frame
            .expect("cue snapshot")
            .compose_cropped();
        assert!(snapshot_cropped.compositions.is_empty());
    }

    #[test]
    fn apply_region_removes_empty_object_placement_entries() {
        let mut context = DvbContext::new();
        context.apply_region(region(1, 16, 16, vec![object_ref(10, 0, 0)]));
        assert!(context.object_placements.contains_key(&10));

        context.apply_region(region(1, 16, 16, vec![object_ref(20, 0, 0)]));
        assert!(!context.object_placements.contains_key(&10));
        assert_eq!(context.object_placements.len(), 1);
        assert!(context.object_placements.contains_key(&20));

        context.apply_region(region(2, 16, 16, vec![object_ref(20, 4, 4)]));
        context.apply_region(region(1, 16, 16, Vec::new()));
        assert_eq!(context.object_placements[&20].len(), 1);
        assert_eq!(context.object_placements[&20][0].region_id, 2);
    }
}
