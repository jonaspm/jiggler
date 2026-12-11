//! Embed the source git commit in the binary for the About dialog.
//!
//! Sets `JIGGLER_GIT_HASH` to the short HEAD hash, suffixed with
//! `+dirty` when the working tree has uncommitted changes, or
//! `unknown` when git / the `.git` directory is unavailable (source
//! tarballs). CI release builds run from a clean checkout, so shipped
//! binaries carry the exact tagged commit they were built from.

use std::process::Command;

/// Run `git` with `args`; `Some(trimmed stdout)` only on clean success.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Watch the refs `HEAD` currently points at so a new commit (which
/// rewrites the branch ref file, not `.git/HEAD`) reruns this script.
fn watch_head_refs() {
    let head = std::fs::read_to_string(".git/HEAD").unwrap_or_default();
    let head = head.trim();
    println!("cargo:rerun-if-changed=.git/HEAD");
    if let Some(reference) = head.strip_prefix("ref: ") {
        println!("cargo:rerun-if-changed=.git/{reference}");
        println!("cargo:rerun-if-changed=.git/packed-refs");
    }
}

fn main() {
    watch_head_refs();

    let hash = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    let dirty = git(&["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
    let value = if dirty && hash != "unknown" {
        format!("{hash}+dirty")
    } else {
        hash
    };
    println!("cargo:rustc-env=JIGGLER_GIT_HASH={value}");
}
