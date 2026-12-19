//! Pictures that may come with a report (format 3).
//!
//! A picture is a PNG the Feedback app wrote anew from pixels, so it
//! carries the image and nothing else. This program does not trust that:
//! it reads the file's structure and refuses anything beyond the bare
//! image. It never decodes the pixels, so no image library runs here.
//!
//! Accepted: the PNG signature; the chunks IHDR, one or more IDAT, IEND,
//! in that order, each with a correct checksum; 8 bits a channel; RGB or
//! RGBA; not interlaced; each side 1 to 1920 pixels; at most 1 MiB.
//! Text, time, color profile and every other chunk are refused, and so
//! is anything after the end of the image.

use crate::report::Refused;

/// The most pictures one report may carry.
pub const MAX_PICTURES: usize = 3;
/// The largest picture, in bytes.
pub const MAX_PICTURE: usize = 1024 * 1024;
/// The longest side of a picture, in pixels.
pub const MAX_SIDE: u32 = 1920;

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn six_bits(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    }))
}

/// Decodes standard base64: with padding, without line breaks, and
/// without stray bits in the last character.
pub fn base64(text: &str) -> Option<Vec<u8>> {
    let b = text.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(4) {
        return None;
    }
    let pad = b.iter().rev().take_while(|c| **c == b'=').count();
    if pad > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let last = b.len() / 4 - 1;
    for (i, quad) in b.as_chunks::<4>().0.iter().enumerate() {
        let keep = if i == last { 4 - pad } else { 4 };
        let mut n = 0u32;
        for (j, c) in quad.iter().enumerate() {
            n = n << 6 | if j < keep { six_bits(*c)? } else { 0 };
        }
        // Bits that would be thrown away must be zero, so one picture has one spelling.
        if (keep == 2 && n & 0xffff != 0) || (keep == 3 && n & 0xff != 0) {
            return None;
        }
        out.extend_from_slice(&n.to_be_bytes()[1..keep]);
    }
    Some(out)
}

/// The checksum PNG puts after each chunk (CRC-32).
fn crc(bytes: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for b in bytes {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Whether these bytes are a PNG of the accepted form.
pub fn bare_png(file: &[u8]) -> bool {
    if file.len() < 8 || &file[..8] != SIGNATURE {
        return false;
    }
    let mut rest = &file[8..];
    // 0: before IHDR, 1: after IHDR, 2: among IDAT, 3: after IEND.
    let mut stage = 0;
    while !rest.is_empty() {
        if stage == 3 || rest.len() < 12 {
            return false;
        }
        let length = be32(rest) as usize;
        if length > rest.len() - 12 {
            return false;
        }
        let (kind, data) = (&rest[4..8], &rest[8..8 + length]);
        if crc(&rest[4..8 + length]) != be32(&rest[8 + length..]) {
            return false;
        }
        stage = match (stage, kind) {
            (0, b"IHDR") if header(data) => 1,
            (1 | 2, b"IDAT") => 2,
            (2, b"IEND") if length == 0 => 3,
            _ => return false,
        };
        rest = &rest[12 + length..];
    }
    stage == 3
}

fn header(d: &[u8]) -> bool {
    if d.len() != 13 {
        return false;
    }
    let (width, height) = (be32(d), be32(&d[4..]));
    // Depth 8; color type 2 (RGB) or 6 (RGBA); the only compression and
    // filter methods there are; not interlaced.
    (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height) && d[8] == 8 && matches!(d[9], 2 | 6) && d[10..] == [0, 0, 0]
}

/// Checks the `pictures` field of a report and returns the files.
pub fn check(value: &serde_json::Value) -> Result<Vec<Vec<u8>>, Refused> {
    let list = value.as_array().filter(|l| (1..=MAX_PICTURES).contains(&l.len())).ok_or(Refused("pictures"))?;
    let texts: Vec<&str> = list.iter().map(|p| p.as_str().ok_or(Refused("pictures"))).collect::<Result<_, _>>()?;
    let mut files = Vec::new();
    for text in texts {
        // Too long to be a picture of the allowed size: not decoded at all.
        if text.len() > MAX_PICTURE.div_ceil(3) * 4 {
            return Err(Refused("picture-size"));
        }
        let file = base64(text).ok_or(Refused("picture-encoding"))?;
        if file.len() > MAX_PICTURE {
            return Err(Refused("picture-size"));
        }
        if !bare_png(&file) {
            return Err(Refused("picture-format"));
        }
        files.push(file);
    }
    Ok(files)
}

/// Writes bytes as standard base64. For tests and stand-ins.
pub fn to_base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

/// One PNG chunk, with its length and checksum.
pub fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut c = (data.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(kind);
    c.extend_from_slice(data);
    let sum = crc(&c[4..]);
    c.extend_from_slice(&sum.to_be_bytes());
    c
}

/// A small picture of the accepted form: gray pixels, stored without
/// compression. For tests and stand-ins.
pub fn sample(width: u32, height: u32) -> Vec<u8> {
    let mut head = width.to_be_bytes().to_vec();
    head.extend_from_slice(&height.to_be_bytes());
    head.extend_from_slice(&[8, 2, 0, 0, 0]);
    // One filter byte and three bytes a pixel in each row.
    let raw = vec![0x80u8; (1 + 3 * width as usize) * height as usize];
    let mut data = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(b) = blocks.next() {
        data.push(u8::from(blocks.peek().is_none()));
        data.extend_from_slice(&(b.len() as u16).to_le_bytes());
        data.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        data.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for x in &raw {
        a = (a + u32::from(*x)) % 65_521;
        b = (b + a) % 65_521;
    }
    data.extend_from_slice(&(b << 16 | a).to_be_bytes());
    let mut png = SIGNATURE.to_vec();
    png.extend(chunk(b"IHDR", &head));
    png.extend(chunk(b"IDAT", &data));
    png.extend(chunk(b"IEND", &[]));
    png
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base64_is_read_strictly() {
        assert_eq!(base64("aGV3bg==").unwrap(), b"hewn");
        assert_eq!(base64("aGV3").unwrap(), b"hew");
        assert_eq!(base64("aGU=").unwrap(), b"he");
        for bytes in [&b"a"[..], b"ab", b"abc", b"abcd", &[0, 255, 254, 3, 9]] {
            assert_eq!(base64(&to_base64(bytes)).unwrap(), bytes);
        }
        // Empty, no padding, line break, other alphabet, padding inside, stray bits.
        for bad in ["", "aGV3bg", "aGV3\nbg==", "aGV3-_==", "aG=3bg==", "a===", "aGV3bh==", "aGV="] {
            assert!(base64(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_checksum_is_the_one_png_uses() {
        assert_eq!(crc(b"IEND"), 0xae42_6082);
        assert_eq!(crc(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn a_bare_picture_is_accepted() {
        assert!(bare_png(&sample(1, 1)));
        assert!(bare_png(&sample(1920, 3)));
        // RGBA, and the image data in two chunks.
        let mut p = sample(2, 2);
        p[25] = 6;
        let sum = crc(&p[12..29]);
        p[29..33].copy_from_slice(&sum.to_be_bytes());
        assert!(bare_png(&p));
        let mut two = p[..33].to_vec();
        two.extend(chunk(b"IDAT", b"ab"));
        two.extend(chunk(b"IDAT", b"cd"));
        two.extend(chunk(b"IEND", &[]));
        assert!(bare_png(&two));
    }

    /// The sample with one header byte changed and the checksum put right.
    fn with_header(at: usize, value: u8) -> Vec<u8> {
        let mut p = sample(2, 2);
        p[16 + at] = value;
        let sum = crc(&p[12..29]);
        p[29..33].copy_from_slice(&sum.to_be_bytes());
        p
    }

    #[test]
    fn anything_beyond_the_bare_picture_is_refused() {
        let good = sample(2, 2);
        let (head, tail) = (&good[..33], &good[33..]);
        let join = |parts: &[&[u8]]| parts.concat();
        assert!(!bare_png(b""));
        assert!(!bare_png(b"\xff\xd8\xff\xe0 a JPEG"));
        assert!(!bare_png(&good[..good.len() - 1]));
        assert!(!bare_png(&join(&[&good, b"more"])));
        assert!(!bare_png(&join(&[&good, &good[8..]])));
        // A text chunk before, between or after.
        let note = chunk(b"tEXt", b"Author\0someone");
        assert!(!bare_png(&join(&[head, &note, tail])));
        assert!(!bare_png(&join(&[&good[..good.len() - 12], &note, &good[good.len() - 12..]])));
        for kind in [b"iTXt", b"zTXt", b"eXIf", b"iCCP", b"pHYs", b"tIME", b"PLTE", b"tRNS", b"gAMA", b"sRGB"] {
            assert!(!bare_png(&join(&[head, &chunk(kind, b"x"), tail])), "{kind:?}");
        }
        // No image data, no end, two headers, a wrong checksum.
        assert!(!bare_png(&join(&[head, &chunk(b"IEND", &[])])));
        assert!(!bare_png(&good[..good.len() - 12]));
        assert!(!bare_png(&join(&[head, &good[8..]])));
        let mut broken = good.clone();
        broken[40] ^= 1;
        assert!(!bare_png(&broken));
        // Size, depth, color type, interlacing.
        assert!(!bare_png(&sample(1921, 1)));
        assert!(!bare_png(&with_header(3, 0)) || !bare_png(&with_header(7, 0)));
        assert!(!bare_png(&with_header(8, 16)));
        for color in [0, 3, 4] {
            assert!(!bare_png(&with_header(9, color)));
        }
        assert!(!bare_png(&with_header(12, 1)));
        // A length that points past the end.
        let mut long = good.clone();
        long[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(!bare_png(&long));
    }

    #[test]
    fn the_field_is_checked_as_a_whole() {
        let p = to_base64(&sample(4, 4));
        assert_eq!(check(&json!([p, p, p])).unwrap().len(), 3);
        assert_eq!(check(&json!([p])).unwrap()[0], sample(4, 4));
        for bad in [json!([]), json!([p, p, p, p]), json!("x"), json!([p, 5]), json!([{"png": p}])] {
            assert_eq!(check(&bad).unwrap_err().0, "pictures");
        }
        assert_eq!(check(&json!([p, "not base64!"])).unwrap_err().0, "picture-encoding");
        assert_eq!(check(&json!([to_base64(b"GIF89a")])).unwrap_err().0, "picture-format");
        assert_eq!(check(&json!([to_base64(&vec![0u8; MAX_PICTURE + 1])])).unwrap_err().0, "picture-size");
        assert_eq!(check(&json!(["A".repeat(4 * MAX_PICTURE)])).unwrap_err().0, "picture-size");
        // One bad picture refuses them all.
        assert!(check(&json!([p, to_base64(b"x")])).is_err());
    }
}
