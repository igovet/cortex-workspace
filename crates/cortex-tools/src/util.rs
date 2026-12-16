//! Small pure helpers: sha256, base64 decoding, text paging.
use sha2::{Digest, Sha256};

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Standard base64 (whitespace ignored, padding optional). `None` on any invalid character.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut padding = false;
    for ch in input.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding = true;
                continue;
            }
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        if padding {
            return None;
        }
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Char-offset page of `text`: `(slice, next_start)`; `next_start` is `None` at the end.
pub fn char_page(text: &str, start: usize, limit: usize) -> (String, Option<usize>) {
    let total = text.chars().count();
    let page: String = text.chars().skip(start).take(limit).collect();
    let end = start.saturating_add(limit);
    (page, (end < total).then_some(end))
}

/// Keep at most `max` bytes from the end, cutting on a char boundary.
pub fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    &s[i..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
    #[test]
    fn base64_decodes_and_rejects() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVs\nbG8").unwrap(), b"hello");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert_eq!(base64_decode("/+8=").unwrap(), vec![0xff, 0xef]);
        assert!(base64_decode("a$b").is_none());
        assert!(base64_decode("ab=c").is_none());
    }
    #[test]
    fn paging_and_tail() {
        assert_eq!(char_page("héllo", 1, 2), ("él".to_string(), Some(3)));
        assert_eq!(char_page("héllo", 3, 10), ("lo".to_string(), None));
        assert_eq!(char_page("abc", 5, 2), (String::new(), None));
        assert_eq!(tail("héllo", 3), "llo");
        assert_eq!(tail("héllo", 4), "llo", "never splits a char");
        assert_eq!(tail("ab", 10), "ab");
    }
}
