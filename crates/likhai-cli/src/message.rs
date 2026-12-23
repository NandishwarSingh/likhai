//! What the terminal and the app say to each other: one JSON line each time.
//!
//! The two can be of different ages, since an app keeps running after an
//! update. So every line is an object with a `version`, and that much has to
//! stay true in every later version.

use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt as _, OsStringExt as _},
    path::Path,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::arguments::{Request, Target};

pub const VERSION: u32 = 1;
/// The longest line either side takes.
pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct RequestLine {
    version: u32,
    wait: bool,
    paths: Vec<TargetLine>,
}

#[derive(Serialize, Deserialize)]
struct TargetLine {
    path: PathLine,
    line: Option<u32>,
    column: Option<u32>,
}

/// A name that isn't valid UTF-8 doesn't fit in a JSON string.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PathLine {
    Text(String),
    Bytes(Vec<u8>),
}

impl PathLine {
    fn new(path: &Path) -> Self {
        match path.to_str() {
            Some(text) => Self::Text(text.to_owned()),
            None => Self::Bytes(path.as_os_str().as_bytes().to_vec()),
        }
    }

    fn into_name(self) -> OsString {
        match self {
            Self::Text(text) => text.into(),
            Self::Bytes(bytes) => OsString::from_vec(bytes),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct AnswerLine {
    version: u32,
    answer: Answer,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Opened,
    Refused(String),
    /// Everything the terminal waits for is closed.
    Done,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unreadable {
    OtherVersion(u32),
    Malformed,
}

pub fn encode_request(request: &Request) -> serde_json::Result<Vec<u8>> {
    let paths = request.paths.iter().map(|target| TargetLine {
        path: PathLine::new(&target.path),
        line: target.line,
        column: target.column,
    });
    serde_json::to_vec(&RequestLine {
        version: VERSION,
        wait: request.wait,
        paths: paths.collect(),
    })
}

pub fn decode_request(line: &[u8]) -> Result<Request, Unreadable> {
    let request: RequestLine = decode(line)?;
    let paths = request.paths.into_iter().map(|target| Target {
        path: target.path.into_name().into(),
        line: target.line,
        column: target.column,
    });
    let request = Request {
        paths: paths.collect(),
        wait: request.wait,
    };
    // The app relies on these, and anything could be on the other end.
    let sound = |target: &Target| {
        target.path.is_absolute()
            && target.line != Some(0)
            && target.column != Some(0)
            && (target.line.is_some() || target.column.is_none())
    };
    if request.paths.is_empty() || !request.paths.iter().all(sound) {
        return Err(Unreadable::Malformed);
    }
    Ok(request)
}

pub fn encode_answer(answer: Answer) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&AnswerLine {
        version: VERSION,
        answer,
    })
}

pub fn decode_answer(line: &[u8]) -> Result<Answer, Unreadable> {
    decode::<AnswerLine>(line).map(|line| line.answer)
}

/// Looks at the version first, as the rest may have changed its shape.
fn decode<T: DeserializeOwned>(line: &[u8]) -> Result<T, Unreadable> {
    let Versioned { version } = serde_json::from_slice(line).map_err(|_| Unreadable::Malformed)?;
    if version != VERSION {
        return Err(Unreadable::OtherVersion(version));
    }
    serde_json::from_slice(line).map_err(|_| Unreadable::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsound_requests_are_malformed() {
        for paths in [
            "[]",
            r#"[{"path":"a"}]"#,
            r#"[{"path":"/a","line":0}]"#,
            r#"[{"path":"/a","column":3}]"#,
            r#"[{"path":[300]}]"#,
        ] {
            let line = format!(r#"{{"version":1,"wait":false,"paths":{paths}}}"#);
            let result = decode_request(line.as_bytes());
            assert_eq!(result, Err(Unreadable::Malformed), "{paths}");
        }
    }

    #[test]
    fn another_version_is_seen_in_a_line_of_another_shape() {
        let result = decode_request(br#"{"version":9,"open":"/a"}"#);
        assert_eq!(result, Err(Unreadable::OtherVersion(9)));
    }
}
