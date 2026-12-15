//! Embed the source git commit in the binary for the About dialog and the
//! generated application icon in the executable's Windows resources.
//!
//! Sets `JIGGLER_GIT_HASH` to the short HEAD hash, suffixed with
//! `+dirty` when the working tree has uncommitted changes, or
//! `unknown` when git / the `.git` directory is unavailable (source
//! tarballs). CI release builds run from a clean checkout, so shipped
//! binaries carry the exact tagged commit they were built from.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[path = "src/icon_art.rs"]
mod icon_art;

/// Icon sizes embedded in the executable's `.ico` resource.
const ICON_SIZES: &[u32] = &[16, 24, 32, 48, 64];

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

    embed_executable_icon();
}

/// Generate the multi-size `.ico` from the tray artwork and embed it as
/// resource group 1 via the Windows SDK resource compiler.
fn embed_executable_icon() {
    println!("cargo:rerun-if-changed=src/icon_art.rs");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is not set"));
    let ico_path = out_dir.join("jiggler.ico");
    fs::write(&ico_path, build_ico(ICON_SIZES)).expect("could not write generated icon");

    let rc_path = out_dir.join("jiggler.rc");
    let ico_for_rc = ico_path.to_string_lossy().replace('\\', "/");
    fs::write(&rc_path, format!("1 ICON \"{ico_for_rc}\"\n"))
        .expect("could not write icon resource script");

    let res_path = out_dir.join("jiggler.res");
    let rc = find_rc().expect(
        "could not find rc.exe from the Windows SDK; install the Windows 10/11 SDK to build",
    );
    let output = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .unwrap_or_else(|error| panic!("could not run {}: {error}", rc.display()));
    if !output.status.success() {
        panic!(
            "rc.exe failed for {}: {}{}",
            rc_path.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

/// Locate the 64-bit `rc.exe` shipped with the Windows SDK.
fn find_rc() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("RC") {
        let candidate = PathBuf::from(explicit);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(bin_dir) = env::var_os("WindowsSdkVerBinPath") {
        let candidate = PathBuf::from(bin_dir).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let mut sdk_roots = Vec::new();
    if let Some(sdk_dir) = env::var_os("WindowsSdkDir") {
        sdk_roots.push(PathBuf::from(sdk_dir).join("bin"));
    }
    for key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = env::var_os(key) {
            sdk_roots.push(
                PathBuf::from(base)
                    .join("Windows Kits")
                    .join("10")
                    .join("bin"),
            );
        }
    }

    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for root in sdk_roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path().join("x64").join("rc.exe");
            if !candidate.is_file() {
                continue;
            }
            let key: Vec<u64> = entry
                .file_name()
                .to_string_lossy()
                .split('.')
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect();
            if best.as_ref().is_none_or(|(best_key, _)| key > *best_key) {
                best = Some((key, candidate));
            }
        }
    }
    if let Some((_, path)) = best {
        return Some(path);
    }
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|directory| directory.join("rc.exe"))
        .find(|candidate| candidate.is_file())
}

/// Build a multi-size Windows `.ico` containing 32bpp BMP DIB images of the
/// ON (green) artwork.
fn build_ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&size| icon_dib(size)).collect();
    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * images.len() as u32;
    for (&size, image) in sizes.iter().zip(&images) {
        let dimension = if size >= 256 { 0 } else { size as u8 };
        ico.push(dimension);
        ico.push(dimension);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(image.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += image.len() as u32;
    }
    for image in images {
        ico.extend_from_slice(&image);
    }
    ico
}

/// Encode one icon size as a 32bpp ICO BMP DIB (bottom-up BGRA pixels plus
/// an all-zero AND mask).
fn icon_dib(size: u32) -> Vec<u8> {
    let rgba = icon_art::icon_pixels(size, true);
    let pixel_bytes = (size * size * 4) as usize;
    let mask_stride = size.div_ceil(32) * 4;
    let mask_bytes = mask_stride * size;
    let mut dib = Vec::with_capacity(40 + pixel_bytes + mask_bytes as usize);
    let side = size as i32;

    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&side.to_le_bytes());
    dib.extend_from_slice(&(side * 2).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&(pixel_bytes as u32 + mask_bytes).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]);

    for row in rgba.as_chunks::<4>().0.rchunks(size as usize) {
        for pixel in row {
            dib.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    dib.resize(dib.len() + mask_bytes as usize, 0);
    dib
}
