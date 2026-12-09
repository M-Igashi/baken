//! The ID3v2.3 tag in front of a transcode (issues #415 and #416), written
//! the way ffmpeg's muxer wrote it: text as ISO-8859-1 when it is all ASCII
//! and as UTF-16 with a byte order mark otherwise, every string terminated,
//! ten bytes of padding.

/// Frames of an ID3v2.3 tag, in the order they were added.
#[derive(Default)]
pub(super) struct Tag {
    frames: Vec<u8>,
}

/// The encoding byte for `texts` together, and one of them in it.
fn encoding(texts: &[&str]) -> u8 {
    u8::from(!texts.iter().all(|t| t.is_ascii()))
}

fn encoded(encoding: u8, text: &str, out: &mut Vec<u8>) {
    match encoding {
        0 => out.extend(text.bytes().chain([0])),
        _ => {
            out.extend([0xFF, 0xFE]);
            out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            out.extend([0, 0]);
        }
    }
}

impl Tag {
    fn frame(&mut self, id: &[u8; 4], body: &[u8]) {
        self.frames.extend_from_slice(id);
        self.frames
            .extend_from_slice(&(body.len() as u32).to_be_bytes());
        self.frames.extend_from_slice(&[0, 0]);
        self.frames.extend_from_slice(body);
    }

    /// A text frame such as `TIT2`.
    pub(super) fn text(&mut self, id: &[u8; 4], value: &str) {
        let enc = encoding(&[value]);
        let mut body = vec![enc];
        encoded(enc, value, &mut body);
        self.frame(id, &body);
    }

    /// A `TXXX` frame: `value` under the name `description`.
    pub(super) fn user_text(&mut self, description: &str, value: &str) {
        let enc = encoding(&[description, value]);
        let mut body = vec![enc];
        encoded(enc, description, &mut body);
        encoded(enc, value, &mut body);
        self.frame(b"TXXX", &body);
    }

    /// A `COMM` or `USLT` frame; `language` is three letters, `und` for
    /// none.
    pub(super) fn long_text(
        &mut self,
        id: &[u8; 4],
        language: &str,
        description: &str,
        value: &str,
    ) {
        let enc = encoding(&[description, value]);
        let mut body = vec![enc];
        body.extend(language.bytes().chain(*b"und").take(3));
        encoded(enc, description, &mut body);
        encoded(enc, value, &mut body);
        self.frame(id, &body);
    }

    /// An `APIC` frame holding `jpeg` as the front cover.
    pub(super) fn cover(&mut self, jpeg: &[u8]) {
        let mut body = b"\0image/jpeg\0\x03\0".to_vec();
        body.extend_from_slice(jpeg);
        self.frame(b"APIC", &body);
    }

    /// The whole tag, header first.
    pub(super) fn bytes(&self) -> Vec<u8> {
        const PADDING: usize = 10;
        let size = (self.frames.len() + PADDING) as u32;
        let mut tag = vec![b'I', b'D', b'3', 3, 0, 0];
        tag.extend((0..4).rev().map(|i| (size >> (7 * i)) as u8 & 0x7F));
        tag.extend_from_slice(&self.frames);
        tag.extend([0; PADDING]);
        tag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes ffmpeg 9.1 wrote for the same values.
    #[test]
    fn frames_are_ffmpegs() {
        let mut tag = Tag::default();
        tag.user_text("BAKEN_CDJSAFE", "2257");
        tag.text(b"TIT2", "Tïtle ö");
        tag.long_text(b"COMM", "und", "", "A comment");
        let bytes = tag.bytes();
        let frames = b"TXXX\x00\x00\x00\x14\x00\x00\x00BAKEN_CDJSAFE\x002257\x00\
            TIT2\x00\x00\x00\x13\x00\x00\x01\xff\xfeT\x00\xef\x00t\x00l\x00e\x00 \x00\xf6\x00\x00\x00\
            COMM\x00\x00\x00\x0f\x00\x00\x00und\x00A comment\x00";
        assert_eq!(
            &bytes[..10],
            [b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, frames.len() as u8 + 10]
        );
        assert_eq!(&bytes[10..10 + frames.len()], frames);
        assert_eq!(bytes[10 + frames.len()..], [0; 10]);
    }

    #[test]
    fn the_size_is_synchsafe() {
        let mut tag = Tag::default();
        tag.user_text("A", &"x".repeat(289));
        // 10 + 1 + 2 + 290 + 10 = 313 = 2 * 128 + 57
        assert_eq!(tag.bytes()[6..10], [0, 0, 2, 0x39]);
    }
}
