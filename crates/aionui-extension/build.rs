//! Precompute the embedded builtin-skills corpus fingerprint at build time.
//!
//! Startup used to hash the whole embedded corpus (~7 MB) on every launch just
//! to decide whether the on-disk `builtin-skills/.version` marker is current.
//! The corpus is compiled into the binary, so the digest is a build-time
//! constant. The algorithm here must stay byte-for-byte identical to the
//! runtime implementation in `skill_service.rs`; a unit test compares both.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn collect(dir: &Path, root: &Path, files: &mut Vec<(String, PathBuf)>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("read corpus entry");
        let path = entry.path();
        let file_type = entry.file_type().expect("corpus entry type");
        if file_type.is_dir() {
            collect(&path, root, files);
        } else if file_type.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            let normalized = relative.to_string_lossy().replace('\\', "/");
            files.push((normalized, path));
        } else {
            panic!("unsupported builtin-skills corpus entry: {}", path.display());
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.join("../aionui-app/assets/builtin-skills");
    println!("cargo:rerun-if-changed={}", root.display());

    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    files.sort_by(|(left, _), (right, _)| left.cmp(right));

    let mut hasher = Sha256::new();
    for (relative_path, path) in files {
        println!("cargo:rerun-if-changed={}", path.display());
        let contents = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        hasher.update(relative_path.as_bytes());
        hasher.update([0]);
        hasher.update((contents.len() as u64).to_le_bytes());
        hasher.update([0]);
        hasher.update(&contents);
        hasher.update([0xff]);
    }
    let digest = hasher.finalize();
    let fingerprint = hex::encode(&digest[..12]);
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("builtin_skills_fingerprint.txt");
    std::fs::write(out, fingerprint).expect("write fingerprint");
}
