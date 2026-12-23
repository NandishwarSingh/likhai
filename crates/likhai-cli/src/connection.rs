//! Lines over a socket, where nothing waits longer than it is told to.

use std::{
    io::{self, Read as _, Write as _},
    os::unix::net::UnixStream,
    time::Instant,
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};

use crate::message::MAX_BYTES;

pub struct Connection {
    stream: UnixStream,
    /// Read already, but part of the next line.
    unread: Vec<u8>,
}

impl Connection {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            unread: Vec::new(),
        })
    }

    /// Sends one line. When the deadline has passed already, it still sends
    /// what fits without waiting.
    pub fn send(&self, mut line: Vec<u8>, deadline: Instant) -> io::Result<()> {
        line.push(b'\n');
        let mut rest = line.as_slice();
        while !rest.is_empty() {
            match (&self.stream).write(rest) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(sent) => rest = &rest[sent..],
                Err(error) => self.wait_after(error, PollFlags::OUT, Some(deadline))?,
            }
        }
        Ok(())
    }

    /// Reads one line. The deadline is for the whole line, so sending it a
    /// byte at a time wins nobody more time.
    pub fn receive(&mut self, deadline: Option<Instant>) -> io::Result<Vec<u8>> {
        let mut searched = 0;
        let mut chunk = [0; 16 * 1024];
        loop {
            let end = self.unread[searched..]
                .iter()
                .position(|&byte| byte == b'\n');
            if let Some(end) = end {
                let rest = self.unread.split_off(searched + end + 1);
                let mut line = std::mem::replace(&mut self.unread, rest);
                line.pop();
                return Ok(line);
            }
            searched = self.unread.len();
            if searched > MAX_BYTES {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => self.unread.extend_from_slice(&chunk[..read]),
                Err(error) => self.wait_after(error, PollFlags::IN, deadline)?,
            }
        }
    }

    /// Whether the other side has hung up. Anything it still says is dropped.
    pub fn is_closed(&self) -> bool {
        let mut chunk = [0; 1024];
        // Bounded, so somebody who never stops talking can't hold us here.
        for _ in 0..64 {
            match (&self.stream).read(&mut chunk) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return error.kind() != io::ErrorKind::WouldBlock,
            }
        }
        false
    }

    fn wait_after(
        &self,
        error: io::Error,
        flags: PollFlags,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        match error.kind() {
            io::ErrorKind::Interrupted => Ok(()),
            io::ErrorKind::WouldBlock => {
                if wait_ready(&mut [PollFd::new(&self.stream, flags)], deadline)? {
                    Ok(())
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            }
            _ => Err(error),
        }
    }
}

/// Waits until one of them is ready. False when the deadline came first.
pub fn wait_ready(fds: &mut [PollFd<'_>], deadline: Option<Instant>) -> io::Result<bool> {
    loop {
        let timeout = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: left.as_secs().try_into().unwrap_or(i64::MAX),
                tv_nsec: left.subsec_nanos().into(),
            }
        });
        match poll(fds, timeout.as_ref()) {
            Ok(ready) => return Ok(ready > 0),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use super::*;

    fn pair() -> (UnixStream, Connection) {
        let (one, other) = UnixStream::pair().unwrap();
        (one, Connection::new(other).unwrap())
    }

    #[test]
    fn lines_that_arrive_together_are_kept_apart() {
        let (mut stream, mut connection) = pair();
        stream.write_all(b"one\ntwo\nthr").unwrap();
        drop(stream);
        assert_eq!(connection.receive(None).unwrap(), b"one");
        assert_eq!(connection.receive(None).unwrap(), b"two");
        let error = connection.receive(None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn sending_slowly_doesnt_win_more_time() {
        let (mut stream, mut connection) = pair();
        let sender = thread::spawn(move || {
            while stream.write_all(b"x").is_ok() {
                thread::sleep(Duration::from_millis(5));
            }
        });
        let deadline = Instant::now() + Duration::from_millis(100);
        let error = connection.receive(Some(deadline)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(connection);
        sender.join().unwrap();
    }

    #[test]
    fn a_reader_who_doesnt_read_holds_nobody_up() {
        let (_stream, connection) = pair();
        let error = connection
            .send(vec![b'x'; MAX_BYTES], Instant::now())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
