use super::engine::{Result, err};
use image::{
    DynamicImage, GrayImage, ImageReader, Luma,
    imageops::{self, FilterType},
};
use ort::{session::Session, value::Tensor};
use std::path::Path;

/// `need` gets the size of the decoded picture in bytes, its width and height. It
/// says how many bytes the whole operation holds at its peak, as measured.
pub fn read(path: &Path, need: impl Fn(f64, u32, u32) -> f64) -> Result<DynamicImage> {
    use image::ImageDecoder;
    let mut reader = ImageReader::open(path)
        .map_err(err)?
        .with_guessed_format()
        .map_err(err)?;
    // The checks below replace the default limits.
    reader.no_limits();
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| "Tento formát obrázku nelze otevřít.".to_string())?;
    let (w, h) = decoder.dimensions();
    let pixels = w as u64 * h as u64;
    if pixels == 0 || pixels > 400_000_000 {
        return Err("Vyber obrázek do 400 megapixelů.".into());
    }
    // Running out of memory later would close QUANT. Saving needs up to 8 bytes
    // for each pixel, even for a gray picture.
    let peak = need(decoder.total_bytes() as f64, w, h).max(pixels as f64 * 8.) + 64e6;
    if Vec::<u8>::new().try_reserve_exact(peak as usize).is_err() {
        return Err("Na tak velký obrázek není dost volné paměti.".into());
    }
    let orientation = decoder.orientation().map_err(err)?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(err)?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Resizing goes through a copy with 16 bytes for each pixel, reduced in one direction.
pub fn resize_need(size: f64, w: u32, h: u32, to: u32) -> f64 {
    let part = f64::from(to) / f64::from(w.max(h).max(1));
    if part >= 1. {
        return 3. * size;
    }
    2. * size + 16. * f64::from(w) * f64::from(h) * part
}

pub(crate) fn session(model: &Path) -> Result<Session> {
    let mut dll = crate::engine::tool("onnxruntime.dll");
    if !dll.is_absolute() {
        #[cfg(windows)]
        {
            dll = std::path::Path::new(
                &std::env::var_os("SystemRoot").ok_or("Chybí složka Windows.")?,
            )
            .join("System32/onnxruntime.dll");
        }
        #[cfg(not(windows))]
        {
            dll = crate::engine::tool_file_name("onnxruntime.dll").into();
        }
    }
    static ENV: std::sync::OnceLock<Result<ort::environment::Environment>> =
        std::sync::OnceLock::new();
    let env = ENV
        .get_or_init(|| {
            ort::init_from(dll)
                .map_err(|e| format!("ONNX Runtime není dostupný. {e}"))?
                .build()
                .map_err(err)
        })
        .as_ref()
        .map_err(Clone::clone)?;
    Session::builder(env)
        .map_err(err)?
        .with_intra_threads(4)
        .map_err(err)?
        .commit_from_file(model)
        .map_err(err)
}

pub fn cutout(img: DynamicImage, model: &Path) -> Result<DynamicImage> {
    let mut session = session(model)?;
    const N: usize = 320;
    const AREA: usize = N * N;
    let small = img
        .resize_exact(N as _, N as _, FilterType::Lanczos3)
        .to_rgb8();
    let peak = small.as_raw().iter().copied().max().unwrap_or(1).max(1) as f32;
    let mut input = vec![0f32; AREA * 3];
    for (i, p) in small.pixels().enumerate() {
        for c in 0..3 {
            input[i + AREA * c] =
                (p[c] as f32 / peak - [0.485, 0.456, 0.406][c]) / [0.229, 0.224, 0.225][c];
        }
    }
    let tensor = Tensor::from_array(([1usize, 3, N, N], input)).map_err(err)?;
    let outputs = session.run(ort::inputs![tensor]).map_err(err)?;
    let (_, data) = outputs[0].try_extract_tensor::<f32>().map_err(err)?;
    let lo = data.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = data.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    if hi - lo < 0.00001 {
        return Err("Nedaří se rozpoznat popředí. Zkus výraznější objekt.".into());
    }
    let mask = GrayImage::from_raw(
        N as _,
        N as _,
        data.iter()
            .map(|v| ((v - lo) * 255. / (hi - lo)).round() as u8)
            .collect(),
    )
    .ok_or("Neplatná maska.")?;
    let mut pixels = img.into_rgba8();
    let mask = imageops::resize(
        &mask,
        pixels.width(),
        pixels.height(),
        FilterType::CatmullRom,
    );
    for (p, a) in pixels.pixels_mut().zip(mask.pixels()) {
        p[3] = ((p[3] as u16 * a[0] as u16 + 127) / 255) as u8;
    }
    Ok(DynamicImage::ImageRgba8(pixels))
}

pub fn resize(img: DynamicImage, edge: u32) -> DynamicImage {
    if img.width().max(img.height()) <= edge {
        img
    } else {
        img.resize(edge, edge, FilterType::Lanczos3)
    }
}

pub fn save(img: DynamicImage, path: &Path, ext: &str) -> Result<()> {
    if ext == "jpg" {
        let mut pixels = img.into_rgba8();
        for p in pixels.pixels_mut() {
            let a = p[3] as u16;
            for c in &mut p.0[..3] {
                *c = (255 - ((255 - *c as u16) * a + 127) / 255) as u8
            }
        }
        let rgb = DynamicImage::ImageRgba8(pixels).into_rgb8();
        let file = std::fs::File::create(path).map_err(err)?;
        image::codecs::jpeg::JpegEncoder::new_with_quality(file, 92)
            .encode_image(&rgb)
            .map_err(err)
    } else {
        img.save(path).map_err(err)
    }
}

pub fn qr(text: &str) -> Result<DynamicImage> {
    if text.trim().is_empty() {
        return Err("Zadej odkaz nebo text.".into());
    }
    let qr =
        qrcode::QrCode::new(text.as_bytes()).map_err(|_| "Text je pro QR kód příliš dlouhý.")?;
    let width = qr.width() as u32;
    let scale = (1024 / (width + 8)).max(4);
    let side = (width + 8) * scale;
    let img = GrayImage::from_fn(side, side, |x, y| {
        let (x, y) = (x / scale, y / scale);
        let black = (4..width + 4).contains(&x)
            && (4..width + 4).contains(&y)
            && qr[((x - 4) as _, (y - 4) as _)] == qrcode::Color::Dark;
        Luma([if black { 0 } else { 255 }])
    });
    Ok(DynamicImage::ImageLuma8(img))
}
#[test]
fn too_much_work_is_refused_before_it_starts() {
    let path = std::env::temp_dir().join(format!("quant-memory-{}.png", std::process::id()));
    image::RgbaImage::new(1_000, 1_000).save(&path).unwrap();
    let (fits, refused) = (read(&path, |size, _, _| 3. * size), read(&path, |_, _, _| 1e18));
    let _ = std::fs::remove_file(&path);
    assert!(fits.is_ok());
    assert!(refused.unwrap_err().contains("paměti"));
    // A large result needs far more than a small one.
    assert_eq!(resize_need(300., 10, 10, 5), 1400.);
    assert_eq!(resize_need(300., 10, 10, 1), 760.);
    assert_eq!(resize_need(300., 10, 10, 20), 900.);
}
#[test]
fn panoramas_over_the_old_limit_open() {
    let path = std::env::temp_dir().join(format!("quant-panorama-{}.png", std::process::id()));
    image::GrayImage::new(33_000, 1_600).save(&path).unwrap();
    let small = read(&path, |size, w, h| resize_need(size, w, h, 16_384)).map(|img| resize(img, 16_384));
    let _ = std::fs::remove_file(&path);
    assert_eq!(small.unwrap().width(), 16_384);
}
