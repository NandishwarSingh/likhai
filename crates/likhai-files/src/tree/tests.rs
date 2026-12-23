use std::os::unix::fs::symlink;

use tempfile::{TempDir, tempdir};

use super::*;

/// Keeps items under numbers, as the real one may rename them too.
#[derive(Debug)]
struct FakeTrash(TempDir);

impl TrashBin for FakeTrash {
    fn put(&self, path: &Path) -> Result<()> {
        let count = fs::read_dir(self.0.path())?.count();
        Ok(fs::rename(path, self.0.path().join(count.to_string()))?)
    }

    fn find(&self, item: &Trashed) -> Result<PathBuf> {
        find_in(self.0.path(), item)
    }
}

/// Makes a project. A path that ends in / becomes a folder.
fn project(paths: &[&str]) -> (TempDir, Tree) {
    let folder = tempdir().unwrap();
    for path in paths {
        let full = folder.path().join(path);
        if path.ends_with('/') {
            fs::create_dir_all(full).unwrap();
        } else {
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, path).unwrap();
        }
    }
    let trash = Arc::new(FakeTrash(tempdir().unwrap()));
    let tree = Tree::with_trash(folder.path(), trash).unwrap();
    (folder, tree)
}

fn names(tree: &Tree, folder: &str) -> Vec<String> {
    let entries = tree.children(folder).unwrap();
    entries.into_iter().map(|entry| entry.name).collect()
}

fn read(tree: &Tree, path: &str) -> String {
    fs::read_to_string(tree.root().join(path)).unwrap()
}

fn error<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => format!("{error:#}"),
    }
}

#[test]
fn lists_folders_first_and_names_in_natural_order() {
    let (_folder, tree) = project(&[
        "file10.txt",
        "file2.txt",
        "File1.txt",
        "file.txt",
        "file02.txt",
        "a-9/x",
        "B/x",
        "a-10/x",
        ".env",
        "Éclair",
        "zebra",
    ]);
    assert_eq!(
        names(&tree, ""),
        [
            "a-9",
            "a-10",
            "B",
            ".env",
            "file.txt",
            "File1.txt",
            "file02.txt",
            "file2.txt",
            "file10.txt",
            "zebra",
            "Éclair",
        ]
    );
}

#[test]
fn compares_numbers_of_any_length() {
    let order = |a, b| assert_eq!(natural_order(a, b), Ordering::Less, "{a} before {b}");
    order("v99999999999999999999998", "v99999999999999999999999");
    order("v9", "v99999999999999999999999");
    order("a0", "a1");
    order("a1b2", "a1b10");
    order("a", "a1");
    order("a.txt", "a1.txt");
    order("a1.txt", "aa.txt");
    order("A", "a");
    order("a", "B");
    assert_eq!(natural_order("x1", "x1"), Ordering::Equal);
}

#[test]
fn reads_one_folder_at_a_time() {
    let (_folder, tree) = project(&["src/deep/a.rs", "src/b.rs", "c.rs"]);
    let entries = tree.children("").unwrap();
    assert_eq!(
        entries[0],
        Entry {
            path: tree.root().join("src"),
            name: "src".into(),
            kind: Kind::Folder,
            ignored: false,
        }
    );
    assert_eq!(entries[1].kind, Kind::File);
    // Works with what it handed out, and shows what was made in the meantime.
    fs::write(tree.root().join("src/new.rs"), "").unwrap();
    assert_eq!(
        names(&tree, entries[0].path.to_str().unwrap()),
        ["deep", "b.rs", "new.rs"]
    );
    assert!(tree.children("missing").is_err());
    assert!(tree.children("c.rs").is_err());
}

#[test]
fn hides_git_and_ignored_files() {
    let (_folder, mut tree) = project(&[
        ".git/HEAD",
        "app.log",
        "keep.log",
        "secret",
        "local",
        "src/app.log",
        "src/generated/a",
        "src/a.rs",
        "Build/out",
        "nested/.git/HEAD",
        "nested/b.rs",
    ]);
    let write = |path: &str, text| {
        let path = tree.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(".gitignore", "*.log\n!keep.log\nbuild/\n");
    write(".ignore", "secret\n");
    write(".git/info/exclude", "local\n");
    write("src/.gitignore", "generated\n");

    assert_eq!(
        names(&tree, ""),
        ["nested", "src", ".gitignore", ".ignore", "keep.log"]
    );
    assert_eq!(names(&tree, "src"), [".gitignore", "a.rs"]);
    assert_eq!(names(&tree, "nested"), ["b.rs"]);

    tree.set_show_ignored(true);
    let ignored = |folder: &str| -> Vec<String> {
        let entries = tree.children(folder).unwrap();
        assert!(entries.iter().all(|entry| entry.name != ".git"));
        let ignored = entries.into_iter().filter(|entry| entry.ignored);
        ignored.map(|entry| entry.name).collect()
    };
    assert_eq!(ignored(""), ["Build", "app.log", "local", "secret"]);
    assert_eq!(ignored("src"), ["generated", "app.log"]);
    // What's in an ignored folder is ignored too.
    assert_eq!(ignored("Build"), ["out"]);

    // A changed ignore file counts right away.
    fs::write(tree.root().join(".gitignore"), "").unwrap();
    assert_eq!(ignored(""), ["local", "secret"]);
}

#[test]
fn ignore_files_count_without_git_and_from_above_with_it() {
    let (folder, tree) = project(&["a.log", "sub/b.log", "sub/c"]);
    fs::write(folder.path().join(".gitignore"), "*.log\n").unwrap();
    assert_eq!(names(&tree, ""), ["sub", ".gitignore"]);

    // Without git, a folder opened by itself knows nothing about the one above.
    let sub = Tree::open(folder.path().join("sub")).unwrap();
    assert_eq!(names(&sub, ""), ["b.log", "c"]);
    fs::create_dir(folder.path().join(".git")).unwrap();
    assert_eq!(names(&sub, ""), ["c"]);
}

#[test]
fn creates_and_undoes_it() {
    let (_folder, tree) = project(&["src/"]);
    let file = tree.create_file("src", "a.rs").unwrap();
    let folder = tree.create_folder("src", "deep").unwrap();
    assert_eq!(names(&tree, "src"), ["deep", "a.rs"]);
    file.undo().unwrap();
    folder.undo().unwrap();
    assert!(names(&tree, "src").is_empty());
    assert!(file.undo().is_err());
}

#[test]
fn undoing_a_creation_keeps_what_was_put_in() {
    let (_folder, tree) = project(&[]);
    let file = tree.create_file("", "a.rs").unwrap();
    fs::write(tree.root().join("a.rs"), "work").unwrap();
    assert!(error(file.undo()).contains("isn't empty any more"));
    assert_eq!(read(&tree, "a.rs"), "work");

    let folder = tree.create_folder("", "src").unwrap();
    fs::write(tree.root().join("src/b.rs"), "work").unwrap();
    assert!(error(folder.undo()).contains("isn't empty any more"));
    assert_eq!(read(&tree, "src/b.rs"), "work");

    // An empty file that someone else put in its place isn't ours to remove.
    let file = tree.create_file("", "c.rs").unwrap();
    fs::write(tree.root().join("other"), "").unwrap();
    fs::rename(tree.root().join("other"), tree.root().join("c.rs")).unwrap();
    assert!(error(file.undo()).contains("was replaced"));
}

#[test]
fn renames_and_undoes_it() {
    let (_folder, tree) = project(&["a.rs", "src/b.rs"]);
    let file = tree.rename("a.rs", "c.rs").unwrap();
    let folder = tree.rename("src", "lib").unwrap();
    assert_eq!(names(&tree, ""), ["lib", "c.rs"]);
    folder.undo().unwrap();
    file.undo().unwrap();
    assert_eq!(names(&tree, ""), ["src", "a.rs"]);
    assert_eq!(read(&tree, "src/b.rs"), "src/b.rs");
}

#[test]
fn renames_when_only_the_case_changes() {
    let (_folder, tree) = project(&["readme.md", "src/b.rs"]);
    let file = tree.rename("readme.md", "README.md").unwrap();
    let folder = tree.rename("src", "Src").unwrap();
    assert_eq!(names(&tree, ""), ["Src", "README.md"]);
    file.undo().unwrap();
    folder.undo().unwrap();
    assert_eq!(names(&tree, ""), ["src", "readme.md"]);
}

#[test]
fn moves_and_undoes_it() {
    let (_folder, tree) = project(&["a.rs", "src/b.rs", "lib/"]);
    let file = tree.move_into("a.rs", "src").unwrap();
    let folder = tree.move_into(tree.root().join("src"), "lib").unwrap();
    assert_eq!(read(&tree, "lib/src/a.rs"), "a.rs");
    folder.undo().unwrap();
    file.undo().unwrap();
    assert_eq!(names(&tree, ""), ["lib", "src", "a.rs"]);
    assert!(names(&tree, "lib").is_empty());

    assert!(error(tree.move_into("src", "src")).contains("into itself"));
    fs::create_dir(tree.root().join("src/deep")).unwrap();
    assert!(error(tree.move_into("src", "src/deep")).contains("into itself"));
    assert!(tree.move_into("a.rs", "src/b.rs").is_err());
}

#[test]
fn trashes_and_undoes_it() {
    let (_folder, tree) = project(&["a.rs", "src/b.rs", "c.rs"]);
    let first = tree.trash("a.rs").unwrap();
    let folder = tree.trash("src").unwrap();
    fs::write(tree.root().join("a.rs"), "another").unwrap();
    let second = tree.trash("a.rs").unwrap();
    assert_eq!(names(&tree, ""), ["c.rs"]);

    first.undo().unwrap();
    folder.undo().unwrap();
    assert_eq!(read(&tree, "a.rs"), "a.rs");
    assert_eq!(read(&tree, "src/b.rs"), "src/b.rs");

    // The place is taken again, so nothing happens until it's free.
    assert!(error(second.undo()).contains("already exists"));
    assert_eq!(read(&tree, "a.rs"), "a.rs");
    tree.rename("a.rs", "old.rs").unwrap();
    second.undo().unwrap();
    assert_eq!(read(&tree, "a.rs"), "another");
    assert!(error(second.undo()).contains("isn't in the Trash"));
}

#[test]
fn copies_in_from_outside_and_undoes_it() {
    let (_folder, tree) = project(&["src/a.txt"]);
    let outside = tempdir().unwrap();
    fs::create_dir_all(outside.path().join("a/b")).unwrap();
    fs::write(outside.path().join("a/b/c.txt"), "c").unwrap();
    fs::write(outside.path().join("a.txt"), "other").unwrap();

    let copied = tree.copy_into(outside.path().join("a.txt"), "src").unwrap();
    assert_eq!(names(&tree, "src"), ["a 2.txt", "a.txt"]);
    assert_eq!(read(&tree, "src/a.txt"), "src/a.txt");
    assert_eq!(read(&tree, "src/a 2.txt"), "other");
    copied.undo().unwrap();
    assert_eq!(names(&tree, "src"), ["a.txt"]);

    tree.copy_into(outside.path().join("a"), "").unwrap();
    assert_eq!(read(&tree, "a/b/c.txt"), "c");
    // What was copied is still there.
    assert!(outside.path().join("a/b/c.txt").exists());

    let itself = tree.copy_into(tree.root(), "src");
    assert!(error(itself).contains("into itself"));
    assert!(tree.copy_into(outside.path().join("no"), "src").is_err());
    assert_eq!(names(&tree, "src"), ["a.txt"]);
}

#[test]
fn finds_a_trashed_file_by_its_inode() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("a.rs");
    fs::write(&path, "").unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let item = Trashed {
        path: path.clone(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    assert_eq!(find_in(folder.path(), &item).unwrap(), path);
    // Another file took the name in the Trash first.
    let renamed = folder.path().join("a 10.32.15.rs");
    fs::rename(&path, &renamed).unwrap();
    fs::write(&path, "other").unwrap();
    assert_eq!(find_in(folder.path(), &item).unwrap(), renamed);
    fs::remove_file(&renamed).unwrap();
    assert!(find_in(folder.path(), &item).is_err());
}

#[test]
fn never_overwrites() {
    let (_folder, tree) = project(&["a.rs", "b.rs", "src/a.rs", "lib/"]);
    let taken = |result: Result<Undo>| assert!(error(result).contains("already exists"));
    taken(tree.create_file("", "a.rs"));
    taken(tree.create_folder("", "lib"));
    taken(tree.create_file("", "lib"));
    taken(tree.rename("a.rs", "b.rs"));
    taken(tree.rename("a.rs", "a.rs"));
    // An empty folder is what a plain rename would replace.
    taken(tree.rename("src", "lib"));
    taken(tree.move_into("a.rs", "src"));
    taken(tree.move_into("a.rs", ""));

    let moved = tree.rename("a.rs", "c.rs").unwrap();
    fs::write(tree.root().join("a.rs"), "new").unwrap();
    taken(moved.undo().map(|()| unreachable!()));
    assert_eq!(read(&tree, "a.rs"), "new");
    assert_eq!(read(&tree, "b.rs"), "b.rs");
    assert_eq!(read(&tree, "c.rs"), "a.rs");
    assert_eq!(read(&tree, "src/a.rs"), "src/a.rs");
}

#[test]
fn a_hard_link_is_not_a_change_of_case() {
    let (_folder, tree) = project(&["a"]);
    let (from, to) = (tree.root().join("a"), tree.root().join("b"));
    fs::hard_link(&from, &to).unwrap();
    assert!(!only_case_differs(&from, &to));
    assert!(error(tree.rename("a", "b")).contains("already exists"));
    assert_eq!(names(&tree, ""), ["a", "b"]);
}

#[test]
fn refuses_bad_names() {
    let (_folder, tree) = project(&["a.rs"]);
    for name in ["", ".", "..", "a/b", "/", "../a", "a\0b"] {
        assert!(tree.create_file("", name).is_err(), "{name:?}");
        assert!(tree.create_folder("", name).is_err(), "{name:?}");
        assert!(tree.rename("a.rs", name).is_err(), "{name:?}");
    }
    assert_eq!(names(&tree, ""), ["a.rs"]);
}

#[test]
fn never_leaves_the_root() {
    let (outside, _) = project(&["other.rs", "deep/"]);
    let (_folder, tree) = project(&["a.rs", "src/"]);
    symlink(outside.path(), tree.root().join("out")).unwrap();
    symlink(outside.path().join("other.rs"), tree.root().join("link.rs")).unwrap();
    symlink("src", tree.root().join("inside")).unwrap();

    let refused = |result: Result<Undo>| {
        assert!(error(result).contains("outside the project"));
    };
    let outside_root = outside.path().to_str().unwrap();
    for folder in ["..", "src/../..", "/", "out", "out/deep", outside_root] {
        refused(tree.create_file(folder, "x"));
        refused(tree.create_folder(folder, "x"));
        refused(tree.move_into("a.rs", folder));
        let listed = tree.children(folder);
        assert!(error(listed).contains("outside the project"));
    }
    for path in ["out/other.rs", "out/deep", outside_root] {
        refused(tree.rename(path, "x"));
        refused(tree.move_into(path, "src"));
        refused(tree.trash(path));
    }
    let root = tree.root().to_path_buf();
    refused(tree.rename(&root, "x"));
    refused(tree.trash(&root));
    refused(tree.trash(""));
    assert!(tree.trash("src/..").is_err());

    // A link is part of the project, wherever it points.
    let entries = tree.children("").unwrap();
    let links = entries.iter().filter(|entry| entry.kind == Kind::Link);
    assert_eq!(links.count(), 3);
    tree.rename("link.rs", "renamed.rs").unwrap();
    tree.move_into("renamed.rs", "src").unwrap();
    tree.trash("out").unwrap().undo().unwrap();
    tree.trash("out").unwrap();
    assert_eq!(names(&tree, ""), ["src", "a.rs", "inside"]);
    tree.create_file("inside", "b.rs").unwrap();
    assert_eq!(names(&tree, "src"), ["b.rs", "renamed.rs"]);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 2);
}
