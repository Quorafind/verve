//! Pictures with more than one frame: decoding them, and choosing the frame to show.
//!
//! GIF, APNG and animated WebP are read frame by frame (each frame already composed onto the
//! whole picture) with the codecs `image` links. Which frame is on show is a function of the time
//! since the picture first appeared in a display list: [`frame_at`] answers it, and how long
//! until it changes, so that the page can sleep till then.

#[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
use std::io::Cursor;
#[cfg(any(
    test,
    feature = "image-gif",
    feature = "image-png",
    feature = "image-webp"
))]
use std::sync::Arc;
use std::time::Duration;

use image::ImageFormat;
#[cfg(feature = "image-gif")]
use image::codecs::gif::GifDecoder;
#[cfg(feature = "image-png")]
use image::codecs::png::PngDecoder;
#[cfg(feature = "image-webp")]
use image::codecs::webp::WebPDecoder;
#[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
use image::{AnimationDecoder, Frame};
use verve_layout::ImageFrames;

/// Frames of a picture that take longer to hold than this are not read: they would take more
/// RAM than the pictures of a whole page should.
#[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
const MOST_BYTES: usize = 32 << 20;

/// A frame that asks to be shown for no longer than this is shown for [`SLOWEST_BLINK`], as
/// Chromium does (`gif_image_decoder.cc`: "Many annoying ads specify a 0 duration to make an
/// image flash as quickly as possible. We follow Firefox's behavior and use a duration of 100 ms
/// for any frames that specify a duration of <= 10 ms").
const BLINK: Duration = Duration::from_millis(10);
const SLOWEST_BLINK: Duration = Duration::from_millis(100);

/// Fast header/chunk pre-filter: returns `false` for formats that cannot animate (JPEG, BMP, ICO)
/// and for static PNG/WebP files lacking `acTL`/`ANIM` chunks, avoiding full decoder setup.
fn may_be_animated(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return png_has_actl(bytes).then_some(ImageFormat::Png);
    }
    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return webp_has_anim(bytes).then_some(ImageFormat::WebP);
    }
    None
}

/// Walks PNG chunk headers (each `len + type + payload + crc`) until `acTL` or `IDAT`.
fn png_has_actl(bytes: &[u8]) -> bool {
    let mut pos = 8usize;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let tag = &header[4..8];
        if tag == b"acTL" {
            return true;
        }
        if tag == b"IDAT" || tag == b"IEND" {
            return false;
        }
        let Some(next) = pos.checked_add(12).and_then(|p| p.checked_add(len)) else {
            return false;
        };
        pos = next;
    }
    false
}

/// Walks RIFF chunks in a WebP container to check for `VP8X` animation bit or `ANIM` chunk.
fn webp_has_anim(bytes: &[u8]) -> bool {
    let mut pos = 12usize;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let tag = &header[0..4];
        let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if tag == b"ANIM" {
            return true;
        }
        if tag == b"VP8X" {
            return bytes.get(pos + 8).is_some_and(|flags| (flags & 0x02) != 0);
        }
        if tag == b"VP8 " || tag == b"VP8L" {
            return false;
        }
        let padded = len.saturating_add(len & 1);
        let Some(next) = pos.checked_add(8).and_then(|p| p.checked_add(padded)) else {
            return false;
        };
        pos = next;
    }
    false
}

/// The frames of an animated picture, or `None` when `bytes` are not one (a still picture, or
/// not a picture at all).
pub fn animated(bytes: &[u8]) -> Option<ImageFrames> {
    let format = may_be_animated(bytes)?;
    #[cfg(not(any(feature = "image-gif", feature = "image-png", feature = "image-webp")))]
    {
        let _ = format;
        return None;
    }
    #[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
    let frames = match format {
        #[cfg(feature = "image-gif")]
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
            let mut read = read(decoder.into_frames())?;
            read.loops = gif_loops(bytes);
            read
        }
        #[cfg(feature = "image-webp")]
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            let mut read = read(decoder.into_frames())?;
            read.loops = webp_loops(bytes);
            read
        }
        #[cfg(feature = "image-png")]
        ImageFormat::Png => {
            let decoder = PngDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.is_apng().ok()? {
                return None;
            }
            let mut read = read(decoder.apng().ok()?.into_frames())?;
            read.loops = apng_loops(bytes);
            read
        }
        _ => return None,
    };
    #[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
    (frames.frames.len() > 1).then_some(frames)
}

#[cfg(any(feature = "image-gif", feature = "image-png", feature = "image-webp"))]
fn read(frames: image::Frames<'_>) -> Option<ImageFrames> {
    let mut out: Vec<(Arc<[u8]>, Duration)> = Vec::new();
    let (mut width, mut height) = (0, 0);
    let mut held = 0;
    for frame in frames {
        let frame: Frame = frame.ok()?;
        let delay = Duration::from(frame.delay());
        let image = frame.into_buffer();
        (width, height) = image.dimensions();
        let mut pixels = image.into_raw();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        held += pixels.len();
        if held > MOST_BYTES {
            break;
        }
        out.push((Arc::from(pixels), delay));
    }
    (width > 0 && height > 0 && !out.is_empty()).then_some(ImageFrames {
        width,
        height,
        frames: out,
        loops: 0,
    })
}

/// How many times a GIF plays: once without the NETSCAPE2.0 loop extension, for ever when it
/// counts 0, and the count and one more otherwise (the count is how many times it repeats).
#[cfg_attr(not(feature = "image-gif"), allow(dead_code))]
fn gif_loops(bytes: &[u8]) -> u32 {
    const EXTENSION: &[u8] = b"NETSCAPE2.0";
    let Some(at) = bytes
        .windows(EXTENSION.len())
        .position(|window| window == EXTENSION)
    else {
        return 1;
    };
    match bytes[at + EXTENSION.len()..] {
        [3, 1, low, high, ..] => match u32::from(low) | u32::from(high) << 8 {
            0 => 0,
            count => count + 1,
        },
        _ => 1,
    }
}

/// How many times an APNG plays: the `num_plays` of its `acTL` chunk (0 is for ever).
#[cfg_attr(not(feature = "image-png"), allow(dead_code))]
fn apng_loops(bytes: &[u8]) -> u32 {
    let Some(at) = bytes.windows(4).position(|window| window == b"acTL") else {
        return 0;
    };
    bytes.get(at + 8..at + 12).map_or(0, |plays| {
        u32::from_be_bytes([plays[0], plays[1], plays[2], plays[3]])
    })
}

/// How many times an animated WebP plays: the loop count in its `ANIM` chunk, 2 bytes little
/// endian after the 4 of the background colour (0 is for ever).
#[cfg_attr(not(feature = "image-webp"), allow(dead_code))]
fn webp_loops(bytes: &[u8]) -> u32 {
    let Some(at) = bytes.windows(4).position(|window| window == b"ANIM") else {
        return 0;
    };
    bytes
        .get(at + 12..at + 14)
        .map_or(0, |count| u32::from(count[0]) | u32::from(count[1]) << 8)
}

/// How long frame `delay` is shown.
fn shown_for(delay: Duration) -> Duration {
    if delay <= BLINK { SLOWEST_BLINK } else { delay }
}

/// The frame of `frames` shown `elapsed` after it appeared, and how long until another one is
/// (`None` when it never changes again: a picture of one frame, or one that has played out).
pub fn frame_at(frames: &ImageFrames, elapsed: Duration) -> (u32, Option<Duration>) {
    let total: Duration = frames.frames.iter().map(|(_, d)| shown_for(*d)).sum();
    if frames.frames.len() < 2 || total.is_zero() {
        return (0, None);
    }
    let last = (frames.frames.len() - 1) as u32;
    if frames.loops > 0 && elapsed >= total * frames.loops {
        return (last, None);
    }
    let into = Duration::from_nanos((elapsed.as_nanos() % total.as_nanos()) as u64);
    let mut start = Duration::ZERO;
    for (index, (_, delay)) in frames.frames.iter().enumerate() {
        let end = start + shown_for(*delay);
        if into < end {
            return (index as u32, Some(end - into));
        }
        start = end;
    }
    (last, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(delays_ms: &[u64], loops: u32) -> ImageFrames {
        ImageFrames {
            width: 1,
            height: 1,
            frames: delays_ms
                .iter()
                .map(|ms| (Arc::from(vec![0u8; 4]), Duration::from_millis(*ms)))
                .collect(),
            loops,
        }
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn the_frame_follows_the_time_and_the_wait_is_to_the_next_one() {
        let pictures = frames(&[200, 300], 0);
        assert_eq!(frame_at(&pictures, MS(0)), (0, Some(MS(200))));
        assert_eq!(frame_at(&pictures, MS(250)), (1, Some(MS(250))));
        assert_eq!(frame_at(&pictures, MS(500)), (0, Some(MS(200))));
    }

    #[test]
    fn a_frame_of_ten_milliseconds_or_less_is_shown_for_a_hundred() {
        let pictures = frames(&[0, 10, 11], 0);
        assert_eq!(frame_at(&pictures, MS(99)), (0, Some(MS(1))));
        assert_eq!(frame_at(&pictures, MS(100)), (1, Some(MS(100))));
        assert_eq!(frame_at(&pictures, MS(200)), (2, Some(MS(11))));
    }

    #[test]
    fn an_animation_that_has_played_out_stays_on_its_last_frame() {
        let pictures = frames(&[100, 100], 2);
        assert_eq!(frame_at(&pictures, MS(399)).0, 1);
        assert_eq!(frame_at(&pictures, MS(150)).0, 1);
        assert_eq!(frame_at(&pictures, MS(400)), (1, None));
        assert_eq!(frame_at(&pictures, MS(10_000)), (1, None));
    }

    #[test]
    fn a_still_picture_never_changes() {
        assert_eq!(frame_at(&frames(&[100], 0), MS(500)), (0, None));
    }

    #[test]
    fn apng_and_webp_play_as_many_times_as_they_count() {
        let apng = [&b"PNG....acTL"[..], &[0, 0, 0, 2, 0, 0, 0, 3]].concat();
        assert_eq!(apng_loops(&apng), 3);
        let webp = [
            &b"RIFF....WEBPANIM"[..],
            &[6, 0, 0, 0, 255, 255, 255, 255, 2, 0],
        ]
        .concat();
        assert_eq!(webp_loops(&webp), 2);
    }

    #[test]
    fn a_gif_plays_as_often_as_its_loop_extension_says() {
        let mut bytes = b"GIF89a".to_vec();
        assert_eq!(gif_loops(&bytes), 1);
        bytes.extend_from_slice(b"NETSCAPE2.0\x03\x01\x00\x00\x00");
        assert_eq!(gif_loops(&bytes), 0);
        let bytes = [&b"GIF89aNETSCAPE2.0"[..], &[3, 1, 2, 0, 0]].concat();
        assert_eq!(gif_loops(&bytes), 3);
    }

    #[test]
    fn static_jpeg_png_and_webp_are_filtered_out_without_animation_decode() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1];
        assert!(may_be_animated(&jpeg).is_none());

        // Static PNG: signature + IHDR + IDAT (no acTL).
        let mut static_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        static_png.extend_from_slice(&0u32.to_be_bytes());
        static_png.extend_from_slice(b"IHDR");
        static_png.extend_from_slice(&[0; 4]);
        static_png.extend_from_slice(&0u32.to_be_bytes());
        static_png.extend_from_slice(b"IDAT");
        static_png.extend_from_slice(&[0; 4]);
        assert!(may_be_animated(&static_png).is_none());

        // APNG: signature + IHDR + acTL + IDAT.
        let mut apng = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        apng.extend_from_slice(&0u32.to_be_bytes());
        apng.extend_from_slice(b"IHDR");
        apng.extend_from_slice(&[0; 4]);
        apng.extend_from_slice(&0u32.to_be_bytes());
        apng.extend_from_slice(b"acTL");
        apng.extend_from_slice(&[0; 4]);
        assert_eq!(may_be_animated(&apng), Some(ImageFormat::Png));

        // Static VP8 WebP vs animated VP8X WebP.
        let static_webp = [
            &b"RIFF\x10\x00\x00\x00WEBP"[..],
            &b"VP8 \x00\x00\x00\x00"[..],
        ]
        .concat();
        assert!(may_be_animated(&static_webp).is_none());

        let anim_webp = [
            &b"RIFF\x18\x00\x00\x00WEBP"[..],
            &b"VP8X\x0A\x00\x00\x00"[..],
            &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(may_be_animated(&anim_webp), Some(ImageFormat::WebP));
    }
}
