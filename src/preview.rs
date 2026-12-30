//! Миниатюры фотографий: отправитель делает их сам, до согласия получатель видит только их.

use std::path::Path;

use hyper::body::Bytes;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

const SIDE: u32 = 128;
const MAX_SIDE: u32 = 256;
pub const MAX_BYTES: usize = 100_000;

/// None — это не картинка или её вид не поддерживается.
pub fn make(path: &Path) -> Option<Bytes> {
    let mut decoder = ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut photo = DynamicImage::from_decoder(decoder).ok()?;
    let (width, height) = (photo.width(), photo.height());
    let side = width.min(height);
    photo = photo.crop_imm((width - side) / 2, (height - side) / 2, side, side).thumbnail_exact(SIDE, SIDE);
    photo.apply_orientation(orientation);
    let mut png = std::io::Cursor::new(Vec::new());
    DynamicImage::from(photo.into_rgba8()).write_to(&mut png, ImageFormat::Png).ok()?;
    Some(png.into_inner().into())
}

/// Миниатюру присылает другое устройство: маленький файл не должен развернуться в огромную картинку.
pub fn is_valid(png: &[u8]) -> bool {
    let side = |at: usize| png.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    png.len() <= MAX_BYTES && png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") && [16, 20].iter().all(|&at| side(at).is_some_and(|side| (1..=MAX_SIDE).contains(&side)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_becomes_a_small_square() {
        let path = std::env::temp_dir().join(format!("landrop-preview-{}.jpg", std::process::id()));
        // Середина зелёная, края красные: обрезка должна оставить середину.
        let photo = image::RgbImage::from_fn(900, 300, |x, _| image::Rgb(if (300..600).contains(&x) { [0, 200, 0] } else { [200, 0, 0] }));
        photo.save_with_format(&path, ImageFormat::Jpeg).unwrap();
        let png = make(&path).unwrap();
        assert!(is_valid(&png));
        let small = image::load_from_memory(&png).unwrap().into_rgb8();
        assert_eq!(small.dimensions(), (SIDE, SIDE));
        assert!([4, 64, 123].iter().all(|&x| { let p = small.get_pixel(x, 64); p[1] > 150 && p[0] < 60 }));
        std::fs::write(&path, "это не картинка").unwrap();
        assert!(make(&path).is_none());
        std::fs::remove_file(&path).unwrap();
    }
}
