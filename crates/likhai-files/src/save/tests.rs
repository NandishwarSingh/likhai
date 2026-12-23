use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

use tempfile::{TempDir, tempdir};

use super::*;

fn folder_with(name: &str, content: &[u8]) -> (TempDir, PathBuf) {
    let folder = tempdir().unwrap();
    let path = folder.path().join(name);
    fs::write(&path, content).unwrap();
    (folder, path)
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn load_error(path: &Path) -> LoadError {
    load(path).unwrap_err().downcast::<LoadError>().unwrap()
}

fn run(program: &str, arguments: &[&str], path: &Path) -> String {
    let output = Command::new(program)
        .args(arguments)
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{program} failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn loads_plain_text() {
    let (_folder, path) = folder_with("a.txt", "one\ntwo é\n".as_bytes());
    let loaded = load(&path).unwrap();
    assert_eq!(loaded.text, "one\ntwo é\n");
    assert_eq!(loaded.line_ending, LineEnding::Lf);
    assert!(!loaded.bom);
    assert!(!loaded.read_only);
    assert_eq!(loaded.stamp.size, 11);
}

#[test]
fn says_why_a_file_does_not_open() {
    let (folder, path) = folder_with("a", b"caf\xe9");
    assert!(matches!(load_error(&path), LoadError::NotUtf8));
    assert!(matches!(load_error(folder.path()), LoadError::Folder));

    fs::write(&path, b"PNG\0data").unwrap();
    assert!(matches!(load_error(&path), LoadError::Binary));

    let missing = load_error(&folder.path().join("missing"));
    assert!(matches!(missing, LoadError::Io(error) if error.kind() == ErrorKind::NotFound));

    let pipe = folder.path().join("pipe");
    run("mkfifo", &[], &pipe);
    assert!(matches!(load_error(&pipe), LoadError::NotAFile));
}

#[test]
fn looks_for_nul_in_the_first_8_kb_only() {
    let mut content = vec![b'a'; 8 * 1024];
    content.push(0);
    let (_folder, path) = folder_with("a", &content);
    assert_eq!(load(&path).unwrap().text.len(), 8 * 1024 + 1);

    content[8 * 1024 - 1] = 0;
    fs::write(&path, &content).unwrap();
    assert!(matches!(load_error(&path), LoadError::Binary));
}

#[test]
fn opens_64_mb_and_no_more() {
    let (_folder, path) = folder_with("big", &vec![b'a'; MAX_SIZE as usize]);
    assert_eq!(load(&path).unwrap().text.len() as u64, MAX_SIZE);

    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(MAX_SIZE + 1).unwrap();
    let error = load_error(&path);
    assert!(matches!(error, LoadError::TooLarge { size } if size == MAX_SIZE + 1));
    assert_eq!(
        error.to_string(),
        "the file is 65 MB, and the limit is 64 MB"
    );
}

#[test]
fn unedited_files_come_back_byte_for_byte() {
    let contents: &[&[u8]] = &[
        b"",
        b"no line end",
        b"\n",
        b"\r\n",
        b"\r",
        b"a\nb\n",
        b"a\r\nb\r\n",
        b"a\r\nb",
        b"\xEF\xBB\xBF",
        b"\xEF\xBB\xBFa\r\nb\r\n",
        b"\xEF\xBB\xBFa\nb\r\nc",
        b"a\r\nb\nc\r\nd",
        b"a\nb\r\n\n\r\n\r\r\n\n\r",
        b"same\nsame\r\nsame\nsame\r\n",
        b"old\rmac\rfile",
        b"a\r\r\nb\n\r\n",
    ];
    for content in contents {
        let (folder, path) = folder_with("a", content);
        let loaded = load(&path).unwrap();
        assert!(!loaded.text.contains('\r'));
        let stamp = save(&path, &loaded.text, &loaded.format(), &loaded.stamp).unwrap();
        assert_eq!(fs::read(&path).unwrap(), *content);
        assert!(stamp.same_content(&loaded.stamp));
        assert_eq!(names(folder.path()), ["a"]);
    }
}

#[test]
fn keeps_crlf_and_bom_in_an_edited_file() {
    let (_folder, path) = folder_with("a", b"\xEF\xBB\xBFone\r\ntwo\r\n");
    let loaded = load(&path).unwrap();
    assert_eq!(loaded.text, "one\ntwo\n");
    assert_eq!(loaded.line_ending, LineEnding::Crlf);
    assert!(loaded.bom);
    // The \r\n in the new text stands for pasted text, and must not become \r\r\n.
    let text = "one\nnew\r\ntwo\n";
    save(&path, text, &loaded.format(), &loaded.stamp).unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        b"\xEF\xBB\xBFone\r\nnew\r\ntwo\r\n"
    );
}

#[test]
fn an_edit_leaves_other_mixed_line_ends_alone() {
    let edit = |content: &str, from: &str, to: &str| {
        let (_folder, path) = folder_with("a", content.as_bytes());
        let loaded = load(&path).unwrap();
        let text = loaded.text.replace(from, to);
        assert_ne!(text, loaded.text);
        save(&path, &text, &loaded.format(), &loaded.stamp).unwrap();
        fs::read_to_string(&path).unwrap()
    };
    let content = "a\r\nb\nc\r\nd\ne\r\n";
    assert_eq!(edit(content, "c", "C\nnew"), "a\r\nb\nC\r\nnew\r\nd\ne\r\n");
    assert_eq!(edit(content, "c\n", ""), "a\r\nb\nd\ne\r\n");
    assert_eq!(edit(content, "a\n", "0\na\n"), "0\r\na\r\nb\nc\r\nd\ne\r\n");
    assert_eq!(edit(content, "e\n", "e\nend"), "a\r\nb\nc\r\nd\ne\r\nend");
    // Every line is the same, so a line must not count as both above and below the edit.
    assert_eq!(edit("x\r\nx\nx\r\n", "x\nx\nx\n", "x\n"), "x\r\n");
    assert_eq!(edit("x\r\nx\n", "x\nx\n", "x\nx\nx\nx\n"), "x\r\nx\nx\nx\n");
}

#[test]
fn notices_a_change_with_the_same_size_and_time() {
    let (folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    fs::write(&path, b"two\n").unwrap();
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(loaded.stamp.modified.unwrap()).unwrap();
    let now = fs::metadata(&path).unwrap();
    assert_eq!(now.modified().ok(), loaded.stamp.modified);
    assert_eq!(now.len(), loaded.stamp.size);

    let error = save(&path, "mine\n", &loaded.format(), &loaded.stamp).unwrap_err();
    let SaveError::ChangedOnDisk { current } = error else {
        panic!("expected ChangedOnDisk, got {error}");
    };
    assert_eq!(current.text, "two\n");
    assert_eq!(fs::read(&path).unwrap(), b"two\n");
    assert_eq!(names(folder.path()), ["a"]);

    // Both ways out of it: replace the version that was shown, or whatever is there.
    save(&path, "mine\n", &loaded.format(), &current.stamp).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"mine\n");
    save_anyway(&path, "again\n", &loaded.format()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"again\n");
}

#[test]
fn a_new_time_alone_is_not_a_change() {
    let (_folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    save(&path, "two\n", &loaded.format(), &loaded.stamp).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"two\n");
}

#[test]
fn saves_again_with_the_returned_stamp() {
    let (_folder, path) = folder_with("a", b"one\r\n");
    let loaded = load(&path).unwrap();
    let mut stamp = loaded.stamp;
    for text in ["two\n", "three\n", "", "four"] {
        stamp = save(&path, text, &loaded.format(), &stamp).unwrap();
        let on_disk = load(&path).unwrap();
        assert_eq!(on_disk.text, text);
        assert!(on_disk.stamp.same_content(&stamp));
        assert_eq!(on_disk.stamp.modified, stamp.modified);
    }
}

#[test]
fn keeps_saving_a_file_that_grew_past_the_limit() {
    let (_folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    let text = "a".repeat(MAX_SIZE as usize + 1);
    let stamp = save(&path, &text, &loaded.format(), &loaded.stamp).unwrap();
    let stamp = save(&path, &text[..10], &loaded.format(), &stamp).unwrap();
    assert_eq!(stamp.size, 10);
}

#[test]
fn says_when_the_file_was_deleted_or_became_binary() {
    let (folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    let format = loaded.format();

    fs::write(&path, b"\0\0").unwrap();
    let error = save(&path, "mine\n", &format, &loaded.stamp).unwrap_err();
    assert!(matches!(
        error,
        SaveError::ChangedToUnreadable(LoadError::Binary)
    ));

    fs::remove_file(&path).unwrap();
    let error = save(&path, "mine\n", &format, &loaded.stamp).unwrap_err();
    assert!(matches!(error, SaveError::DeletedOnDisk));
    assert!(names(folder.path()).is_empty());

    save_anyway(&path, "mine\n", &format).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"mine\n");
    assert_eq!(names(folder.path()), ["a"]);

    let error = save_anyway(folder.path(), "mine\n", &format).unwrap_err();
    assert!(matches!(error, SaveError::NotAFile));
}

#[test]
fn keeps_permissions_attributes_and_creation_date() {
    let (_folder, path) = folder_with("run.sh", b"one\n");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
    run("xattr", &["-w", "com.example.note", "kept"], &path);
    run("chmod", &["+a", "everyone allow read,execute"], &path);
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    let created = SystemTime::now() - Duration::from_secs(1_000_000);
    file.set_times(FileTimes::new().set_created(created))
        .unwrap();
    let created = fs::metadata(&path).unwrap().created().unwrap();

    let loaded = load(&path).unwrap();
    save(&path, "two\n", &loaded.format(), &loaded.stamp).unwrap();

    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o7777, 0o751);
    assert_eq!(metadata.created().unwrap(), created);
    assert_eq!(
        run("xattr", &["-p", "com.example.note"], &path).trim(),
        "kept"
    );
    assert!(run("ls", &["-le"], &path).contains("everyone allow read,execute"));
    assert_eq!(fs::read(&path).unwrap(), b"two\n");
}

#[test]
fn an_access_list_that_forbids_deleting_stops_the_save() {
    let (folder, path) = folder_with("a", b"one\n");
    run("chmod", &["+a", "everyone deny delete"], &path);
    let error = save_anyway(&path, "two\n", &Format::default()).unwrap_err();
    let left = names(folder.path());
    run("chmod", &["-N"], &path);
    assert_eq!(left, ["a"]);
    assert_eq!(fs::read(&path).unwrap(), b"one\n");
    assert!(matches!(error, SaveError::Io(error) if error.kind() == ErrorKind::PermissionDenied));
}

#[test]
fn replaces_the_target_of_a_symlink() {
    let (folder, path) = folder_with("real", b"one\n");
    let elsewhere = tempdir().unwrap();
    let first = elsewhere.path().join("first");
    let second = folder.path().join("second");
    symlink("real", &second).unwrap();
    symlink(&second, &first).unwrap();

    let loaded = load(&first).unwrap();
    save(&first, "two\n", &loaded.format(), &loaded.stamp).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"two\n");
    assert!(fs::symlink_metadata(&first).unwrap().is_symlink());
    assert!(fs::symlink_metadata(&second).unwrap().is_symlink());

    // A link to nothing gets its target back.
    fs::remove_file(&path).unwrap();
    save_anyway(&first, "three\n", &loaded.format()).unwrap();
    assert!(fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(names(folder.path()), ["real", "second"]);
    assert_eq!(names(elsewhere.path()), ["first"]);

    let circle = folder.path().join("circle");
    symlink("circle", &circle).unwrap();
    assert!(matches!(
        save_anyway(&circle, "", &loaded.format()),
        Err(SaveError::Io(_))
    ));
}

#[test]
fn does_not_replace_a_read_only_or_locked_file() {
    let (folder, path) = folder_with("a", b"one\n");
    let format = load(&path).unwrap().format();
    let check = || {
        let loaded = load(&path).unwrap();
        assert!(loaded.read_only);
        let error = save(&path, "two\n", &format, &loaded.stamp).unwrap_err();
        assert!(matches!(error, SaveError::ReadOnly));
        let error = save_anyway(&path, "two\n", &format).unwrap_err();
        assert!(matches!(error, SaveError::ReadOnly));
        assert_eq!(fs::read(&path).unwrap(), b"one\n");
        assert_eq!(names(folder.path()), ["a"]);
    };

    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    check();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    run("chflags", &["uchg"], &path);
    check();
    run("chflags", &["nouchg"], &path);
    save_anyway(&path, "two\n", &format).unwrap();
}

#[test]
fn a_failure_at_any_step_changes_nothing() {
    let (folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    for step in [Step::Copied, Step::Written, Step::Synced, Step::Checked] {
        let temp_files = std::cell::Cell::new(0);
        let fail = |reached| {
            temp_files.set(names(folder.path()).len() - 1);
            if reached == step {
                return Err(io::Error::other("full disk"));
            }
            Ok(())
        };
        let expected = Some(&loaded.stamp);
        let error = replace(&path, "two\n", &loaded.format(), expected, &fail).unwrap_err();
        assert_eq!(error.to_string(), "full disk");
        assert_eq!(temp_files.get(), 1, "{step:?}");
        assert_eq!(fs::read(&path).unwrap(), b"one\n", "{step:?}");
        assert_eq!(names(folder.path()), ["a"], "{step:?}");
    }
}

#[test]
fn a_failed_rename_or_an_unwritable_folder_changes_nothing() {
    let (folder, path) = folder_with("a", b"one\n");
    let format = load(&path).unwrap().format();

    let block_rename = |step| {
        if step == Step::Checked {
            fs::remove_file(&path)?;
            fs::create_dir(&path)?;
        }
        Ok(())
    };
    let error = replace(&path, "two\n", &format, None, &block_rename);
    assert!(matches!(error, Err(SaveError::Io(_))));
    assert_eq!(names(folder.path()), ["a"]);
    fs::remove_dir(&path).unwrap();

    fs::write(&path, b"one\n").unwrap();
    fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let error = save_anyway(&path, "two\n", &format);
    fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(error, Err(SaveError::Io(_))));
    assert_eq!(fs::read(&path).unwrap(), b"one\n");
    assert_eq!(names(folder.path()), ["a"]);
}

#[test]
fn notices_a_change_made_while_saving() {
    let (folder, path) = folder_with("a", b"one\n");
    let loaded = load(&path).unwrap();
    let interfere = |step| {
        if step == Step::Synced {
            fs::write(&path, b"agent\n")?;
        }
        Ok(())
    };
    let expected = Some(&loaded.stamp);
    let error = replace(&path, "mine\n", &loaded.format(), expected, &interfere).unwrap_err();
    assert!(matches!(error, SaveError::ChangedOnDisk { current } if current.text == "agent\n"));
    assert_eq!(fs::read(&path).unwrap(), b"agent\n");
    assert_eq!(names(folder.path()), ["a"]);
}
