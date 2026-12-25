//! Additional RGB-grid interchange formats. Rows are normalized into the model's
//! red-fastest order before the profile library writes the look.
use super::portable::read;
use anyhow::{Context, Result, ensure};
use std::path::Path;

pub(super) fn from_path(path: &Path, extension: &str) -> Result<(usize, Vec<[f32; 3]>)> {
    let text = String::from_utf8(read(path, 64_000_000)?)?;
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty());
    if extension == "spi3d" {
        spi3d(&mut lines)
    } else {
        three_dl(lines)
    }
}

fn spi3d<'a>(lines: &mut impl Iterator<Item = &'a str>) -> Result<(usize, Vec<[f32; 3]>)> {
    let ints = |line: &str| {
        line.split_whitespace()
            .map(str::parse::<usize>)
            .collect::<std::result::Result<Vec<_>, _>>()
    };
    ensure!(
        lines.next() == Some("SPILUT 1.0"),
        "Expected SPI3D version 1.0"
    );
    ensure!(
        ints(lines.next().context("Missing SPI3D channels")?)? == [3, 3],
        "Expected RGB SPI3D"
    );
    let dimensions = ints(lines.next().context("Missing SPI3D dimensions")?)?;
    let n = *dimensions.first().context("Missing SPI3D grid size")?;
    ensure!(
        (2..=128).contains(&n) && dimensions == [n, n, n],
        "Expected a uniform cubic SPI3D grid"
    );
    let mut samples = vec![None; n.pow(3)];
    for line in lines {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [r, g, b, red, green, blue] = fields.as_slice() else {
            anyhow::bail!("Invalid SPI3D row")
        };
        let (r, g, b) = (
            r.parse::<usize>()?,
            g.parse::<usize>()?,
            b.parse::<usize>()?,
        );
        ensure!(r < n && g < n && b < n, "SPI3D coordinate outside its grid");
        let rgb = [
            red.parse::<f32>()?,
            green.parse::<f32>()?,
            blue.parse::<f32>()?,
        ];
        ensure!(rgb.iter().all(|v| v.is_finite()), "Invalid SPI3D value");
        ensure!(
            samples[(b * n + g) * n + r].replace(rgb).is_none(),
            "Duplicate SPI3D coordinate"
        );
    }
    Ok((
        n,
        samples
            .into_iter()
            .collect::<Option<_>>()
            .context("Incomplete SPI3D grid")?,
    ))
}

fn three_dl<'a>(lines: impl Iterator<Item = &'a str>) -> Result<(usize, Vec<[f32; 3]>)> {
    let mut samples = Vec::new();
    let mut shaper = Vec::new();
    let mut mesh = None;
    for line in lines {
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            [kind] if kind.eq_ignore_ascii_case("3DMESH") => {}
            [kind, level, bits] if kind.eq_ignore_ascii_case("mesh") => {
                let (level, bits) = (level.parse::<u32>()?, bits.parse::<u32>()?);
                ensure!(
                    (1..=6).contains(&level) && (8..=16).contains(&bits) && mesh.is_none(),
                    "Unsupported 3DL Mesh definition"
                );
                mesh = Some(((1usize << level) + 1, bits));
            }
            [r, g, b] => {
                ensure!(samples.len() < 128usize.pow(3), "3DL grid is too large");
                samples.push([r.parse::<u16>()?, g.parse::<u16>()?, b.parse::<u16>()?]);
            }
            values
                if shaper.is_empty() && samples.is_empty() && (4..=128).contains(&values.len()) =>
            {
                shaper = values
                    .iter()
                    .map(|value| value.parse::<u16>())
                    .collect::<std::result::Result<_, _>>()?;
            }
            _ => anyhow::bail!("Unsupported 3DL row"),
        }
    }
    let n = (2..=128usize)
        .find(|n| n.pow(3) == samples.len())
        .context("Incomplete 3DL grid")?;
    let peak = samples.iter().flatten().copied().max().unwrap_or(0);
    let bits = if let Some((declared, bits)) = mesh {
        ensure!(declared == n, "3DL Mesh does not match its grid");
        bits
    } else {
        [8, 10, 12, 14, 16]
            .into_iter()
            .find(|&bits| u32::from(peak) < 1u32 << bits)
            .unwrap_or(16)
    };
    let scale = ((1u32 << bits) - 1) as f32;
    ensure!(
        f32::from(peak) <= scale,
        "3DL sample exceeds declared precision"
    );
    if !shaper.is_empty() {
        ensure!(
            shaper.len() == n && shaper.windows(2).all(|pair| pair[0] < pair[1]),
            "Invalid 3DL input grid"
        );
        let max = f32::from(*shaper.last().unwrap());
        // 3DL stores code values for its input grid. Only uniformly spaced
        // grids can be represented exactly by the shared sampled-LUT API.
        ensure!(
            shaper
                .iter()
                .enumerate()
                .all(|(i, v)| (f32::from(*v) - i as f32 * max / (n - 1) as f32).abs() <= 1.),
            "Non-uniform 3DL input grids are unsupported"
        );
    }
    let nodes = (0..n.pow(3))
        .map(|i| {
            let input = (i % n * n + i / n % n) * n + i / (n * n);
            samples[input].map(|v| f32::from(v) / scale)
        })
        .collect();
    Ok((n, nodes))
}
