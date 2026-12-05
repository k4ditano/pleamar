//! The door a picture file comes in through: what `image` reads, except the JPEGs it reads wrong.
//!
//! A baseline JPEG can send its colours one scan at a time (all the brightness, then each chroma)
//! instead of interleaved in one: libjpeg's `cjpeg -scans` does, and so does Browse for its
//! screenshots under quality 90. zune-jpeg 0.5.15, `image`'s decoder, lays the rows of such a
//! scan out as if each were a whole row of MCUs: with the brightness sampled twice as tall as the
//! colour (4:2:0, almost every photo), it fills every other band of 8 rows, reads the rest of the
//! file out of step, and the picture comes out as horizontal green stripes. Those, and only those
//! (a baseline frame of several colours whose first scan carries fewer of them), are read with
//! jpeg-decoder, which handles them; everything else, the interleaved and progressive JPEGs and
//! every other format, stays with `image` as before, at its speed. Should jpeg-decoder fail on
//! one, `image` is still tried.

use image::{DynamicImage, ImageResult};

/// The most a picture read here may take, as `image` allows by default (`Limits::default`).
const MAX_BYTES: usize = 512 * 1024 * 1024;

/// A picture from its bytes, of any format `image` reads (`image::load_from_memory`).
pub fn decode(data: &[u8]) -> ImageResult<DynamicImage> {
    if scans_one_colour_at_a_time(data) {
        if let Some(img) = decode_by_scans(data) {
            return Ok(img);
        }
    }
    image::load_from_memory(data)
}

/// A picture from its file (`image::open`, its format told by its bytes).
pub fn open(path: impl AsRef<std::path::Path>) -> ImageResult<DynamicImage> {
    decode(&std::fs::read(path).map_err(image::ImageError::IoError)?)
}

/// The file names a video has: what `image` shows the first picture of, as a still.
const VIDEO_EXTENSIONS: [&str; 13] = ["mp4", "m4v", "mkv", "webm", "mov", "avi", "ogv", "mpg", "mpeg", "ts", "m2ts", "wmv", "flv"];

/// How long ffmpeg may take to give a video's first picture before it is given up on.
const STILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether a path names a video by its extension (`VIDEO_EXTENSIONS`).
pub fn is_video(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| e.eq_ignore_ascii_case(v)))
}

/// What an `image` reads for a file: the file itself, or, for a video, its first picture as a
/// PNG made once by ffmpeg and kept in `$XDG_CACHE_HOME/pleamar/stills` (or `~/.cache/…`),
/// named by the video's real path, size and time it changed: a video saved again gets a new
/// one. Only that file is read (`-protocol_whitelist file`, by its real path), one picture,
/// no sound; ffmpeg has `STILL_TIMEOUT` to do it. Without ffmpeg, or with a video it cannot
/// read, the path as it was, and the console says why (once per video and run).
pub fn still_or_same(path: &std::path::Path) -> std::path::PathBuf {
    if !is_video(path) {
        return path.to_owned();
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".cache")));
    let made = match base {
        Some(base) => still_of_video(path, &base.join("pleamar").join("stills")),
        None => Err("there is no cache folder to keep its first picture in".into()),
    };
    match made {
        Ok(p) => p,
        Err(why) => {
            static SAID: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());
            let mut said = SAID.lock().unwrap();
            if !said.iter().any(|p| p == path) {
                eprintln!("image  · {}: {why}", path.display());
                said.push(path.to_owned());
            }
            path.to_owned()
        }
    }
}

/// `still_or_same`'s still, kept in `dir`.
fn still_of_video(path: &std::path::Path, dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    use std::hash::{Hash, Hasher};
    let real = std::fs::canonicalize(path).map_err(|_| "there is no such video".to_string())?;
    let meta = std::fs::metadata(&real).map_err(|_| "there is no such video".to_string())?;
    if !meta.is_file() {
        return Err("there is no such video".into());
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    real.hash(&mut h);
    meta.len().hash(&mut h);
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).hash(&mut h);
    let still = dir.join(format!("{:016x}.png", h.finish()));
    if still.is_file() {
        return Ok(still);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("its first picture cannot be kept: {e}"))?;
    // Written beside it and renamed: a picture half written is never read.
    let part = dir.join(format!("{:016x}.{}.part.png", h.finish(), std::process::id()));
    let input = format!("file:{}", real.display());
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-protocol_whitelist", "file", "-i", &input, "-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn", "-f", "image2", "-c:v", "png", "-y"])
        .arg(&part)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| "a video's first picture needs ffmpeg, and it is not installed".to_string())?;
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() < STILL_TIMEOUT => std::thread::sleep(std::time::Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&part);
                return Err("ffmpeg took too long to give its first picture".into());
            }
        }
    };
    if !status.success() || !part.is_file() {
        let _ = std::fs::remove_file(&part);
        return Err("ffmpeg could not read a picture from it".into());
    }
    std::fs::rename(&part, &still).map_err(|e| format!("its first picture cannot be kept: {e}"))?;
    Ok(still)
}

/// Whether these bytes are a baseline (or extended) JPEG of several colours whose first scan does not
/// carry them all. Only the headers before that scan are read.
pub(crate) fn scans_one_colour_at_a_time(data: &[u8]) -> bool {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut colours = None;
    let mut i = 2;
    loop {
        // Any number of 0xFF may stand before a marker.
        while data.get(i) == Some(&0xFF) && data.get(i + 1) == Some(&0xFF) {
            i += 1;
        }
        let (Some(&0xFF), Some(&marker)) = (data.get(i), data.get(i + 1)) else { return false };
        i += 2;
        match marker {
            0x01 | 0xD0..=0xD8 => continue,
            0xD9 => return false,
            _ => {}
        }
        let Some(len) = data.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize).filter(|&l| l >= 2) else { return false };
        let Some(segment) = data.get(i + 2..i + len) else { return false };
        match marker {
            // Baseline and extended, Huffman coded: the frames zune-jpeg decodes scan by scan.
            0xC0 | 0xC1 => colours = segment.get(5).copied(),
            // Progressive, lossless, arithmetic: its own way, or not at all.
            0xC2 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return false,
            0xDA => return matches!((colours, segment.first()), (Some(n), Some(&first)) if n > 1 && first < n),
            _ => {}
        }
        i += len;
    }
}

/// One of those, with jpeg-decoder: `None` if it can't, or if it is not RGB (a CMYK one goes to `image`).
fn decode_by_scans(data: &[u8]) -> Option<DynamicImage> {
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.set_max_decoding_buffer_size(MAX_BYTES);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => image::RgbImage::from_raw(info.width.into(), info.height.into(), pixels).map(DynamicImage::ImageRgb8),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tests/jpeg`: a 61 × 45 crop of `assets/desktop.png`, written by libjpeg-turbo's `cjpeg -quality 75`
    /// in each of the ways below (`-scans` with one colour per scan, or the brightness and then both
    /// chromas; `-restart`; `-progressive`; `-grayscale`), and `scans-420-ids-from-0` with its colours
    /// numbered from 0, as Browse numbers them. `reference-*.png` is what libjpeg-turbo's `djpeg` reads
    /// from them: every JPEG with the same sampling holds the same coefficients, so it decodes the same.
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/jpeg/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// What a decoder may differ from libjpeg by (its own IDCT and upsampling: 3 at most here), and on
    /// average; striped, `scans-420` was off by 54 on average.
    fn close_to(name: &str, reference: &str) {
        let ours = decode(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}")).to_rgb8();
        let want = image::load_from_memory(&fixture(reference)).unwrap().to_rgb8();
        assert_eq!(ours.dimensions(), want.dimensions(), "{name}");
        let diffs: Vec<u32> = ours.as_raw().iter().zip(want.as_raw()).map(|(a, b)| a.abs_diff(*b) as u32).collect();
        let worst = *diffs.iter().max().unwrap();
        let mean = diffs.iter().sum::<u32>() as f32 / diffs.len() as f32;
        assert!(worst <= 12 && mean <= 1.0, "{name}: off from libjpeg by {worst} at worst, {mean:.2} on average");
    }

    #[test]
    fn a_jpeg_with_a_scan_per_colour_is_read_as_libjpeg_reads_it() {
        for name in ["scans-420.jpg", "scans-420-ids-from-0.jpg", "scans-420-restart.jpg", "scans-y-cbcr-420.jpg"] {
            close_to(name, "reference-420.png");
        }
        close_to("scans-444.jpg", "reference-444.png");
    }

    #[test]
    fn interleaved_progressive_and_gray_jpegs_still_read_right() {
        close_to("interleaved-420.jpg", "reference-420.png");
        close_to("progressive-420.jpg", "reference-420.png");
        close_to("progressive-444-restart.jpg", "reference-444.png");
        close_to("gray-restart.jpg", "reference-gray.png");
        assert_eq!(decode(&fixture("gray-restart.jpg")).unwrap().color(), image::ColorType::L8);
    }

    /// A video's first picture is made once, at its size, and kept; anything else is left as it is.
    /// Needs ffmpeg (as video playing does): without it, there is nothing to try.
    #[test]
    fn a_video_is_read_as_its_first_picture_made_once() {
        let made = |args: &[&str]| std::process::Command::new("ffmpeg").args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        let dir = std::env::temp_dir().join(format!("pleamar-still-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("red.mkv");
        // Red for a second, then blue: the first picture is the red one.
        if !made(&["-v", "error", "-f", "lavfi", "-i", "color=c=red:s=64x36:r=10:d=1", "-f", "lavfi", "-i", "color=c=blue:s=64x36:r=10:d=1", "-filter_complex", "[0][1]concat=n=2:v=1", "-c:v", "ffv1", "-y", video.to_str().unwrap()]) {
            eprintln!("no ffmpeg: not tried");
            return;
        }
        let kept = dir.join("stills");
        let still = still_of_video(&video, &kept).expect("a still");
        assert!(still.starts_with(&kept) && still.extension().is_some_and(|e| e == "png"), "{still:?}");
        let img = open(&still).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (64, 36));
        let p = img.get_pixel(32, 18).0;
        assert!(p[0] > 200 && p[1] < 60 && p[2] < 60, "the first picture is red: {p:?}");
        // Asked again, the same file, not made again.
        let when = std::fs::metadata(&still).unwrap().modified().unwrap();
        assert_eq!(still_of_video(&video, &kept).unwrap(), still);
        assert_eq!(std::fs::metadata(&still).unwrap().modified().unwrap(), when);
        // No half-written one left behind.
        assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 1);
        // A picture is not a video; a video that is not there is said so.
        assert!(is_video(&video) && is_video(std::path::Path::new("a/B.MP4")) && !is_video(std::path::Path::new("a/b.png")));
        assert_eq!(still_or_same(std::path::Path::new("/nowhere/b.png")), std::path::PathBuf::from("/nowhere/b.png"));
        assert!(still_of_video(&dir.join("none.mp4"), &kept).is_err());
        // Something that is not a video, named as one: an error, and nothing kept.
        std::fs::write(dir.join("fake.mp4"), b"not a video").unwrap();
        assert!(still_of_video(&dir.join("fake.mp4"), &kept).is_err());
        assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the JPEGs zune-jpeg reads wrong leave `image`: the rest keep its speed.
    #[test]
    fn only_a_baseline_jpeg_with_its_colours_in_several_scans_goes_aside() {
        for name in ["scans-420.jpg", "scans-420-ids-from-0.jpg", "scans-420-restart.jpg", "scans-y-cbcr-420.jpg", "scans-444.jpg"] {
            assert!(scans_one_colour_at_a_time(&fixture(name)), "{name}");
        }
        for name in ["interleaved-420.jpg", "progressive-420.jpg", "progressive-444-restart.jpg", "gray-restart.jpg", "reference-420.png"] {
            assert!(!scans_one_colour_at_a_time(&fixture(name)), "{name}");
        }
        // Cut short anywhere, it reads nothing past its end.
        let whole = fixture("scans-420.jpg");
        for end in 0..whole.len().min(700) {
            let _ = scans_one_colour_at_a_time(&whole[..end]);
        }
    }
}
