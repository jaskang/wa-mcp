/// Minimal, zero-dependency protobuf wire-format parser for WhatsApp's
/// `ZWAMEDIAITEM.ZMETADATA` blob on macOS.
///
/// Observed top-level wire fields in macOS WhatsApp (v27.x):
/// - Field 5 (wire type 2, bytes/UTF-8): Quoted/replied-to message `ZSTANZAID`
/// - Field 6 (wire type 2, bytes/UTF-8): Quoted/replied-to message sender JID (`@lid` or `@s.whatsapp.net`)
/// - Field 8 (wire type 2, repeated UTF-8): Mentioned user JIDs (`@lid` or `@s.whatsapp.net`)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMetadata {
    pub reply_stanza_id: Option<String>,
    pub reply_sender_jid: Option<String>,
    pub mentioned_jids: Vec<String>,
}

pub fn parse_zmetadata(data: &[u8]) -> ParsedMetadata {
    let mut out = ParsedMetadata::default();
    let mut idx = 0usize;
    let len = data.len();

    while idx < len {
        let Some((tag, next_idx)) = read_varint(data, idx) else {
            break;
        };
        idx = next_idx;
        let field_num = tag >> 3;
        let wire_type = (tag & 0x07) as u8;

        match wire_type {
            0 => {
                // Varint
                let Some((_, next)) = read_varint(data, idx) else {
                    break;
                };
                idx = next;
            }
            1 => {
                // 64-bit
                if idx + 8 > len {
                    break;
                }
                idx += 8;
            }
            2 => {
                // Length-delimited
                let Some((byte_len, next)) = read_varint(data, idx) else {
                    break;
                };
                idx = next;
                let Ok(byte_len) = usize::try_from(byte_len) else {
                    break;
                };
                if idx.checked_add(byte_len).is_none_or(|end| end > len) {
                    break;
                }
                let slice = &data[idx..idx + byte_len];
                idx += byte_len;

                match field_num {
                    5 => {
                        if let Ok(s) = std::str::from_utf8(slice) {
                            let s = s.trim();
                            if !s.is_empty() && out.reply_stanza_id.is_none() {
                                out.reply_stanza_id = Some(s.to_string());
                            }
                        }
                    }
                    6 => {
                        if let Ok(s) = std::str::from_utf8(slice) {
                            let s = s.trim();
                            if !s.is_empty() && out.reply_sender_jid.is_none() {
                                out.reply_sender_jid = Some(s.to_string());
                            }
                        }
                    }
                    8 => {
                        if let Ok(s) = std::str::from_utf8(slice) {
                            let s = s.trim();
                            if !s.is_empty() && !out.mentioned_jids.iter().any(|x| x == s) {
                                out.mentioned_jids.push(s.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            5 => {
                // 32-bit
                if idx + 4 > len {
                    break;
                }
                idx += 4;
            }
            _ => {
                // Unknown/deprecated wire type: stop safely
                break;
            }
        }
    }

    out
}

fn read_varint(data: &[u8], mut idx: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while idx < data.len() {
        let byte = data[idx];
        idx += 1;
        if shift >= 64 {
            return None;
        }
        result |= ((byte & 0x7F) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Some((result, idx));
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_len_field(field_num: u64, value: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tag = (field_num << 3) | 2;
        loop {
            let mut b = (tag & 0x7F) as u8;
            tag >>= 7;
            if tag != 0 {
                b |= 0x80;
            }
            buf.push(b);
            if tag == 0 {
                break;
            }
        }
        let mut l = value.len() as u64;
        loop {
            let mut b = (l & 0x7F) as u8;
            l >>= 7;
            if l != 0 {
                b |= 0x80;
            }
            buf.push(b);
            if l == 0 {
                break;
            }
        }
        buf.extend_from_slice(value);
        buf
    }

    #[test]
    fn parses_reply_and_mentions() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&encode_len_field(5, b"3EB0ABC123456789"));
        blob.extend_from_slice(&encode_len_field(6, b"1234567890@lid"));
        blob.extend_from_slice(&encode_len_field(8, b"1111111111@lid"));
        blob.extend_from_slice(&encode_len_field(8, b"2222222222@s.whatsapp.net"));
        blob.extend_from_slice(&encode_len_field(68, b"\x01\x02\x03"));

        let parsed = parse_zmetadata(&blob);
        assert_eq!(parsed.reply_stanza_id.as_deref(), Some("3EB0ABC123456789"));
        assert_eq!(parsed.reply_sender_jid.as_deref(), Some("1234567890@lid"));
        assert_eq!(
            parsed.mentioned_jids,
            vec!["1111111111@lid", "2222222222@s.whatsapp.net"]
        );
    }

    #[test]
    fn handles_truncated_and_empty_safely() {
        assert_eq!(parse_zmetadata(&[]), ParsedMetadata::default());
        assert_eq!(
            parse_zmetadata(&[0x2a, 0xff, 0x01]),
            ParsedMetadata::default()
        );
    }
}
