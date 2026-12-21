//! What rewriting a picture's pixels would lose, for the two rotate backends: further pages and frames, and the metadata and
//! colour profile an encoder doesn't write back by itself. Pure bytes in, bytes out.

use anyhow::{Result, bail, ensure};

const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// (type, the whole chunk with length and checksum), in file order.
fn png_chunks(src: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    ensure!(src.starts_with(PNG_SIG), "This is not a PNG picture");
    let mut out = Vec::new();
    let mut at = PNG_SIG.len();
    while at + 12 <= src.len() {
        let len = u32::from_be_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]) as usize;
        let Some(end) = at.checked_add(12).and_then(|e| e.checked_add(len)).filter(|&e| e <= src.len()) else { bail!("The PNG is damaged") };
        let kind = [src[at + 4], src[at + 5], src[at + 6], src[at + 7]];
        out.push((kind, &src[at..end]));
        at = end;
        if &kind == b"IEND" {
            return Ok(out);
        }
    }
    bail!("The PNG is damaged")
}

/// Colour and size information, and everything the PNG rules allow to be copied over changed pixels.
fn kept(kind: &[u8; 4]) -> bool {
    matches!(kind, b"iCCP" | b"sRGB" | b"gAMA" | b"cHRM" | b"cICP" | b"pHYs" | b"tIME") || kind[3].is_ascii_lowercase()
}

fn png_is_gray(chunks: &[([u8; 4], &[u8])]) -> bool {
    // (IHDR: width, height, bit depth, colour type; 0 and 4 are the gray ones)
    chunks.first().and_then(|(_, c)| c.get(17)).is_some_and(|t| matches!(t, 0 | 4))
}

/// `new` (the turned picture as an encoder wrote it) with the metadata and colour profile of `old`.
pub fn keep_png_chunks(old: &[u8], new: &[u8]) -> Result<Vec<u8>> {
    let (old, new) = (png_chunks(old)?, png_chunks(new)?);
    if old.iter().any(|(k, _)| k == b"iCCP") && png_is_gray(&old) != png_is_gray(&new) {
        bail!("The picture's colour profile doesn't fit the rewritten picture, so it was left as it is");
    }
    let pixels = old.iter().position(|(k, _)| k == b"IDAT").unwrap_or(old.len());
    let push = |out: &mut Vec<u8>, kind: &[u8; 4], chunk: &[u8]| {
        if kind == b"pHYs" && chunk.len() == 21 {
            // the resolution turns with the picture: x and y change places
            let mut c = chunk.to_vec();
            c[8..12].copy_from_slice(&chunk[12..16]);
            c[12..16].copy_from_slice(&chunk[8..12]);
            let crc = crc32fast::hash(&c[4..17]);
            c[17..].copy_from_slice(&crc.to_be_bytes());
            out.extend_from_slice(&c);
        } else {
            out.extend_from_slice(chunk);
        }
    };
    let mut out = PNG_SIG.to_vec();
    for (i, (kind, chunk)) in new.iter().enumerate() {
        if kept(kind) {
            continue;
        }
        if kind == b"IEND" {
            for (k, c) in old[pixels..].iter().filter(|(k, _)| kept(k)) {
                push(&mut out, k, c);
            }
        }
        out.extend_from_slice(chunk);
        if i == 0 {
            for (k, c) in old[..pixels].iter().filter(|(k, _)| kept(k)) {
                push(&mut out, k, c);
            }
        }
    }
    Ok(out)
}

/// The tags of a TIFF's first directory and whether another one follows.
fn tiff_first_ifd(src: &[u8]) -> Option<(Vec<u16>, bool)> {
    let le = match src.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let num = |at: usize, len: usize| -> Option<u64> {
        let b = src.get(at..at.checked_add(len)?)?;
        let add = |v: u64, &x: &u8| (v << 8) | u64::from(x);
        Some(if le { b.iter().rev().fold(0, add) } else { b.iter().fold(0, add) })
    };
    // classic TIFF, or BigTIFF with its wider counts and offsets
    let big = num(2, 2)? == 43;
    let (first, count_len, entry, next_len) = if big { (num(8, 8)?, 8, 20, 8) } else { (num(4, 4)?, 2, 12, 4) };
    let first = usize::try_from(first).ok()?;
    let n = usize::try_from(num(first, count_len)?).ok().filter(|&n| n <= 4096)?;
    let tags = (0..n).map(|i| num(first + count_len + i * entry, 2).map(|t| t as u16)).collect::<Option<Vec<_>>>()?;
    Some((tags, num(first + count_len + n * entry, next_len)? != 0))
}

/// Whether the file holds more than the one picture a rewrite would keep: an animated PNG or WebP, a TIFF of several pages.
pub fn has_more_pictures(src: &[u8]) -> bool {
    if src.starts_with(PNG_SIG) {
        return png_chunks(src).is_ok_and(|c| c.iter().any(|(k, _)| k == b"acTL"));
    }
    if src.starts_with(b"RIFF") && src.get(8..12) == Some(b"WEBP") {
        return webp_chunks(src).any(|k| k == b"ANIM" || k == b"ANMF");
    }
    tiff_first_ifd(src).is_some_and(|(_, more)| more)
}

fn webp_chunks(src: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut at = 12;
    std::iter::from_fn(move || {
        let head = src.get(at..at + 8)?;
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        at = at.checked_add(8 + len + (len & 1))?;
        Some(&head[..4])
    })
}

/// What a TIFF or WebP holds besides the picture that a plain re-encode would drop.
pub fn unkept_metadata(src: &[u8]) -> Option<&'static str> {
    if src.starts_with(b"RIFF") {
        return webp_chunks(src).find_map(|k| match k {
            b"ICCP" => Some("a colour profile"),
            b"EXIF" => Some("EXIF data"),
            b"XMP " => Some("XMP data"),
            _ => None,
        });
    }
    let (tags, _) = tiff_first_ifd(src)?;
    tags.into_iter().find_map(|t| match t {
        34675 => Some("a colour profile"),
        34665 | 34853 => Some("EXIF data"),
        700 | 33723 => Some("XMP or IPTC data"),
        270..=272 | 305 | 306 | 315 | 33432 => Some("a description, camera or author details"),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(data);
        let crc = crc32fast::hash(&c[4..]);
        c.extend_from_slice(&crc.to_be_bytes());
        c
    }

    fn png(extra: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = PNG_SIG.to_vec();
        out.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
        for (k, d) in extra {
            out.extend(chunk(k, d));
        }
        out.extend(chunk(b"IDAT", &[1, 2, 3]));
        out.extend(chunk(b"IEND", &[]));
        out
    }

    #[test]
    fn png_metadata_goes_along_and_the_resolution_turns() {
        let old = png(&[(b"iCCP", b"profile"), (b"tEXt", b"Author\0me"), (b"pHYs", &[0, 0, 0, 1, 0, 0, 0, 2, 1])]);
        let new = png(&[(b"sRGB", &[0])]);
        let out = keep_png_chunks(&old, &new).unwrap();
        assert_eq!(out, png(&[(b"iCCP", b"profile"), (b"tEXt", b"Author\0me"), (b"pHYs", &[0, 0, 0, 2, 0, 0, 0, 1, 1])]));
    }

    #[test]
    fn further_pictures_are_noticed() {
        assert!(!has_more_pictures(&png(&[])));
        assert!(has_more_pictures(&png(&[(b"acTL", &[0; 8])])));
        // a little-endian TIFF: one empty directory, followed by another or not
        assert!(!has_more_pictures(b"II*\0\x08\0\0\0\0\0\0\0\0\0"));
        assert!(has_more_pictures(b"II*\0\x08\0\0\0\0\0\x0e\0\0\0\0\0\0\0\0\0"));
        assert_eq!(unkept_metadata(b"RIFF\x14\0\0\0WEBPICCP\x02\0\0\0ab"), Some("a colour profile"));
        assert!(has_more_pictures(b"RIFF\x0c\0\0\0WEBPANIM\0\0\0\0"));
    }
}
