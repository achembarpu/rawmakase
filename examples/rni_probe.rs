//! Compare two original RNI styles on RAWmakase's scene and rendered inputs.
//! The camera-input experiment tests linear and encoded white-balanced
//! camera RGB as candidate inputs to the Fujifilm profile.
use anyhow::{Context as _, Result, ensure};
use clap::Parser;
use rawmakase_core::{Cancel, Context, ExportRequest, RawDefaults};
use rawmakase_decode::raw::Raw;
use rawmakase_interop::{
    import::{Destinations, ImportKind, import},
    presets::PresetLibrary,
};
use rawmakase_model::{camera_data::Decode, color::srgb_encode, model::image_frame::ImageFrame};
use rawmakase_model::{
    camera_data::{Metadata, Source},
    camera_profiles::{ProfileLibrary, RgbLook},
    color::srgb_decode,
    lens::lensfun::installed::Handle,
};
use rayon::prelude::*;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use tiff::{
    decoder::Decoder,
    encoder::{TiffEncoder, colortype::RGB16},
    tags::Tag,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    fuji: PathBuf,
    #[arg(long)]
    jpeg: PathBuf,
    #[arg(long)]
    output: PathBuf,
    raw: Vec<PathBuf>,
}

fn portra(pack: PathBuf) -> Result<RgbLook> {
    let scratch = tempfile::tempdir()?;
    let mut pack = zip::ZipArchive::new(File::open(pack)?)?;
    let key = pack
        .file_names()
        .filter_map(Result::ok)
        .find(|key| key.ends_with("negative/100%/kodak-portra-160-v.4-100%.costyle"))
        .context("missing plain Portra 160 V.4 100%")?
        .into_owned();
    let style = String::from_utf8(member(&mut pack, &key, 2_000_000)?)?;
    let (parent, name) = key
        .rsplit_once('/')
        .context("style has no containing folder")?;
    // Both original Portra packs ship this style with a same-stem ICC. The
    // native importer checks its ICCProfile reference when it reads the style.
    let icc = format!(
        "{}.icc",
        name.strip_suffix(".costyle")
            .context("invalid style name")?
    );
    let lookup = format!("{key}.{icc}");
    let data = member(&mut pack, &lookup, 32_000_000)
        .or_else(|_| member(&mut pack, &format!("{parent}/{icc}"), 32_000_000))?;
    let source = scratch.path().join(name);
    std::fs::write(&source, &style)?;
    std::fs::write(scratch.path().join(icc), data)?;
    let presets = PresetLibrary::in_data_dirs(&[scratch.path().to_owned()]);
    let to = Destinations {
        profiles: scratch.path().join("camera-profiles"),
        lens_profiles: scratch.path().join("lens-profiles"),
        presets: presets
            .destination()
            .context("missing preset library")?
            .to_owned(),
    };
    let report = import(ImportKind::Presets, &[source], &to, &presets, &|_| {});
    ensure!(report.imported == 1, "{}", report.details(4));
    let library = presets.load();
    let preset = library
        .presets
        .iter()
        .find(|p| !p.builtin)
        .context("imported style is missing")?;
    let rendered = Metadata {
        source: Source::Rendered,
        ..Default::default()
    };
    let profiles = ProfileLibrary::in_dirs(vec![to.profiles]).listed(&rendered);
    let recipe = preset.apply(
        &Default::default(),
        &rendered,
        &profiles.profiles,
        None,
        &Handle::none(),
    )?;
    recipe
        .profile
        .as_ref()
        .and_then(|p| p.enhanced.as_ref())
        .and_then(|look| look.rgb())
        .cloned()
        .context("Portra style has no installed RGB table")
}

fn member(pack: &mut zip::ZipArchive<File>, key: &str, limit: u64) -> Result<Vec<u8>> {
    let mut entry = pack.by_name(key)?;
    let mut bytes = Vec::new();
    (&mut entry).take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "style entry is too large");
    Ok(bytes)
}

fn sample(look: &RgbLook, encoded: [f32; 3]) -> [f32; 3] {
    look.apply(encoded.map(|v| srgb_decode(v.clamp(0., 1.))))
        .map(srgb_encode)
}

fn write_tiff(path: &Path, dimensions: (u32, u32), rgb: &[[f32; 3]], icc: &[u8]) -> Result<()> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut encoder = TiffEncoder::new(file)?;
    let mut image = encoder.new_image::<RGB16>(dimensions.0, dimensions.1)?;
    image.encoder().write_tag(Tag::IccProfile, icc)?;
    let samples: Vec<_> = rgb
        .par_iter()
        .flat_map_iter(|p| p.map(|x| (x.clamp(0., 1.) * 65535.).round() as u16))
        .collect();
    image.write_data(&samples)?;
    Ok(())
}

fn render(
    context: &Context,
    raw: &Path,
    output: &Path,
    fuji: &RgbLook,
    jpeg: &RgbLook,
) -> Result<()> {
    let source = Raw::open_file(raw)?;
    ensure!(
        source.metadata.make.eq_ignore_ascii_case("Fujifilm"),
        "expected a Fujifilm RAW: {}",
        raw.display()
    );
    let camera = source.develop(Decode::Full(Default::default()), Cancel::NEVER)?;
    let photo = context.open(raw, Cancel::NEVER)?;
    let recipe = photo
        .starting_recipe(&context.raw_defaults(&RawDefaults::default()))?
        .recipe;
    let baseline_path = output.join("baseline.tif");
    let mut request = ExportRequest::new(&baseline_path);
    request.settings.long_edge = Some(1200);
    photo.export(&recipe, &request, Cancel::NEVER, |_| {})?;
    let pixels = image::open(&baseline_path)?.into_rgb16();
    let dimensions = pixels.dimensions();
    let icc = Decoder::new(BufReader::new(File::open(&baseline_path)?))?
        .get_tag_u8_vec(Tag::IccProfile)?;
    let display = pixels.as_raw().as_chunks::<3>().0;
    for (name, transform) in [("fuji-rgb", fuji), ("jpeg-rgb", jpeg)] {
        let out: Vec<_> = display
            .par_iter()
            .map(|px| sample(transform, px.map(|c| f32::from(c) / 65535.)))
            .collect();
        write_tiff(&output.join(format!("{name}.tif")), dimensions, &out, &icc)?;
    }

    // Sample the oriented camera crop at the same output scale. This follows
    // RAW geometry only. Compare against aligned patches if lens correction or
    // a different active area changes the framing in a reference export.
    let frame = ImageFrame::new(&camera);
    let inputs: Vec<_> = (0..dimensions.1)
        .into_par_iter()
        .flat_map_iter(|y| (0..dimensions.0).map(move |x| (x, y)))
        .map(|(x, y)| {
            let [sx, sy] = frame.to_source([
                (x as f32 + 0.5) / dimensions.0 as f32,
                (y as f32 + 0.5) / dimensions.1 as f32,
            ]);
            let sx = (sx.round() as usize).min(camera.width as usize - 1);
            let sy = (sy.round() as usize).min(camera.height as usize - 1);
            camera.pixels[sy * camera.width as usize + sx]
        })
        .collect();
    let clipped = inputs
        .iter()
        .filter(|pixel| pixel.iter().any(|c| !(0.0..=1.0).contains(c)))
        .count();
    let out: Vec<_> = inputs.par_iter().map(|px| sample(fuji, *px)).collect();
    write_tiff(
        &output.join("fuji-camera-linear.tif"),
        dimensions,
        &out,
        &icc,
    )?;
    // Test whether the linear trial's dark result is due to the input
    // transfer curve. This leaves camera primaries and white balance intact.
    let encoded: Vec<_> = inputs
        .par_iter()
        .map(|px| sample(fuji, px.map(srgb_encode)))
        .collect();
    write_tiff(
        &output.join("fuji-camera-encoded.tif"),
        dimensions,
        &encoded,
        &icc,
    )?;
    println!(
        "{}: {:.2}% of camera RGB samples outside the ICC table domain",
        raw.file_name().unwrap_or_default().to_string_lossy(),
        100. * clipped as f64 / inputs.len() as f64
    );
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(!args.raw.is_empty(), "supply at least one original RAF");
    let fuji = portra(args.fuji)?;
    let jpeg = portra(args.jpeg)?;
    let context = Context::builder().build()?;
    std::fs::create_dir(&args.output)?;
    for raw in args.raw {
        let output = args
            .output
            .join(raw.file_stem().context("RAW has no stem")?);
        std::fs::create_dir(&output)?;
        render(&context, &raw, &output, &fuji, &jpeg)?;
    }
    Ok(())
}
