use std::sync::OnceLock;

use crate::utils::{rgb_to_rgba, ycbcr_to_rgba};

#[derive(Debug, Clone)]
pub struct Clut {
    pub id: u8,
    pub version: i8,
    pub clut4: [u32; 4],
    pub clut16: [u32; 16],
    pub clut256: [u32; 256],
}

impl Clut {
    pub fn default_clut(id: u8) -> Self {
        let mut clut = Self {
            id,
            version: -1,
            clut4: [0; 4],
            clut16: [0; 16],
            clut256: [0; 256],
        };

        clut.clut4[0] = rgb_to_rgba(0, 0, 0, 0);
        clut.clut4[1] = rgb_to_rgba(255, 255, 255, 255);
        clut.clut4[2] = rgb_to_rgba(0, 0, 0, 255);
        clut.clut4[3] = rgb_to_rgba(127, 127, 127, 255);

        let entry = |i: usize, base: u8, lo: u8, hi: u8, a: u8| {
            let channel = |bit: u32| {
                base + if i & (1 << bit) != 0 { lo } else { 0 }
                    + if i & (1 << (bit + 4)) != 0 { hi } else { 0 }
            };
            rgb_to_rgba(channel(0), channel(1), channel(2), a)
        };

        clut.clut16[0] = rgb_to_rgba(0, 0, 0, 0);
        for i in 1..16 {
            let lo = if i < 8 { 255 } else { 127 };
            clut.clut16[i] = entry(i, 0, lo, 0, 255);
        }

        clut.clut256[0] = rgb_to_rgba(0, 0, 0, 0);
        for i in 1..256usize {
            let (base, lo, hi, a) = if i < 8 {
                (0, 255, 0, 63)
            } else {
                match i & 0x88 {
                    0x00 => (0, 85, 170, 255),
                    0x08 => (0, 85, 170, 127),
                    0x80 => (127, 43, 85, 255),
                    _ => (0, 43, 85, 255),
                }
            };
            clut.clut256[i] = entry(i, base, lo, hi, a);
        }

        clut
    }

    pub fn entries_for_depth(&self, depth: u8) -> &[u32] {
        match depth {
            2 => &self.clut4,
            4 => &self.clut16,
            _ => &self.clut256,
        }
    }

    pub(crate) fn default_entries_for_depth(depth: u8) -> &'static [u32] {
        static DEFAULT_CLUT: OnceLock<Clut> = OnceLock::new();
        DEFAULT_CLUT
            .get_or_init(|| Clut::default_clut(0))
            .entries_for_depth(depth)
    }

    /// Apply a CLUT definition segment payload.
    pub fn apply_definition(&mut self, data: &[u8]) -> bool {
        if data.len() < 2 {
            return false;
        }

        let clut_id = data[0];
        let version = ((data[1] >> 4) & 0x0F) as i8;
        self.id = clut_id;

        if self.version == version {
            return true;
        }
        self.version = version;

        let mut offset = 2;
        while offset + 2 <= data.len() {
            let entry_id = data[offset] as usize;
            let depth_flags = data[offset + 1] & 0xE0;
            let full_range = (data[offset + 1] & 0x01) != 0;
            offset += 2;

            let (y, cr, cb, t) = if full_range {
                if offset + 4 > data.len() {
                    break;
                }
                let y = data[offset];
                let cr = data[offset + 1];
                let cb = data[offset + 2];
                let t = data[offset + 3];
                offset += 4;
                (y, cr, cb, t)
            } else {
                if offset + 2 > data.len() {
                    break;
                }
                let y = data[offset] & 0xFC;
                let cr = (((data[offset] & 3) << 2) | ((data[offset + 1] >> 6) & 3)) << 4;
                let cb = (data[offset + 1] << 2) & 0xF0;
                let t = (data[offset + 1] << 6) & 0xC0;
                offset += 2;
                (y, cr, cb, t)
            };

            let rgba = ycbcr_t_to_rgba(y, cb, cr, t);

            if depth_flags & 0x80 != 0 && entry_id < 4 {
                self.clut4[entry_id] = rgba;
            }
            if depth_flags & 0x40 != 0 && entry_id < 16 {
                self.clut16[entry_id] = rgba;
            }
            if depth_flags & 0x20 != 0 {
                self.clut256[entry_id] = rgba;
            }
        }

        true
    }
}

/// Convert DVB Y/Cb/Cr/T to packed RGBA.
/// `T` is transparency (0 = opaque, 255 = transparent). `Y == 0` forces full transparency.
#[inline]
pub fn ycbcr_t_to_rgba(y: u8, cb: u8, cr: u8, t: u8) -> u32 {
    if y == 0 {
        return rgb_to_rgba(0, 0, 0, 0);
    }
    let a = 255u8.saturating_sub(t);
    ycbcr_to_rgba(y, cb, cr, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_polarity_and_y_zero() {
        let transparent = ycbcr_t_to_rgba(0, 128, 128, 0);
        assert_eq!(transparent.to_le_bytes()[3], 0);

        let opaque_white = ycbcr_t_to_rgba(255, 128, 128, 0);
        let bytes = opaque_white.to_le_bytes();
        assert_eq!(bytes[3], 255);
        assert!(bytes[0] > 250);

        let half = ycbcr_t_to_rgba(128, 128, 128, 128);
        assert_eq!(half.to_le_bytes()[3], 127);
    }

    #[test]
    fn default_clut_basics() {
        let clut = Clut::default_clut(0);
        assert_eq!(clut.clut4[0].to_le_bytes(), [0, 0, 0, 0]);
        assert_eq!(clut.clut4[1].to_le_bytes(), [255, 255, 255, 255]);
        assert_eq!(clut.clut4[2].to_le_bytes(), [0, 0, 0, 255]);
        assert_eq!(clut.clut4[3].to_le_bytes(), [127, 127, 127, 255]);

        assert_eq!(clut.clut16[0].to_le_bytes(), [0, 0, 0, 0]);
        assert_eq!(clut.clut16[5].to_le_bytes(), [255, 0, 255, 255]);
        assert_eq!(clut.clut16[8].to_le_bytes(), [0, 0, 0, 255]);
        assert_eq!(clut.clut16[15].to_le_bytes(), [127, 127, 127, 255]);

        assert_eq!(clut.clut256[0].to_le_bytes(), [0, 0, 0, 0]);
        assert_eq!(clut.clut256[7].to_le_bytes(), [255, 255, 255, 63]);
        assert_eq!(clut.clut256[0x11].to_le_bytes(), [255, 0, 0, 255]);
        assert_eq!(clut.clut256[0x2A].to_le_bytes(), [0, 255, 0, 127]);
        assert_eq!(clut.clut256[0x80].to_le_bytes(), [127, 127, 127, 255]);
        assert_eq!(clut.clut256[0xF7].to_le_bytes(), [255, 255, 255, 255]);
        assert_eq!(clut.clut256[0x88].to_le_bytes(), [0, 0, 0, 255]);
        assert_eq!(clut.clut256[0xFF].to_le_bytes(), [128, 128, 128, 255]);
    }
}
