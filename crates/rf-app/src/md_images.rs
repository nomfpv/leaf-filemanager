//! The pictures of a previewed Markdown document. Only files beside or below the document are shown, and a `data:` URL's own
//! picture: never the network or a `\\server` path, so opening a file tells nobody, and never anything the document reaches
//! for elsewhere (an absolute path, `..` out of its folder, a link).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{Image, ImageFormat, ImageSource, SharedUri};

/// The resolver for `TextView::image_source` for the document at `doc`.
pub(crate) fn source(doc: &Path) -> impl Fn(&SharedUri) -> ImageSource + Send + Sync + 'static {
    let dir = doc.parent().map(Path::to_path_buf).unwrap_or_default();
    move |url| {
        let url = url.to_string();
        if let Some(image) = data_image(&url) {
            return ImageSource::Image(Arc::new(image));
        }
        match local_file(&dir, &url) {
            Some(path) => ImageSource::from(path),
            None => ImageSource::Custom(Arc::new(|_, _| None)),
        }
    }
}

/// The file under `dir` that a relative destination names.
fn local_file(dir: &Path, url: &str) -> Option<PathBuf> {
    let url = url.split(['?', '#']).next().unwrap_or("");
    let rel = percent_decode(url).replace('\\', "/");
    // (a scheme or a drive has a colon; `/x` and `//server/x` start with a slash)
    if rel.is_empty() || rel.starts_with('/') || rel.contains(':') || rel.contains('\0') || dir.as_os_str().is_empty() {
        return None;
    }
    let mut path = dir.to_path_buf();
    let mut depth = 0usize;
    for part in Path::new(&rel).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = depth.checked_sub(1)?;
                path.pop();
            }
            Component::Normal(name) => {
                depth += 1;
                path.push(name);
                // looked at without following: a link may lead anywhere, the network included
                if std::fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    (depth > 0 && path.is_file()).then_some(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |k: usize| b.get(k).and_then(|&c| (c as char).to_digit(16));
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `data:image/png;base64,...`
fn data_image(url: &str) -> Option<Image> {
    let (kind, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    let format = match kind {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::Webp,
        "image/svg+xml" => ImageFormat::Svg,
        "image/bmp" => ImageFormat::Bmp,
        _ => return None,
    };
    let (mut bytes, mut acc, mut bits) = (Vec::with_capacity(data.len() / 4 * 3), 0u32, 0);
    for c in data.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    Some(Image::from_bytes(format, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_beside_the_document_is_found_and_nothing_outside_it() {
        let root = std::env::temp_dir().join(format!("rf-md-{}", std::process::id()));
        let dir = root.join("doc");
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(dir.join("img/a b.png"), b"x").unwrap();
        std::fs::write(root.join("secret.png"), b"x").unwrap();
        for ok in ["img/a%20b.png", "./img/a b.png", r"img\a b.png", "img/../img/a b.png?v=1#x"] {
            assert_eq!(local_file(&dir, ok), Some(dir.join("img").join("a b.png")), "{ok}");
        }
        let outside = root.join("secret.png").to_string_lossy().into_owned();
        for no in ["../secret.png", "img/../../secret.png", "%2e%2e/secret.png", "/etc/passwd", r"\\server\share\a.png", "//server/a.png", "http://x/a.png", &outside, "img", "missing.png"] {
            assert_eq!(local_file(&dir, no), None, "{no}");
        }
        assert!(data_image("data:image/png;base64,aGk=").is_some_and(|i| i.bytes == b"hi"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
