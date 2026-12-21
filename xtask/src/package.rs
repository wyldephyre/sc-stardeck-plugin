//! `cargo xtask package`: a `.streamDeckPlugin` with a fresh build number, so it updates in place.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _, Result};
use zip::write::{SimpleFileOptions, ZipWriter};

use crate::manifest::{PLUGIN_NAME, PLUGIN_UUID};

// 2026-01-01T00:00:00Z; seconds from here fit a 32-bit version component for decades.
const EPOCH: Duration = Duration::from_secs(1_767_225_600);

const TARGET: &str = "x86_64-pc-windows-msvc";
const BINARY: &str = "sc-streamdeck.exe";

pub fn run(out: Option<PathBuf>, skip_build: bool, build_only: bool) -> Result<()> {
    let bundle = crate::plugin_dir();
    crate::generate::run_selected(&bundle, true)?;

    if !skip_build {
        build_binary()?;
        let built = crate::root()
            .join("target")
            .join(TARGET)
            .join("release")
            .join(BINARY);
        std::fs::copy(&built, bundle.join(BINARY))
            .with_context(|| format!("staging {} into the bundle", built.display()))?;
    }
    if build_only {
        println!("built {}", bundle.join(BINARY).display());
        return Ok(());
    }
    if !bundle.join(BINARY).is_file() {
        bail!("the bundle has no {BINARY}; run without --skip-build");
    }

    let version = format!("{}.{}", env!("CARGO_PKG_VERSION"), build_number()?);
    let out = out.unwrap_or_else(|| {
        crate::root()
            .join("dist")
            .join(format!("{PLUGIN_NAME}.streamDeckPlugin"))
    });
    write_package(&bundle, &out, &version)?;

    println!("wrote {} — {PLUGIN_NAME} {version}", out.display());
    println!("open it to install, or to update an installed {PLUGIN_NAME} in place");
    Ok(())
}

fn build_binary() -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    if !cfg!(windows) {
        command.arg("xwin");
    }
    command
        .args([
            "build",
            "--release",
            "--target",
            TARGET,
            "-p",
            "sc-streamdeck",
        ])
        .current_dir(crate::root());
    // One `--config` so Cargo keeps `.cargo/config.toml`'s `+crt-static` and every remap.
    // Separate `--config` entries replace the array instead of appending to it.
    command.arg("--config").arg(windows_rustflags_config());
    let status = command.status().context(
        "running cargo to build the plugin binary (cargo-xwin is needed outside Windows)",
    )?;
    if !status.success() {
        bail!("building the plugin binary failed ({status})");
    }
    Ok(())
}

/// `--remap-path-prefix` flags that keep build-machine paths (the home folder with its user name,
/// the checkout) out of the shipped binary.
fn remapped_paths() -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        flags.push(format!(
            "--remap-path-prefix={}=/build",
            home.to_string_lossy()
        ));
    }
    flags.push(format!(
        "--remap-path-prefix={}=/stardeck",
        crate::root().display()
    ));
    flags
}

/// The Windows plugin links the C runtime statically and remaps build paths. Both have to
/// land in one rustflags array, or a later `--config` drops the earlier flags.
fn windows_rustflags_config() -> String {
    let mut flags = vec!["-C".to_owned(), "target-feature=+crt-static".to_owned()];
    flags.extend(remapped_paths());
    let encoded = flags
        .iter()
        .map(|flag| format!("{flag:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("target.{TARGET}.rustflags=[{encoded}]")
}

fn build_number() -> Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("the system clock is before 1970")?;
    Ok(now.saturating_sub(EPOCH).as_secs())
}

fn write_package(bundle: &Path, out: &Path, version: &str) -> Result<()> {
    let mut files = Vec::new();
    collect(bundle, &mut files)?;
    files.sort();

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let file = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut zip = ZipWriter::new(std::io::BufWriter::new(file));
    // Stored: the workspace builds `zip` without compressors, and the art is PNG already.
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let root = format!("{PLUGIN_UUID}.sdPlugin");

    for path in files {
        let relative = path
            .strip_prefix(bundle)
            .expect("collected from under the bundle")
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let contents = if relative == "manifest.json" {
            stamp(&path, version)?
        } else {
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?
        };
        zip.start_file(format!("{root}/{relative}"), options)?;
        std::io::Write::write_all(&mut zip, &contents)?;
    }
    zip.finish()?;
    Ok(())
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

fn stamp(manifest: &Path, version: &str) -> Result<Vec<u8>> {
    let text = std::fs::read_to_string(manifest)
        .with_context(|| format!("reading {}", manifest.display()))?;
    let mut json: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
    json["Version"] = serde_json::Value::String(version.to_owned());
    Ok(serde_json::to_vec_pretty(&json)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_rustflags_keep_crt_static_and_every_remap() {
        let config = windows_rustflags_config();
        assert!(
            config.contains("target-feature=+crt-static"),
            "the shipped plugin must not depend on VCRUNTIME140.dll: {config}"
        );
        assert!(
            config.contains("--remap-path-prefix="),
            "build paths must be remapped: {config}"
        );
        assert!(
            config.contains("/stardeck"),
            "the checkout path must be remapped: {config}"
        );
        assert_eq!(
            config.matches("target-feature=+crt-static").count(),
            1,
            "{config}"
        );
    }

    #[test]
    fn build_numbers_count_up_and_fit_a_version_component() {
        let number = build_number().expect("a sane clock");
        assert!(number > 0, "the epoch is in the past");
        assert!(number < u64::from(i32::MAX as u32), "{number}");
    }

    #[test]
    fn a_package_holds_the_bundle_under_its_directory_with_the_version_stamped() {
        let temp = tempfile::tempdir().expect("a temp dir");
        let bundle = temp.path().join("bundle");
        std::fs::create_dir_all(bundle.join("imgs")).expect("dirs");
        std::fs::write(
            bundle.join("manifest.json"),
            r#"{"Name":"X","Version":"0.1.0.0"}"#,
        )
        .expect("manifest");
        std::fs::write(bundle.join("imgs/a.png"), b"png").expect("art");
        let out = temp.path().join("X.streamDeckPlugin");

        write_package(&bundle, &out, "0.1.0.42").expect("packs");

        let mut archive =
            zip::ZipArchive::new(std::fs::File::open(&out).expect("opens")).expect("a zip");
        let root = format!("{PLUGIN_UUID}.sdPlugin");
        let mut names: Vec<String> = archive.file_names().map(str::to_owned).collect();
        names.sort();
        assert_eq!(
            names,
            [
                format!("{root}/imgs/a.png"),
                format!("{root}/manifest.json")
            ]
        );

        let mut manifest = String::new();
        std::io::Read::read_to_string(
            &mut archive
                .by_name(&format!("{root}/manifest.json"))
                .expect("present"),
            &mut manifest,
        )
        .expect("utf-8");
        let json: serde_json::Value = serde_json::from_str(&manifest).expect("json");
        assert_eq!(json["Version"], "0.1.0.42");
        assert_eq!(json["Name"], "X");
    }
}
