//! Where the socket is, and who may talk to it.
//!
//! Whoever can write to the socket can open files in the app, and whoever can
//! put another socket in its place sees what is opened. So the folder keeps
//! everyone else out, and both sides check it.

use std::{
    env,
    fs::{self, DirBuilder},
    io,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
};

use rustix::process::geteuid;

/// The most macOS takes: 104 bytes with the zero at the end.
const MAX_PATH: usize = 103;

/// The socket the app listens on and the terminal connects to.
pub fn default_path() -> PathBuf {
    path_for(env::home_dir().as_deref(), &env::temp_dir())
}

fn path_for(home: Option<&Path>, temporary: &Path) -> PathBuf {
    if let Some(home) = home.filter(|home| home.is_absolute()) {
        let path = home.join("Library/Application Support/likhai/likhai.sock");
        if path.as_os_str().len() <= MAX_PATH {
            return path;
        }
    }
    // The user is in the name because a temporary folder may be shared.
    temporary.join(format!("likhai-{}/likhai.sock", geteuid().as_raw()))
}

pub fn folder_of(socket: &Path) -> io::Result<&Path> {
    socket
        .parent()
        .filter(|folder| folder.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the socket needs a full path, not {}", socket.display()),
            )
        })
}

pub fn make_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    check_folder(folder)
}

/// Refuses a folder where somebody else could put a socket of their own.
pub fn check_folder(folder: &Path) -> io::Result<()> {
    let me = geteuid().as_raw();
    // A link has an owner too, who can make it lead somewhere else.
    let link = fs::symlink_metadata(folder)?;
    let there = fs::metadata(folder)?;
    let problem = if !there.is_dir() {
        "isn't a folder"
    } else if link.uid() != me || there.uid() != me {
        "belongs to another user"
    } else if there.mode() & 0o022 != 0 {
        "can be changed by other users, fix it with chmod 700"
    } else {
        return Ok(());
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {problem}", folder.display()),
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn the_socket_is_in_the_home_folder() {
        assert_eq!(
            path_for(Some(Path::new("/Users/me")), Path::new("/tmp")),
            Path::new("/Users/me/Library/Application Support/likhai/likhai.sock")
        );
    }

    #[test]
    fn a_long_home_falls_back_to_the_temporary_folder() {
        let rest = "/Library/Application Support/likhai/likhai.sock".len();
        let longest = format!("/{}", "h".repeat(MAX_PATH - rest - 1));
        assert!(path_for(Some(Path::new(&longest)), Path::new("/tmp")).starts_with(&longest));

        let too_long = format!("{longest}h");
        let path = path_for(Some(Path::new(&too_long)), Path::new("/tmp"));
        assert!(path.starts_with("/tmp"));
        assert!(path.ends_with("likhai.sock"));
        assert_eq!(path, path_for(None, Path::new("/tmp")));
    }

    #[test]
    fn the_folder_is_made_for_its_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a/b");
        make_folder(&folder).unwrap();
        assert_eq!(fs::metadata(&folder).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_folder_others_can_write_to_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o770, 0o707] {
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).unwrap();
            let error = make_folder(dir.path()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn a_folder_of_someone_else_is_refused() {
        // Root owns this one, and only root can write to it.
        let refused = check_folder(Path::new("/usr")).is_err();
        assert_eq!(refused, !geteuid().is_root());
    }
}
