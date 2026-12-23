use std::{
    thread,
    time::{Duration, Instant},
};

use likhai_cli::{Request, Target};

pub const LONG: Duration = Duration::from_secs(8);

pub fn request(path: &str, wait: bool) -> Request {
    let target = Target {
        path: path.into(),
        line: Some(120),
        column: Some(7),
    };
    Request {
        paths: vec![target],
        wait,
    }
}

pub fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + LONG;
    while !holds() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}
