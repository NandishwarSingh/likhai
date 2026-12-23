use tempfile::{TempDir, tempdir};

use super::*;

fn project(paths: &[&str]) -> (TempDir, Index) {
    let folder = tempdir().unwrap();
    for path in paths {
        write(folder.path(), path, "");
    }
    let index = Index::new(folder.path()).unwrap();
    (folder, index)
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn found(index: &Index, query: &str) -> Vec<String> {
    let matches = index.query(query, 100);
    let paths = matches.into_iter().map(|found| found.path);
    paths
        .map(|path| path.into_os_string().into_string().unwrap())
        .collect()
}

fn update(index: &mut Index, changed: &[&str]) {
    let changed: Vec<PathBuf> = changed.iter().map(|path| index.root().join(path)).collect();
    index.update(&changed);
    let again = Index::new(index.root()).unwrap();
    assert_eq!(index.paths, again.paths);
}

#[test]
fn lists_every_file_that_is_not_ignored() {
    let (folder, _) = project(&[
        ".git/HEAD",
        ".env",
        "src/a.rs",
        "src/deep/b.rs",
        "target/out",
        "local",
    ]);
    write(folder.path(), ".gitignore", "target/\n");
    write(folder.path(), ".git/info/exclude", "local\n");
    let link = |target: &str, name| {
        std::os::unix::fs::symlink(target, folder.path().join(name)).unwrap();
    };
    link("src/a.rs", "link.rs");
    link("src", "folder-link");
    link("missing", "dead-link");
    let index = Index::new(folder.path()).unwrap();
    assert_eq!(
        index.paths,
        [".env", ".gitignore", "link.rs", "src/a.rs", "src/deep/b.rs"]
    );
    assert_eq!(index.len(), 5);
    assert_eq!(index.query("", 3).len(), 3);
    assert_eq!(index.query("", 100).len(), 5);
    assert!(Index::new(folder.path().join("missing")).is_err());
}

#[test]
fn prefers_the_file_name() {
    let (_folder, index) = project(&[
        "files/other.rs",
        "src/files.rs",
        "src/profiles.rs",
        "src/files.rs.orig",
        "fa/ib/lc/ed/s.rs",
        "nothing",
    ]);
    assert_eq!(
        found(&index, "files"),
        [
            "src/files.rs",
            "src/files.rs.orig",
            "src/profiles.rs",
            "files/other.rs",
            "fa/ib/lc/ed/s.rs",
        ]
    );
}

#[test]
fn a_word_in_a_folder_beats_scattered_letters_in_a_name() {
    let (_folder, index) = project(&["src/fairly-silly-tests.rs", "files/other.rs"]);
    assert_eq!(found(&index, "files")[0], "files/other.rs");
}

#[test]
fn matches_the_path_and_several_words() {
    let (_folder, index) = project(&["crates/files/src/lib.rs", "crates/chat/src/lib.rs"]);
    assert_eq!(found(&index, "files/lib"), ["crates/files/src/lib.rs"]);
    assert_eq!(found(&index, "lib chat"), ["crates/chat/src/lib.rs"]);
    assert_eq!(found(&index, "lib").len(), 2);
    assert!(found(&index, "lib nowhere").is_empty());
}

#[test]
fn capitals_match_only_capitals() {
    let (_folder, index) = project(&["README.md", "src/readme.rs"]);
    assert_eq!(found(&index, "readme").len(), 2);
    assert_eq!(found(&index, "README"), ["README.md"]);
}

#[test]
fn says_where_it_matched_in_bytes() {
    let (_folder, index) = project(&["src/save.rs", "é/ünï.rs", "docs/x/plan.md"]);
    let positions = |query: &str| {
        let matches = index.query(query, 1);
        let path = matches[0].path.to_str().unwrap();
        let characters = matches[0].positions.iter();
        let characters = characters.map(|&at| path[at..].chars().next().unwrap());
        (characters.collect::<String>(), matches[0].positions.clone())
    };
    assert_eq!(positions("save"), ("save".into(), vec![4, 5, 6, 7]));
    assert_eq!(positions("sars"), ("sars".into(), vec![4, 5, 9, 10]));
    assert_eq!(positions("docsplan").0, "docsplan");
    assert_eq!(positions("plan docs").0, "docsplan");
    assert_eq!(positions("ünï"), ("ünï".into(), vec![3, 5, 6]));
    assert_eq!(positions("uni").0, "ünï");
    assert!(positions("").1.is_empty());
}

#[test]
fn finds_accents_however_they_are_stored() {
    let (_folder, index) = project(&["re\u{301}sume\u{301}.md", "r\u{e9}sum\u{e9}.txt"]);
    assert_eq!(found(&index, "resume").len(), 2);
    assert_eq!(found(&index, "r\u{e9}sum\u{e9}").len(), 2);
}

#[test]
fn takes_in_single_changes() {
    let (folder, mut index) = project(&["a.rs", "src/b.rs", "src.rs", "src-old/x"]);
    write(folder.path(), "src/new/c.rs", "");
    update(&mut index, &["src/new/c.rs"]);
    fs::remove_file(folder.path().join("a.rs")).unwrap();
    update(&mut index, &["a.rs"]);
    assert_eq!(
        index.paths,
        ["src-old/x", "src.rs", "src/b.rs", "src/new/c.rs"]
    );

    // A renamed folder is told by its two names only.
    fs::rename(folder.path().join("src"), folder.path().join("lib")).unwrap();
    update(&mut index, &["src", "lib"]);
    assert_eq!(
        index.paths,
        ["lib/b.rs", "lib/new/c.rs", "src-old/x", "src.rs"]
    );
    update(&mut index, &["src.rs", "src.rs", "lib", "lib/b.rs"]);
    index.update(&[PathBuf::from("/elsewhere/x")]);
    assert_eq!(index.len(), 4);
}

#[test]
fn takes_in_a_change_of_case() {
    let (folder, mut index) = project(&["readme.md", "src/b.rs"]);
    std::os::unix::fs::symlink("readme.md", folder.path().join("link")).unwrap();
    update(&mut index, &["link"]);
    for (from, to) in [("readme.md", "README.md"), ("src", "Src"), ("link", "LINK")] {
        fs::rename(folder.path().join(from), folder.path().join(to)).unwrap();
        update(&mut index, &[from, to]);
    }
    // The link points to the new name on a disk that doesn't care about case.
    assert!(index.paths.contains(&"README.md".to_string()));
    assert!(index.paths.contains(&"Src/b.rs".to_string()));
}

#[test]
fn takes_in_changed_ignore_files() {
    let (folder, mut index) = project(&["a.log", "src/b.log", "src/c.rs", ".git/HEAD"]);
    write(folder.path(), "src/.gitignore", "*.log\n");
    update(&mut index, &["src/.gitignore"]);
    assert_eq!(index.paths, ["a.log", "src/.gitignore", "src/c.rs"]);
    write(folder.path(), ".ignore", "src\n");
    update(&mut index, &[".ignore"]);
    assert_eq!(index.paths, [".ignore", "a.log"]);
    write(folder.path(), "src/d.rs", "");
    write(folder.path(), ".git/index", "");
    update(&mut index, &["src/d.rs", ".git/index", ".git"]);
    assert_eq!(index.len(), 2);
    fs::remove_file(folder.path().join(".ignore")).unwrap();
    update(&mut index, &[".ignore"]);
    assert_eq!(index.len(), 4);
}

#[test]
fn follows_the_watcher() {
    let (folder, mut index) = project(&["a.rs"]);
    let (sender, receiver) = channel();
    let watcher = crate::watch::watch(folder.path(), move |paths| drop(sender.send(paths)));
    let _watcher = watcher.unwrap();
    // Both ways to store an accent, as the watcher and the disk have to agree on them.
    let names = [
        "src/b.rs",
        "re\u{301}sume\u{301}.md",
        "r\u{e9}sum\u{e9}.txt",
    ];
    let settle = |index: &mut Index| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let wanted = Index::new(folder.path()).unwrap().paths;
            if index.paths == wanted {
                return;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let changed = receiver.recv_timeout(left);
            let changed =
                changed.unwrap_or_else(|_| panic!("{:?} never became {wanted:?}", index.paths));
            index.update(&changed);
        }
    };
    for name in names {
        write(folder.path(), name, "");
        settle(&mut index);
    }
    assert_eq!(index.len(), 4);
    for name in names {
        fs::remove_file(folder.path().join(name)).unwrap();
        settle(&mut index);
    }
    assert_eq!(index.len(), 1);
}
