//! Converts between paths and the `file://` addresses servers use.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use lsp_types::Uri;

/// The `file://` address of an absolute path.
pub fn path_to_uri(path: &Path) -> anyhow::Result<Uri> {
    ensure!(path.is_absolute(), "{} is not absolute", path.display());
    let mut text = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            text.push(byte as char);
        } else {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text.parse()
        .with_context(|| format!("{} has no address", path.display()))
}

/// The path of a `file://` address, or `None` for any other kind.
///
/// Servers escape addresses in their own ways, so compare paths, not addresses.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    let path = path.split(['?', '#']).next()?;
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut left = path.as_bytes();
    while let Some((&byte, rest)) = left.split_first() {
        if byte == b'%' {
            let digits = std::str::from_utf8(rest.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(digits, 16).ok()?);
            left = &rest[2..];
        } else {
            bytes.push(byte);
            left = rest;
        }
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_survive_the_round_trip() {
        for path in ["/a/b.rs", "/with space/@scope/[id].tsx", "/é/100%/#?.css"] {
            let uri = path_to_uri(Path::new(path)).unwrap();
            assert_eq!(uri_to_path(&uri).unwrap(), Path::new(path), "{uri:?}");
        }
    }

    #[test]
    fn escapes_what_an_address_cannot_hold() {
        let uri = path_to_uri(Path::new("/a b/é.rs")).unwrap();
        assert_eq!(uri.as_str(), "file:///a%20b/%C3%A9.rs");
        assert!(path_to_uri(Path::new("a.rs")).is_err());
    }

    #[test]
    fn reads_addresses_escaped_differently() {
        let uri: Uri = "file:///p/%40scope/a%3ab.ts".parse().unwrap();
        assert_eq!(uri_to_path(&uri).unwrap(), Path::new("/p/@scope/a:b.ts"));
        let uri: Uri = "https://example.com/a".parse().unwrap();
        assert_eq!(uri_to_path(&uri), None);
    }
}
