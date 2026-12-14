//! One keyframe of an elementary stream, as a JPEG.
//!
//! A sleeping battery camera's still can come from its last recording rather
//! than from the camera: the NVR hands back the recording's first keyframe as
//! H.264 or H.265 (see `api::vendor::baichuan::cover`). The wall's stills are
//! JPEGs throughout — decoded, cut down and kept on disk as such by
//! [`super::still`] — so the keyframe is turned into one here, once, rather
//! than giving the stills a second kind of picture to carry.

use ffmpeg_next as ffmpeg;
use ffmpeg::format::Pixel;
use ffmpeg::media::Type;
use ffmpeg::software::scaling;

use super::bc_avio::{AvioInput, SliceSource};

/// Decode the first picture in `stream` (H.265 if `h265`, else H.264) and
/// encode it as a JPEG.
pub fn to_jpeg(stream: Vec<u8>, h265: bool) -> Result<Vec<u8>, String> {
    let format = if h265 { "hevc" } else { "h264" };
    let mut input = AvioInput::open(Box::new(SliceSource::new(stream)), Some(format))?;
    let video = input.streams().best(Type::Video).ok_or("no video in the keyframe")?;
    let index = video.index();
    let mut decoder = ffmpeg::codec::context::Context::from_parameters(video.parameters())
        .and_then(|c| c.decoder().video())
        .map_err(|e| format!("no {format} decoder: {e}"))?;
    let packets: Vec<_> = input.packets().filter(|(s, _)| s.index() == index).map(|(_, p)| p).collect();

    let mut decoded = ffmpeg::frame::Video::empty();
    let mut got = false;
    for packet in &packets {
        if decoder.send_packet(packet).is_ok() && decoder.receive_frame(&mut decoded).is_ok() {
            got = true;
            break;
        }
    }
    if !got {
        // One frame alone is often held back until the decoder hears the end.
        decoder.send_eof().ok();
        got = decoder.receive_frame(&mut decoded).is_ok();
    }
    if !got || decoded.width() == 0 || decoded.height() == 0 {
        return Err(format!("the {format} keyframe did not decode ({} packets)", packets.len()));
    }

    let (width, height) = (decoded.width(), decoded.height());
    let mut scaler = scaling::Context::get(decoded.format(), width, height, Pixel::RGB24, width, height, scaling::Flags::BILINEAR)
        .map_err(|e| e.to_string())?;
    let mut rgb = ffmpeg::frame::Video::empty();
    scaler.run(&decoded, &mut rgb).map_err(|e| e.to_string())?;

    // ffmpeg pads each row to its stride; the image wants them packed.
    let (stride, row) = (rgb.stride(0), width as usize * 3);
    let data = rgb.data(0);
    let mut packed = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        packed.extend_from_slice(&data[y * stride..y * stride + row]);
    }
    let image = image::RgbImage::from_raw(width, height, packed).ok_or("keyframe size does not add up")?;
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Jpeg).map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyframe_becomes_a_jpeg() {
        let stream = include_bytes!("testdata/synthetic_h264.bin").to_vec();
        let jpeg = to_jpeg(stream, false).unwrap();
        let image = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((image.width(), image.height()), (320, 240));
    }

    #[test]
    fn nonsense_is_an_error_not_a_picture() {
        assert!(to_jpeg(vec![0; 64], false).is_err());
    }
}
