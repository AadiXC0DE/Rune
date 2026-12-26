//! A UTF-16 file read as UTF-8, a part at a time.
//!
//! Windows programs write such files, and a search reads a line at a time whatever the
//! size of the file.

use std::io::Read;

use rune_core::encoding::Encoding;

/// Bytes read at once.
const PART: usize = 8 * 1024;

/// What `inner` holds after its byte order mark, as UTF-8. Half a character stands as
/// U+FFFD, as in any other text.
pub(crate) struct Utf16<R> {
    inner: R,
    high_first: bool,
    /// What was turned into UTF-8 and not handed on, and how much of it was.
    text: Vec<u8>,
    taken: usize,
    /// A byte without its other half.
    byte: Option<u8>,
    /// The first half of a pair.
    half: Option<u16>,
    ended: bool,
}

impl<R: Read> Utf16<R> {
    pub(crate) fn new(inner: R, encoding: Encoding) -> Self {
        Self {
            inner,
            high_first: encoding == Encoding::Utf16Be,
            text: Vec::new(),
            taken: 0,
            byte: None,
            half: None,
            ended: false,
        }
    }

    /// Reads the next part and turns it into text.
    fn more(&mut self) -> std::io::Result<()> {
        let mut part = [0_u8; PART];
        let read = self.inner.read(&mut part)?;
        self.ended = read == 0;
        let mut units: Vec<u16> = self.half.take().into_iter().collect();
        for byte in part.iter().take(read).copied() {
            match self.byte.take() {
                None => self.byte = Some(byte),
                Some(first) if self.high_first => units.push(u16::from_be_bytes([first, byte])),
                Some(first) => units.push(u16::from_le_bytes([first, byte])),
            }
        }
        if !self.ended && units.last().is_some_and(|unit| unit & 0xfc00 == 0xd800) {
            self.half = units.pop();
        }
        let mut text = String::with_capacity(units.len());
        text.extend(
            char::decode_utf16(units).map(|found| found.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
        if self.ended && self.byte.take().is_some() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
        self.text = text.into_bytes();
        self.taken = 0;
        Ok(())
    }
}

impl<R: Read> Read for Utf16<R> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        while self.taken == self.text.len() && !self.ended {
            self.more()?;
        }
        let rest = self.text.get(self.taken..).unwrap_or_default();
        let count = rest.len().min(into.len());
        into[..count].copy_from_slice(&rest[..count]);
        self.taken = self.taken.saturating_add(count);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands on `size` bytes at a time.
    struct Slowly<'a>(&'a [u8], usize);

    impl Read for Slowly<'_> {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            let count = self.1.min(self.0.len()).min(into.len());
            into[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    #[test]
    fn characters_come_whole_however_the_file_is_read() {
        let text = "h\u{e9}\u{65e5}\u{1f600}\r\nend";
        for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
            let bytes = encoding.encode(text).expect("bytes");
            for size in [1, 2, 3, 5, 100] {
                let mut read = String::new();
                Utf16::new(Slowly(&bytes, size), encoding)
                    .read_to_string(&mut read)
                    .expect("UTF-8");
                assert_eq!(read, text, "{size}");
            }
            let mut cut = String::new();
            Utf16::new(&bytes[..9], encoding)
                .read_to_string(&mut cut)
                .expect("UTF-8");
            assert_eq!(cut, "h\u{e9}\u{65e5}\u{fffd}\u{fffd}");
        }
    }
}
