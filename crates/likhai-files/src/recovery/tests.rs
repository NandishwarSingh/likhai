use std::env;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};

use super::*;

const PROJECT: &str = "/projects/likhai";

fn open(dir: &TempDir) -> Recovery {
    Recovery::new(&dir.path().join("state"), Path::new(PROJECT))
}

fn keep(recovery: &Recovery, id: &str, text: &str) {
    recovery
        .keep(id, None, None, [text].into_iter(), 0)
        .unwrap();
}

/// Keeps one copy as a likhai that is gone by now, and says where it is.
fn left_behind(dir: &TempDir, path: Option<&Path>, base: Option<&Stamp>, text: &str) -> PathBuf {
    let recovery = open(dir);
    recovery
        .keep("a", path, base, [text].into_iter(), 0)
        .unwrap();
    let session = session_of(&recovery);
    recovery.file_of(&session, "a")
}

fn session_of(recovery: &Recovery) -> String {
    let session = recovery.session.lock().unwrap();
    session.as_ref().unwrap().name.clone()
}

fn texts(recovery: &Recovery) -> Vec<String> {
    let leftovers = recovery.leftovers().into_iter();
    leftovers.map(|leftover| leftover.text).collect()
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// A copy with everything in its header.
fn full_copy(text: &str) -> Vec<u8> {
    let dir = tempdir().unwrap();
    let stamp = Stamp {
        size: 6,
        modified: Some(SystemTime::now()),
        hash: 7,
    };
    let path = Path::new("/projects/likhai/a.txt");
    let whole = fs::read(left_behind(&dir, Some(path), Some(&stamp), text)).unwrap();
    assert!(decode(whole.clone()).is_some());
    whole
}

#[test]
fn a_copy_comes_back_whole() {
    let dir = tempdir().unwrap();
    let before = SystemTime::now();
    let path = Path::new(OsStr::from_bytes(b"/projects/likhai/\xFF.txt"));
    let recovery = open(&dir);
    let chunks = ["héllo\n", "", "wörld"].into_iter();
    recovery.keep("a", Some(path), None, chunks, 7).unwrap();
    drop(recovery);

    let [leftover] = open(&dir).leftovers().try_into().unwrap();
    assert_eq!(leftover.text, "héllo\nwörld");
    assert_eq!(leftover.path.as_deref(), Some(path));
    assert_eq!(leftover.cursor, 7);
    assert!(leftover.kept_at >= before && leftover.kept_at <= SystemTime::now());
}

#[test]
fn nothing_is_written_before_the_first_copy() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    assert!(recovery.leftovers().is_empty());
    recovery.forget("a").unwrap();
    assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn the_last_copy_replaces_the_one_before() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    keep(&recovery, "a", "a longer first text");
    keep(&recovery, "a", "second");
    drop(recovery);
    assert_eq!(texts(&open(&dir)), ["second"]);
}

#[test]
fn the_newest_comes_first() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    for text in ["1", "2", "3", "4"] {
        keep(&recovery, text, text);
        thread::sleep(Duration::from_millis(2));
    }
    drop(recovery);
    assert_eq!(texts(&open(&dir)), ["4", "3", "2", "1"]);
}

#[test]
fn a_forgotten_copy_is_gone() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    keep(&recovery, "a", "saved");
    keep(&recovery, "b", "unsaved");
    recovery.forget("a").unwrap();
    recovery.forget("a").unwrap();
    drop(recovery);

    let recovery = open(&dir);
    let [leftover] = recovery.leftovers().try_into().unwrap();
    assert_eq!(leftover.text, "unsaved");
    recovery.forget(&leftover.id).unwrap();
    recovery.forget(&leftover.id).unwrap();
    assert!(recovery.leftovers().is_empty());
}

#[test]
fn an_old_leftover_and_a_new_document_can_have_the_same_id() {
    let dir = tempdir().unwrap();
    left_behind(&dir, None, None, "old");
    let recovery = open(&dir);
    keep(&recovery, "a", "new");
    recovery.forget("a").unwrap();
    assert_eq!(texts(&recovery), ["old"]);
}

#[test]
fn two_windows_keep_out_of_each_others_way() {
    let dir = tempdir().unwrap();
    let (one, two) = (open(&dir), open(&dir));
    keep(&one, "a", "one");
    keep(&two, "a", "two");
    assert!(one.leftovers().is_empty());
    assert!(two.leftovers().is_empty());

    assert!(two.forget(&format!("{}.a", session_of(&one))).is_err());
    two.forget("a").unwrap();
    drop(one);
    assert_eq!(texts(&two), ["one"]);
}

#[test]
fn windows_that_look_while_others_start_dont_disturb_them() {
    let dir = tempdir().unwrap();
    left_behind(&dir, None, None, "old");
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..10 {
                    let recovery = open(&dir);
                    keep(&recovery, "a", "new");
                    assert_eq!(texts(&recovery), ["old"]);
                    recovery.forget("a").unwrap();
                }
            });
        }
    });
}

#[test]
fn projects_have_their_own_folders() {
    let dir = tempdir().unwrap();
    left_behind(&dir, None, None, "text");
    let other = Recovery::new(&dir.path().join("state"), Path::new("/other/likhai"));
    assert!(other.leftovers().is_empty());
    let same = Recovery::new(&dir.path().join("state"), Path::new("/projects/likhai/"));
    assert_eq!(texts(&same), ["text"]);
}

#[test]
fn copies_go_on_after_the_folder_was_deleted() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    keep(&recovery, "a", "one");
    fs::remove_dir_all(dir.path().join("state")).unwrap();
    keep(&recovery, "a", "two");
    assert!(open(&dir).leftovers().is_empty());
    drop(recovery);
    assert_eq!(texts(&open(&dir)), ["two"]);
}

#[test]
fn the_cursor_is_always_on_a_character() {
    let dir = tempdir().unwrap();
    for (cursor, expected) in [(0, 0), (1, 0), (2, 2), (3, 3), (4, 3), (usize::MAX, 3)] {
        let recovery = open(&dir);
        let text = ["éa"].into_iter();
        recovery.keep("a", None, None, text, cursor).unwrap();
        drop(recovery);
        let recovery = open(&dir);
        let [leftover] = recovery.leftovers().try_into().unwrap();
        assert_eq!(leftover.cursor, expected);
        recovery.forget(&leftover.id).unwrap();
    }
}

#[test]
fn a_copy_cut_off_anywhere_is_damaged() {
    let whole = full_copy(&"text é\n".repeat(50));
    assert!(whole.len() > 500);
    for length in 0..whole.len() {
        assert!(decode(whole[..length].to_vec()).is_none(), "{length}");
    }
    let mut longer = whole;
    longer.push(b'a');
    assert!(decode(longer).is_none());
}

#[test]
fn a_copy_with_any_byte_changed_is_damaged() {
    let whole = full_copy(&"text é\n".repeat(10));
    for at in 0..whole.len() {
        for change in 1..=255 {
            let mut bytes = whole.clone();
            bytes[at] ^= change;
            assert!(decode(bytes).is_none(), "byte {at} changed by {change}");
        }
    }
}

#[test]
fn a_damaged_copy_is_moved_aside_and_the_others_come_back() {
    let dir = tempdir().unwrap();
    let cut = left_behind(&dir, None, None, "cut off");
    let changed = left_behind(&dir, None, None, "changed");
    let empty = left_behind(&dir, None, None, "empty");
    left_behind(&dir, None, None, "good");
    let whole = fs::read(&cut).unwrap();
    fs::write(&cut, &whole[..whole.len() - 1]).unwrap();
    let mut bytes = fs::read(&changed).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&changed, &bytes).unwrap();
    fs::write(&empty, "").unwrap();

    let recovery = open(&dir);
    assert_eq!(texts(&recovery), ["good"]);
    assert_eq!(texts(&recovery), ["good"]);
    for copy in [&cut, &changed, &empty] {
        assert!(!copy.exists());
        assert!(copy.with_extension(DAMAGED).exists());
    }
    assert_eq!(fs::read(changed.with_extension(DAMAGED)).unwrap(), bytes);
}

#[test]
fn what_a_crash_leaves_half_done_is_cleared_away() {
    let dir = tempdir().unwrap();
    let copy = left_behind(&dir, None, None, "text");
    for ending in [LOCK, UNFINISHED] {
        let half = copy.with_file_name(format!("0123456789abcdef.{ending}"));
        fs::write(half, "half").unwrap();
    }
    assert_eq!(texts(&open(&dir)), ["text"]);
    assert_eq!(files(dir.path()), [copy]);
}

#[test]
fn only_the_owner_can_read_copies() {
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    keep(&recovery, "a", "secret");
    let files = files(dir.path());
    assert_eq!(files.len(), 2);
    for file in files {
        assert_eq!(mode(&file), 0o600, "{}", file.display());
    }
    let state = dir.path().join("state");
    for folder in [&state, &recovery.unsaved, &recovery.copies] {
        assert_eq!(mode(folder), 0o700, "{}", folder.display());
    }

    // Folders from before that others can look into are closed again.
    for folder in [&recovery.unsaved, &recovery.copies] {
        fs::set_permissions(folder, Permissions::from_mode(0o755)).unwrap();
    }
    keep(&open(&dir), "a", "secret");
    assert_eq!(mode(&recovery.unsaved), 0o700);
    assert_eq!(mode(&recovery.copies), 0o700);
}

#[test]
fn an_id_cant_leave_the_folder() {
    let dir = tempdir().unwrap();
    let long = "é/".repeat(2000);
    let longer = format!("{long}a");
    let mut ids = [
        "",
        ".",
        "..",
        "../../out",
        "/etc/passwd",
        "a/b",
        "a\0b",
        "a%2fb",
        "a",
        "A",
        "é",
        "e\u{301}",
        &long,
        &longer,
    ];
    let recovery = open(&dir);
    for id in ids {
        keep(&recovery, id, id);
    }
    // One for each, and the lock.
    let inside = fs::read_dir(&recovery.copies).unwrap().count();
    assert_eq!(inside, ids.len() + 1);
    assert_eq!(files(dir.path()).len(), inside);
    drop(recovery);

    let recovery = open(&dir);
    let mut found = texts(&recovery);
    found.sort_unstable();
    ids.sort_unstable();
    assert_eq!(found, ids);
    for leftover in recovery.leftovers() {
        recovery.forget(&leftover.id).unwrap();
    }
    assert!(recovery.leftovers().is_empty());
}

#[test]
fn forgetting_cant_leave_the_folder_either() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    keep(&recovery, "a", "text");
    let outside = recovery.unsaved.join("out.copy");
    fs::write(&outside, "").unwrap();
    // Makes the second path below a real one.
    fs::create_dir(recovery.copies.join("0123456789abcdef.")).unwrap();
    let ids = [
        "../out",
        "0123456789abcdef./../../out",
        "0123456789abcdef.\0",
        "..",
    ];
    for id in ids {
        recovery.forget(id).unwrap();
    }
    assert!(outside.exists());
}

#[test]
fn a_change_on_disk_is_noticed() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "before").unwrap();
    let stamp = save::load(&file).unwrap().stamp;
    left_behind(&dir, Some(&file), Some(&stamp), "unsaved");
    let recovery = open(&dir);
    let changed = || recovery.leftovers()[0].disk_changed;
    assert!(!changed());

    // The same length, so only the content tells.
    fs::write(&file, "BEFORE").unwrap();
    assert!(changed());
    // A new time alone is not a change.
    fs::write(&file, "before").unwrap();
    assert!(!changed());
    fs::write(&file, "before and after").unwrap();
    assert!(changed());
    fs::remove_file(&file).unwrap();
    assert!(changed());
    fs::create_dir(&file).unwrap();
    assert!(changed());
}

#[test]
fn a_file_that_appears_under_a_new_text_is_a_change() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("new.txt");
    left_behind(&dir, Some(&file), None, "unsaved");
    let recovery = open(&dir);
    assert!(!recovery.leftovers()[0].disk_changed);
    fs::write(&file, "").unwrap();
    assert!(recovery.leftovers()[0].disk_changed);
}

#[test]
fn another_builds_hash_is_not_trusted() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "before").unwrap();
    let mut base = Base::new(&save::load(&file).unwrap().stamp);
    base.hash ^= 1;
    assert!(is_changed(&file, Some(&base)));
    base.hasher ^= 1;
    assert!(!is_changed(&file, Some(&base)));
    base.modified = Some(SystemTime::UNIX_EPOCH);
    assert!(is_changed(&file, Some(&base)));
}

#[test]
fn a_file_from_before_1970_can_be_kept() {
    let dir = tempdir().unwrap();
    let stamp = Stamp {
        size: 0,
        modified: Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1)),
        hash: 0,
    };
    left_behind(&dir, Some(Path::new("/gone")), Some(&stamp), "text");
    assert_eq!(texts(&open(&dir)), ["text"]);
}

#[test]
fn the_checksum_is_the_same_however_the_text_is_cut() {
    let bytes: Vec<u8> = (0..100).collect();
    let whole = Checksum::of(&bytes);
    for size in 1..30 {
        let mut checksum = Checksum::default();
        for piece in bytes.chunks(size) {
            checksum.add(piece);
        }
        assert_eq!(checksum.finish(), whole, "{size}");
    }
    assert_ne!(Checksum::of(b""), Checksum::of(b"\0"));
}

const CHILD_FOLDER: &str = "LIKHAI_RECOVERY_TEST_FOLDER";

/// Not a test by itself: `Typing` runs it in a process of its own.
#[test]
fn child_that_types() {
    let Some(folder) = env::var_os(CHILD_FOLDER) else {
        return;
    };
    let recovery = Recovery::new(Path::new(&folder), Path::new(PROJECT));
    // Ends by itself should the parent fail to kill it.
    let start = Instant::now();
    let mut text = String::new();
    while start.elapsed() < Duration::from_secs(60) {
        text.push('a');
        keep(&recovery, "a", &text);
        println!("\nkept {}", text.len());
    }
}

/// Another likhai, where one letter after the other is typed and kept.
struct Typing {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Typing {
    fn start(dir: &TempDir) -> Typing {
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery::tests::child_that_types",
                "--nocapture",
            ])
            .env(CHILD_FOLDER, dir.path().join("state"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Typing { child, output }
    }

    fn wait_for(&mut self, length: usize) {
        let mut line = String::new();
        while line.trim() != format!("kept {length}") {
            line.clear();
            assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "it ended");
        }
    }

    /// Kills it with SIGKILL, and returns the last length it reported since `wait_for`.
    fn kill(mut self) -> Option<usize> {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        // The kill can cut off the last line, so only whole ones count.
        let whole = &rest[..rest.rfind('\n').map_or(0, |end| end + 1)];
        let mut lengths = whole.lines().filter_map(|line| line.strip_prefix("kept "));
        lengths.next_back().map(|length| length.parse().unwrap())
    }
}

#[test]
fn a_killed_process_leaves_its_copy_and_a_running_one_keeps_it() {
    let dir = tempdir().unwrap();
    let mut killed = Typing::start(&dir);
    let mut running = Typing::start(&dir);
    killed.wait_for(20);
    running.wait_for(1);
    let recovery = open(&dir);
    assert!(recovery.leftovers().is_empty());

    let reported = killed.kill().unwrap_or(20);
    let [leftover] = recovery.leftovers().try_into().unwrap();
    // The kill can come between the copy and the report of it.
    let length = leftover.text.len();
    assert!(
        length == reported || length == reported + 1,
        "{length} came back, and {reported} was kept"
    );

    recovery.forget(&leftover.id).unwrap();
    assert!(recovery.leftovers().is_empty());
    running.kill();
    assert_eq!(recovery.leftovers().len(), 1);
}

/// The time only counts in release:
/// `cargo test --release -p likhai-files ten_megabytes -- --ignored --nocapture`
#[test]
#[ignore = "measures time"]
fn ten_megabytes() {
    let dir = tempdir().unwrap();
    let recovery = open(&dir);
    let chunk = "some text é\n".repeat(80);
    let count = 10 * 1024 * 1024 / chunk.len();
    let mut times = Vec::new();
    for _ in 0..30 {
        let text = std::iter::repeat_n(chunk.as_str(), count);
        let start = Instant::now();
        recovery.keep("a", None, None, text, 0).unwrap();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    println!("median {:?}, slowest {:?}", times[15], times[29]);
    assert!(times[15] < Duration::from_millis(50));
}
