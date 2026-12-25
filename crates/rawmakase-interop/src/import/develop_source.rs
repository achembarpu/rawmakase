//! Converts Develop settings to an ordinary XMP preset without evaluating Lua.
use super::portable::read;
use crate::xml::escape_attribute;
use anyhow::{Context, Result, ensure};
use std::path::Path;

pub(super) fn template(path: &Path) -> Result<(String, String, String)> {
    let source = String::from_utf8(read(path, 2_000_000)?)?;
    let mut name = None;
    let mut fields = String::new();
    let mut curves = String::new();
    let mut lines = source.trim_start_matches('\u{feff}').lines().map(str::trim);
    let mut settings = false;
    while let Some(line) = lines.next() {
        if settings && line.starts_with('}') {
            break;
        }
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = raw.trim().trim_end_matches(',').trim();
        if !key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            continue;
        }
        if !settings {
            match key {
                "title" => name = string(value).map(str::to_owned),
                "settings" if value == "{" => settings = true,
                _ => {}
            }
            continue;
        }
        if let Some(body) = value.strip_prefix('{') {
            let mut list = body.to_owned();
            // Flat numeric curves are the only tables imported from this format.
            // Skip other nested tables together so their keys cannot become settings.
            let mut depth =
                1 + body.matches('{').count() as isize - body.matches('}').count() as isize;
            while depth > 0 {
                let more = lines.next().context("Unclosed Lightroom template table")?;
                depth += more.matches('{').count() as isize - more.matches('}').count() as isize;
                if key.starts_with("ToneCurve") {
                    list.push_str(more);
                }
            }
            if key.starts_with("ToneCurve") {
                let body = list.trim().trim_end_matches(',').trim_end_matches('}');
                let values = body
                    .split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::parse::<i32>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                ensure!(
                    values.len() >= 4 && values.len().is_multiple_of(2),
                    "Invalid legacy tone curve"
                );
                curves.push_str(&format!("<crs:{key}><rdf:Seq>"));
                for [x, y] in values.as_chunks::<2>().0 {
                    curves.push_str(&format!("<rdf:li>{x}, {y}</rdf:li>"));
                }
                curves.push_str(&format!("</rdf:Seq></crs:{key}>"));
            }
        } else if preset_field(key)
            && (string(value).is_some()
                || value.parse::<f64>().is_ok_and(f64::is_finite)
                || matches!(value, "true" | "false"))
        {
            add_attribute(&mut fields, key, string(value).unwrap_or(value));
        }
    }
    ensure!(
        settings && (!fields.is_empty() || !curves.is_empty()),
        "No Develop settings in Lightroom template"
    );
    Ok((name.unwrap_or_default(), fields, curves))
}

fn string(value: &str) -> Option<&str> {
    value.strip_prefix('"')?.strip_suffix('"')
}

fn preset_field(key: &str) -> bool {
    key == "ProcessVersion"
        || (!crate::xmp::is_metadata_key(key)
            && !key.starts_with("Crop")
            && !key.starts_with("Perspective"))
}

fn add_attribute(out: &mut String, key: &str, value: &str) {
    out.push_str(&format!(r#" crs:{key}="{}""#, escape_attribute(value)));
}

pub(super) fn dng(path: &Path) -> Result<(String, String, String)> {
    // XMP is tag 700 of the main IFD. The shared TIFF reader handles both byte orders
    // and reads only that directory and the bounded packet, without decoding the photo.
    let mut tiff = rawmakase_tiff::Tiff::open(std::fs::File::open(path)?, 0)
        .context("Not a supported DNG TIFF container")?;
    let ifd = tiff
        .ifd(tiff.first)
        .context("Could not read the DNG directory")?;
    let packet = ifd.get(&700).context("DNG has no embedded XMP")?;
    ensure!(
        u64::from(packet.count)
            * packet.type_size().context("Unsupported DNG XMP encoding")? as u64
            <= 8_000_000,
        "DNG XMP is too large"
    );
    let bytes = tiff.raw(packet).context("Could not read DNG XMP")?;
    let text = std::str::from_utf8(&bytes)?.trim_end_matches('\0');
    let crate::xmp::DevelopXmp::Present(text) = crate::xmp::extract_develop_xmp(text)? else {
        anyhow::bail!("DNG has no embedded Develop settings");
    };
    let settings = crate::xmp::parse_photo_settings(path, &text)?;
    let mut fields = String::new();
    for (key, value) in settings.settings.iter().filter(|(k, _)| {
        preset_field(k)
            && (*k == "ProcessVersion" || crate::xmp::preset_write::group_of_key(k).is_some())
    }) {
        if key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            add_attribute(&mut fields, key, value);
        }
    }
    let mut curves = String::new();
    for (key, curve) in &settings.curves {
        if !key.starts_with("ToneCurve") || !key.bytes().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        curves.push_str(&format!("<crs:{key}><rdf:Seq>"));
        for [x, y] in &curve.points {
            curves.push_str(&format!(
                "<rdf:li>{}, {}</rdf:li>",
                (x * 255.).round(),
                (y * 255.).round()
            ));
        }
        curves.push_str(&format!("</rdf:Seq></crs:{key}>"));
    }
    ensure!(
        !fields.is_empty() || !curves.is_empty(),
        "DNG has no reusable Develop controls"
    );
    Ok((String::new(), fields, curves))
}
