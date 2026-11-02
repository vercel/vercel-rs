//! A small base64url decoder for JWT payloads (padding optional), so the
//! crate needs no base64 dependency.

/// Decodes base64url (`-`/`_`), also accepting the standard alphabet and
/// optional `=` padding, as vercel-py does. `None` on invalid input.
pub(crate) fn decode(input: &str) -> Option<Vec<u8>> {
    let input = input.trim_end_matches('=');
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    // A single leftover sextet cannot encode a byte.
    if bits >= 6 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn decodes_with_and_without_padding() {
        assert_eq!(decode("aGVsbG8").unwrap(), b"hello");
        assert_eq!(decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode("").unwrap(), b"");
        // `?` and `>` encode to `+`/`/` in the standard alphabet, `-`/`_` in url.
        assert_eq!(decode("Pz4-").unwrap(), b"?>>");
        assert_eq!(decode("Pz4+").unwrap(), b"?>>");
    }

    #[test]
    fn rejects_invalid_input() {
        assert!(decode("a$").is_none());
        assert!(decode("a").is_none());
    }
}
