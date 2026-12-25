//! Photomator collections carry editable controls and may embed an RGB LUT.
//! Keep the table and grain separate in RAWmakase presets.
use super::{Found, Summary, portable::read};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use plist::Value;
use std::io::Cursor;
use std::path::Path;

fn plist(path: &Path) -> Result<Value> {
    Ok(Value::from_reader(Cursor::new(read(path, 64_000_000)?))?)
}

fn identifier(id: &Value) -> Result<&str> {
    let id = id.as_string().context("Invalid Photomator identifier")?;
    ensure!(
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
        "Invalid Photomator identifier"
    );
    Ok(id)
}

pub(super) fn expand(file: &Found, summary: &mut Summary) -> Vec<Found> {
    let path = &file.path;
    let mut found = Vec::new();
    let result = (|| -> Result<()> {
        let manifest = plist(&path.join("Adjustments-LibraryInfo.plist"))?;
        let collections = manifest
            .as_dictionary()
            .and_then(|d| d.get("collections-list"))
            .and_then(Value::as_array)
            .context("Missing Photomator collections")?;
        ensure!(collections.len() <= 8192, "Too many Photomator collections");
        for collection in collections {
            let result = (|| -> Result<()> {
                let id = identifier(collection)?;
                let group = plist(&path.join("collections").join(format!("{id}.plist")))?;
                let group = group
                    .as_dictionary()
                    .context("Invalid Photomator collection")?;
                let title = group
                    .get("meta")
                    .and_then(Value::as_dictionary)
                    .and_then(|m| m.get("PXTKitPresetsGroupDescriptiveNameKey"))
                    .or_else(|| group.get("name"))
                    .and_then(Value::as_string)
                    .unwrap_or(id);
                let title = crate::presets::user::file_name(title);
                let entries = group
                    .get("presets-list")
                    .and_then(Value::as_array)
                    .context("Missing Photomator preset list")?;
                ensure!(
                    found.len() + entries.len() <= 8192,
                    "Too many Photomator presets"
                );
                for entry in entries {
                    match identifier(entry) {
                        Ok(id) => found.push(Found {
                            path: path.join("presets").join(format!("{id}.plist")),
                            folder: file.folder.join(&title),
                            chosen: true,
                        }),
                        Err(error) => summary.fail(path, error.to_string()),
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                summary.fail(path, format!("{error:#}"));
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        summary.fail(path, format!("{error:#}"));
    }
    found
}

pub(super) struct Table {
    pub size: usize,
    pub domain: [[f32; 3]; 2],
    pub samples: Vec<[f32; 3]>,
    pub amount: f32,
}

pub(super) struct Preset {
    pub name: String,
    pub table: Option<Table>,
    pub grain: Option<f32>,
    pub size: Option<f32>,
    pub omitted: bool,
}

pub(super) fn preset(path: &Path) -> Result<Preset> {
    let plist = plist(path)?;
    let record = plist.as_dictionary().context("Invalid Photomator preset")?;
    let name = record
        .get("name")
        .and_then(Value::as_string)
        .context("Missing Photomator preset name")?
        .to_owned();
    let properties = record
        .get("properties")
        .and_then(Value::as_array)
        .context("Missing Photomator properties")?;
    let data = properties
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|p| p.get("key").and_then(Value::as_string) == Some("ColorAdjustmentData"))
        .and_then(|p| p.get("value"))
        .and_then(Value::as_data)
        .context("Missing Photomator adjustments")?;
    let envelope: serde_json::Value = serde_json::from_slice(data)?;
    let adjustments = envelope[1]
        .as_object()
        .context("Unsupported Photomator settings")?;
    let enabled = |value: &serde_json::Value| {
        value["E"]
            .as_bool()
            .unwrap_or(value["E"].as_u64() == Some(1))
    };
    let table = if let Some(lut) = adjustments.get("cL").map(|v| &v[1]).filter(|v| enabled(v)) {
        let entry = &lut["cL"][1];
        ensure!(
            entry["d"].as_u64() == Some(3),
            "Only embedded 3D Photomator LUTs are supported"
        );
        let size = entry["s"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| (2..=128).contains(v))
            .context("Invalid Photomator LUT size")?;
        let encoded = entry["D"].as_str().context("Missing Photomator LUT data")?;
        let bytes = STANDARD.decode(encoded)?;
        ensure!(
            bytes.len() == size.pow(3) * 12,
            "Invalid Photomator LUT sample count"
        );
        let samples = bytes
            .as_chunks::<12>()
            .0
            .iter()
            .map(|sample| {
                let rgb = sample.as_chunks::<4>().0;
                [rgb[0], rgb[1], rgb[2]].map(f32::from_le_bytes)
            })
            .collect();
        let domain = [
            serde_json::from_value(entry["m"].clone())?,
            serde_json::from_value(entry["M"].clone())?,
        ];
        let amount = lut["a"].as_f64().unwrap_or(1.).clamp(0., 2.) as f32;
        Some(Table {
            size,
            domain,
            samples,
            amount,
        })
    } else {
        None
    };
    let grain = adjustments.get("g").map(|v| &v[1]).filter(|v| enabled(v));
    Ok(Preset {
        name,
        table,
        grain: grain
            .and_then(|v| v["i"].as_f64())
            .map(|v| (v * 100.).clamp(0., 100.) as f32),
        size: grain
            .and_then(|v| v["s"].as_f64())
            .map(|v| (v * 100.).clamp(0., 100.) as f32),
        omitted: adjustments
            .iter()
            .any(|(key, value)| key != "cL" && key != "g" && enabled(&value[1])),
    })
}
