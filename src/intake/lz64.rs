//! lz-string's `compressToBase64` format, decoded with a cap on the output. Ported from PostHog's
//! `rust/common/compression/src/lz64.rs` (MIT, Copyright (c) 2023 PostHog).

/// lz-string's base64 alphabet; a character's index is its 6-bit value.
const BASE64_KEY: &[u8; 65] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
const BITS_PER_CHAR: u8 = 6;
const START_CODE_BITS: u8 = 2;
const U8_CODE: u32 = 0;
const U16_CODE: u32 = 1;
const CLOSE_CODE: u32 = 2;
/// Wider codes only come from corrupt input; refusing them keeps `1 << n` inside a `u32`.
const MAX_CODE_BITS: u8 = 31;

#[derive(Debug, PartialEq, Eq)]
pub enum Lz64Error {
    Invalid,
    /// The output would pass the limit.
    TooLarge,
    /// The caller's budget refused more output.
    Busy,
}

/// The UTF-16 units of a `compressToBase64` string, refused once their UTF-8 size would pass `limit`.
/// The dictionary holds ranges into the output, so memory stays a small multiple of `limit`.
pub fn decompress(compressed: &str, limit: usize) -> Result<Vec<u16>, Lz64Error> {
    decompress_within(compressed, limit, &mut |_| true)
}

/// Like [`decompress`], asking `budget` for twice the UTF-8 bytes before each write (UTF-16 and
/// the dictionary take about that); a refusal stops it with [`Lz64Error::Busy`].
pub fn decompress_within(
    compressed: &str,
    limit: usize,
    budget: &mut dyn FnMut(usize) -> bool,
) -> Result<Vec<u16>, Lz64Error> {
    let limit = limit.min(u32::MAX as usize);
    const BASE64_VALUE: [u8; 256] = {
        let mut table = [255u8; 256];
        let mut i = 0;
        while i < BASE64_KEY.len() {
            table[BASE64_KEY[i] as usize] = i as u8;
            i += 1;
        }
        table
    };
    // Characters outside the alphabet are skipped, as lz-string skips them.
    let input = compressed.encode_utf16().filter_map(|c| {
        let value = if c < 256 {
            BASE64_VALUE[c as usize]
        } else {
            255
        };
        (value != 255).then_some(u16::from(value))
    });
    let Some(mut reader) = BitReader::new(input, BITS_PER_CHAR) else {
        return Ok(Vec::new());
    };
    let first = match reader
        .read_bits(START_CODE_BITS)
        .ok_or(Lz64Error::Invalid)?
    {
        code @ (U8_CODE | U16_CODE) => read_literal(&mut reader, code)?,
        CLOSE_CODE => return Ok(Vec::new()),
        _ => return Err(Lz64Error::Invalid),
    };

    let mut out = Output {
        units: Vec::new(),
        utf8_len: 0,
        budget,
    };
    // Placeholders for the three reserved codes, which are never looked up.
    let mut dictionary: Vec<(u32, u32)> = vec![(0, 0); 3];
    out.push(first, limit)?;
    dictionary.push((0, 1));
    let mut w: (u32, u32) = (0, 1);
    let mut num_bits: u8 = 3;
    let mut enlarge_in: u64 = 4;
    loop {
        if num_bits > MAX_CODE_BITS {
            return Err(Lz64Error::Invalid);
        }
        let mut code = reader.read_bits(num_bits).ok_or(Lz64Error::Invalid)?;
        let mut literal = None;
        match code {
            U8_CODE | U16_CODE => {
                literal = Some(read_literal(&mut reader, code)?);
                dictionary.push((out.len(), 1));
                code = u32::try_from(dictionary.len() - 1).map_err(|_| Lz64Error::Invalid)?;
                enlarge_in -= 1;
            }
            CLOSE_CODE => return Ok(out.units),
            _ => {}
        }
        if enlarge_in == 0 {
            enlarge_in = 1 << num_bits;
            num_bits += 1;
        }
        let entry = if let Some(unit) = literal {
            out.push(unit, limit)?;
            (out.len() - 1, 1)
        } else if let Some(&(start, len)) = dictionary.get(code as usize) {
            out.copy_range(start, len, limit)?;
            (out.len() - len, len)
        } else if code as usize == dictionary.len() {
            // LZW's "code about to be defined": w and w's first unit.
            let (start, len) = w;
            out.copy_range(start, len, limit)?;
            let first_unit = out.units[start as usize];
            out.push(first_unit, limit)?;
            (out.len() - len - 1, len + 1)
        } else {
            return Err(Lz64Error::Invalid);
        };
        // w and entry's first unit sit next to each other in `out`.
        dictionary.push((w.0, w.1 + 1));
        enlarge_in -= 1;
        w = entry;
        if enlarge_in == 0 {
            enlarge_in = 1 << num_bits;
            num_bits += 1;
        }
    }
}

/// Reads the bits lz-string packs into base64 characters.
struct BitReader<I> {
    val: u16,
    data: I,
    position: u16,
    reset_val: u16,
}

impl<I: Iterator<Item = u16>> BitReader<I> {
    fn new(mut data: I, bits_per_char: u8) -> Option<Self> {
        let reset_val = 1 << (bits_per_char - 1);
        Some(BitReader {
            val: data.next()?,
            data,
            position: reset_val,
            reset_val,
        })
    }

    fn read_bit(&mut self) -> Option<bool> {
        let res = self.val & self.position;
        self.position >>= 1;
        if self.position == 0 {
            self.position = self.reset_val;
            self.val = self.data.next()?;
        }
        Some(res != 0)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let mut res = 0;
        let max_power: u32 = 1 << n;
        let mut power: u32 = 1;
        while power != max_power {
            res |= u32::from(self.read_bit()?) * power;
            power <<= 1;
        }
        Some(res)
    }
}

fn read_literal<I: Iterator<Item = u16>>(
    reader: &mut BitReader<I>,
    code: u32,
) -> Result<u16, Lz64Error> {
    let bits = if code == U8_CODE { 8 } else { 16 };
    let value = reader.read_bits(bits).ok_or(Lz64Error::Invalid)?;
    u16::try_from(value).map_err(|_| Lz64Error::Invalid)
}

/// The decoded units and their UTF-8 size, charged before every write.
struct Output<'b> {
    units: Vec<u16>,
    utf8_len: usize,
    budget: &'b mut dyn FnMut(usize) -> bool,
}

impl Output<'_> {
    /// The cap keeps the output within `u32::MAX` units.
    fn len(&self) -> u32 {
        self.units.len() as u32
    }

    fn push(&mut self, unit: u16, limit: usize) -> Result<(), Lz64Error> {
        self.charge(utf8_len_of(unit), limit)?;
        self.units.push(unit);
        Ok(())
    }

    fn copy_range(&mut self, start: u32, len: u32, limit: usize) -> Result<(), Lz64Error> {
        let range = start as usize..(start + len) as usize;
        let added: usize = self.units[range.clone()]
            .iter()
            .copied()
            .map(utf8_len_of)
            .sum();
        self.charge(added, limit)?;
        self.units.extend_from_within(range);
        Ok(())
    }

    fn charge(&mut self, bytes: usize, limit: usize) -> Result<(), Lz64Error> {
        let total = self.utf8_len + bytes;
        if total > limit {
            return Err(Lz64Error::TooLarge);
        }
        if !(self.budget)(bytes * 2) {
            return Err(Lz64Error::Busy);
        }
        self.utf8_len = total;
        Ok(())
    }
}

/// UTF-8 bytes of one UTF-16 unit; each half of a surrogate pair counts 2.
fn utf8_len_of(unit: u16) -> usize {
    match unit {
        0x0000..=0x007F => 1,
        0x0080..=0x07FF => 2,
        0xD800..=0xDFFF => 2,
        _ => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENEROUS: usize = 1024 * 1024;

    fn text(compressed: &str, limit: usize) -> Result<String, Lz64Error> {
        decompress(compressed, limit).map(|units| String::from_utf16(&units).unwrap())
    }

    /// Packs codes as lz-string does: lowest bit first, six bits to a character.
    #[derive(Default)]
    struct Writer {
        chars: String,
        value: u8,
        used: u8,
    }

    impl Writer {
        fn bits(&mut self, value: u32, count: u8) {
            for bit in 0..count {
                self.value = (self.value << 1) | ((value >> bit) & 1) as u8;
                self.used += 1;
                if self.used == BITS_PER_CHAR {
                    self.chars.push(BASE64_KEY[self.value as usize] as char);
                    (self.value, self.used) = (0, 0);
                }
            }
        }

        fn finish(mut self) -> String {
            loop {
                self.value <<= 1;
                self.used += 1;
                if self.used == BITS_PER_CHAR {
                    self.chars.push(BASE64_KEY[self.value as usize] as char);
                    break;
                }
            }
            while !self.chars.len().is_multiple_of(4) {
                self.chars.push('=');
            }
            self.chars
        }
    }

    /// `a`, then `codes` codes that each repeat the last entry one unit longer: the output grows
    /// with the square of the input.
    fn quadratic_bomb(codes: u32) -> String {
        let mut out = Writer::default();
        out.bits(U8_CODE, START_CODE_BITS);
        out.bits(u32::from(b'a'), 8);
        let (mut next_code, mut num_bits, mut enlarge_in) = (4_u32, 3_u8, 4_u64);
        for _ in 0..codes {
            out.bits(next_code, num_bits);
            next_code += 1;
            enlarge_in -= 1;
            if enlarge_in == 0 {
                enlarge_in = 1 << num_bits;
                num_bits += 1;
            }
        }
        out.bits(CLOSE_CODE, num_bits);
        out.finish()
    }

    #[test]
    fn matches_lz_str_on_roundtrips() {
        let repeated = r#"{"event":"$pageview"},"#.repeat(500);
        let long = "a".repeat(100_000);
        let cases = [
            "",
            "{}",
            r#"{"event":"$pageview","properties":{"$lib":"web"}}"#,
            repeated.as_str(),
            r#"{"event":"クリック","emoji":"🦔","accents":"ãéî"}"#,
            long.as_str(),
        ];
        for case in cases {
            let compressed = lz_str::compress_to_base64(case);
            assert_eq!(
                decompress(&compressed, GENEROUS).unwrap(),
                lz_str::decompress_from_base64(&compressed).unwrap()
            );
            assert_eq!(text(&compressed, GENEROUS).unwrap(), case);
        }
    }

    #[test]
    fn matches_lz_str_on_generated_payloads() {
        let mut seed: u64 = 0x5eed;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize
        };
        let alphabet = [
            "a",
            "b",
            "{",
            "}",
            "\"",
            ":",
            ",",
            "0",
            "$pageview",
            "properties",
            "🦔",
        ];
        for case in 0..200 {
            let length = 1 + next() % 400;
            let payload: String = (0..length)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();
            let compressed = lz_str::compress_to_base64(&payload);
            assert_eq!(
                decompress(&compressed, GENEROUS).unwrap(),
                lz_str::decompress_from_base64(&compressed).unwrap(),
                "case {case}: {payload}"
            );
        }
    }

    #[test]
    fn matches_lz_str_on_corrupted_streams() {
        let compressed = lz_str::compress_to_base64(&r#"{"event":"$pageview","i":0},"#.repeat(40));
        let bytes = compressed.as_bytes();
        let mut seed: u64 = 0xC0FFEE;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize
        };
        for case in 0..300 {
            let at = next() % bytes.len();
            let mut corrupted = compressed.clone();
            match case % 3 {
                0 => corrupted.replace_range(
                    at..at + 1,
                    &(BASE64_KEY[next() % BASE64_KEY.len()] as char).to_string(),
                ),
                1 => corrupted.insert(at, '!'),
                _ => {
                    corrupted.remove(at);
                }
            }
            assert_eq!(
                decompress(&corrupted, GENEROUS).ok(),
                lz_str::decompress_from_base64(&corrupted),
                "case {case}"
            );
        }
    }

    #[test]
    fn the_cap_is_utf8_bytes() {
        let compressed = lz_str::compress_to_base64(&"b".repeat(4096));
        assert_eq!(text(&compressed, 4096).unwrap(), "b".repeat(4096));
        let over = lz_str::compress_to_base64(&"b".repeat(4097));
        assert_eq!(decompress(&over, 4096), Err(Lz64Error::TooLarge));
        // One UTF-16 unit, three UTF-8 bytes; a surrogate pair, four.
        let wide = lz_str::compress_to_base64(&"\u{4E00}".repeat(1000));
        assert_eq!(text(&wide, 3000).unwrap().len(), 3000);
        assert_eq!(decompress(&wide, 2999), Err(Lz64Error::TooLarge));
        let pairs = lz_str::compress_to_base64(&"\u{1F600}".repeat(500));
        assert_eq!(text(&pairs, 2000).unwrap().len(), 2000);
        assert_eq!(decompress(&pairs, 1999), Err(Lz64Error::TooLarge));
    }

    #[test]
    fn truncated_and_empty_input() {
        let compressed = lz_str::compress_to_base64(r#"{"event":"$pageview"}"#);
        for case in [&compressed[..compressed.len() / 2], "A"] {
            assert_eq!(
                decompress(case, GENEROUS),
                Err(Lz64Error::Invalid),
                "{case:?}"
            );
        }
        for case in ["", "!!!!"] {
            assert_eq!(
                decompress(case, GENEROUS).unwrap(),
                lz_str::decompress_from_base64(case).unwrap()
            );
        }
    }

    /// The review's attack: a few kilobytes whose output grows with the square of their length.
    #[test]
    fn a_quadratic_bomb_stops_at_the_cap() {
        let small = quadratic_bomb(50);
        assert_eq!(
            lz_str::decompress_from_base64(&small).map(|units| units.len()),
            Some(51 * 52 / 2)
        );
        let bomb = quadratic_bomb(3_000);
        assert!(bomb.len() < 8 * 1024);
        assert!(lz_str::decompress_from_base64(&bomb).unwrap().len() > 4_000_000);
        assert_eq!(decompress(&bomb, 1024 * 1024), Err(Lz64Error::TooLarge));
    }
}
