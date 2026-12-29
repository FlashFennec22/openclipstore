//! Reading from and writing to the Windows clipboard.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};

use clipboard_win::{Clipboard, formats, options::NoClear, raw};
use image::ImageFormat;

use crate::media;
use crate::store::Content;

const MAX_FILE: u64 = 256 * 1024 * 1024;

pub enum Request {
    Paste,
    AddFiles(Vec<PathBuf>),
    Copy {
        id: u64,
        content: Content,
        /// The store is encrypted: write no plaintext files, and keep the
        /// content out of clipboard history and cloud sync.
        private: bool,
    },
    /// Delete the file made when copying this item, or all of them.
    Forget(Option<u64>),
}

pub enum Reply {
    Added {
        contents: Vec<Content>,
        skipped: usize,
    },
    Copied(u64),
    Forgotten,
    Failed(String),
}

/// Handles requests in order on one background thread, with one reply each.
pub fn spawn_worker(dir: PathBuf, reply: impl Fn(Reply) + Send + 'static) -> Sender<Request> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        while let Ok(request) = rx.recv() {
            let result = std::panic::catch_unwind(|| handle(&dir, request));
            reply(match result {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Reply::Failed(e),
                Err(_) => Reply::Failed("That content could not be processed.".into()),
            });
        }
    });
    tx
}

fn handle(dir: &Path, request: Request) -> Result<Reply, String> {
    match request {
        Request::Paste => paste(),
        Request::AddFiles(paths) => add_files(&paths),
        Request::Copy {
            id,
            content,
            private,
        } => copy(dir, id, &content, private).map(|()| Reply::Copied(id)),
        Request::Forget(id) => {
            forget(dir, id).map_err(|e| format!("Could not delete temporary files: {e}"))?;
            Ok(Reply::Forgotten)
        }
    }
}

fn open() -> Result<Clipboard, String> {
    Clipboard::new_attempts(20).map_err(|e| format!("The clipboard is in use: {e}"))
}

fn named(name: &str) -> Option<u32> {
    raw::register_format(name).map(|f| f.get())
}

fn read(format: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    raw::is_format_avail(format).then(|| raw::get_vec(format, &mut out).ok())??;
    Some(out)
}

pub fn read_text() -> Option<String> {
    let _open = open().ok()?;
    read_text_opened()
}

fn read_text_opened() -> Option<String> {
    let mut out = Vec::new();
    raw::get_string(&mut out).ok()?;
    String::from_utf8(out).ok().filter(|s| !s.is_empty())
}

fn paste() -> Result<Reply, String> {
    let clipboard = open()?;
    let mut files = Vec::new();
    if raw::is_format_avail(formats::CF_HDROP) {
        let _ = raw::get_file_list_path(&mut files);
    }
    // Text wins over images because Office offers a picture of any copied text.
    let text = read_text_opened();
    let mut encoded = Vec::new();
    let mut dib = None;
    if text.is_none() {
        // Original files first (they may be animated), then lossless PNG.
        let names = [
            "GIF",
            "image/gif",
            "image/webp",
            "PNG",
            "image/png",
            "JFIF",
            "image/jpeg",
        ];
        encoded.extend(names.iter().filter_map(|n| read(named(n)?)));
        dib = read(formats::CF_DIB);
    }
    drop(clipboard); // don't block other programs while decoding

    if !files.is_empty() {
        let added = add_files(&files);
        if added.is_ok() || (text.is_none() && encoded.is_empty() && dib.is_none()) {
            return added;
        }
    }
    let content = if let Some(text) = text {
        Content::Text(text.into())
    } else {
        let image = encoded.into_iter().find_map(|b| media::import(b, None));
        let image = image.or_else(|| media::dib_to_png(&dib?));
        Content::Image(
            image
                .ok_or("There is no text or image on the clipboard.")?
                .into(),
        )
    };
    Ok(Reply::Added {
        contents: vec![content],
        skipped: 0,
    })
}

fn add_files(paths: &[PathBuf]) -> Result<Reply, String> {
    let contents: Vec<_> = paths.iter().filter_map(|p| read_image_file(p)).collect();
    if contents.is_empty() {
        return Err("Only image files in a supported format can be added.".into());
    }
    let skipped = paths.len() - contents.len();
    Ok(Reply::Added { contents, skipped })
}

fn read_image_file(path: &Path) -> Option<Content> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str());
    Some(Content::Image(
        media::import(fs::read(path).ok()?, ext)?.into(),
    ))
}

fn copy(dir: &Path, id: u64, content: &Content, private: bool) -> Result<(), String> {
    // Prepare everything before opening, to hold the clipboard only briefly.
    let mut data: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut file = None;
    match content {
        Content::Image(bytes) => {
            let img = media::decode_still(bytes).ok_or("This image is damaged.")?;
            let format = media::format_of(bytes);
            let original = match format {
                Some(ImageFormat::Gif) => Some("GIF"),
                Some(ImageFormat::Jpeg) => Some("JFIF"),
                Some(ImageFormat::WebP) => Some("image/webp"),
                _ => None,
            };
            if let Some(f) = original.and_then(named) {
                data.push((f, bytes.to_vec()));
            }
            let png = match format {
                Some(ImageFormat::Png) => Some(bytes.to_vec()),
                _ => media::encode_png(&img),
            };
            if let (Some(f), Some(png)) = (named("PNG"), png) {
                data.push((f, png));
            }
            data.push((formats::CF_DIB, media::to_dib(&img)));
            // Bitmaps can't move. Chat apps and Explorer accept animations as files.
            if !private && media::is_animated(bytes) {
                file = Some(write_file(dir, id, bytes).map_err(|e| e.to_string())?);
            }
        }
        Content::RichText(doc) => {
            if let Some(f) = named("HTML Format") {
                let mut html = doc.to_cf_html().into_bytes();
                html.push(0);
                data.push((f, html));
            }
        }
        Content::Text(_) => {}
    }

    let failed = |e| format!("Could not write to the clipboard: {e}");
    let _open = open()?;
    raw::empty().map_err(failed)?;
    if private && let Some(f) = named("ExcludeClipboardContentFromMonitorProcessing") {
        raw::set_without_clear(f, &[1]).map_err(failed)?;
    }
    match content {
        Content::Text(text) => raw::set_string_with(text, NoClear).map_err(failed)?,
        Content::RichText(doc) => raw::set_string_with(&doc.text, NoClear).map_err(failed)?,
        Content::Image(_) => {}
    }
    if let Some(path) = file {
        raw::set_file_list_with(&[path], NoClear).map_err(failed)?;
    }
    for (format, bytes) in data {
        raw::set_without_clear(format, &bytes).map_err(failed)?;
    }
    Ok(())
}

fn write_file(dir: &Path, id: u64, bytes: &[u8]) -> std::io::Result<String> {
    let ext = media::format_of(bytes)
        .and_then(|f| f.extensions_str().first())
        .unwrap_or(&"gif");
    let path = dir.join(format!("clip-{id}.{ext}"));
    fs::create_dir_all(dir)?;
    fs::write(&path, bytes)?;
    Ok(path.to_string_lossy().into_owned())
}

fn forget(dir: &Path, id: Option<u64>) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let prefix = id.map_or("clip-".into(), |id| format!("clip-{id}."));
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pasted() -> Content {
        match paste().unwrap() {
            Reply::Added { mut contents, .. } => contents.remove(0),
            _ => unreachable!(),
        }
    }

    #[test]
    fn clipboard_round_trips() {
        let _guard = crate::private_clipboard::enter();
        let dir = std::env::temp_dir().join(format!("ocs-clip-{}", std::process::id()));

        let text = Content::Text("línea 1\r\nline 2 😀".into());
        copy(&dir, 1, &text, false).unwrap();
        assert_eq!(pasted(), text);

        let mut rich = crate::richtext::RichTextDoc::new("hello bold", vec![]);
        rich.modify_range(6, 10, |s| s.bold = true);
        copy(&dir, 3, &Content::RichText(rich.into()), false).unwrap();
        assert_eq!(read_text().as_deref(), Some("hello bold"));
        let clip = open().unwrap();
        let html_bytes = read(named("HTML Format").unwrap()).unwrap();
        drop(clip);
        let html = String::from_utf8_lossy(&html_bytes);
        assert!(html.contains("<strong>bold</strong>"));

        let gif = Content::Image(media::tests::gif(3).into());
        for private in [false, true] {
            copy(&dir, 2, &gif, private).unwrap();
            assert_eq!(raw::is_format_avail(formats::CF_HDROP), !private);
            assert!(raw::is_format_avail(formats::CF_DIB));
            assert_eq!(pasted(), gif, "private: {private}");
        }

        // What screenshots look like: nothing but a bitmap.
        let img = image::DynamicImage::new_rgb8(5, 4);
        let open = open().unwrap();
        raw::set(formats::CF_DIB, &media::to_dib(&img)).unwrap();
        drop(open);
        let Content::Image(png) = pasted() else {
            panic!()
        };
        assert_eq!(media::decode_still(&png).unwrap().to_rgb8(), img.to_rgb8());

        forget(&dir, Some(2)).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(&dir).unwrap();
    }
}
