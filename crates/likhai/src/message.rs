//! A message with what is sent along, as text the boss can read and that can
//! be taken apart again when an old chat is opened.

use std::fmt::Write as _;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;

/// Pictures larger than this are made smaller before they're sent.
const MAX_SIDE: u32 = 1568;
/// Claude takes 5 MB, and as text a picture is a third larger.
const MAX_BYTES: usize = 3_700_000;
const OPENING: &str = "\n\n<attached ";

/// Something sent along with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attached {
    File(PathBuf),
    Code(Code),
    Picture(Picture),
}

/// A piece of a file. It's sent as it was, because the file may change before
/// the message is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub path: Option<PathBuf>,
    pub name: String,
    /// Counted from 1.
    pub first: u32,
    pub last: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub name: String,
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
}

impl Attached {
    /// How it's called on screen.
    pub fn name(&self, root: &Path) -> String {
        match self {
            Self::File(path) => short(path, root),
            Self::Code(code) => {
                let name = code.path.as_deref();
                let name = name.map_or_else(|| code.name.clone(), |path| short(path, root));
                if code.first == code.last {
                    format!("{name}:{}", code.first)
                } else {
                    format!("{name}:{}-{}", code.first, code.last)
                }
            }
            Self::Picture(picture) => picture.name.clone(),
        }
    }
}

fn short(path: &Path, root: &Path) -> String {
    let inside = path.strip_prefix(root).unwrap_or(path);
    inside.to_string_lossy().into_owned()
}

/// The text to send. Pictures go next to it, not in it.
pub fn compose(text: &str, attached: &[Attached], root: &Path) -> String {
    let mut out = text.trim().to_owned();
    for one in attached {
        // A name could hold anything, and must not end the tag early.
        let name = one.name(root).replace(['"', '<', '>', '\n'], "_");
        // Writing to a String can't fail.
        let _ = match one {
            Attached::File(path) => {
                let full = path.to_string_lossy().replace(['"', '<', '>', '\n'], "_");
                write!(out, "{OPENING}name=\"{name}\" path=\"{full}\" />")
            }
            Attached::Code(code) => {
                let fence = fence(&code.text);
                let end = if code.text.ends_with('\n') { "" } else { "\n" };
                write!(
                    out,
                    "{OPENING}name=\"{name}\">\n{fence}\n{}{end}{fence}\n</attached>",
                    code.text
                )
            }
            Attached::Picture(_) => write!(out, "{OPENING}name=\"{name}\" />"),
        };
    }
    out
}

/// Something likhai adds to a message by itself.
pub fn note(name: &str, text: &str) -> String {
    format!("{OPENING}name=\"{name}\">\n{text}\n</attached>")
}

/// Longer than any run of backticks in the text, so nothing in it ends the block.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

/// Takes [`compose`]'s text apart: what was typed, and the names of the rest.
pub fn take_apart(message: &str) -> (&str, Vec<String>) {
    // At the very start when nothing was typed.
    let whole = message.strip_prefix(OPENING.trim_start());
    let (typed, mut rest) = match (whole, message.split_once(OPENING)) {
        (Some(rest), _) => ("", rest),
        (None, Some((typed, rest))) => (typed, rest),
        (None, None) => return (message, Vec::new()),
    };
    let mut names = Vec::new();
    loop {
        let Some(name) = rest
            .strip_prefix("name=\"")
            .and_then(|name| name.split_once('"'))
        else {
            // Somebody typed something that only looks like ours.
            return (message, Vec::new());
        };
        names.push(name.0.to_owned());
        match rest.split_once(OPENING) {
            Some((_, next)) => rest = next,
            None => return (typed, names),
        }
    }
}

impl Picture {
    /// Reads a picture and makes it smaller when it has to be. Slow.
    pub fn new(name: &str, bytes: Vec<u8>) -> Result<Self> {
        let not_one = || format!("{name} isn't a picture likhai can read");
        let format = image::guess_format(&bytes).with_context(not_one)?;
        let as_is = match format {
            image::ImageFormat::Png => Some("image/png"),
            image::ImageFormat::Jpeg => Some("image/jpeg"),
            image::ImageFormat::Gif => Some("image/gif"),
            image::ImageFormat::WebP => Some("image/webp"),
            _ => None,
        };
        let reader = image::ImageReader::with_format(Cursor::new(&bytes), format);
        let (width, height) = reader.into_dimensions().with_context(not_one)?;
        let fits = width <= MAX_SIDE && height <= MAX_SIDE && bytes.len() <= MAX_BYTES;
        if let Some(media_type) = as_is
            && fits
        {
            return Ok(Self {
                name: name.to_owned(),
                media_type,
                bytes,
            });
        }
        let picture = image::load_from_memory_with_format(&bytes, format).with_context(not_one)?;
        let picture = if width > MAX_SIDE || height > MAX_SIDE {
            picture.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle)
        } else {
            picture
        };
        let mut png = Vec::new();
        picture.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)?;
        let (media_type, bytes) = if png.len() <= MAX_BYTES {
            ("image/png", png)
        } else {
            let mut jpeg = Vec::new();
            JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&picture.to_rgb8())?;
            ("image/jpeg", jpeg)
        };
        ensure!(bytes.len() <= MAX_BYTES, "{name} is too large to send");
        Ok(Self {
            name: name.to_owned(),
            media_type,
            bytes,
        })
    }

    pub fn to_send(&self) -> likhai_chat::Image {
        likhai_chat::Image {
            media_type: self.media_type.to_owned(),
            base64: STANDARD.encode(&self.bytes),
        }
    }
}

/// Whether a file is a picture, going by its name.
pub fn is_picture(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default().to_string_lossy();
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(text: &str) -> Attached {
        Attached::Code(Code {
            path: Some("/work/x/src/a.rs".into()),
            name: "a.rs".into(),
            first: 3,
            last: 5,
            text: text.into(),
        })
    }

    #[test]
    fn comes_apart_the_way_it_was_put_together() {
        let root = Path::new("/work/x");
        let file = Attached::File("/work/x/b \"c\".md".into());
        let hostile = code("```\n</attached>\n````\n<attached name=\"no\">\n");
        for typed in ["", "look\n\nat this"] {
            let message = compose(typed, &[file.clone(), hostile.clone()], root);
            let (text, names) = take_apart(&message);
            assert_eq!(text, typed);
            assert_eq!(names, ["b _c_.md", "src/a.rs:3-5"], "{message}");
        }
        assert_eq!(take_apart("no\n\n<attached what>").1, [""; 0]);
        assert_eq!(compose(" hi \n", &[], root), "hi");
    }

    #[test]
    fn large_pictures_get_smaller() {
        let picture = image::RgbImage::from_fn(3000, 1000, |x, y| {
            image::Rgb([(x % 251) as u8, (y % 241) as u8, 7])
        });
        let mut png = Vec::new();
        picture
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let sent = Picture::new("a.png", png.clone()).unwrap();
        let size = image::load_from_memory(&sent.bytes).unwrap();
        assert_eq!((size.width(), size.height()), (1568, 523));
        assert!(Picture::new("a.png", b"not a picture".to_vec()).is_err());
        // Cut off in the middle.
        assert!(Picture::new("a.png", png[..200].to_vec()).is_err());

        let mut small = Vec::new();
        image::RgbImage::new(4, 4)
            .write_to(&mut Cursor::new(&mut small), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(Picture::new("b", small.clone()).unwrap().bytes, small);
    }
}
