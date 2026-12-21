//! Renders the plugin's generated files from `actions.toml`, `assets.toml`, `fields.toml` and the profiles.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use zip::write::{SimpleFileOptions, ZipWriter};

use crate::catalog::Catalog;
use crate::{
    action_icons, actions_js, ann, assets, assistant, fields_js, icons, manifest, pi_html,
    plugin_dir, presets, presets_js, profiles, root,
};

#[derive(Debug)]
pub struct Output {
    pub relative_path: String,
    pub contents: String,
}

impl Output {
    fn new(relative_path: &str, contents: String) -> Self {
        Output {
            relative_path: relative_path.to_owned(),
            contents,
        }
    }
}

pub fn render() -> Result<Vec<Output>> {
    let catalog = Catalog::load(&root())?;
    let presets = presets::load(&root(), &catalog)?;

    let mut bundles = profiles::Bundles::load(&root(), &catalog)?;

    let mut outputs = vec![
        Output::new(
            "manifest.json",
            manifest::build(&catalog, &bundles.declarations),
        ),
        Output::new("propertyinspector/fields.js", fields_js::build(&catalog)),
        Output::new("propertyinspector/actions.js", actions_js::build(&catalog)),
        Output::new("propertyinspector/presets.js", presets_js::build(&presets)),
        Output::new(
            "propertyinspector/icons.js",
            icons::build_js(&icons::catalogue(&root())?),
        ),
    ];
    outputs.append(&mut bundles.files);
    let table = assistant::load(&root())?;
    let inspector = pi_html::read(&root())?;
    outputs.extend(assistant::outputs(&table, &catalog, &inspector));
    Ok(outputs)
}

pub fn run(out_dir: &Path) -> Result<()> {
    run_selected(out_dir, true)
}

pub fn run_selected(out_dir: &Path, with_profiles: bool) -> Result<()> {
    let catalog = Catalog::load(&root())?;
    let bundles = profiles::Bundles::load(&root(), &catalog)?;

    if with_profiles {
        let tree = out_dir.join(profiles::PROFILES_DIR);
        if tree.is_dir() {
            std::fs::remove_dir_all(&tree)
                .with_context(|| format!("clearing {}", tree.display()))?;
        }
    }

    let mut archives: BTreeMap<String, Vec<(String, Vec<u8>)>> = BTreeMap::new();
    if with_profiles {
        for (relative_path, png) in bundles.images {
            if let Some((archive, inside)) = profiles::split(&relative_path) {
                archives
                    .entry(archive.to_owned())
                    .or_default()
                    .push((inside.to_owned(), png));
            }
        }
    }

    for output in render()? {
        if let Some((archive, inside)) = profiles::split(&output.relative_path) {
            if with_profiles {
                archives
                    .entry(archive.to_owned())
                    .or_default()
                    .push((inside.to_owned(), output.contents.into_bytes()));
            }
            continue;
        }
        let path = out_dir.join(&output.relative_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&path, &output.contents)
            .with_context(|| format!("writing {}", path.display()))?;
        println!("wrote {}", path.display());
    }

    if with_profiles {
        for (path, entries) in &archives {
            pack(&out_dir.join(path), entries).with_context(|| format!("packing {path}"))?;
        }
        for line in &bundles.summary {
            println!("wrote {line}");
        }
        let count = icons::write(&root(), out_dir)?;
        println!(
            "wrote {count} icons to {}",
            out_dir.join(icons::ICON_DIR).display()
        );
        let count = action_icons::write(&root(), out_dir)?;
        println!(
            "wrote {count} action icons to {}",
            out_dir.join(action_icons::ACTION_ICON_DIR).display()
        );
    }

    // Snapshot tests generate tables into a temp dir that has no art. A real bundle
    // generate, including `--out` of a copied plugin folder, is checked in place.
    if with_profiles {
        let bundle = if out_dir == plugin_dir() || out_dir.join("imgs/plugin.png").is_file() {
            out_dir
        } else {
            return Ok(());
        };
        check_art(bundle)?;
        check_layouts(bundle)?;
        check_annunciator_art(bundle)?;
        check_action_art(bundle)?;
    }
    Ok(())
}

fn pack(path: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }

    let file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut zip = ZipWriter::new(std::io::BufWriter::new(file));
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .last_modified_time(
            zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)
                .expect("1980-01-01 is the start of the MS-DOS epoch a zip stamp counts from"),
        );

    let mut entries: Vec<&(String, Vec<u8>)> = entries.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    for (name, contents) in entries {
        zip.start_file(name, options)
            .with_context(|| format!("starting {name}"))?;
        zip.write_all(contents)
            .with_context(|| format!("writing {name}"))?;
    }
    zip.finish().context("finishing the archive")?;
    Ok(())
}

fn check_action_art(bundle: &Path) -> Result<()> {
    assets::check_art(bundle, &assets::Inputs::load(&root())?)
}

fn check_layouts(bundle: &Path) -> Result<()> {
    let missing: Vec<String> = manifest::layout_paths()
        .into_iter()
        .filter(|relative| !bundle.join(relative).is_file())
        .collect();

    if !missing.is_empty() {
        bail!(
            "manifest.json names custom layouts that are not in the bundle:\n{}",
            missing
                .iter()
                .map(|path| format!("  {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    Ok(())
}

fn check_art(bundle: &Path) -> Result<()> {
    let mut problems = Vec::new();

    for reference in manifest::image_paths() {
        if Path::new(&reference).extension().is_some() {
            problems.push(format!(
                "  {reference} — manifest image paths are extension-less"
            ));
            continue;
        }
        let file: PathBuf = bundle.join(format!("{reference}.png"));
        if !file.is_file() {
            problems.push(format!("  {reference} — no {} on disk", file.display()));
        }
    }

    if !problems.is_empty() {
        bail!(
            "manifest.json refers to art that is missing or misnamed:\n{}\n\n\
             Phase 1 art is placeholder; regenerate it with:\n  \
             cargo xtask placeholder-art",
            problems.join("\n")
        );
    }
    Ok(())
}

fn check_annunciator_art(bundle: &Path) -> Result<()> {
    let catalog = Catalog::load(&root())?;
    let missing: Vec<String> = ann::image_files(&catalog)?
        .into_iter()
        .filter(|relative| !bundle.join(relative).is_file())
        .collect();

    if !missing.is_empty() {
        bail!(
            "{} annunciator frames are missing, starting with:\n{}\n\n\
             Regenerate them with:\n  cargo xtask ann-art",
            missing.len(),
            missing
                .iter()
                .take(5)
                .map(|path| format!("  {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    Ok(())
}
