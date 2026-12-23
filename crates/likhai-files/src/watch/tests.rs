use std::fs;
use std::sync::mpsc::Sender;

use tempfile::{TempDir, tempdir};

use super::*;

const PATIENCE: Duration = Duration::from_secs(10);

/// A temp folder, and its path without the symlinks of macOS.
fn temp_folder() -> (TempDir, PathBuf) {
    let folder = tempdir().unwrap();
    let path = folder.path().canonicalize().unwrap();
    (folder, path)
}

fn start(folder: &Path) -> (Watcher, Receiver<Vec<PathBuf>>) {
    let (sender, receiver) = channel();
    let watcher = watch(folder, move |paths| drop(sender.send(paths))).unwrap();
    (watcher, receiver)
}

/// Collects batches until `path` is among them.
fn wait_for(receiver: &Receiver<Vec<PathBuf>>, path: &Path) -> Vec<Vec<PathBuf>> {
    let deadline = Instant::now() + PATIENCE;
    let mut batches: Vec<Vec<PathBuf>> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let batch = receiver.recv_timeout(left);
        let batch = batch.unwrap_or_else(|_| panic!("no {} in {batches:?}", path.display()));
        let found = batch.iter().any(|changed| changed == path);
        batches.push(batch);
        if found {
            return batches;
        }
    }
}

#[test]
fn tells_what_was_created_changed_and_removed() {
    let (_temp, folder) = temp_folder();
    let (_watcher, receiver) = start(&folder);
    let path = folder.join("a.rs");
    fs::write(&path, "one").unwrap();
    wait_for(&receiver, &path);
    fs::write(&path, "two").unwrap();
    wait_for(&receiver, &path);
    let renamed = folder.join("b.rs");
    fs::rename(&path, &renamed).unwrap();
    wait_for(&receiver, &renamed);
    fs::remove_file(&renamed).unwrap();
    wait_for(&receiver, &renamed);
    let deep = folder.join("deep/er");
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("c.rs"), "").unwrap();
    wait_for(&receiver, &deep.join("c.rs"));
}

#[test]
fn tells_real_paths() {
    let (_temp, folder) = temp_folder();
    fs::create_dir(folder.join("real")).unwrap();
    let link = folder.join("link");
    std::os::unix::fs::symlink("real", &link).unwrap();
    let (sender, receiver) = channel();
    let _watcher = watch(&link, move |paths| drop(sender.send(paths))).unwrap();
    fs::write(link.join("a.rs"), "").unwrap();
    wait_for(&receiver, &folder.join("real/a.rs"));
}

#[test]
fn leaves_out_git_internals() {
    let (_temp, folder) = temp_folder();
    let git = folder.join(".git");
    fs::create_dir_all(git.join("objects/ab")).unwrap();
    let (_watcher, receiver) = start(&folder);
    fs::write(git.join("objects/ab/cdef"), "").unwrap();
    fs::write(git.join("index.lock"), "").unwrap();
    fs::rename(git.join("index.lock"), git.join("index")).unwrap();
    fs::write(git.join("HEAD"), "").unwrap();
    let last = folder.join("last");
    let mut told = wait_for(&receiver, &git.join("HEAD"));
    fs::write(&last, "").unwrap();
    told.extend(wait_for(&receiver, &last));
    let told: HashSet<PathBuf> = told.into_iter().flatten().collect();
    assert!(told.contains(&git.join("index")));
    let internals = told.iter().filter(|path| path.starts_with(&git));
    let allowed = [git.clone(), git.join("index"), git.join("HEAD")];
    for path in internals {
        assert!(allowed.contains(path), "{}", path.display());
    }
}

#[test]
fn knows_git_internals() {
    for path in [
        ".git/config",
        ".git/refs/HEAD",
        ".git/index.lock",
        "sub/.git/config",
    ] {
        assert!(is_git_internal(Path::new(path)), "{path}");
    }
    for path in [
        "",
        ".git",
        ".git/HEAD",
        "sub/.git/index",
        ".gitignore",
        "HEAD/x",
    ] {
        assert!(!is_git_internal(Path::new(path)), "{path}");
    }
}

#[test]
fn a_burst_is_one_batch_without_duplicates() {
    let (sender, receiver) = channel();
    for _ in 0..3 {
        for name in ["a", "b", ".git/objects", "a"] {
            sender.send(Path::new("/root").join(name)).unwrap();
        }
    }
    let started = Instant::now();
    let batch = next_batch(&receiver).unwrap();
    assert!(started.elapsed() >= QUIET);
    assert_eq!(batch.len(), 12);
    assert_eq!(
        tidy(batch, Path::new("/root")),
        [Path::new("/root/a"), Path::new("/root/b")]
    );
}

#[test]
fn constant_change_does_not_hold_a_batch_back() {
    let (sender, receiver) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = thread::spawn({
        let stop = stop.clone();
        move || {
            while !stop.load(Ordering::Relaxed) {
                sender.send(PathBuf::from("/a")).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let started = Instant::now();
    next_batch(&receiver).unwrap();
    let waited = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
    assert!(waited < Duration::from_millis(500), "{waited:?}");
}

#[test]
fn batches_come_while_a_file_keeps_changing() {
    let (_temp, folder) = temp_folder();
    let path = folder.join("log");
    let (_watcher, receiver) = start(&folder);
    let stop = Arc::new(AtomicBool::new(false));
    let writer = thread::spawn({
        let (stop, path) = (stop.clone(), path.clone());
        move || {
            while !stop.load(Ordering::Relaxed) {
                fs::write(&path, "more").unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        }
    });
    for _ in 0..3 {
        wait_for(&receiver, &path);
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn dropping_it_stops_it() {
    struct OnDrop(Sender<()>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    let (_temp, folder) = temp_folder();
    let (gone_sender, gone) = channel();
    let (sender, receiver) = channel();
    let guard = OnDrop(gone_sender);
    let watcher = watch(&folder, move |paths| {
        let _ = &guard;
        let _ = sender.send(paths);
    })
    .unwrap();
    let path = folder.join("a");
    fs::write(&path, "").unwrap();
    wait_for(&receiver, &path);

    drop(watcher);
    // The callback is dropped with its thread, so it can't be called again.
    gone.recv_timeout(PATIENCE).unwrap();
    fs::write(folder.join("b"), "").unwrap();
    let late = folder.join("b");
    assert!(receiver.iter().flatten().all(|changed| changed != late));
}

#[test]
fn a_missing_root_is_an_error() {
    let (_temp, folder) = temp_folder();
    assert!(watch(folder.join("missing"), |_| {}).is_err());
}
