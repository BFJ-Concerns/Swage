//! A smaller copy of a picture that is too large to be sent to a model.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use swage_core::ImageKind;

/// A picture is drawn or copied no longer than this in pixels, which is as
/// far as providers scale one down before a model reads it.
pub(super) const LONGEST_EDGE: f32 = 1568.0;
/// The most pixels it is given. Even a picture that does not compress at all
/// is then small enough for a result to carry.
pub(super) const MOST_PIXELS: f32 = 1_700_000.0;

/// The largest file a picture is sent as it is. As base64, which is how it
/// travels, that is the 5 MB the strictest provider takes for one image.
const MOST_BYTES_SENT: usize = 5 * 1024 * 1024 / 4 * 3;
/// The longest side a provider takes. It refuses the request over one longer.
const MOST_EDGE_SENT: u32 = 8000;

/// The largest file a smaller copy is made of. It is held in memory.
pub(super) const MOST_PICTURE_BYTES: u64 = 256 * 1024 * 1024;

const JPEG_QUALITY: u8 = 88;

/// Whether every provider that takes pictures takes this one as it is.
pub(super) fn can_be_sent(bytes: &[u8], kind: &ImageKind) -> bool {
    bytes.len() <= MOST_BYTES_SENT
        && kind
            .dimensions
            .is_none_or(|(width, height)| width.max(height) <= MOST_EDGE_SENT)
}

/// A copy of a picture that can be sent in its place.
pub(super) struct SmallerCopy {
    pub bytes: Vec<u8>,
    /// Whether the file says its picture is seen another way up than its
    /// pixels are stored, or mirrored. The copy's pixels are as it is seen.
    pub turned: bool,
}

/// The same picture, no larger than a model is shown one, turned the way up
/// its file says. An animation gives its first frame. `None` for a file that
/// cannot be decoded, or not within the memory a picture may take.
pub(super) fn smaller_copy(bytes: &[u8]) -> Option<SmallerCopy> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    let (width, height) = (picture.width() as f32, picture.height() as f32);
    let scale = (LONGEST_EDGE / width.max(height)).min((MOST_PIXELS / (width * height)).sqrt());
    if scale < 1.0 {
        picture = scaled(&picture, scale);
    }
    picture.apply_orientation(orientation);

    let mut bytes = encoded(&picture)?;
    // One that is see-through and full of detail hardly compresses.
    while bytes.len() > MOST_BYTES_SENT {
        picture = scaled(&picture, 0.75);
        bytes = encoded(&picture)?;
    }
    Some(SmallerCopy {
        bytes,
        turned: orientation != Orientation::NoTransforms,
    })
}

fn scaled(picture: &DynamicImage, scale: f32) -> DynamicImage {
    let edge = |pixels: u32| ((pixels as f32 * scale) as u32).max(1);
    picture.resize_exact(
        edge(picture.width()),
        edge(picture.height()),
        FilterType::Triangle,
    )
}

fn encoded(picture: &DynamicImage) -> Option<Vec<u8>> {
    let mut copy = Cursor::new(Vec::new());
    if is_see_through(picture) {
        // JPEG has no way to say so, and what is drawn in white on nothing
        // would be lost.
        let picture = DynamicImage::from(picture.to_rgba8());
        picture.write_to(&mut copy, ImageFormat::Png).ok()?;
    } else {
        picture
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut copy, JPEG_QUALITY))
            .ok()?;
    }
    Some(copy.into_inner())
}

fn is_see_through(picture: &DynamicImage) -> bool {
    picture.color().has_alpha()
        && picture
            .to_rgba8()
            .pixels()
            .any(|pixel| pixel.0[3] < u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};
    use swage_core::sniff_image;

    fn png(picture: &DynamicImage) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        picture.write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn a_picture_with_a_side_no_provider_takes_is_copied_smaller() {
        let long = png(&RgbImage::from_pixel(10, 8001, Rgb([0, 0, 255])).into());
        assert!(!can_be_sent(&long, &sniff_image(&long).unwrap()));

        let copy = smaller_copy(&long).unwrap();
        assert!(!copy.turned);
        let kind = sniff_image(&copy.bytes).unwrap();
        assert!(can_be_sent(&copy.bytes, &kind));
        let (width, height) = kind.dimensions.unwrap();
        assert!(width >= 1 && height <= 1568, "{width} {height}");
    }

    /// A phone saves a picture as its sensor lay and says how to turn it.
    #[test]
    fn a_copy_is_the_right_way_up() {
        // Red on the left, to be turned a quarter clockwise: red on top.
        let picture = RgbImage::from_fn(64, 32, |x, _| {
            if x < 32 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let mut jpeg = Vec::new();
        picture
            .write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, 95))
            .unwrap();
        let exif = b"\xFF\xE1\0\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        jpeg.splice(2..2, exif.iter().copied());

        let copy = smaller_copy(&jpeg).unwrap();
        assert!(copy.turned);
        let copy = image::load_from_memory(&copy.bytes).unwrap().into_rgb8();
        assert_eq!(copy.dimensions(), (32, 64));
        assert!(copy.get_pixel(16, 8).0[0] > 200, "red is on top");
        assert!(copy.get_pixel(16, 56).0[2] > 200, "blue is beneath");
    }

    #[test]
    fn a_picture_on_nothing_stays_so() {
        let drawn = RgbaImage::from_fn(20, 20, |x, _| {
            Rgba([255, 255, 255, if x < 10 { 0 } else { 255 }])
        });
        let copy = smaller_copy(&png(&drawn.into())).unwrap();
        let copy = image::load_from_memory(&copy.bytes).unwrap().into_rgba8();
        assert_eq!(copy.get_pixel(0, 0).0[3], 0);
    }

    #[test]
    fn a_see_through_picture_full_of_detail_still_has_a_copy_that_can_be_sent() {
        let mut noise = 1u32;
        let drawn = RgbaImage::from_fn(1500, 1100, |_, _| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Rgba((noise ^ (noise >> 15)).to_be_bytes())
        });
        let whole = png(&drawn.into());
        assert!(!can_be_sent(&whole, &sniff_image(&whole).unwrap()));
        let copy = smaller_copy(&whole).unwrap().bytes;
        assert!(can_be_sent(&copy, &sniff_image(&copy).unwrap()));
    }

    #[test]
    fn a_picture_cut_short_has_no_copy() {
        let whole = png(&RgbImage::new(50, 50).into());
        assert!(smaller_copy(&whole[..40]).is_none());
    }
}
