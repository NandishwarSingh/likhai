//! Which chat changed what, with tools that run one after the other and at
//! the same time.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use likhai_review::{Kind, Reach, Recorder, Scope, Touched};
use tempfile::{TempDir, tempdir};

struct Project {
    folder: TempDir,
    copies: TempDir,
    recorder: Recorder,
}

const CHAT: u64 = 1;

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let folder = tempdir().unwrap();
        let copies = tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let project = Self {
            recorder: Recorder::new(root, copies.path().join("shadow"), false),
            folder,
            copies,
        };
        for (name, text) in files {
            project.write(name, text);
        }
        project
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().canonicalize().unwrap().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A command that does something.
    fn run(&self, message: u64, act: impl FnOnce()) -> Vec<Touched> {
        self.recorder
            .before(CHAT, message, "command", Reach::Anything);
        act();
        self.recorder.after("command")
    }

    /// The changes of a chat, like `a.txt Modified`.
    fn changes(&self, chat: u64, scope: Scope) -> Vec<String> {
        let changes = self.recorder.changes(chat, scope);
        changes
            .iter()
            .map(|change| {
                let name = |path: &PathBuf| {
                    let path = path.strip_prefix(self.path("")).unwrap();
                    path.display().to_string()
                };
                match &change.kind {
                    Kind::Renamed { from } => format!("{} was {}", name(&change.path), name(from)),
                    kind => format!("{} {kind:?}", name(&change.path)),
                }
            })
            .collect()
    }
}

#[test]
fn a_command_shows_everything_it_did() {
    let project = Project::new(&[
        (".gitignore", "out/\n"),
        ("edit.txt", "one\ntwo\nthree\n"),
        ("gone.txt", "gone\n"),
        ("old/name.txt", "moved along\n"),
        ("same.txt", "same\n"),
        ("out/log", "1"),
    ]);
    let touched = project.run(1, || {
        project.write("edit.txt", "one\n2\nthree\n");
        project.write("new.txt", "new\n");
        project.write("same.txt", "same\n");
        project.write("out/log", "2");
        fs::remove_file(project.path("gone.txt")).unwrap();
        fs::rename(project.path("old/name.txt"), project.path("other.txt")).unwrap();
    });
    assert_eq!(
        project.changes(CHAT, Scope::Chat),
        [
            "edit.txt Modified",
            "gone.txt Deleted",
            "new.txt Added",
            "other.txt was old/name.txt"
        ]
    );
    let edit = touched
        .iter()
        .find(|t| t.path == project.path("edit.txt"))
        .unwrap();
    assert_eq!(edit.line, Some(2));
    // Every file goes back to what it was.
    let undone = project
        .recorder
        .undo_file(CHAT, Scope::Chat, &project.path("gone.txt"))
        .unwrap();
    assert!(undone.wrote);
    assert_eq!(
        fs::read_to_string(project.path("gone.txt")).unwrap(),
        "gone\n"
    );
}

#[test]
fn messages_are_kept_apart() {
    let project = Project::new(&[("a.txt", "0\n")]);
    project.run(1, || project.write("a.txt", "1\n"));
    project.run(2, || project.write("b.txt", "b\n"));
    let edit = Reach::File(project.path("a.txt"));
    project.recorder.before(CHAT, 3, "edit", edit);
    project.write("a.txt", "0\n");
    project.recorder.after("edit");
    let changes = |scope| project.changes(CHAT, scope);
    assert_eq!(changes(Scope::Message(1)), ["a.txt Modified"]);
    assert_eq!(changes(Scope::Message(2)), ["b.txt Added"]);
    assert_eq!(changes(Scope::Message(3)), ["a.txt Modified"]);
    // Back to where it started is no change of the chat.
    assert_eq!(changes(Scope::Chat), ["b.txt Added"]);
}

#[test]
fn others_changes_stay_out() {
    let project = Project::new(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let recorder = &project.recorder;
    project.run(1, || {});
    // Between two tools, by the user.
    project.write("a.txt", "user\n");
    recorder.before(CHAT, 2, "slow", Reach::Anything);
    // While it waits for a permission.
    project.write("b.txt", "user\n");
    recorder.allowed("slow");
    // While it runs: another chat's edit, and one the user saved in likhai.
    recorder.before(2, 1, "edit", Reach::File(project.path("c.txt")));
    project.write("c.txt", "other chat\n");
    recorder.after("edit");
    project.write("a.txt", "user again\n");
    recorder.saved(&project.path("a.txt"));
    project.write("mine.txt", "mine\n");
    // Another command starts in the meantime, which must not hide it.
    recorder.before(2, 1, "other command", Reach::Anything);
    recorder.after("other command");
    recorder.after("slow");
    assert_eq!(project.changes(CHAT, Scope::Chat), ["mine.txt Added"]);
    assert_eq!(project.changes(2, Scope::Chat), ["c.txt Modified"]);
}

#[test]
fn an_edit_that_waited_starts_from_what_is_there() {
    let project = Project::new(&[("a.txt", "a\nb\n")]);
    let recorder = &project.recorder;
    let edit = || Reach::File(project.path("a.txt"));
    recorder.before(CHAT, 1, "edit", edit());
    project.write("a.txt", "a\nuser\n");
    recorder.allowed("edit");
    project.write("a.txt", "chat\nuser\n");
    recorder.after("edit");
    let changes = recorder.changes(CHAT, Scope::Chat);
    assert_eq!(changes[0].hunks.len(), 1);
    assert_eq!(changes[0].hunks[0].old_text, "a\n");
    // One that was denied leaves nothing behind.
    recorder.before(CHAT, 2, "no", edit());
    recorder.denied("no");
    project.write("a.txt", "user\n");
    recorder.end_turn(CHAT, 9);
    assert!(project.changes(CHAT, Scope::Message(2)).is_empty());
}

#[test]
fn a_stopped_command_still_shows_what_it_did() {
    let project = Project::new(&[("a.txt", "a\n")]);
    let recorder = &project.recorder;
    recorder.before(CHAT, 1, "never ends", Reach::Anything);
    project.write("a.txt", "half\n");
    recorder.end_turn(CHAT, 9);
    assert_eq!(project.changes(CHAT, Scope::Chat), ["a.txt Modified"]);
    recorder.forget(CHAT);
    assert!(project.changes(CHAT, Scope::Chat).is_empty());
}

#[test]
fn a_new_ignore_rule_changes_nothing() {
    let project = Project::new(&[
        (".gitignore", "a.txt\n"),
        ("a.txt", "a\n"),
        ("b.txt", "b\n"),
    ]);
    project.run(1, || project.write(".gitignore", "b.txt\n"));
    assert_eq!(project.changes(CHAT, Scope::Chat), [".gitignore Modified"]);
}

#[test]
fn undoing_and_taking_that_back() {
    let project = Project::new(&[("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n")]);
    let recorder = &project.recorder;
    let path = project.path("a.txt");
    let after = "one\n2\n3\n4\n5\n6\n7\n8\nnine\n";
    project.run(1, || project.write("a.txt", after));
    let piece = recorder.changes(CHAT, Scope::Chat)[0].hunks[0].id;
    recorder
        .undo_piece(CHAT, Scope::Chat, &path, piece)
        .unwrap();
    let text = || fs::read_to_string(&path).unwrap();
    assert_eq!(text(), "1\n2\n3\n4\n5\n6\n7\n8\nnine\n");
    assert_eq!(recorder.redo(CHAT).unwrap(), std::slice::from_ref(&path));
    assert_eq!(text(), after);
    // An undo isn't a change by whatever runs next.
    recorder
        .undo_piece(CHAT, Scope::Chat, &path, piece)
        .unwrap();
    project.run(2, || {});
    assert!(project.changes(CHAT, Scope::Message(2)).is_empty());
}

#[test]
fn the_copies_go_away() {
    let project = Project::new(&[("a.txt", "a\n")]);
    project.run(1, || {});
    let copies = project.copies.path().join("shadow");
    assert!(copies.exists());
    drop(project.recorder);
    let end = Instant::now() + Duration::from_secs(10);
    while copies.exists() {
        assert!(Instant::now() < end, "the copies are still there");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_folder_nobody_reads_through_still_shows_edits() {
    let folder = tempdir().unwrap();
    let copies = tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let recorder = Recorder::new(root.clone(), copies.path().join("shadow"), true);
    recorder.prepare();
    recorder.before(CHAT, 1, "command", Reach::Anything);
    fs::write(root.join("a.txt"), "a\n").unwrap();
    assert!(recorder.after("command").is_empty());
    // Through a link, as a chat may write it.
    std::os::unix::fs::symlink(&root, copies.path().join("link")).unwrap();
    let path = copies.path().join("link/b.txt");
    recorder.before(CHAT, 1, "edit", Reach::File(path.clone()));
    fs::write(&path, "b\n").unwrap();
    assert_eq!(recorder.after("edit")[0].path, root.join("b.txt"));
    assert!(recorder.is_blind());
    assert!(!copies.path().join("shadow").exists());
}

/// Run with `--ignored --nocapture` for the numbers.
#[test]
#[ignore = "measures"]
fn how_long_a_command_waits() {
    let project = Project::new(&[]);
    for index in 0..10_000 {
        project.write(&format!("d{}/f{index}.txt", index % 100), "some text\n");
    }
    for round in 1..=4 {
        let start = Instant::now();
        project
            .recorder
            .before(CHAT, round, "command", Reach::Anything);
        let before = start.elapsed();
        project.write("d1/f1.txt", &round.to_string());
        let start = Instant::now();
        assert_eq!(project.recorder.after("command").len(), 1);
        println!("before {before:?}, after {:?}", start.elapsed());
    }
}
