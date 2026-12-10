//! A small PNG writer for gallery snapshots: 8-bit RGB, per-row Sub/Up filter and
//! a fixed-Huffman deflate stream with greedy LZ77 matching. It keeps the example
//! free of new dependencies (no lockfile change) and writes exact renderer pixels.

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const WINDOW: usize = 32 * 1024;
const MAX_MATCH: usize = 258;

struct Bits {
    out: Vec<u8>,
    acc: u32,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        self.acc |= value << self.used;
        self.used += count;
        while self.used >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.used -= 8;
        }
    }

    // Huffman codes are packed starting from their most significant bit.
    fn code(&mut self, code: u32, len: u32) {
        let mut reversed = 0;
        for i in 0..len {
            reversed |= ((code >> i) & 1) << (len - 1 - i);
        }
        self.put(reversed, len);
    }

    fn literal(&mut self, symbol: u32) {
        match symbol {
            0..=143 => self.code(0x30 + symbol, 8),
            144..=255 => self.code(0x190 + symbol - 144, 9),
            256..=279 => self.code(symbol - 256, 7),
            _ => self.code(0xC0 + symbol - 280, 8),
        }
    }

    fn matched(&mut self, len: usize, dist: usize) {
        let li = LENGTH_BASE
            .iter()
            .rposition(|b| *b as usize <= len)
            .unwrap();
        self.literal(257 + li as u32);
        self.put(
            (len - LENGTH_BASE[li] as usize) as u32,
            LENGTH_EXTRA[li] as u32,
        );
        let di = DIST_BASE.iter().rposition(|b| *b as usize <= dist).unwrap();
        self.code(di as u32, 5);
        self.put(
            (dist - DIST_BASE[di] as usize) as u32,
            DIST_EXTRA[di] as u32,
        );
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

fn hash(data: &[u8], i: usize) -> usize {
    ((data[i] as usize) << 10 ^ (data[i + 1] as usize) << 5 ^ data[i + 2] as usize) & 0x7fff
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut bits = Bits {
        out: Vec::with_capacity(data.len() / 4),
        acc: 0,
        used: 0,
    };
    bits.put(1, 1); // final block
    bits.put(1, 2); // fixed Huffman codes
    let mut head = vec![usize::MAX; 1 << 15];
    let n = data.len();
    let mut i = 0;
    while i < n {
        let mut best = (0, 0);
        if i + 3 <= n {
            let limit = MAX_MATCH.min(n - i);
            if i > 0 {
                let byte = data[i - 1];
                let run = data[i..i + limit]
                    .iter()
                    .take_while(|b| **b == byte)
                    .count();
                if run >= 3 {
                    best = (run, 1);
                }
            }
            let h = hash(data, i);
            let candidate = head[h];
            if candidate != usize::MAX && i - candidate <= WINDOW && best.0 < limit {
                let len = (0..limit)
                    .take_while(|k| data[candidate + k] == data[i + k])
                    .count();
                if len >= 3 && len > best.0 {
                    best = (len, i - candidate);
                }
            }
            head[h] = i;
        }
        if best.0 >= 3 {
            bits.matched(best.0, best.1);
            for k in i + 1..i + best.0 {
                if k + 3 <= n {
                    head[hash(data, k)] = k;
                }
            }
            i += best.0;
        } else {
            bits.literal(data[i] as u32);
            i += 1;
        }
    }
    bits.literal(256);
    bits.finish()
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for byte in chunk {
            a += *byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn crc32(parts: &[&[u8]]) -> u32 {
    let mut table = [0u32; 256];
    for (n, entry) in table.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for byte in *part {
            crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    crc ^ 0xFFFF_FFFF
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// Encodes straight (non-premultiplied) RGBA pixels as an opaque RGB PNG.
pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    assert_eq!(rgba.len(), w * h * 4, "pixel buffer size");
    let stride = w * 3;
    let mut raw = Vec::with_capacity((stride + 1) * h);
    let mut prev = vec![0u8; stride];
    let mut row = vec![0u8; stride];
    let mut sub = vec![0u8; stride];
    let mut up = vec![0u8; stride];
    for y in 0..h {
        for x in 0..w {
            let s = (y * w + x) * 4;
            row[x * 3..x * 3 + 3].copy_from_slice(&rgba[s..s + 3]);
        }
        for i in 0..stride {
            sub[i] = row[i].wrapping_sub(if i >= 3 { row[i - 3] } else { 0 });
            up[i] = row[i].wrapping_sub(prev[i]);
        }
        let zeros = |v: &[u8]| v.iter().filter(|b| **b == 0).count();
        if zeros(&up) >= zeros(&sub) {
            raw.push(2);
            raw.extend_from_slice(&up);
        } else {
            raw.push(1);
            raw.extend_from_slice(&sub);
        }
        std::mem::swap(&mut prev, &mut row);
    }
    let mut zlib = vec![0x78, 0x01];
    zlib.extend(deflate(&raw));
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}
