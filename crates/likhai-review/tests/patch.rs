//! Patches made by the real git, read, applied and taken back.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use likhai_review::{ApplyError, Patch, PatchKind, apply, check, check_back, take_back};
use tempfile::TempDir;

/// Every file below a folder: its bytes and whether it can be run.
type Tree = BTreeMap<PathBuf, (Vec<u8>, bool)>;

/// A repository with a patch file next to it.
struct Project {
    folder: TempDir,
}

impl Project {
    /// A repository with these files committed.
    fn new(files: &[(&str, &[u8])]) -> Project {
        let project = Project {
            folder: TempDir::new().unwrap(),
        };
        fs::create_dir(project.root()).unwrap();
        project.git(&["init", "-q"]);
        for (path, content) in files {
            project.write(path, content);
        }
        project.git(&["add", "-A"]);
        project.git(&["commit", "-q", "--allow-empty", "-m", "start"]);
        project
    }

    fn root(&self) -> PathBuf {
        self.folder.path().join("repo")
    }

    fn patch(&self) -> PathBuf {
        self.folder.path().join("agent.diff")
    }

    fn write(&self, path: &str, content: &[u8]) {
        let full = self.root().join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    fn write_patch(&self, diff: impl AsRef<[u8]>) {
        fs::write(self.patch(), diff).unwrap();
    }

    /// Runs git the same way on every machine, whatever the user has set up.
    fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .current_dir(self.root())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {said}");
        output.stdout
    }

    /// Saves everything changed since the commit as the patch, gives the
    /// changed files, and puts the project back.
    fn save_changes(&self, options: &[&str]) -> Tree {
        self.git(&["add", "-A"]);
        let diff = [&["diff", "--cached", "--binary"], options].concat();
        self.write_patch(self.git(&diff));
        let after = tree(&self.root());
        self.git(&["reset", "-q", "--hard"]);
        after
    }
}

fn tree(root: &Path) -> Tree {
    let mut found = Tree::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if path.ends_with(".git") {
                continue;
            } else if meta.is_dir() {
                folders.push(path);
            } else if meta.is_file() {
                let name = path.strip_prefix(root).unwrap().to_path_buf();
                let can_run = meta.permissions().mode() & 0o111 != 0;
                found.insert(name, (fs::read(&path).unwrap(), can_run));
            }
        }
    }
    found
}

fn numbered(lines: std::ops::Range<usize>) -> Vec<u8> {
    let lines: String = lines.map(|line| format!("line {line}\n")).collect();
    lines.into_bytes()
}

/// A project whose patch has one of everything git can say about files.
fn one_of_everything() -> (Project, Tree) {
    let text = numbered(0..60);
    let bytes: Vec<u8> = (0..=255).cycle().take(3000).collect();
    let project = Project::new(&[
        ("change.txt", &text),
        ("gone/deep/file.txt", b"bye\n"),
        ("old name.txt", &numbered(100..160)),
        ("exact.txt", &numbered(200..260)),
        ("copied.txt", &numbered(300..360)),
        ("picture.bin", &bytes),
        ("old.bin", b"\0gone"),
        ("no-end.txt", b"one\ntwo"),
        ("gets-end.txt", b"one\ntwo"),
        ("windows.txt", b"one\r\ntwo\r\nthree\r\n"),
        ("with space.txt", b"one\n"),
        ("caf\u{e9}.txt", b"one\n"),
        ("run.sh", b"#!/bin/sh\n"),
        ("run-and-change.sh", b"#!/bin/sh\n"),
        ("headers.txt", b"-- a/x\n++ b/x\nsame\n"),
        ("latin.txt", b"caf\xe9\n"),
    ]);
    let root = project.root();

    let mut changed = numbered(0..60);
    changed.extend_from_slice(b"\nmore\n");
    changed.splice(0..7, *b"first");
    project.write("change.txt", &changed);
    project.write("new/deep/file.txt", b"hello\n\nworld\n");
    project.write("empty.txt", b"");
    fs::remove_dir_all(root.join("gone")).unwrap();
    let mut moved = numbered(100..160);
    moved.extend_from_slice(b"end\n");
    fs::remove_file(root.join("old name.txt")).unwrap();
    project.write("moved/new name.txt", &moved);
    fs::rename(root.join("exact.txt"), root.join("exact-moved.txt")).unwrap();
    fs::copy(root.join("copied.txt"), root.join("copy.txt")).unwrap();
    let mut picture = bytes;
    picture[1000] = 7;
    picture.push(1);
    project.write("picture.bin", &picture);
    project.write("new.bin", b"\0\x01\x02new");
    fs::remove_file(root.join("old.bin")).unwrap();
    project.write("no-end.txt", b"one\n2");
    project.write("gets-end.txt", b"one\ntwo\n");
    project.write("windows.txt", b"one\r\n2\r\nthree\r\n");
    project.write("with space.txt", b"two\n");
    project.write("caf\u{e9}.txt", b"two\n");
    project.write("run-and-change.sh", b"#!/bin/sh\necho\n");
    for name in ["run.sh", "run-and-change.sh"] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    project.write("headers.txt", b"same\n-- b/x\n");
    project.write("latin.txt", b"th\xe9\n");

    let after = project.save_changes(&["-M", "-C", "--find-copies-harder"]);
    (project, after)
}

/// Reads `git diff --numstat -z`: path, where it came from, added, removed.
/// Binary files have no counts.
type Stat = (PathBuf, Option<PathBuf>, Option<(usize, usize)>);

fn numstat(output: &[u8]) -> Vec<Stat> {
    let text = std::str::from_utf8(output).unwrap();
    let mut parts = text.split_terminator('\0');
    let mut stats = Vec::new();
    while let Some(entry) = parts.next() {
        let fields: Vec<&str> = entry.splitn(3, '\t').collect();
        let counts = fields[0].parse().ok().zip(fields[1].parse().ok());
        // A rename leaves the path empty and gives both paths after it.
        let (from, path) = match fields[2] {
            "" => (parts.next().map(PathBuf::from), parts.next().unwrap()),
            path => (None, path),
        };
        stats.push((PathBuf::from(path), from, counts));
    }
    stats
}

#[test]
fn reads_what_git_says() {
    let (project, after) = one_of_everything();
    let patch = Patch::read(&project.patch()).unwrap();

    // The same diff again, this time only counted.
    project.git(&["apply", "--index", project.patch().to_str().unwrap()]);
    assert_eq!(tree(&project.root()), after);
    let options = ["-M", "-C", "--find-copies-harder"];
    let counted = [&["diff", "--cached", "--numstat", "-z"][..], &options].concat();
    let ours: Vec<Stat> = patch
        .files
        .iter()
        .map(|file| {
            let counts = (!file.binary).then_some((file.added, file.removed));
            (file.path.clone(), file.from.clone(), counts)
        })
        .collect();
    assert_eq!(ours, numstat(&project.git(&counted)));

    let kind = |name: &str| {
        let file = patch.files.iter().find(|file| file.path == Path::new(name));
        file.unwrap().kind
    };
    assert_eq!(kind("change.txt"), PatchKind::Changed);
    assert_eq!(kind("new/deep/file.txt"), PatchKind::New);
    assert_eq!(kind("gone/deep/file.txt"), PatchKind::Deleted);
    assert_eq!(kind("moved/new name.txt"), PatchKind::Renamed);
    assert_eq!(kind("copy.txt"), PatchKind::Copied);
    assert_eq!(kind("run.sh"), PatchKind::ModeOnly);
    assert_eq!(kind("run-and-change.sh"), PatchKind::Changed);
}

#[test]
fn applies_like_git_and_takes_everything_back() {
    let (project, after) = one_of_everything();
    let root = project.root();
    let before = tree(&root);

    check(&root, &project.patch()).unwrap();
    assert!(check_back(&root, &project.patch()).is_err());
    assert_eq!(tree(&root), before, "a check changes nothing");

    apply(&root, &project.patch()).unwrap();
    assert!(check(&root, &project.patch()).is_err());
    check_back(&root, &project.patch()).unwrap();
    assert_eq!(tree(&root), after);
    assert!(project.git(&["diff", "--cached"]).is_empty());
    assert_eq!(project.git(&["rev-list", "--count", "HEAD"]), b"1\n");

    // Applied twice it can't fit.
    assert!(apply(&root, &project.patch()).is_err());
    assert_eq!(tree(&root), after);

    take_back(&root, &project.patch()).unwrap();
    assert_eq!(tree(&root), before);
    assert!(take_back(&root, &project.patch()).is_err());
    assert_eq!(tree(&root), before);
}

/// Git itself can't take a copy back, so this is our own work.
#[test]
fn a_copy_is_only_taken_back_when_nothing_is_lost() {
    let text = numbered(0..60);
    let project = Project::new(&[("a.txt", &text)]);
    let mut edited = text.clone();
    edited.extend_from_slice(b"more\n");
    project.write("caf\u{e9}/exact.txt", &text);
    project.write("edited.txt", &edited);
    project.write("other.txt", b"other\n");
    let after = project.save_changes(&["-C", "--find-copies-harder"]);
    let root = project.root();
    let before = tree(&root);
    // The spare name is already somebody's.
    project.write(".likhai-copy-0", b"mine\n");

    apply(&root, &project.patch()).unwrap();
    for name in ["caf\u{e9}/exact.txt", "edited.txt"] {
        let good = fs::read(root.join(name)).unwrap();
        project.write(name, &[b"my own line\n", good.as_slice()].concat());
        let now = tree(&root);
        let error = take_back(&root, &project.patch()).unwrap_err();
        let ApplyError::DoesntFit { files, .. } = error else {
            panic!("{error}");
        };
        assert_eq!(files, [Path::new(name)]);
        assert_eq!(tree(&root), now);
        project.write(name, &good);
    }
    take_back(&root, &project.patch()).unwrap();
    assert_eq!(fs::read(root.join(".likhai-copy-0")).unwrap(), b"mine\n");
    fs::remove_file(root.join(".likhai-copy-0")).unwrap();
    assert_eq!(tree(&root), before);

    // The same in a folder of a bigger repository.
    let app = root.join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("a.txt"), &text).unwrap();
    apply(&app, &project.patch()).unwrap();
    assert_eq!(tree(&app), after);
    take_back(&app, &project.patch()).unwrap();
    assert_eq!(tree(&app), before);
}

#[test]
fn a_patch_that_no_longer_fits_changes_nothing_and_names_the_file() {
    let project = Project::new(&[("a.txt", b"one\n"), ("b c.txt", b"one\n")]);
    project.write("a.txt", b"two\n");
    project.write("b c.txt", b"two\n");
    project.write("new.txt", b"new\n");
    project.save_changes(&[]);
    project.write("b c.txt", b"something else\n");
    project.write("new.txt", b"already here\n");
    let before = tree(&project.root());

    for result in [
        check(&project.root(), &project.patch()),
        apply(&project.root(), &project.patch()),
    ] {
        let error = result.unwrap_err();
        assert!(error.to_string().contains("b c.txt"), "{error}");
        let ApplyError::DoesntFit { files, .. } = error else {
            panic!("{error}");
        };
        assert_eq!(files, [Path::new("b c.txt"), Path::new("new.txt")]);
    }
    assert_eq!(tree(&project.root()), before);
}

/// Plain `git apply` says all is well here and changes nothing.
#[test]
fn a_folder_inside_a_repository_is_really_changed() {
    let files: &[(&str, &[u8])] = &[
        ("x.txt", b"one\n"),
        ("my app/x.txt", b"one\n"),
        ("my app/old.txt", b"a\nb\nc\nd\n"),
    ];
    let project = Project::new(files);
    let app = project.root().join("my app");
    project.write("my app/x.txt", b"two\n");
    fs::rename(app.join("old.txt"), app.join("moved.txt")).unwrap();
    let after = project.save_changes(&["-M", "--relative=my app/"]);
    let before = tree(&project.root());

    let plain = Command::new("git")
        .current_dir(&app)
        .arg("apply")
        .arg(project.patch())
        .status()
        .unwrap();
    assert!(plain.success());
    assert_eq!(tree(&project.root()), before, "git skipped every file");

    apply(&app, &project.patch()).unwrap();
    assert_eq!(tree(&project.root()), after);
    take_back(&app, &project.patch()).unwrap();
    assert_eq!(tree(&project.root()), before);

    // A patch for the top doesn't fit the folder, and must not say it did.
    project.write("other.txt", b"one\n");
    project.git(&["add", "-A"]);
    project.git(&["commit", "-q", "-m", "other"]);
    project.write("other.txt", b"two\n");
    project.save_changes(&[]);
    let error = apply(&app, &project.patch()).unwrap_err();
    let ApplyError::DoesntFit { files, .. } = error else {
        panic!("{error}");
    };
    assert_eq!(files, [Path::new("other.txt")]);
}

#[test]
fn works_without_a_repository() {
    let (project, after) = one_of_everything();
    fs::remove_dir_all(project.root().join(".git")).unwrap();
    let before = tree(&project.root());
    apply(&project.root(), &project.patch()).unwrap();
    assert_eq!(tree(&project.root()), after);
    take_back(&project.root(), &project.patch()).unwrap();
    assert_eq!(tree(&project.root()), before);
}

#[test]
fn refuses_unsafe_patches_before_git_sees_them() {
    let project = Project::new(&[("x", b"one\n")]);
    let new = |path: &str, mode: &str| {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+x\n"
        )
    };
    for diff in [
        new("../out", "100644"),
        new(".GIT/hooks/pre-commit", "100755"),
        new("link", "120000"),
        new("module", "160000"),
    ] {
        project.write_patch(diff);
        for run in [check, apply, take_back] {
            let error = run(&project.root(), &project.patch()).unwrap_err();
            assert!(matches!(error, ApplyError::Unsafe(_)), "{error}");
        }
    }
    assert!(!project.folder.path().join("out").exists());
    assert!(!project.root().join(".git/hooks/pre-commit").exists());
}

#[test]
fn a_real_symlink_is_refused_and_never_followed() {
    let project = Project::new(&[("x", b"one\n")]);
    symlink("/etc", project.root().join("link")).unwrap();
    project.save_changes(&[]);
    let error = apply(&project.root(), &project.patch()).unwrap_err();
    assert!(matches!(error, ApplyError::Unsafe(_)), "{error}");

    // One that is already in the project isn't a way out either.
    let outside = project.folder.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("x"), "one\n").unwrap();
    symlink(&outside, project.root().join("link")).unwrap();
    project.write_patch(
        "diff --git a/link/x b/link/x\n--- a/link/x\n+++ b/link/x\n@@ -1 +1 @@\n-one\n+two\n",
    );
    assert!(apply(&project.root(), &project.patch()).is_err());
    assert_eq!(fs::read(outside.join("x")).unwrap(), b"one\n");
}

#[test]
fn puts_everything_back_when_git_stops_halfway() {
    let project = Project::new(&[("a.txt", b"one\n"), ("locked/b.txt", b"one\n")]);
    project.write("a.txt", b"two\n");
    project.write("fresh/new.txt", b"new\n");
    project.write("locked/new.txt", b"new\n");
    project.save_changes(&[]);
    let before = tree(&project.root());
    let locked = project.root().join("locked");

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let result = apply(&project.root(), &project.patch());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let error = result.unwrap_err();
    assert!(matches!(error, ApplyError::Io(_)), "{error}");
    assert_eq!(tree(&project.root()), before);
    assert!(!project.root().join("fresh").exists());
}

#[test]
fn says_when_there_is_nothing_to_apply() {
    let project = Project::new(&[]);
    project.write_patch("");
    let error = apply(&project.root(), &project.patch()).unwrap_err();
    assert!(error.to_string().contains("no changes"), "{error}");

    let missing = project.folder.path().join("missing.diff");
    let error = apply(&project.root(), &missing).unwrap_err();
    assert!(matches!(error, ApplyError::Io(_)), "{error}");
    assert!(error.to_string().contains("missing.diff"), "{error}");
}

#[test]
fn refuses_a_huge_file() {
    let project = Project::new(&[]);
    let file = fs::File::create(project.patch()).unwrap();
    file.set_len(20 * 1024 * 1024 + 1).unwrap();
    let error = Patch::read(&project.patch()).unwrap_err();
    assert!(error.to_string().contains("over 20 MB"), "{error}");
}

/// Small and repeatable, so a failure can be run again.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

#[test]
fn never_panics_on_a_damaged_diff() {
    let (project, _) = one_of_everything();
    let diff = fs::read(project.patch()).unwrap();
    let mut random = Random(0x5eed);
    let mut readable = 0;
    for _ in 0..3000 {
        let start = random.below(diff.len());
        let end = start + random.below(diff.len() - start + 1);
        let _ = Patch::parse(&diff[start..end]);
        let _ = Patch::parse(&diff[..end]);

        let mut damaged = diff.clone();
        let at = random.below(damaged.len());
        damaged[at] = random.below(256) as u8;
        readable += usize::from(Patch::parse(&damaged).is_ok());
    }
    // Most damage is in the text of a line, which can still be read.
    assert!(readable > 0);
}
