//! The pictures of a previewed document, and other pictures out of files somebody else wrote. Only files beside or below the
//! document are shown, and a `data:` URL's own picture: never the network or a `\\server` path, so opening a file tells nobody,
//! and never anything the document reaches for elsewhere (an absolute path, `..` out of its folder, a link).
//! None of the bytes go to gpui's SVG renderer, which opens whatever path an SVG names (it takes every file it can't tell
//! the kind of for one): raster pictures are told by their first bytes, and an SVG is drawn here with outside files closed.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{App, Asset, Image, ImageCacheError, ImageFormat, ImageSource, RenderImage, SharedUri};

/// The resolver for `TextView::image_source` for the document at `doc`: every view of a document has to set it.
pub(crate) fn source(doc: &Path) -> impl Fn(&SharedUri) -> ImageSource + Send + Sync + 'static {
    let dir = doc.parent().map(Path::to_path_buf).unwrap_or_default();
    move |url| {
        let url = url.to_string();
        if let Some(bytes) = data_bytes(&url) {
            return shown(Source::Data(Arc::new(bytes)));
        }
        match local_file(&dir, &url) {
            Some(path) => file(path),
            None => ImageSource::Custom(Arc::new(|_, _| None)),
        }
    }
}

/// A picture file somebody else wrote, whatever its name says it is.
pub(crate) fn file(path: PathBuf) -> ImageSource {
    shown(Source::File(path))
}

fn shown(source: Source) -> ImageSource {
    ImageSource::Custom(Arc::new(move |window, cx| window.use_asset::<Picture>(&source, cx)))
}

#[derive(Clone, Hash)]
enum Source {
    File(PathBuf),
    Data(Arc<Vec<u8>>),
}

/// Read and decoded away from the UI thread, and kept by gpui.
enum Picture {}

impl Asset for Picture {
    type Source = Source;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(source: Source, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move {
            let bytes = match source {
                Source::File(path) => std::fs::read(path)?,
                Source::Data(bytes) => bytes.to_vec(),
            };
            let image = crate::guarded(|| picture(bytes), || None).ok_or_else(|| ImageCacheError::Asset("not a picture".into()))?;
            // (always a raster format here: the renderer is not used)
            Ok(image.to_image_data(renderer)?)
        }
    }
}

/// The bytes as a raster picture gpui can't mistake for anything else.
fn picture(bytes: Vec<u8>) -> Option<Image> {
    use image::ImageFormat as F;
    let format = match image::guess_format(&bytes) {
        Ok(F::Png) => ImageFormat::Png,
        Ok(F::Jpeg) => ImageFormat::Jpeg,
        Ok(F::Gif) => ImageFormat::Gif,
        Ok(F::WebP) => ImageFormat::Webp,
        Ok(F::Bmp) => ImageFormat::Bmp,
        Ok(F::Tiff) => ImageFormat::Tiff,
        Ok(F::Ico) => ImageFormat::Ico,
        _ => return crate::card_img::svg_png(&bytes).map(|png| Image::from_bytes(ImageFormat::Png, png)),
    };
    Some(Image::from_bytes(format, bytes))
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

/// What a `data:image/...;base64,...` URL holds. The kind it claims is not asked: the bytes say it.
fn data_bytes(url: &str) -> Option<Vec<u8>> {
    let (kind, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    if !kind.starts_with("image/") {
        return None;
    }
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
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_beside_the_document_is_found_and_nothing_outside_it() {
        let root = std::env::temp_dir().join(format!("rf-md-img-{}", std::process::id()));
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
        assert_eq!(data_bytes("data:image/png;base64,aGk="), Some(b"hi".to_vec()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An SVG, as a `data:` URL or a file of any name, draws nothing from outside itself.
    #[test]
    fn an_svg_reaches_no_file_and_no_server() {
        let dir = std::env::temp_dir().join(format!("rf-md-svg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let red = dir.join("red.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 0, 255])).save(&red).unwrap();
        let path = red.to_string_lossy().replace('\\', "/");
        let svg = |href: &str| format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="{href}" width="8" height="8"/></svg>"#);
        let empty = |svg: String| {
            let drawn = picture(svg.into_bytes()).expect("still a picture");
            assert_eq!(drawn.format, ImageFormat::Png);
            image::load_from_memory(&drawn.bytes).unwrap().to_rgba8().pixels().all(|p| p.0[3] == 0)
        };
        // (the control: with the library's own resolver this file is read and drawn)
        let open = resvg::usvg::Tree::from_str(&svg(&path), &Default::default()).unwrap();
        assert!(open.root().has_children(), "the reference itself is good");
        for href in [path.clone(), format!("file:///{path}"), r"\\host.invalid\share\x.png".to_string(), "//host.invalid/share/x.png".to_string()] {
            assert!(empty(svg(&href)), "{href}");
        }
        // one SVG inside another, and a file that only says it is a PNG
        let inner = svg(&path).replace('#', "%23").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;");
        assert!(empty(svg(&format!("data:image/svg+xml;utf8,{inner}"))));
        let fake = dir.join("fake.png");
        std::fs::write(&fake, svg(&path)).unwrap();
        assert!(empty(std::fs::read_to_string(&fake).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
