//! What each way of typing `likhai` asks for.

use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt as _, fs::symlink},
    path::Path,
};

use likhai_cli::{Command, HELP, Request, Target, parse};
use tempfile::TempDir;

/// A folder with the file `a.rs` and the folder `src` in it.
fn project() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "").unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    dir
}

fn read(folder: &Path, args: &[&str]) -> Result<Command, String> {
    parse(args.iter().map(OsString::from), folder)
}

fn request(folder: &Path, args: &[&str]) -> Request {
    match read(folder, args) {
        Ok(Command::Open(request)) => request,
        other => panic!("{args:?} gave {other:?}"),
    }
}

/// The one path asked for, relative to the folder, with its line and column.
fn one(folder: &Path, arg: &str) -> (String, Option<u32>, Option<u32>) {
    let mut paths = request(folder, &[arg]).paths;
    assert_eq!(paths.len(), 1);
    let Target { path, line, column } = paths.remove(0);
    let path = path.strip_prefix(folder).unwrap().to_str().unwrap();
    (path.to_owned(), line, column)
}

#[test]
fn no_path_is_the_current_folder() {
    let dir = project();
    let dir = dir.path();
    for args in [&[][..], &["."], &["--"], &["./"], &["src/.."]] {
        let request = request(dir, args);
        assert!(!request.wait);
        assert_eq!(request.paths.len(), 1);
        assert_eq!(request.paths[0].path, dir, "{args:?}");
    }
}

#[test]
fn flags() {
    let dir = project();
    let dir = dir.path();
    for args in [["-w", "a.rs"], ["--wait", "a.rs"], ["a.rs", "--wait"]] {
        assert!(request(dir, &args).wait, "{args:?}");
    }
    assert!(!request(dir, &["a.rs"]).wait);
    for flag in ["-h", "--help"] {
        assert_eq!(read(dir, &["a.rs", flag]), Ok(Command::Help));
    }
    for flag in ["-V", "--version"] {
        assert_eq!(read(dir, &[flag]), Ok(Command::Version));
    }
    for flag in ["--wait", "--help", "--version"] {
        assert!(HELP.contains(flag));
    }
}

#[test]
fn an_unknown_flag_is_named() {
    let dir = project();
    for flag in ["--wiat", "-x", "-", "-wh", "--wait=yes"] {
        let error = read(dir.path(), &["a.rs", flag]).unwrap_err();
        assert!(error.contains(flag), "{error}");
    }
}

#[test]
fn two_dashes_end_the_flags() {
    let dir = project();
    let request = request(dir.path(), &["-w", "--", "--help", "--"]);
    assert!(request.wait);
    let paths: Vec<_> = request
        .paths
        .into_iter()
        .map(|target| target.path)
        .collect();
    assert_eq!(paths, [dir.path().join("--help"), dir.path().join("--")]);
}

#[test]
fn lines_and_columns() {
    let dir = project();
    let dir = dir.path();
    let a = |line, column| ("a.rs".to_owned(), line, column);
    assert_eq!(one(dir, "a.rs"), a(None, None));
    assert_eq!(one(dir, "a.rs:120"), a(Some(120), None));
    assert_eq!(one(dir, "a.rs:120:7"), a(Some(120), Some(7)));
    assert_eq!(one(dir, "a.rs:12:0"), a(Some(12), Some(1)));
    assert_eq!(one(dir, "a.rs:99999999999"), a(Some(u32::MAX), None));
    assert_eq!(one(dir, "new.rs:3").0, "new.rs");
    // None of these has a line.
    for name in ["a.rs:", "a.rs:x", "a.rs:+1", ":120", "src/:120"] {
        assert_eq!(one(dir, name), (name.to_owned(), None, None));
    }
}

#[test]
fn a_real_name_wins_over_a_line() {
    let dir = project();
    let dir = dir.path();
    fs::write(dir.join("a.rs:120"), "").unwrap();
    let odd = |line| ("a.rs:120".to_owned(), line, None);
    assert_eq!(one(dir, "a.rs:120"), odd(None));
    assert_eq!(one(dir, "a.rs:120:7"), odd(Some(7)));
    assert_eq!(one(dir, "a.rs:121").1, Some(121));
}

#[test]
fn dots_are_resolved_without_the_file() {
    let dir = project();
    let dir = dir.path();
    assert_eq!(one(dir, "./src/.././new.rs").0, "new.rs");
    assert_eq!(one(dir, "gone/../new.rs").0, "new.rs");
    let up = request(&dir.join("src"), &["../new.rs"]);
    assert_eq!(up.paths[0].path, dir.join("new.rs"));
    let root = request(dir, &["/../usr"]);
    assert_eq!(root.paths[0].path, Path::new("/usr"));
}

#[test]
fn above_a_link_is_above_where_it_leads() {
    let dir = project();
    let dir = dir.path().canonicalize().unwrap();
    fs::create_dir(dir.join("src/deep")).unwrap();
    symlink(dir.join("src/deep"), dir.join("link")).unwrap();
    assert_eq!(one(&dir, "link/../new.rs").0, "src/new.rs");
    assert_eq!(one(&dir, "link/new.rs").0, "link/new.rs");
}

#[test]
fn a_new_file_needs_its_folder() {
    let dir = project();
    let dir = dir.path();
    assert_eq!(one(dir, "src/new.rs").0, "src/new.rs");
    for name in [
        "gone/new.rs",
        "gone/new.rs:3",
        "a.rs/new.rs",
        "gone/",
        "a.rs/",
    ] {
        let error = read(dir, &[name]).unwrap_err();
        assert!(error.contains("no folder"), "{name}: {error}");
    }
    assert!(read(dir, &[""]).is_err());
}

#[test]
fn a_folder_has_no_lines_and_cant_be_waited_for() {
    let dir = project();
    let dir = dir.path();
    assert_eq!(one(dir, "src").0, "src");
    assert!(read(dir, &["src:12"]).unwrap_err().contains("src"));
    for args in [&["--wait"][..], &["--wait", "src"], &["-w", "a.rs", "."]] {
        let error = read(dir, args).unwrap_err();
        assert!(error.contains("--wait"), "{error}");
    }
}

#[test]
fn names_dont_have_to_be_utf8() {
    let name = OsStr::from_bytes(b"\xff\xfe:12");
    let Ok(Command::Open(request)) = parse([name.to_owned()], Path::new("/usr")) else {
        panic!("not opened");
    };
    let path = Path::new("/usr").join(OsStr::from_bytes(b"\xff\xfe"));
    assert_eq!(request.paths[0].path, path);
    assert_eq!(request.paths[0].line, Some(12));
}
