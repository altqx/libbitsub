const MAX_2BIT_TOKEN_BITS: u32 = 16;
const MAX_4BIT_TOKEN_BITS: u32 = 20;

struct BitReader<'a> {
    data: &'a [u8],
    byte_idx: usize,
    buf: u64,
    bit_count: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        let mut reader = Self {
            data,
            byte_idx: 0,
            buf: 0,
            bit_count: 0,
        };
        reader.refill();
        reader
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.byte_idx + 8 <= self.data.len() {
            let avail_bytes = ((64 - self.bit_count) >> 3) as usize;
            if avail_bytes > 0 {
                let word = u64::from_be_bytes(
                    self.data[self.byte_idx..self.byte_idx + 8]
                        .try_into()
                        .unwrap(),
                );
                let discard_bits = 64 - (avail_bytes as u32) * 8;
                let aligned = (word >> discard_bits) << discard_bits;
                self.buf |= aligned >> self.bit_count;
                self.byte_idx += avail_bytes;
                self.bit_count += (avail_bytes as u32) * 8;
            }
        } else {
            while self.bit_count <= 56 && self.byte_idx < self.data.len() {
                let shift = 56 - self.bit_count;
                self.buf |= (self.data[self.byte_idx] as u64) << shift;
                self.byte_idx += 1;
                self.bit_count += 8;
            }
        }
    }

    #[inline(always)]
    fn bits_left(&self) -> usize {
        (self.data.len() - self.byte_idx)
            .saturating_mul(8)
            .saturating_add(self.bit_count as usize)
    }

    #[inline(always)]
    fn take_unchecked(&mut self, n: u32) -> u32 {
        let val = (self.buf >> (64 - n)) as u32;
        self.buf <<= n;
        self.bit_count -= n;
        val
    }

    #[inline(always)]
    fn get_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.bit_count < n {
            self.refill();
            if self.bit_count < n {
                return None;
            }
        }
        Some(self.take_unchecked(n))
    }

    #[inline(always)]
    fn get_bit(&mut self) -> Option<u32> {
        self.get_bits(1)
    }

    #[inline(always)]
    fn byte_pos(&self) -> usize {
        self.byte_idx - (self.bit_count as usize >> 3)
    }
}

pub struct ObjectField<'a> {
    pub depth: u8,
    pub x: usize,
    pub y: usize,
    pub data: &'a [u8],
    pub field_index: usize,
    pub non_modifying: bool,
}

#[inline(always)]
fn write_run(
    dest: &mut [u8],
    pixels_read: &mut usize,
    width: usize,
    mapped_value: u8,
    run_length: usize,
    skip: bool,
) {
    let start = *pixels_read;
    let end = start.saturating_add(run_length).min(width);
    if !skip {
        let len = end - start;
        if len > 8 {
            dest[start..end].fill(mapped_value);
        } else {
            for pixel in &mut dest[start..end] {
                *pixel = mapped_value;
            }
        }
    }
    *pixels_read = end;
}

pub fn read_2bit_string(
    dest: &mut [u8],
    src: &[u8],
    non_mod: bool,
    map_table: Option<&[u8]>,
    x_pos: usize,
) -> (usize, usize) {
    let mut map = [0u8, 1, 2, 3];
    if let Some(table) = map_table {
        for (slot, &val) in map.iter_mut().zip(table.iter()) {
            *slot = val;
        }
        if non_mod {
            read_2bit_string_inner::<true, false>(dest, src, &map, x_pos)
        } else {
            read_2bit_string_inner::<false, false>(dest, src, &map, x_pos)
        }
    } else if non_mod {
        read_2bit_string_inner::<true, true>(dest, src, &map, x_pos)
    } else {
        read_2bit_string_inner::<false, true>(dest, src, &map, x_pos)
    }
}

#[inline(always)]
fn read_2bit_string_inner<const NON_MOD: bool, const IDENTITY: bool>(
    dest: &mut [u8],
    src: &[u8],
    map: &[u8; 4],
    mut x_pos: usize,
) -> (usize, usize) {
    let width = dest.len();
    let mut reader = BitReader::new(src);
    let zero_mapped = if IDENTITY { 0 } else { map[0] };

    #[inline(always)]
    fn map2<const IDENTITY: bool>(map: &[u8; 4], v: usize) -> u8 {
        if IDENTITY { v as u8 } else { map[v] }
    }

    while x_pos < width {
        if reader.bit_count < MAX_2BIT_TOKEN_BITS {
            reader.refill();
        }
        while x_pos < width && reader.bit_count >= MAX_2BIT_TOKEN_BITS {
            let bits = reader.take_unchecked(2) as usize;
            if bits != 0 {
                if !(NON_MOD && bits == 1) {
                    dest[x_pos] = map2::<IDENTITY>(map, bits);
                }
                x_pos += 1;
                continue;
            }

            if reader.take_unchecked(1) == 1 {
                let run_length = reader.take_unchecked(3) as usize + 3;
                let value = reader.take_unchecked(2) as usize;
                write_run(
                    dest,
                    &mut x_pos,
                    width,
                    map2::<IDENTITY>(map, value),
                    run_length,
                    NON_MOD && value == 1,
                );
            } else if reader.take_unchecked(1) == 0 {
                match reader.take_unchecked(2) {
                    2 => {
                        let run_length = reader.take_unchecked(4) as usize + 12;
                        let value = reader.take_unchecked(2) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map2::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    3 => {
                        let run_length = reader.take_unchecked(8) as usize + 29;
                        let value = reader.take_unchecked(2) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map2::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    1 => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 2, false);
                    }
                    _ => {
                        return (x_pos, reader.byte_pos());
                    }
                }
            } else {
                write_run(dest, &mut x_pos, width, zero_mapped, 1, false);
            }
        }

        if x_pos >= width {
            break;
        }
        reader.refill();
        if reader.bit_count >= MAX_2BIT_TOKEN_BITS {
            continue;
        }

        if reader.bits_left() < 2 {
            break;
        }
        let bits = reader.get_bits(2).unwrap_or(0) as usize;
        if bits != 0 {
            if !(NON_MOD && bits == 1) {
                dest[x_pos] = map2::<IDENTITY>(map, bits);
            }
            x_pos += 1;
            continue;
        }

        let flag = reader.get_bit().unwrap_or(0);
        if flag == 1 {
            let run_length = reader.get_bits(3).unwrap_or(0) as usize + 3;
            let value = reader.get_bits(2).unwrap_or(0) as usize;
            write_run(
                dest,
                &mut x_pos,
                width,
                map2::<IDENTITY>(map, value),
                run_length,
                NON_MOD && value == 1,
            );
        } else {
            let flag2 = reader.get_bit().unwrap_or(0);
            if flag2 == 0 {
                match reader.get_bits(2).unwrap_or(0) {
                    2 => {
                        let run_length = reader.get_bits(4).unwrap_or(0) as usize + 12;
                        let value = reader.get_bits(2).unwrap_or(0) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map2::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    3 => {
                        let run_length = reader.get_bits(8).unwrap_or(0) as usize + 29;
                        let value = reader.get_bits(2).unwrap_or(0) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map2::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    1 => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 2, false);
                    }
                    _ => {
                        return (x_pos, reader.byte_pos());
                    }
                }
            } else {
                write_run(dest, &mut x_pos, width, zero_mapped, 1, false);
            }
        }
    }

    let _ = reader.get_bits(6.min(reader.bits_left()) as u32);
    (x_pos, reader.byte_pos())
}

pub fn read_4bit_string(
    dest: &mut [u8],
    src: &[u8],
    non_mod: bool,
    map_table: Option<&[u8]>,
    x_pos: usize,
) -> (usize, usize) {
    let mut map = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    if let Some(table) = map_table {
        for (slot, &val) in map.iter_mut().zip(table.iter()) {
            *slot = val;
        }
        if non_mod {
            read_4bit_string_inner::<true, false>(dest, src, &map, x_pos)
        } else {
            read_4bit_string_inner::<false, false>(dest, src, &map, x_pos)
        }
    } else if non_mod {
        read_4bit_string_inner::<true, true>(dest, src, &map, x_pos)
    } else {
        read_4bit_string_inner::<false, true>(dest, src, &map, x_pos)
    }
}

#[inline(always)]
fn read_4bit_string_inner<const NON_MOD: bool, const IDENTITY: bool>(
    dest: &mut [u8],
    src: &[u8],
    map: &[u8; 16],
    mut x_pos: usize,
) -> (usize, usize) {
    let width = dest.len();
    let mut reader = BitReader::new(src);
    let zero_mapped = if IDENTITY { 0 } else { map[0] };

    #[inline(always)]
    fn map4<const IDENTITY: bool>(map: &[u8; 16], v: usize) -> u8 {
        if IDENTITY { v as u8 } else { map[v] }
    }

    while x_pos < width {
        if reader.bit_count < MAX_4BIT_TOKEN_BITS {
            reader.refill();
        }
        while x_pos < width && reader.bit_count >= MAX_4BIT_TOKEN_BITS {
            let bits = reader.take_unchecked(4) as usize;
            if bits != 0 {
                if !(NON_MOD && bits == 1) {
                    dest[x_pos] = map4::<IDENTITY>(map, bits);
                }
                x_pos += 1;
                continue;
            }

            if reader.take_unchecked(1) == 0 {
                let run_length = reader.take_unchecked(3) as usize;
                if run_length == 0 {
                    return (x_pos, reader.byte_pos());
                }
                write_run(dest, &mut x_pos, width, zero_mapped, run_length + 2, false);
            } else if reader.take_unchecked(1) == 0 {
                let run_length = reader.take_unchecked(2) as usize + 4;
                let value = reader.take_unchecked(4) as usize;
                write_run(
                    dest,
                    &mut x_pos,
                    width,
                    map4::<IDENTITY>(map, value),
                    run_length,
                    NON_MOD && value == 1,
                );
            } else {
                match reader.take_unchecked(2) {
                    2 => {
                        let run_length = reader.take_unchecked(4) as usize + 9;
                        let value = reader.take_unchecked(4) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map4::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    3 => {
                        let run_length = reader.take_unchecked(8) as usize + 25;
                        let value = reader.take_unchecked(4) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map4::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    1 => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 2, false);
                    }
                    _ => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 1, false);
                    }
                }
            }
        }

        if x_pos >= width {
            break;
        }
        reader.refill();
        if reader.bit_count >= MAX_4BIT_TOKEN_BITS {
            continue;
        }

        if reader.bits_left() < 4 {
            break;
        }
        let bits = reader.get_bits(4).unwrap_or(0) as usize;
        if bits != 0 {
            if !(NON_MOD && bits == 1) {
                dest[x_pos] = map4::<IDENTITY>(map, bits);
            }
            x_pos += 1;
            continue;
        }

        let flag = reader.get_bit().unwrap_or(0);
        if flag == 0 {
            let run_length = reader.get_bits(3).unwrap_or(0) as usize;
            if run_length == 0 {
                return (x_pos, reader.byte_pos());
            }
            write_run(dest, &mut x_pos, width, zero_mapped, run_length + 2, false);
        } else {
            let flag2 = reader.get_bit().unwrap_or(0);
            if flag2 == 0 {
                let run_length = reader.get_bits(2).unwrap_or(0) as usize + 4;
                let value = reader.get_bits(4).unwrap_or(0) as usize;
                write_run(
                    dest,
                    &mut x_pos,
                    width,
                    map4::<IDENTITY>(map, value),
                    run_length,
                    NON_MOD && value == 1,
                );
            } else {
                match reader.get_bits(2).unwrap_or(0) {
                    2 => {
                        let run_length = reader.get_bits(4).unwrap_or(0) as usize + 9;
                        let value = reader.get_bits(4).unwrap_or(0) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map4::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    3 => {
                        let run_length = reader.get_bits(8).unwrap_or(0) as usize + 25;
                        let value = reader.get_bits(4).unwrap_or(0) as usize;
                        write_run(
                            dest,
                            &mut x_pos,
                            width,
                            map4::<IDENTITY>(map, value),
                            run_length,
                            NON_MOD && value == 1,
                        );
                    }
                    1 => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 2, false);
                    }
                    _ => {
                        write_run(dest, &mut x_pos, width, zero_mapped, 1, false);
                    }
                }
            }
        }
    }

    let _ = reader.get_bits(8.min(reader.bits_left()) as u32);
    (x_pos, reader.byte_pos())
}

pub fn read_8bit_string(
    dest: &mut [u8],
    src: &[u8],
    non_mod: bool,
    mut x_pos: usize,
) -> (usize, usize) {
    let width = dest.len();
    let mut offset = 0usize;

    while offset < src.len() && x_pos < width {
        let bits = src[offset];
        offset += 1;

        if bits != 0 {
            if !(non_mod && bits == 1) {
                dest[x_pos] = bits;
            }
            x_pos += 1;
            continue;
        }

        if offset >= src.len() {
            break;
        }
        let next = src[offset];
        offset += 1;
        let run_length = (next & 0x7F) as usize;
        if next & 0x80 == 0 {
            if run_length == 0 {
                return (x_pos, offset);
            }
            write_run(dest, &mut x_pos, width, 0, run_length, false);
        } else {
            if offset >= src.len() {
                break;
            }
            let value = src[offset];
            offset += 1;
            write_run(
                dest,
                &mut x_pos,
                width,
                value,
                run_length,
                non_mod && value == 1,
            );
        }
    }

    if offset + 2 <= src.len() && src[offset] == 0 && src[offset + 1] == 0 {
        offset += 2;
    } else if offset < src.len() {
        offset += 1;
    }
    (x_pos, offset)
}

/// Decode a bitmap object field into an interlaced region buffer.
pub fn decode_object_field(
    region: &mut [u8],
    region_width: usize,
    region_height: usize,
    object: ObjectField<'_>,
) {
    let ObjectField {
        depth,
        x: obj_x,
        y: obj_y,
        data: field,
        field_index: top_bottom,
        non_modifying: non_mod,
    } = object;
    let mut map2to4 = [0x0, 0x7, 0x8, 0xf];
    let mut map2to8 = [0x00, 0x77, 0x88, 0xff];
    let mut map4to8 = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    let mut offset = 0usize;
    let mut x_pos = obj_x;
    let mut y_pos = obj_y + top_bottom;

    while offset < field.len() {
        if y_pos >= region_height {
            break;
        }
        if field[offset] != 0xF0 && x_pos >= region_width {
            break;
        }

        let code = field[offset];
        offset += 1;

        match code {
            0x10 => {
                let map = if depth == 8 {
                    Some(map2to8.as_slice())
                } else if depth == 4 {
                    Some(map2to4.as_slice())
                } else {
                    None
                };
                let line_start = y_pos * region_width;
                let line_end = line_start + region_width;
                if line_end > region.len() {
                    break;
                }
                let (new_x, consumed) = read_2bit_string(
                    &mut region[line_start..line_end],
                    &field[offset..],
                    non_mod,
                    map,
                    x_pos,
                );
                x_pos = new_x;
                offset += consumed;
            }
            0x11 => {
                if depth < 4 {
                    break;
                }
                let map = if depth == 8 {
                    Some(map4to8.as_slice())
                } else {
                    None
                };
                let line_start = y_pos * region_width;
                let line_end = line_start + region_width;
                if line_end > region.len() {
                    break;
                }
                let (new_x, consumed) = read_4bit_string(
                    &mut region[line_start..line_end],
                    &field[offset..],
                    non_mod,
                    map,
                    x_pos,
                );
                x_pos = new_x;
                offset += consumed;
            }
            0x12 => {
                if depth < 8 {
                    break;
                }
                let line_start = y_pos * region_width;
                let line_end = line_start + region_width;
                if line_end > region.len() {
                    break;
                }
                let (new_x, consumed) = read_8bit_string(
                    &mut region[line_start..line_end],
                    &field[offset..],
                    non_mod,
                    x_pos,
                );
                x_pos = new_x;
                offset += consumed;
            }
            0x20 => {
                if offset + 2 > field.len() {
                    break;
                }
                map2to4[0] = field[offset] >> 4;
                map2to4[1] = field[offset] & 0x0F;
                map2to4[2] = field[offset + 1] >> 4;
                map2to4[3] = field[offset + 1] & 0x0F;
                offset += 2;
            }
            0x21 => {
                if offset + 4 > field.len() {
                    break;
                }
                map2to8.copy_from_slice(&field[offset..offset + 4]);
                offset += 4;
            }
            0x22 => {
                if offset + 16 > field.len() {
                    break;
                }
                map4to8.copy_from_slice(&field[offset..offset + 16]);
                offset += 16;
            }
            0xF0 => {
                x_pos = obj_x;
                y_pos += 2;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_bit_single_pixels_and_end() {
        let mut dest = [0u8; 8];
        let src = [0x03, 0x04, 0x00, 0x00];
        let (x, consumed) = read_8bit_string(&mut dest, &src, false, 0);
        assert_eq!(x, 2);
        assert_eq!(dest[0], 3);
        assert_eq!(dest[1], 4);
        assert!(consumed >= 3);
    }

    #[test]
    fn eight_bit_full_width_consumes_two_byte_terminator_for_subsequent_rows() {
        let mut region = [0u8; 2 * 4];
        let top_field = [
            0x12, 0x01, 0x02, 0x00, 0x00, 0xF0, 0x12, 0x03, 0x04, 0x00, 0x00, 0xF0,
        ];
        decode_object_field(
            &mut region,
            2,
            4,
            ObjectField {
                depth: 8,
                x: 0,
                y: 0,
                data: &top_field,
                field_index: 0,
                non_modifying: false,
            },
        );
        assert_eq!(&region[0..2], &[1, 2]);
        assert_eq!(&region[4..6], &[3, 4]);
    }

    struct RefBitReader<'a> {
        data: &'a [u8],
        bit_pos: usize,
    }
    impl<'a> RefBitReader<'a> {
        fn bits_left(&self) -> usize {
            self.data
                .len()
                .saturating_mul(8)
                .saturating_sub(self.bit_pos)
        }
        fn get_bits(&mut self, n: usize) -> Option<u32> {
            if n == 0 {
                return Some(0);
            }
            if self.bits_left() < n {
                return None;
            }
            let mut v = 0u32;
            for _ in 0..n {
                let b = (self.data[self.bit_pos / 8] >> (7 - (self.bit_pos % 8))) & 1;
                v = (v << 1) | u32::from(b);
                self.bit_pos += 1;
            }
            Some(v)
        }
        fn byte_pos(&self) -> usize {
            self.bit_pos.div_ceil(8)
        }
    }

    fn ref_read_2bit(
        dest: &mut [u8],
        src: &[u8],
        non_mod: bool,
        map_table: Option<&[u8]>,
        mut x_pos: usize,
    ) -> (usize, usize) {
        let width = dest.len();
        let mut r = RefBitReader {
            data: src,
            bit_pos: 0,
        };
        let map = |v: u8| {
            map_table
                .and_then(|t| t.get(v as usize).copied())
                .unwrap_or(v)
        };
        let write = |dest: &mut [u8], x: &mut usize, val: u8, len: usize, skip: bool| {
            if skip {
                *x = (*x + len).min(width);
                return;
            }
            for _ in 0..len {
                if *x >= width {
                    break;
                }
                dest[*x] = val;
                *x += 1;
            }
        };
        while r.bits_left() >= 2 && x_pos < width {
            let bits = r.get_bits(2).unwrap_or(0) as u8;
            if bits != 0 {
                if !(non_mod && bits == 1) {
                    dest[x_pos] = map(bits);
                }
                x_pos += 1;
                continue;
            }
            if r.get_bits(1).unwrap_or(0) == 1 {
                let len = r.get_bits(3).unwrap_or(0) as usize + 3;
                let val = r.get_bits(2).unwrap_or(0) as u8;
                write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
            } else if r.get_bits(1).unwrap_or(0) == 0 {
                match r.get_bits(2).unwrap_or(0) {
                    2 => {
                        let len = r.get_bits(4).unwrap_or(0) as usize + 12;
                        let val = r.get_bits(2).unwrap_or(0) as u8;
                        write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
                    }
                    3 => {
                        let len = r.get_bits(8).unwrap_or(0) as usize + 29;
                        let val = r.get_bits(2).unwrap_or(0) as u8;
                        write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
                    }
                    1 => write(dest, &mut x_pos, map(0), 2, false),
                    _ => return (x_pos, r.byte_pos()),
                }
            } else {
                write(dest, &mut x_pos, map(0), 1, false);
            }
        }
        let _ = r.get_bits(6.min(r.bits_left()));
        (x_pos, r.byte_pos())
    }

    fn ref_read_4bit(
        dest: &mut [u8],
        src: &[u8],
        non_mod: bool,
        map_table: Option<&[u8]>,
        mut x_pos: usize,
    ) -> (usize, usize) {
        let width = dest.len();
        let mut r = RefBitReader {
            data: src,
            bit_pos: 0,
        };
        let map = |v: u8| {
            map_table
                .and_then(|t| t.get(v as usize).copied())
                .unwrap_or(v)
        };
        let write = |dest: &mut [u8], x: &mut usize, val: u8, len: usize, skip: bool| {
            if skip {
                *x = (*x + len).min(width);
                return;
            }
            for _ in 0..len {
                if *x >= width {
                    break;
                }
                dest[*x] = val;
                *x += 1;
            }
        };
        while r.bits_left() >= 4 && x_pos < width {
            let bits = r.get_bits(4).unwrap_or(0) as u8;
            if bits != 0 {
                if !(non_mod && bits == 1) {
                    dest[x_pos] = map(bits);
                }
                x_pos += 1;
                continue;
            }
            if r.get_bits(1).unwrap_or(0) == 0 {
                let len = r.get_bits(3).unwrap_or(0) as usize;
                if len == 0 {
                    return (x_pos, r.byte_pos());
                }
                write(dest, &mut x_pos, map(0), len + 2, false);
            } else if r.get_bits(1).unwrap_or(0) == 0 {
                let len = r.get_bits(2).unwrap_or(0) as usize + 4;
                let val = r.get_bits(4).unwrap_or(0) as u8;
                write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
            } else {
                match r.get_bits(2).unwrap_or(0) {
                    2 => {
                        let len = r.get_bits(4).unwrap_or(0) as usize + 9;
                        let val = r.get_bits(4).unwrap_or(0) as u8;
                        write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
                    }
                    3 => {
                        let len = r.get_bits(8).unwrap_or(0) as usize + 25;
                        let val = r.get_bits(4).unwrap_or(0) as u8;
                        write(dest, &mut x_pos, map(val), len, non_mod && val == 1);
                    }
                    1 => write(dest, &mut x_pos, map(0), 2, false),
                    _ => write(dest, &mut x_pos, map(0), 1, false),
                }
            }
        }
        let _ = r.get_bits(8.min(r.bits_left()));
        (x_pos, r.byte_pos())
    }

    #[test]
    fn buffered_bitreader_matches_reference_for_2bit_and_4bit_all_opcodes_and_truncations() {
        let mut data = Vec::with_capacity(96);
        let mut s = 0x5EED_CAFE_1234_5678u64;
        for _ in 0..96 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            data.push((s & 0xFF) as u8);
        }
        data.extend_from_slice(&[0x00, 0x00]);

        let map2 = [0x00u8, 0x05, 0x0A, 0x0F];
        let map4 = [
            0x00u8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ];

        for non_mod in [false, true] {
            for map_opt in [None, Some(map2.as_slice())] {
                for trunc in 0..=data.len() {
                    let slice = &data[..trunc];
                    let mut fast_dest = vec![0x77u8; 512];
                    let mut ref_dest = vec![0x77u8; 512];
                    let fast_res = read_2bit_string(&mut fast_dest, slice, non_mod, map_opt, 3);
                    let ref_res = ref_read_2bit(&mut ref_dest, slice, non_mod, map_opt, 3);
                    assert_eq!(
                        fast_res,
                        ref_res,
                        "2-bit mismatch (non_mod={non_mod}, map={}, trunc={trunc})",
                        map_opt.is_some()
                    );
                    assert_eq!(
                        fast_dest, ref_dest,
                        "2-bit pixels mismatch at trunc={trunc}"
                    );
                }
            }
            for map_opt in [None, Some(map4.as_slice())] {
                for trunc in 0..=data.len() {
                    let slice = &data[..trunc];
                    let mut fast_dest = vec![0x77u8; 512];
                    let mut ref_dest = vec![0x77u8; 512];
                    let fast_res = read_4bit_string(&mut fast_dest, slice, non_mod, map_opt, 5);
                    let ref_res = ref_read_4bit(&mut ref_dest, slice, non_mod, map_opt, 5);
                    assert_eq!(
                        fast_res,
                        ref_res,
                        "4-bit mismatch (non_mod={non_mod}, map={}, trunc={trunc})",
                        map_opt.is_some()
                    );
                    assert_eq!(
                        fast_dest, ref_dest,
                        "4-bit pixels mismatch at trunc={trunc}"
                    );
                }
            }
        }
    }

    #[test]
    fn non_modifying_checks_pre_map_pixel_code_consistently_for_single_and_rle_runs() {
        let map2_custom = [0x01u8, 0x77, 0x01, 0xFF];
        let mut dest2 = [0xAAu8; 16];
        let src2 = [0b0100_1000, 0b0110_0010, 0b0010_0001, 0b0000_0000];
        let (x2, _) = read_2bit_string(&mut dest2, &src2, true, Some(&map2_custom), 0);
        assert_eq!(x2, 9);
        assert_eq!(&dest2[0..4], &[0xAA, 0xAA, 0xAA, 0xAA]);
        assert_eq!(&dest2[4..8], &[0x01, 0x01, 0x01, 0x01]);
        assert_eq!(dest2[8], 0x01);

        let mut map4_custom = [0x00u8; 16];
        map4_custom[0] = 0x01;
        map4_custom[1] = 0x11;
        map4_custom[2] = 0x01;
        let mut dest4 = [0xBBu8; 16];
        let src4 = [
            0b0001_0000,
            0b1000_0001,
            0b0010_0000,
            0b1000_0010,
            0b0000_0000,
        ];
        let (x4, _) = read_4bit_string(&mut dest4, &src4, true, Some(&map4_custom), 0);
        assert_eq!(x4, 10);
        assert_eq!(&dest4[0..5], &[0xBB, 0xBB, 0xBB, 0xBB, 0xBB]);
        assert_eq!(&dest4[5..10], &[0x01, 0x01, 0x01, 0x01, 0x01]);
    }
}
