//! Utility functions for binary reading and color conversion.

use byteorder::{BigEndian, ReadBytesExt};
use std::io::{Cursor, Read};

/// Binary reader wrapper for big-endian data (used in PGS).
pub struct BigEndianReader<'a> {
    cursor: Cursor<&'a [u8]>,
}

impl<'a> BigEndianReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(data),
        }
    }

    #[inline]
    pub fn position(&self) -> usize {
        self.cursor.position() as usize
    }

    #[inline]
    pub fn set_position(&mut self, pos: usize) {
        self.cursor.set_position(pos as u64);
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.cursor.get_ref().len() - self.position()
    }

    #[inline]
    pub fn read_u8(&mut self) -> Option<u8> {
        self.cursor.read_u8().ok()
    }

    #[inline]
    pub fn read_u16(&mut self) -> Option<u16> {
        self.cursor.read_u16::<BigEndian>().ok()
    }

    #[inline]
    pub fn read_u24(&mut self) -> Option<u32> {
        let mut buf = [0u8; 3];
        self.cursor.read_exact(&mut buf).ok()?;
        Some(((buf[0] as u32) << 16) | ((buf[1] as u32) << 8) | (buf[2] as u32))
    }

    #[inline]
    pub fn read_u32(&mut self) -> Option<u32> {
        self.cursor.read_u32::<BigEndian>().ok()
    }

    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.cursor.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    #[inline]
    pub fn skip(&mut self, len: usize) -> bool {
        let new_pos = self.position() + len;
        if new_pos <= self.cursor.get_ref().len() {
            self.cursor.set_position(new_pos as u64);
            true
        } else {
            false
        }
    }
}

/// The matrix a subtitle stream's YCbCr values are written with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    /// ITU-R BT.601, for standard definition.
    Bt601,
    /// ITU-R BT.709, for high definition.
    Bt709,
}

impl ColorMatrix {
    /// The matrix for a screen of `height` lines: BT.601 up to 576 lines,
    /// BT.709 above, and when the height is not known (0). This is the
    /// choice FFmpeg's PGS decoder makes.
    #[inline]
    pub fn for_height(height: u16) -> Self {
        if height == 0 || height > 576 {
            Self::Bt709
        } else {
            Self::Bt601
        }
    }
}

/// Convert video-range YCbCr to RGBA (packed as u32 in little-endian: ABGR layout for canvas).
///
/// Subtitle palettes carry video levels: luma from 16 (black) to 235
/// (white) and chroma from 16 to 240, centred on 128. They are scaled to
/// the full 0-255 range here, as FFmpeg and hardware players do.
#[inline]
pub fn ycbcr_to_rgba(y: u8, cb: u8, cr: u8, a: u8, matrix: ColorMatrix) -> u32 {
    let y = ((y as f32) - 16.0) * (255.0 / 219.0);
    let cb = ((cb as f32) - 128.0) * (255.0 / 224.0);
    let cr = ((cr as f32) - 128.0) * (255.0 / 224.0);

    let (r, g, b) = match matrix {
        ColorMatrix::Bt601 => (
            y + 1.40200 * cr,
            y - 0.34414 * cb - 0.71414 * cr,
            y + 1.77200 * cb,
        ),
        ColorMatrix::Bt709 => (
            y + 1.57480 * cr,
            y - 0.18732 * cb - 0.46812 * cr,
            y + 1.85560 * cb,
        ),
    };
    let r = clamp(r.round() as i32, 0, 255) as u8;
    let g = clamp(g.round() as i32, 0, 255) as u8;
    let b = clamp(b.round() as i32, 0, 255) as u8;

    // Pack as RGBA (for ImageData which expects [R, G, B, A] bytes)
    // In little-endian memory: byte order is R, G, B, A
    u32::from_le_bytes([r, g, b, a])
}

/// Convert RGB to packed RGBA u32.
#[inline]
pub fn rgb_to_rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
    u32::from_le_bytes([r, g, b, a])
}

#[inline]
pub fn clamp<T: Ord>(value: T, min: T, max: T) -> T {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// Fast binary search for finding timestamp index.
pub fn binary_search_timestamp(timestamps: &[u32], target: u32) -> usize {
    if timestamps.is_empty() {
        return 0;
    }

    let mut low = 0;
    let mut high = timestamps.len();

    while low < high {
        let mid = low + (high - low) / 2;
        if timestamps[mid] <= target {
            low = mid + 1;
        } else {
            high = mid;
        }
    }

    if low > 0 { low - 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_binary_search_timestamp() {
        let timestamps = vec![0, 1000, 2000, 3000, 4000];

        assert_eq!(binary_search_timestamp(&timestamps, 0), 0);
        assert_eq!(binary_search_timestamp(&timestamps, 500), 0);
        assert_eq!(binary_search_timestamp(&timestamps, 1000), 1);
        assert_eq!(binary_search_timestamp(&timestamps, 1500), 1);
        assert_eq!(binary_search_timestamp(&timestamps, 4500), 4);
    }

    #[test]
    fn test_ycbcr_to_rgba() {
        // White (Y=255, Cb=128, Cr=128) -> RGB(255, 255, 255)
        let white = ycbcr_to_rgba(255, 128, 128, 255, ColorMatrix::Bt709);
        let bytes = white.to_le_bytes();
        assert_eq!(bytes[0], 255); // R
        assert_eq!(bytes[1], 255); // G
        assert_eq!(bytes[2], 255); // B
        assert_eq!(bytes[3], 255); // A
    }

    #[test]
    fn video_range_levels_become_full_range() {
        for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709] {
            // Video white (235) and black (16), and a grey between them.
            assert_eq!(
                ycbcr_to_rgba(235, 128, 128, 255, matrix).to_le_bytes(),
                [255, 255, 255, 255]
            );
            assert_eq!(
                ycbcr_to_rgba(16, 128, 128, 200, matrix).to_le_bytes(),
                [0, 0, 0, 200]
            );
            assert_eq!(
                ycbcr_to_rgba(126, 128, 128, 255, matrix).to_le_bytes(),
                [128, 128, 128, 255]
            );
        }
    }

    #[test]
    fn primaries_follow_the_matrix() {
        // Pure red, green and blue as each matrix writes them.
        let bt709 = [(63, 102, 240), (173, 42, 26), (32, 240, 118)];
        let bt601 = [(81, 90, 240), (145, 54, 34), (41, 240, 110)];
        let expected = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];

        for (matrix, colors) in [(ColorMatrix::Bt709, bt709), (ColorMatrix::Bt601, bt601)] {
            for ((y, cb, cr), expected) in colors.into_iter().zip(expected) {
                let rgba = ycbcr_to_rgba(y, cb, cr, 255, matrix).to_le_bytes();
                for channel in 0..3 {
                    assert!(
                        rgba[channel].abs_diff(expected[channel]) <= 2,
                        "{matrix:?} {y},{cb},{cr} gave {rgba:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn matrix_follows_the_screen_height() {
        assert_eq!(ColorMatrix::for_height(480), ColorMatrix::Bt601);
        assert_eq!(ColorMatrix::for_height(576), ColorMatrix::Bt601);
        assert_eq!(ColorMatrix::for_height(720), ColorMatrix::Bt709);
        assert_eq!(ColorMatrix::for_height(1080), ColorMatrix::Bt709);
        assert_eq!(ColorMatrix::for_height(0), ColorMatrix::Bt709);
    }
}
