//! Bounded, handle-relative capture of a file version, not a live preview path.

#![cfg(unix)]

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use rustix::fs::{Mode, OFlags, open, openat};
use sha2::{Digest, Sha256};

const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn is_office_relative_path(path: &str) -> bool {
    if path.len() > 1024
        || path.chars().any(|c| c.is_control() || matches!(c, '\\' | ':'))
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("docx") || ext.eq_ignore_ascii_case("xlsx"))
}

pub(crate) fn fingerprint(root: &Path, relative: &str) -> io::Result<(String, u64)> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    if !root.is_absolute() || !is_office_relative_path(relative) {
        return Err(invalid());
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = open("/", dir_flags, Mode::empty())?;
    for part in root.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => dir = openat(&dir, name, dir_flags, Mode::empty())?,
            _ => return Err(invalid()),
        }
    }
    let mut pieces = relative.rsplitn(2, '/');
    let leaf = pieces.next().ok_or_else(invalid)?;
    if let Some(parents) = pieces.next() {
        for name in parents.split('/') {
            dir = openat(&dir, name, dir_flags, Mode::empty())?;
        }
    }
    // Open once, don't follow links, and don't block opening a FIFO.
    let fd = openat(
        &dir,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let before = file.metadata()?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 32 * 1024];
    let mut input = (&file).take(MAX_BYTES + 1);
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        hash.update(&buffer[..count]);
    }
    let after = file.metadata()?;
    if size > MAX_BYTES
        || size != before.len()
        || size != after.len()
        || after.nlink() != 1
        || (before.mtime(), before.mtime_nsec(), before.ctime(), before.ctime_nsec())
            != (after.mtime(), after.mtime_nsec(), after.ctime(), after.ctime_nsec())
    {
        return Err(invalid());
    }
    Ok((hex::encode(hash.finalize()), size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn captures_the_actual_bytes_and_new_version_without_writing_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        let file = root.join("nested/报告.DOCX");
        fs::write(&file, b"abc").unwrap();
        assert_eq!(
            fingerprint(&root, "nested/报告.DOCX").unwrap(),
            (
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
                3
            )
        );
        assert_eq!(fs::read(&file).unwrap(), b"abc");
        fs::write(&file, b"def").unwrap();
        assert_ne!(
            fingerprint(&root, "nested/报告.DOCX").unwrap().0,
            hex::encode(Sha256::digest(b"abc"))
        );
    }

    #[test]
    fn refuses_noncanonical_references_and_incorrect_types() {
        for path in [
            "",
            "/x.docx",
            "../x.xlsx",
            "./x.docx",
            "a//x.docx",
            "a/../x.docx",
            "a\\x.docx",
            "x.docx:ads",
            "x.log",
            "x.docx\n",
        ] {
            assert!(!is_office_relative_path(path), "{path:?}");
        }
        assert!(is_office_relative_path("交付/报表.xlsx"));
    }

    #[test]
    fn refuses_linked_entries_directories_and_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("sample.docx");
        fs::write(&target, b"not in the workspace").unwrap();
        symlink(&target, root.join("symlink.docx")).unwrap();
        symlink(outside.path(), root.join("alias")).unwrap();
        fs::hard_link(&target, root.join("hardlink.docx")).unwrap();
        fs::create_dir(root.join("directory.docx")).unwrap();
        File::create(root.join("big.xlsx"))
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        for name in [
            "symlink.docx",
            "alias/sample.docx",
            "hardlink.docx",
            "directory.docx",
            "big.xlsx",
        ] {
            assert!(fingerprint(&root, name).is_err(), "{name}");
        }
        assert!(fingerprint(&root.join("alias"), "sample.docx").is_err());
    }
}
