//! Text files that are not UTF-8.
//!
//! Windows programs write UTF-16, and older ones a code page. Both are read as
//! the text they are, and a changed file is written back in its own encoding, so
//! that every byte the change does not touch stays what it was.

use std::borrow::Cow;

use crate::error::{ErrorCode, Result, RuneError};

/// How the bytes of a file stand for its text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    Utf8,
    /// UTF-16 with a byte order mark, the low byte first.
    Utf16Le,
    /// UTF-16 with a byte order mark, the high byte first.
    Utf16Be,
    /// Anything else without a zero byte, read as Windows-1252. Each byte is one
    /// character there and back, so even a file in another code page keeps its
    /// bytes.
    Windows1252,
}

/// The characters of the bytes 0x80 to 0x9f in Windows-1252. The five it leaves
/// open stand for themselves, as browsers have it.
const HIGH_CONTROLS: [char; 32] = [
    '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
];

/// Reads a file's bytes as text, or returns `None` when they are not text. A
/// byte order mark stays as the first character.
pub fn decode(bytes: &[u8]) -> Option<(Cow<'_, str>, Encoding)> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some((Cow::Borrowed(text), Encoding::Utf8));
    }
    if let Some(encoding) = utf16(bytes) {
        let (pairs, rest) = bytes.as_chunks::<2>();
        let units = pairs.iter().map(|pair| match encoding {
            Encoding::Utf16Le => u16::from_le_bytes(*pair),
            _ => u16::from_be_bytes(*pair),
        });
        let text: std::result::Result<String, _> = char::decode_utf16(units).collect();
        let text = text.ok().filter(|text| !text.contains('\0'))?;
        return rest.is_empty().then_some((Cow::Owned(text), encoding));
    }
    (!bytes.contains(&0)).then(|| {
        let text = bytes
            .iter()
            .map(|byte| {
                byte.checked_sub(0x80)
                    .and_then(|at| HIGH_CONTROLS.get(usize::from(at)))
                    .copied()
                    .unwrap_or(char::from(*byte))
            })
            .collect();
        (Cow::Owned(text), Encoding::Windows1252)
    })
}

/// A file's bytes as text without its byte order mark, or `None` when they are
/// not text.
///
/// `cut` says that the file goes on after them. Half a character at the end is
/// left out then, rather than taken for a sign of another encoding.
#[must_use]
pub fn text(bytes: &[u8], cut: bool) -> Option<String> {
    let whole = if !cut {
        bytes.len()
    } else if let Some(encoding) = utf16(bytes) {
        // The first half of a pair stands in the last two bytes.
        let even = bytes.len() & !1;
        let high = match encoding {
            Encoding::Utf16Le => even.checked_sub(1),
            _ => even.checked_sub(2),
        };
        let half = high.and_then(|at| bytes.get(at));
        even.saturating_sub(if half.is_some_and(|high| high & 0xfc == 0xd8) {
            2
        } else {
            0
        })
    } else {
        std::str::from_utf8(bytes)
            .err()
            .filter(|err| err.error_len().is_none())
            .map_or(bytes.len(), |err| err.valid_up_to())
    };
    // A zero byte is valid UTF-8 and never text: it is a sign of UTF-16 without
    // its mark, or of no text at all.
    let (text, _) = decode(bytes.get(..whole)?).filter(|(text, _)| !text.contains(char::MIN))?;
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

/// The kind of UTF-16 whose mark these bytes begin with.
pub fn utf16(bytes: &[u8]) -> Option<Encoding> {
    match bytes {
        [0xff, 0xfe, ..] => Some(Encoding::Utf16Le),
        [0xfe, 0xff, ..] => Some(Encoding::Utf16Be),
        _ => None,
    }
}

impl Encoding {
    /// The bytes of `text` in this encoding.
    ///
    /// # Errors
    ///
    /// Names the first character a code page does not have.
    pub fn encode(self, text: &str) -> Result<Vec<u8>> {
        match self {
            Self::Utf8 => Ok(text.as_bytes().to_vec()),
            Self::Utf16Le => Ok(text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
            Self::Utf16Be => Ok(text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
            Self::Windows1252 => text
                .chars()
                .map(|character| {
                    let high = HIGH_CONTROLS.iter().position(|known| *known == character);
                    high.and_then(|at| u8::try_from(at.saturating_add(0x80)).ok())
                        .or_else(|| u8::try_from(u32::from(character)).ok())
                        .ok_or_else(|| {
                            RuneError::new(
                                ErrorCode::InvalidField,
                                format!(
                                    "the file is in an older encoding, read as Windows-1252, which \
                                     has no `{character}`"
                                ),
                            )
                            .with_hint(
                                "leave that character out, or convert the file to UTF-8 with a \
                                 command first",
                            )
                        })
                })
                .collect(),
        }
    }

    /// What a reader is told of a file in this encoding.
    pub const fn note(self) -> &'static str {
        match self {
            Self::Utf8 => "",
            Self::Utf16Le | Self::Utf16Be => " [UTF-16: an edit keeps the encoding]",
            Self::Windows1252 => {
                " [not UTF-8: read as Windows-1252; an edit keeps the encoding and every other byte]"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_of_a_code_page_comes_back() {
        let bytes: Vec<u8> = (1..=255).collect();
        let (text, encoding) = decode(&bytes).expect("text");
        assert_eq!(encoding, Encoding::Windows1252);
        assert!(text.contains("\u{20ac}") && text.contains('é'), "{text}");
        assert_eq!(encoding.encode(&text).expect("bytes"), bytes);
        assert!(encoding.encode("日").is_err());
    }

    #[test]
    fn a_text_that_was_cut_ends_before_the_character_it_was_cut_in() {
        let utf16 = |text: &str| Encoding::Utf16Le.encode(text).expect("bytes");
        let whole = utf16("\u{feff}né\u{1f600}");
        for (bytes, cut, wanted) in [
            (&b"\xef\xbb\xbfn\xc3\xa9"[..], false, Some("né")),
            (b"n\xc3\xa9", true, Some("né")),
            (b"n\xc3", true, Some("n")),
            (b"n\xc3", false, Some("nÃ")),
            (b"n\xe9 x", true, Some("né x")),
            (&whole, false, Some("né\u{1f600}")),
            (&whole[..whole.len() - 1], true, Some("né")),
            (&whole[..whole.len() - 2], true, Some("né")),
            (&whole[..whole.len() - 2], false, None),
            (b"a\0", true, None),
        ] {
            assert_eq!(text(bytes, cut).as_deref(), wanted, "{bytes:?}");
        }
    }

    #[test]
    fn utf16_is_told_by_its_mark_and_has_to_be_whole() {
        for (encoding, bytes) in [
            (Encoding::Utf16Le, &b"\xff\xfeh\x00\xe9\x00\n\x00"[..]),
            (Encoding::Utf16Be, &b"\xfe\xff\x00h\x00\xe9\x00\n"[..]),
        ] {
            let (text, found) = decode(bytes).expect("text");
            assert_eq!((text.as_ref(), found), ("\u{feff}hé\n", encoding));
            assert_eq!(encoding.encode(&text).expect("bytes"), bytes);
        }
        for binary in [
            &b"\xff\xfe\x00\x00h\x00\x00\x00"[..],
            b"\xff\xfeh",
            b"\xff\xfe\x00\xd8",
            b"\x00\x01\xff",
        ] {
            assert_eq!(decode(binary), None, "{binary:?}");
        }
    }
}
