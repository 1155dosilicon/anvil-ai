//! Decoding of hand-edited text files (JSON written by Windows tools).

use std::io;

/// Drop a leading UTF-8 byte order mark. Windows PowerShell 5.1
/// (`Set-Content -Encoding UTF8`, `Out-File -Encoding utf8`) and older Notepad write one,
/// and `serde_json` rejects it.
pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Decode a text file that is UTF-8 (with or without BOM) or UTF-16 LE/BE with a BOM
/// (what `>` writes in Windows PowerShell 5.1). The BOM is removed.
pub fn decode_text(bytes: Vec<u8>) -> io::Result<String> {
    let utf16 = |rest: &[u8], from: fn([u8; 2]) -> u16| -> io::Result<String> {
        if rest.len() % 2 != 0 {
            return Err(invalid("UTF-16 text with an odd number of bytes"));
        }
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| from([c[0], c[1]])).collect();
        String::from_utf16(&units).map_err(|_| invalid("stream did not contain valid UTF-16"))
    };
    match bytes.as_slice() {
        [0xFF, 0xFE, 0x00, 0x00, ..] | [0x00, 0x00, 0xFE, 0xFF, ..] => {
            Err(invalid("UTF-32 text is not supported; save as UTF-8 or UTF-16"))
        }
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => {
            let text = String::from_utf8(bytes).map_err(|_| invalid("stream did not contain valid UTF-8"))?;
            Ok(match text.strip_prefix('\u{feff}') {
                Some(rest) => rest.to_string(),
                None => text,
            })
        }
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_only_a_leading_bom() {
        assert_eq!(strip_bom("\u{feff}{}"), "{}");
        assert_eq!(strip_bom("{}"), "{}");
        assert_eq!(strip_bom("{\u{feff}}"), "{\u{feff}}");
    }

    #[test]
    fn decodes_utf8_and_utf16_with_bom() {
        let json = "{\"a\": \"é\"}";
        assert_eq!(decode_text(json.as_bytes().to_vec()).unwrap(), json);
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(json.as_bytes());
        assert_eq!(decode_text(bom).unwrap(), json);

        let mut le = vec![0xFF, 0xFE];
        le.extend(json.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_text(le).unwrap(), json);
        let mut be = vec![0xFE, 0xFF];
        be.extend(json.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode_text(be).unwrap(), json);

        assert!(decode_text(vec![0xFF, 0xFE, 0x7B]).is_err(), "odd length");
        assert!(decode_text(vec![0x7B, 0xFF, 0x7D]).is_err(), "invalid UTF-8");
        // Unpaired surrogate.
        assert!(decode_text(vec![0xFF, 0xFE, 0x00, 0xD8]).is_err());
        // UTF-32 LE/BE BOMs must not be decoded as UTF-16 with NULs.
        assert!(decode_text(vec![0xFF, 0xFE, 0x00, 0x00, 0x7B, 0x00, 0x00, 0x00]).is_err());
        assert!(decode_text(vec![0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, 0x7B]).is_err());
    }
}
