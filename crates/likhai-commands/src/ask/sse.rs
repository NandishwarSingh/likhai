//! Takes server-sent events apart.

/// Pieces of a stream go in as they arrive, whole events come out.
#[derive(Default)]
pub struct Events {
    /// The line that isn't finished yet. Bytes, because a letter may be split.
    line: Vec<u8>,
    data: Option<String>,
}

impl Events {
    /// The data of every event these bytes finish.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut done = Vec::new();
        for &byte in bytes {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                done.extend(self.data.take());
            } else if let Some(more) = line.strip_prefix("data:") {
                let more = more.strip_prefix(' ').unwrap_or(more);
                match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(more);
                    }
                    None => self.data = Some(more.to_owned()),
                }
            }
            // Other lines are names, numbers and comments that only keep the
            // connection alive.
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = ": OPENROUTER PROCESSING\n\nevent: x\ndata: é1\r\n\r\ndata:a\ndata: b\n\nid: 4\n\ndata: unfinished\n";

    #[test]
    fn events_survive_being_split_anywhere() {
        let expected = ["é1", "a\nb"];
        assert_eq!(Events::default().feed(STREAM.as_bytes()), expected);
        for at in 0..STREAM.len() {
            let (a, b) = STREAM.as_bytes().split_at(at);
            let mut events = Events::default();
            let mut all = events.feed(a);
            all.extend(events.feed(b));
            assert_eq!(all, expected, "split at {at}");
        }
    }
}
