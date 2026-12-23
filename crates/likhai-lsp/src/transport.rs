//! Reads and writes LSP messages: a small header block, then a JSON-RPC 2.0 body.

use std::fmt;
use std::io::{self, BufRead, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most a header block may take, its closing blank line included.
pub const MAX_HEADER: usize = 8 * 1024;
/// The most a message body may take, in either direction.
pub const MAX_BODY: usize = 64 * 1024 * 1024;

/// One JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// `id` is null when the other side couldn't tell which request it is about.
    Response {
        id: Value,
        result: Result<Value, ResponseError>,
    },
}

/// The error half of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseError {
    pub code: i64,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug)]
pub enum TransportError {
    /// The pipe failed or closed in the middle of a message.
    Io(io::Error),
    /// The header block is too long or makes no sense.
    Header(String),
    /// The body is over [`MAX_BODY`].
    BodyTooBig(u64),
    /// The body isn't a JSON-RPC message. The next message can still be read.
    Body(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Header(reason) => write!(f, "bad message header: {reason}"),
            Self::BodyTooBig(size) => {
                write!(f, "message body of {size} bytes is over {MAX_BODY} bytes")
            }
            Self::Body(reason) => write!(f, "bad message body: {reason}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Reads the next message, or `None` when the input ends between two messages.
pub fn read_message(input: &mut impl BufRead) -> Result<Option<Message>, TransportError> {
    let Some(length) = read_header(input)? else {
        return Ok(None);
    };
    if length > MAX_BODY as u64 {
        return Err(TransportError::BodyTooBig(length));
    }
    // read_to_end grows the buffer as bytes arrive, so a length the server
    // claims but never sends costs nothing.
    let mut body = Vec::new();
    input.take(length).read_to_end(&mut body)?;
    if (body.len() as u64) < length {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    parse(&body).map(Some)
}

/// Writes one message and flushes. Nothing is written if the message is refused.
pub fn write_message(output: &mut impl Write, message: &Message) -> Result<(), TransportError> {
    write_limited(output, message, MAX_BODY)
}

fn write_limited(
    output: &mut impl Write,
    message: &Message,
    limit: usize,
) -> Result<(), TransportError> {
    let body = serde_json::to_vec(&Wire::from(message))
        .map_err(|error| TransportError::Body(error.to_string()))?;
    if body.len() > limit {
        return Err(TransportError::BodyTooBig(body.len() as u64));
    }
    let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend_from_slice(&body);
    output.write_all(&bytes)?;
    output.flush()?;
    Ok(())
}

/// Reads a header block and returns its Content-Length, or `None` at the end of the input.
fn read_header(input: &mut impl BufRead) -> Result<Option<u64>, TransportError> {
    let mut left = MAX_HEADER;
    let mut length = None;
    loop {
        let mut line = Vec::new();
        let read = input.take(left as u64).read_until(b'\n', &mut line)?;
        if read == 0 && left == MAX_HEADER {
            return Ok(None);
        }
        left -= read;
        if line.last() != Some(&b'\n') {
            return Err(if left == 0 {
                TransportError::Header(format!("over {MAX_HEADER} bytes"))
            } else {
                io::Error::from(io::ErrorKind::UnexpectedEof).into()
            });
        }
        let line = line.trim_ascii();
        if line.is_empty() {
            return match length {
                Some(length) => Ok(Some(length)),
                None => Err(TransportError::Header("no Content-Length".into())),
            };
        }
        let text = String::from_utf8_lossy(line);
        let Some((name, value)) = text.split_once(':') else {
            return Err(TransportError::Header(format!("no colon in {text:?}")));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let value = value.trim();
            length = Some(value.parse().map_err(|_| {
                TransportError::Header(format!("Content-Length is {value:?}, not a number"))
            })?);
        }
    }
}

/// A message as it is on the wire. Which fields are there tells the three kinds apart.
#[derive(Serialize, Deserialize)]
struct Wire {
    #[serde(default)]
    jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ResponseError>,
}

fn parse(body: &[u8]) -> Result<Message, TransportError> {
    let wire: Wire =
        serde_json::from_slice(body).map_err(|error| TransportError::Body(error.to_string()))?;
    let params = wire.params.unwrap_or(Value::Null);
    match (wire.method, wire.id, wire.error) {
        (Some(method), Some(id), _) => Ok(Message::Request { id, method, params }),
        (Some(method), None, _) => Ok(Message::Notification { method, params }),
        (None, id, Some(error)) => Ok(Message::Response {
            id: id.unwrap_or(Value::Null),
            result: Err(error),
        }),
        // Some servers leave the result out when it is null.
        (None, Some(id), None) => Ok(Message::Response {
            id,
            result: Ok(wire.result.unwrap_or(Value::Null)),
        }),
        (None, None, None) => Err(TransportError::Body("neither a method nor an id".into())),
    }
}

impl From<&Message> for Wire {
    fn from(message: &Message) -> Self {
        let mut wire = Wire {
            jsonrpc: "2.0".into(),
            id: None,
            method: None,
            params: None,
            result: None,
            error: None,
        };
        // JSON-RPC has no null params: they are left out instead.
        let some_params = |params: &Value| (!params.is_null()).then(|| params.clone());
        match message {
            Message::Request { id, method, params } => {
                wire.id = Some(id.clone());
                wire.method = Some(method.clone());
                wire.params = some_params(params);
            }
            Message::Notification { method, params } => {
                wire.method = Some(method.clone());
                wire.params = some_params(params);
            }
            Message::Response { id, result } => {
                wire.id = Some(id.clone());
                match result {
                    Ok(result) => wire.result = Some(result.clone()),
                    Err(error) => wire.error = Some(error.clone()),
                }
            }
        }
        wire
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use serde_json::json;

    use super::*;

    /// Hands out at most `step` bytes a time, and remembers what it was asked for.
    struct Pieces<R> {
        input: R,
        step: usize,
        taken: usize,
        largest_buffer: usize,
    }

    impl<R: Read> Read for Pieces<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.largest_buffer = self.largest_buffer.max(buffer.len());
            let step = self.step.min(buffer.len());
            let count = self.input.read(&mut buffer[..step])?;
            self.taken += count;
            Ok(count)
        }
    }

    fn pieces<R: Read>(input: R, step: usize) -> BufReader<Pieces<R>> {
        BufReader::new(Pieces {
            input,
            step,
            taken: 0,
            largest_buffer: 0,
        })
    }

    fn read_all(bytes: &[u8], step: usize) -> Vec<Message> {
        let mut input = pieces(bytes, step);
        let mut messages = Vec::new();
        while let Some(message) = read_message(&mut input).unwrap() {
            messages.push(message);
        }
        messages
    }

    fn samples() -> Vec<Message> {
        vec![
            Message::Request {
                id: json!(1),
                method: "a/b".into(),
                params: json!({ "text": "héllo\r\n\r\n" }),
            },
            Message::Request {
                id: json!("text id"),
                method: "shutdown".into(),
                params: Value::Null,
            },
            Message::Notification {
                method: "c".into(),
                params: json!([1, 2]),
            },
            Message::Response {
                id: json!(2),
                result: Ok(Value::Null),
            },
            Message::Response {
                id: Value::Null,
                result: Err(ResponseError {
                    code: -32700,
                    message: "what?".into(),
                    data: Some(json!(3)),
                }),
            },
        ]
    }

    #[test]
    fn messages_survive_any_split() {
        let mut bytes = Vec::new();
        for message in samples() {
            write_message(&mut bytes, &message).unwrap();
        }
        // The last step puts every message in one read.
        for step in [1, 2, 7, 100, bytes.len()] {
            assert_eq!(read_all(&bytes, step), samples(), "{step} bytes a time");
        }
    }

    #[test]
    fn writes_what_the_protocol_asks_for() {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &samples()[1]).unwrap();
        let body = r#"{"jsonrpc":"2.0","id":"text id","method":"shutdown"}"#;
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        );
    }

    #[test]
    fn takes_other_headers_in_any_case() {
        let text = "content-type: application/vscode-jsonrpc; charset=utf-8\r\n\
            CONTENT-length:14  \r\nX-Other: a:b\r\n\r\n{\"method\":\"a\"}";
        assert_eq!(
            read_all(text.as_bytes(), 5),
            [Message::Notification {
                method: "a".into(),
                params: Value::Null
            }]
        );
    }

    fn read_error(input: impl Read) -> TransportError {
        read_message(&mut BufReader::new(input)).unwrap_err()
    }

    #[test]
    fn a_header_block_may_take_8_kb_and_no_more() {
        let block = |size: usize| {
            let start = "X-Padding: ";
            let end = "\r\nContent-Length: 14\r\n\r\n";
            let padding = "x".repeat(size - start.len() - end.len());
            format!("{start}{padding}{end}{{\"method\":\"a\"}}")
        };
        assert_eq!(read_all(block(MAX_HEADER).as_bytes(), 100).len(), 1);
        let error = read_error(block(MAX_HEADER + 1).as_bytes());
        assert!(matches!(error, TransportError::Header(_)), "{error}");
    }

    #[test]
    fn stops_reading_an_endless_header() {
        let mut one_line = pieces(io::repeat(b'a'), 1000);
        let error = read_message(&mut one_line).unwrap_err();
        assert!(matches!(error, TransportError::Header(_)), "{error}");
        assert!(one_line.get_ref().taken <= MAX_HEADER + 1000);

        let text = "A: b\r\n".repeat(10_000);
        let mut many_lines = pieces(text.as_bytes(), 1000);
        let error = read_message(&mut many_lines).unwrap_err();
        assert!(matches!(error, TransportError::Header(_)), "{error}");
        assert!(many_lines.get_ref().taken <= MAX_HEADER + 1000);
    }

    #[test]
    fn refuses_a_body_over_the_limit_without_reading_it() {
        let header = format!("Content-Length: {}\r\n\r\n", MAX_BODY + 1);
        let mut input = pieces(header.as_bytes().chain(io::repeat(b' ')), 1000);
        let error = read_message(&mut input).unwrap_err();
        assert!(matches!(error, TransportError::BodyTooBig(_)), "{error}");
        assert!(input.get_ref().taken <= 1000);
    }

    #[test]
    fn a_claimed_length_allocates_nothing_by_itself() {
        let text = format!("Content-Length: {MAX_BODY}\r\n\r\n{{}}");
        let mut input = pieces(text.as_bytes(), 1000);
        let error = read_message(&mut input).unwrap_err();
        assert!(matches!(error, TransportError::Io(_)), "{error}");
        assert!(input.get_ref().largest_buffer <= 64 * 1024);
    }

    #[test]
    fn refuses_headers_that_make_no_sense() {
        for text in [
            "\r\n",
            "X-Other: 1\r\n\r\n{}",
            "Content-Length: many\r\n\r\n",
            "Content-Length: -1\r\n\r\n",
            "Content-Length: 99999999999999999999999\r\n\r\n",
            "Starting up...\r\n\r\n",
        ] {
            let error = read_error(text.as_bytes());
            assert!(
                matches!(error, TransportError::Header(_)),
                "{text:?}: {error}"
            );
        }
    }

    #[test]
    fn tells_a_clean_end_from_a_cut_message() {
        assert_eq!(read_message(&mut io::empty()).unwrap(), None);
        for text in [
            "Content-Le",
            "Content-Length: 5\r\n",
            "Content-Length: 5\r\n\r\n{}",
        ] {
            let error = read_error(text.as_bytes());
            assert!(matches!(error, TransportError::Io(_)), "{text:?}: {error}");
        }
    }

    #[test]
    fn goes_on_after_a_body_that_is_no_message() {
        let text = "Content-Length: 2\r\n\r\n{]Content-Length: 2\r\n\r\n{}\
            Content-Length: 14\r\n\r\n{\"method\":\"a\"}";
        let mut input = text.as_bytes();
        for _ in 0..2 {
            let error = read_message(&mut input).unwrap_err();
            assert!(matches!(error, TransportError::Body(_)), "{error}");
        }
        assert!(read_message(&mut input).unwrap().is_some());
    }

    #[test]
    fn a_response_without_a_result_has_a_null_one() {
        assert_eq!(
            read_all(b"Content-Length: 8\r\n\r\n{\"id\":4}", 100),
            [Message::Response {
                id: json!(4),
                result: Ok(Value::Null)
            }]
        );
    }

    #[test]
    fn refuses_to_write_a_body_over_the_limit() {
        // A small limit, because 64 MB of JSON takes seconds in a debug build.
        let body = serde_json::to_vec(&Wire::from(&samples()[0])).unwrap();
        let mut bytes = Vec::new();
        let error = write_limited(&mut bytes, &samples()[0], body.len() - 1).unwrap_err();
        assert!(matches!(error, TransportError::BodyTooBig(_)), "{error}");
        assert!(bytes.is_empty());
        write_limited(&mut bytes, &samples()[0], body.len()).unwrap();
        assert!(bytes.ends_with(&body));
    }
}
