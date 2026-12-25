//! Reads portable preset sources for the shared preset importer.
use super::{Found, ImportKind, Summary, gather};
use crate::camera_profiles::{self, LutSpace};
use crate::xml::{escape_attribute, escape_text, ns::CRS, xmpmeta};
use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const EXTENSIONS: &[&str] = &[
    "xmp",
    "cube",
    "png",
    "icc",
    "icm",
    "costyle",
    "costylepack",
    "zip",
    "lrtemplate",
    "dng",
    "spi3d",
    "3dl",
    "adjustments",
];
pub(super) const ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const ICC_BYTES: u64 = 32_000_000;

pub(super) fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Expand only the archive's supported files into a private directory. A pack
/// may contain Capture One packs, which are expanded under the same byte budget.
pub(super) fn expand(
    archive: &Found,
    staged: &Path,
    remaining: &mut u64,
    summary: &mut Summary,
) -> Vec<Found> {
    let source = &archive.path;
    let Some(stem) = source.file_stem() else {
        return Vec::new();
    };
    let folder = staged.join(stem);
    let capture_one = extension(source) == "costylepack";
    let expanded = (|| -> Result<()> {
        let file = File::open(source)?;
        ensure!(
            file.metadata()?.len() <= ARCHIVE_BYTES,
            "Preset archive is too large"
        );
        let mut zip = zip::ZipArchive::new(file)?;
        ensure!(zip.len() <= 8192, "Preset archive has too many entries");
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            if !entry.is_file() || entry.is_symlink() {
                continue;
            }
            let Some(name) = entry.enclosed_name() else {
                summary.fail(source, "Archive contains a path outside the pack");
                continue;
            };
            if entry.name()?.contains(['\\', ':']) || name.components().any(|part| {
                !matches!(part, std::path::Component::Normal(name) if !name.to_string_lossy().starts_with('.') && name != "__MACOSX")
            }) { continue; }
            let ext = extension(&name);
            let wanted = if capture_one {
                matches!(ext.as_str(), "costyle" | "icc" | "icm")
            } else {
                (EXTENSIONS.contains(&ext.as_str())
                    || (ext == "plist" && name.ancestors().any(|p| extension(p) == "adjustments")))
                    && !matches!(ext.as_str(), "zip" | "dng")
            };
            if !wanted {
                continue;
            }
            let size = entry.size();
            ensure!(
                size <= ENTRY_BYTES.min(*remaining),
                "Preset archive exceeds its extraction limit"
            );
            let target = folder.join(&name);
            fs::create_dir_all(target.parent().context("Archive entry has no parent")?)?;
            let mut out = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(out) => out,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    summary.fail(
                        source,
                        format!("Duplicate archive entry {}", name.display()),
                    );
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            *remaining -= size;
            let copied = io::copy(&mut (&mut entry).take(size + 1), &mut out);
            match copied {
                Ok(bytes) if bytes == size => {}
                result => {
                    drop(out);
                    fs::remove_file(&target)?;
                    summary.fail(
                        source,
                        format!("Could not extract {}: {result:?}", name.display()),
                    );
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = expanded {
        summary.fail(source, format!("{error:#}"));
    }
    if !folder.is_dir() {
        return Vec::new();
    }
    let mut found = gather(ImportKind::Presets, &[folder]);
    if capture_one {
        found.retain(|file| extension(&file.path) == "costyle");
    }
    if !archive.chosen {
        for file in &mut found {
            file.folder = archive.folder.join(&file.folder);
        }
    }
    found
}

pub(super) fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "Preset source is too large");
    Ok(bytes)
}

struct Style {
    name: String,
    icc: Option<PathBuf>,
    grain: Option<f32>,
    size: Option<f32>,
    omitted: Vec<String>,
}

fn read_style(path: &Path, fallback: &str) -> Result<Style> {
    let text = String::from_utf8(read(path, 2_000_000)?)?;
    let doc = roxmltree::Document::parse(text.trim_start_matches('\u{feff}'))?;
    let root = doc.root_element();
    ensure!(root.has_tag_name("SL"), "Expected a Capture One style");
    let fields: std::collections::BTreeMap<_, _> = root
        .children()
        .filter(|node| node.has_tag_name("E"))
        .filter_map(|node| Some((node.attribute("K")?, node.attribute("V")?)))
        .collect();
    let name = fields
        .get("Name")
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_owned();
    let slider = |key| -> Result<Option<f32>> {
        let Some(value) = fields.get(key) else {
            return Ok(None);
        };
        let value: f32 = value.parse().with_context(|| format!("Invalid {key}"))?;
        ensure!(value.is_finite(), "Invalid {key}");
        Ok(Some(value.clamp(0., 100.)))
    };
    let icc = fields
        .get("ICCProfile")
        .map(|profile| -> Result<_> {
            ensure!(
                !profile.contains(['/', '\\', ':'])
                    && matches!(extension(Path::new(profile)).as_str(), "icc" | "icm"),
                "Invalid Capture One ICC reference"
            );
            let mut joined = path.as_os_str().to_os_string();
            joined.push(format!(".{profile}"));
            let joined = PathBuf::from(joined);
            let named = path.with_file_name(profile);
            if joined.is_file() {
                Ok(joined)
            } else if named.is_file() {
                Ok(named)
            } else {
                anyhow::bail!("Missing Capture One ICC profile {profile}")
            }
        })
        .transpose()?;
    let omitted = fields
        .keys()
        .filter(|key| {
            !matches!(
                **key,
                "Name"
                    | "UUID"
                    | "StyleSource"
                    | "ICCProfile"
                    | "FilmGrainAmount"
                    | "FilmGrainGranularity"
            )
        })
        .map(|key| (*key).to_owned())
        .collect();
    Ok(Style {
        name,
        icc,
        grain: slider("FilmGrainAmount")?,
        size: slider("FilmGrainGranularity")?,
        omitted,
    })
}

pub(super) fn style_profiles(sources: &[Found]) -> std::collections::HashSet<PathBuf> {
    sources
        .iter()
        .filter(|source| extension(&source.path) == "costyle")
        .filter_map(|source| read_style(&source.path, "").ok()?.icc)
        .collect()
}

fn sample_icc(path: &Path) -> Result<(usize, Vec<[f32; 3]>)> {
    use moxcms::{
        ColorProfile, DataColorSpace, InterpolationMethod, Layout, RenderingIntent,
        TransformOptions,
    };
    let profile = ColorProfile::new_from_slice(&read(path, ICC_BYTES)?)?;
    ensure!(
        profile.color_space == DataColorSpace::Rgb,
        "Expected an RGB ICC profile"
    );
    let srgb = ColorProfile::new_srgb();
    let transform = |rendering_intent| {
        profile.create_transform_f32(
            Layout::Rgb,
            &srgb,
            Layout::Rgb,
            TransformOptions {
                rendering_intent,
                interpolation_method: InterpolationMethod::Tetrahedral,
                ..Default::default()
            },
        )
    };
    let transform = match transform(profile.rendering_intent) {
        Err(moxcms::CmsError::UnsupportedProfileConnection)
            if profile.lut_a_to_b_perceptual.is_some() =>
        {
            transform(RenderingIntent::Perceptual)?
        }
        result => result?,
    };
    let size = 33usize;
    let scale = (size - 1) as f32;
    let input: Vec<_> = (0..size.pow(3))
        .map(|i| [i % size, i / size % size, i / (size * size)].map(|v| v as f32 / scale))
        .collect();
    let mut output = vec![[0.; 3]; input.len()];
    transform.transform(input.as_flattened(), output.as_flattened_mut())?;
    Ok((size, output))
}

/// A normal preset referencing the same look the profile library installed.
/// The preset owns its name and controls even when the LUT is shared.
pub(super) fn preset(
    file: &Found,
    profiles: &Path,
    summary: &mut Summary,
) -> Result<Option<(String, String)>> {
    let path = &file.path;
    let fallback = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported preset");
    let ext = extension(path);
    if matches!(ext.as_str(), "lrtemplate" | "dng") {
        let (name, attributes, children) = if ext == "dng" {
            let result = super::develop_source::dng(path)?;
            summary.notes.push((path.clone(), "Copied global Develop controls and curves. Photo-specific data and look profiles were skipped".into()));
            result
        } else {
            super::develop_source::template(path)?
        };
        let name = if name.is_empty() { fallback } else { &name };
        return Ok(Some(preset_xml(file, name, &attributes, &children)));
    }
    let style = (ext == "costyle")
        .then(|| read_style(path, fallback))
        .transpose()?;
    let mut photomator = (ext == "plist")
        .then(|| super::photomator::preset(path))
        .transpose()?;
    let name = photomator
        .as_ref()
        .map(|p| p.name.as_str())
        .or_else(|| style.as_ref().map(|s| s.name.as_str()))
        .unwrap_or(fallback)
        .to_owned();
    let icc = style
        .as_ref()
        .and_then(|s| s.icc.as_deref())
        .or_else(|| matches!(ext.as_str(), "icc" | "icm").then_some(path.as_path()));
    if ext == "png" && !file.chosen {
        match camera_profiles::found_hald(path) {
            None => return Ok(None),
            Some(found) => found?,
        }
    }
    let source = path.with_file_name(format!("{}.cube", crate::presets::user::file_name(&name)));
    let range = [[0.; 3], [1.; 3]];
    let mut amount = 1.;
    let installed = if let Some(preset) = &mut photomator {
        if let Some(table) = preset.table.take() {
            amount = table.amount;
            Some(camera_profiles::import_sampled_lut(
                &source,
                table.size,
                table.domain,
                table.samples,
                profiles,
                LutSpace::Srgb,
            )?)
        } else {
            None
        }
    } else if let Some(icc) = icc {
        let (size, samples) = sample_icc(icc)?;
        Some(camera_profiles::import_sampled_lut(
            &source,
            size,
            range,
            samples,
            profiles,
            LutSpace::Srgb,
        )?)
    } else if matches!(ext.as_str(), "spi3d" | "3dl") {
        let (size, samples) = super::lut_sources::from_path(path, &ext)?;
        Some(camera_profiles::import_sampled_lut(
            path,
            size,
            range,
            samples,
            profiles,
            LutSpace::Srgb,
        )?)
    } else if matches!(ext.as_str(), "cube" | "png") {
        Some(
            camera_profiles::import_into_dir(std::slice::from_ref(path), profiles, LutSpace::Srgb)?
                .into_iter()
                .next()
                .context("No LUT was imported")?,
        )
    } else if style.is_some() {
        None
    } else {
        anyhow::bail!("Unsupported preset format");
    };
    let mut notes = Vec::new();
    if icc.is_some() {
        notes.push("ICC sampled as an sRGB look. Camera calibration and vendor base curves are outside the look".to_owned());
    }
    let mut attributes = String::new();
    let grain = style
        .as_ref()
        .map(|p| (p.grain, p.size))
        .or_else(|| photomator.as_ref().map(|p| (p.grain, p.size)));
    if let Some((grain, size)) = grain {
        if let Some(amount) = grain {
            attributes.push_str(&format!(r#" crs:GrainAmount="{amount}""#));
        }
        if let Some(size) = size {
            attributes.push_str(&format!(r#" crs:GrainSize="{size}""#));
        }
        if grain.is_some() || size.is_some() {
            notes.push("Grain uses RAWmakase's amount and size controls".into());
        }
    }
    if let Some(style) = &style {
        if !style.omitted.is_empty() {
            notes.push(format!(
                "Skipped Capture One settings: {}",
                style.omitted.join(", ")
            ));
        }
    }
    if photomator.is_some() {
        notes.push("Photomator LUTs use an sRGB interpretation in RAWmakase".into());
        if photomator.as_ref().is_some_and(|p| p.omitted) {
            notes.push("Skipped Photomator controls outside the LUT and grain".into());
        }
    }
    ensure!(
        installed.is_some() || !attributes.is_empty(),
        "Style has no supported settings"
    );
    let mut look = String::new();
    if let Some(installed) = installed {
        let cube = installed.cube.context("Imported profile is not a look")?;
        summary.profiles += usize::from(!cube.already);
        let xml = fs::read_to_string(&installed.path)?;
        let doc = roxmltree::Document::parse(&xml)?;
        let uuid = doc
            .descendants()
            .find_map(|node| node.attribute((CRS, "UUID")))
            .context("Imported look has no UUID")?;
        // The UUID resolves the current profile even after Manage Profiles renames it.
        let look_name = escape_attribute(&name);
        let uuid = escape_attribute(uuid);
        look = format!(
            r#"<crs:Look><rdf:Description crs:Name="{look_name}" crs:UUID="{uuid}" crs:Amount="{amount}"/></crs:Look>"#
        );
        summary.cubes.push((path.clone(), cube));
    }
    if !notes.is_empty() {
        summary.notes.push((path.clone(), notes.join(". ")));
    }
    Ok(Some(preset_xml(file, &name, &attributes, &look)))
}

fn preset_xml(file: &Found, name: &str, attributes: &str, look: &str) -> (String, String) {
    let group = file
        .folder
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported presets");
    let group = escape_text(group);
    let title = escape_text(name);
    let xml = xmpmeta(&format!(
        r#"  <rdf:Description rdf:about="" xmlns:crs="{CRS}" crs:PresetType="Normal" crs:SupportsAmount="True" crs:HasSettings="True"{attributes}>
    <crs:Name><rdf:Alt><rdf:li xml:lang="x-default">{title}</rdf:li></rdf:Alt></crs:Name>
    <crs:Group><rdf:Alt><rdf:li xml:lang="x-default">{group}</rdf:li></rdf:Alt></crs:Group>
    {look}
  </rdf:Description>"#
    ));
    (
        format!("{}.xmp", crate::presets::user::file_name(name)),
        xml,
    )
}
