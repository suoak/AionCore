//! Bounded, handle-relative capture of a file version, not a live preview path.

#![cfg(unix)]

use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use aionui_api_types::TaskReviewFilePreview;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;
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
    read_fingerprint(root, relative, MAX_BYTES, &mut io::sink())
}

fn read_fingerprint(root: &Path, relative: &str, max_bytes: u64, output: &mut impl Write) -> io::Result<(String, u64)> {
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
    if !before.is_file() || before.nlink() != 1 || before.len() > max_bytes {
        return Err(invalid());
    }
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 32 * 1024];
    let mut input = (&file).take(max_bytes + 1);
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    let after = file.metadata()?;
    if size > max_bytes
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

const MAX_PREVIEW_PACKAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_BODY_XML: u64 = 2 * 1024 * 1024;
const MAX_PREVIEW_CHARS: usize = 12_000;
const WORD: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const STRICT_WORD: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";

pub(crate) fn preview_office(
    root: &Path,
    path: &str,
    expected_hash: &str,
    expected_size: u64,
) -> TaskReviewFilePreview {
    let extension = Path::new(path).extension().and_then(|s| s.to_str()).unwrap_or_default();
    let sheet = extension.eq_ignore_ascii_case("xlsx");
    if !sheet && !extension.eq_ignore_ascii_case("docx") {
        return TaskReviewFilePreview::UnsupportedFormat;
    }
    // The hash and the parser both use this exact read; neither opens the path again.
    let mut bytes = Vec::new();
    match read_fingerprint(root, path, MAX_PREVIEW_PACKAGE_BYTES, &mut bytes) {
        Ok((hash, size)) if hash == expected_hash && size == expected_size => {}
        Ok(_) => return TaskReviewFilePreview::Differs,
        Err(_) => return TaskReviewFilePreview::Unavailable,
    }
    if sheet {
        return crate::task_review_xlsx::preview(&bytes).unwrap_or(TaskReviewFilePreview::Unavailable);
    }
    match extract_word_body(&bytes) {
        Some((text, truncated)) => TaskReviewFilePreview::Ready { text, truncated },
        None => TaskReviewFilePreview::Unavailable,
    }
}

pub(crate) type PreviewArchive<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

pub(crate) fn open_preview_archive(bytes: &[u8]) -> Option<PreviewArchive<'_>> {
    let archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    (archive.len() <= 2048).then_some(archive)
}

pub(crate) fn read_preview_xml(archive: &mut PreviewArchive<'_>, name: &str, limit: u64) -> Option<String> {
    let part = archive.by_name(name).ok()?;
    if part.size() > limit
        || !matches!(
            part.compression(),
            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
        )
    {
        return None;
    }
    let mut xml = String::new();
    part.take(limit + 1).read_to_string(&mut xml).ok()?;
    (xml.len() as u64 <= limit).then_some(xml)
}

fn extract_word_body(bytes: &[u8]) -> Option<(String, bool)> {
    let mut archive = open_preview_archive(bytes)?;
    word_excerpt(&read_preview_xml(&mut archive, "word/document.xml", MAX_BODY_XML)?)
}

fn word_excerpt(xml: &str) -> Option<(String, bool)> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut seen_body = false;
    let mut body_depth = None;
    let mut text_depth = None;
    let mut text = String::new();
    let mut count = 0;
    let mut truncated = false;
    let mut append = |s: &str| {
        if truncated {
            return;
        }
        for c in s.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')) {
            if count == MAX_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            count += 1;
            text.push(c);
        }
    };
    loop {
        let (ns, event) = reader.read_resolved_event().ok()?;
        let word = matches!(ns, ResolveResult::Bound(ns) if [WORD, STRICT_WORD].contains(&ns.as_ref()));
        match event {
            Event::Start(element) => {
                depth += 1;
                if depth > 128 || text_depth.is_some() {
                    return None;
                }
                let name = element.local_name();
                if depth == 1 {
                    if seen_root || !word || name.as_ref() != "document" {
                        return None;
                    }
                    seen_root = true;
                } else if depth == 2 && word && name.as_ref() == "body" {
                    if seen_body {
                        return None;
                    }
                    seen_body = true;
                    body_depth = Some(depth);
                } else if body_depth.is_some() && word {
                    match name.as_ref() {
                        "t" => text_depth = Some(depth),
                        "br" | "cr" => append("\n"),
                        "tab" => append("\t"),
                        _ => {}
                    }
                }
            }
            Event::End(element) => {
                if body_depth.is_some() && word && element.local_name().as_ref() == "p" {
                    append("\n");
                }
                if text_depth == Some(depth) {
                    text_depth = None;
                }
                if body_depth == Some(depth) {
                    body_depth = None;
                }
                depth = depth.checked_sub(1)?;
            }
            Event::Text(content) if text_depth.is_some() => append(&content.xml10_content()),
            Event::CData(content) if text_depth.is_some() => append(&content.xml10_content()),
            Event::GeneralRef(reference) if text_depth.is_some() => {
                if let Some(ch) = reference.resolve_char_ref().ok()? {
                    append(ch.encode_utf8(&mut [0; 4]));
                } else {
                    append(quick_xml::escape::resolve_xml_entity(&reference)?);
                }
            }
            Event::Text(content) if depth == 0 && !content.xml10_content().trim().is_empty() => return None,
            Event::DocType(_) => return None,
            Event::Eof => break,
            _ => {}
        }
    }
    (seen_root && seen_body && depth == 0).then(|| (text.trim_end().to_owned(), truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn docx_package(xml: &str) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("word/document.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(xml.as_bytes()).unwrap();
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn task_review_docx_renders_only_matching_bytes_as_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("review.docx");
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:q="urn:other"><q:t>not in body</q:t><w:body><w:p><w:r><w:t>&lt;b&gt;甲 &amp; &#x4e59;</w:t>
            <w:tab/><w:t>value</w:t><w:br/><w:t>last</w:t></w:r></w:p></w:body></w:document>"#;
        let bytes = docx_package(xml);
        fs::write(&path, &bytes).unwrap();
        let (hash, size) = fingerprint(&root, "review.docx").unwrap();
        assert_eq!(
            preview_office(&root, "review.docx", &hash, size),
            TaskReviewFilePreview::Ready {
                text: "<b>甲 & 乙\tvalue\nlast".into(),
                truncated: false
            }
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(&path, docx_package(&xml.replace("last", "replacement"))).unwrap();
        assert_eq!(
            preview_office(&root, "review.docx", &hash, size),
            TaskReviewFilePreview::Differs
        );
        assert_eq!(
            preview_office(&root, "review.csv", &hash, size),
            TaskReviewFilePreview::UnsupportedFormat
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            preview_office(&root, "review.docx", &hash, size),
            TaskReviewFilePreview::Unavailable
        );
    }

    #[test]
    fn task_review_docx_bounds_text_and_rejects_dtd_or_oversize_body() {
        let xml = format!(
            r#"<document xmlns="http://purl.oclc.org/ooxml/wordprocessingml/main">
            <body><p><r><t>{}</t></r></p></body></document>"#,
            "甲".repeat(MAX_PREVIEW_CHARS + 1)
        );
        let (text, truncated) = extract_word_body(&docx_package(&xml)).unwrap();
        assert!(truncated);
        assert_eq!(text.chars().count(), MAX_PREVIEW_CHARS);
        let dtd = format!(r#"<!DOCTYPE document [<!ENTITY val SYSTEM "file:///not-a-preview">]>{xml}"#);
        assert_eq!(extract_word_body(&docx_package(&dtd)), None);
        assert_eq!(
            extract_word_body(&docx_package(&" ".repeat(MAX_BODY_XML as usize + 1))),
            None
        );
        assert_eq!(
            word_excerpt(r#"<document xmlns="urn:foreign"><body><t>not Word</t></body></document>"#),
            None
        );
        assert_eq!(
            word_excerpt(
                r#"<document xmlns="http://purl.oclc.org/ooxml/wordprocessingml/main">
            <body><p><t>unclosed"#
            ),
            None
        );
    }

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
