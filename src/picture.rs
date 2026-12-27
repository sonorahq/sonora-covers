//! Finding where a picture ends, so nothing sent behind it is kept.

use imagesize::ImageType;

/// The marker that ends a JPEG.
const JPEG_END: u8 = 0xd9;
/// The marker the compressed part of a JPEG follows.
const JPEG_SCAN: u8 = 0xda;

/// How many bytes the picture at the start of `bytes` takes, or `None` when it is cut short or of a
/// kind that is not taken. What the picture shows is not looked at.
pub fn end(bytes: &[u8], kind: ImageType) -> Option<usize> {
    match kind {
        ImageType::Jpeg => jpeg(bytes),
        ImageType::Png => png(bytes),
        ImageType::Webp => webp(bytes),
        _ => None,
    }
}

/// Goes from segment to segment, and through the compressed bytes behind a scan, where a marker
/// is the first `0xff` that is neither stuffed with a zero nor a restart.
fn jpeg(bytes: &[u8]) -> Option<usize> {
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        while *bytes.get(at)? == 0xff {
            at += 1;
        }
        let marker = bytes[at];
        at += 1;
        match marker {
            JPEG_END => return Some(at),
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?);
        if length < 2 {
            return None;
        }
        at += usize::from(length);
        if marker == JPEG_SCAN {
            while *bytes.get(at)? != 0xff || matches!(bytes.get(at + 1)?, 0x00 | 0xd0..=0xd7) {
                at += 1;
            }
        }
    }
}

/// Goes from chunk to chunk up to the one called `IEND`.
fn png(bytes: &[u8]) -> Option<usize> {
    let mut at = 8;
    loop {
        let length = u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?);
        let name = bytes.get(at + 4..at + 8)?;
        // the length, the name and the checksum take four bytes each
        at = at.checked_add(12 + length as usize)?;
        if at > bytes.len() {
            return None;
        }
        if name == b"IEND" {
            return Some(at);
        }
    }
}

/// A WebP says how long it is in its first bytes.
fn webp(bytes: &[u8]) -> Option<usize> {
    let length = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let end = (length as usize).checked_add(8)?;
    (end <= bytes.len()).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that `picture` ends where it does whatever follows, and that a shorter part of it
    /// never ends.
    fn ends(picture: &[u8], kind: ImageType) {
        assert_eq!(end(picture, kind), Some(picture.len()));
        let longer = [picture, b"\xff\xd9 more"].concat();
        assert_eq!(end(&longer, kind), Some(picture.len()));
        for short in 0..picture.len() {
            assert_eq!(end(&picture[..short], kind), None, "{short}");
        }
    }

    #[test]
    fn a_picture_ends_where_its_format_says() {
        // a segment holding an end marker of its own, as an embedded thumbnail does, then two
        // scans with a stuffed byte, a restart and a fill byte
        ends(
            b"\xff\xd8\xff\xe1\x00\x06\xff\xd8\xff\xd9\xff\xda\x00\x03\x01ab\xff\x00c\xff\xd0d\
              \xff\xda\x00\x03\x01e\xff\xff\xd9",
            ImageType::Jpeg,
        );
        ends(
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x04IDATIEND\x01\x02\x03\x04\x00\x00\x00\x00IEND\xae\x42\x60\x82",
            ImageType::Png,
        );
        ends(b"RIFF\x08\x00\x00\x00WEBPVP8 ", ImageType::Webp);
    }
}
