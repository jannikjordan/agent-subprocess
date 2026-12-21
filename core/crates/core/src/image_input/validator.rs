//! The validator runs in a separate contained invocation of the core.

use super::{Image, MAX_ENCODED, digit, parse};
use crate::failure::{Error, Failure, Result};
use crate::process::{
    Invocation, RecordMode, Reply, Stop, run_child_with_settlement, settle_orphans,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

pub const FLAG: &str = "--validate-images";
const INVALID_MEDIA: i32 = 3;
const BATCH_LIMIT: Duration = Duration::from_secs(5);
const MAX_AXIS: u32 = 4096;
const MAX_PIXELS: u32 = 4_194_304;
const MAX_METADATA: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Media {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
}

impl Media {
    pub(crate) fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

pub(crate) fn failed() -> Failure {
    Failure::new(
        "image_validation_failed",
        "The image validator could not complete.",
    )
}

fn invalid_media() -> Failure {
    Failure::new(
        "invalid_request",
        "An image is malformed or outside the supported media limits.",
    )
}

pub(crate) async fn validate(
    images: &[Image],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    cleanup_error: &mut Option<&'static str>,
) -> Result<Vec<Media>> {
    let executable = std::env::current_exe().map_err(|_| failed())?;
    let argv = [executable.into_os_string(), FLAG.into()];
    let mut reply = None;
    let mut collect = |record: &[u8]| {
        if record.len() > 100 || reply.is_some() {
            return Err(failed());
        }
        let media: Vec<Media> = serde_json::from_slice(record).map_err(|_| failed())?;
        if media.len() != images.len() {
            return Err(failed());
        }
        reply = Some(media);
        Ok(Reply::Nothing)
    };
    let batch = (Instant::now() + BATCH_LIMIT).min(deadline);
    let (exit, unconfirmed) = run_child_with_settlement(
        Invocation {
            argv: &argv,
            cwd,
            input: serde_json::to_vec(images).map_err(|_| failed())?,
            interactive: false,
            records: RecordMode::StrictJson,
            label: hook_label!("image-validator"),
        },
        &mut collect,
        stop,
        batch,
        None,
    )
    .await;
    let unsettled = unconfirmed || settle_orphans(batch).await.is_err();
    if unsettled {
        *cleanup_error = Some("process_unsettled");
    }
    let exit = exit.and_then(|exit| exit.complete()).map_err(|error| {
        if error.code() == Some("cancelled")
            || (error.code() == Some("timeout") && batch == deadline)
        {
            error
        } else {
            Error::from(failed())
        }
    })?;
    match (exit.code, reply) {
        (0, Some(_)) if unsettled => Err(Failure::new(
            "image_cleanup_failed",
            "Image processing could not be fully cleaned up.",
        )
        .into()),
        (0, Some(media)) => Ok(media),
        (INVALID_MEDIA, None) => Err(invalid_media().into()),
        _ => Err(failed().into()),
    }
}

/// Read the private validator request. Only the MIME types leave this process.
pub(super) fn helper(with_budget: fn(fn(&Image) -> Option<Media>, &Image) -> Option<Media>) -> i32 {
    const INPUT_LIMIT: usize = MAX_ENCODED + 128;
    let mut input = String::new();
    if std::io::stdin()
        .take(INPUT_LIMIT as u64 + 1)
        .read_to_string(&mut input)
        .is_err()
        || input.len() > INPUT_LIMIT
    {
        return INVALID_MEDIA;
    }
    let Ok(images) = parse(Some(&Value::String(input))) else {
        return INVALID_MEDIA;
    };
    if images.is_empty() {
        return INVALID_MEDIA;
    }
    let work = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            images
                .iter()
                .map(|image| with_budget(decode, image))
                .collect::<Option<Vec<_>>>()
        });
    let Ok(thread) = work else { return 1 };
    match thread.join() {
        Ok(Some(media)) => {
            println!(
                "{}",
                serde_json::to_string(&media).expect("fixed media names")
            );
            0
        }
        Ok(None) => INVALID_MEDIA,
        Err(_) => 1,
    }
}

fn base64(encoded: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(super::decoded_size(encoded.as_bytes())?);
    for chunk in encoded.as_bytes().chunks_exact(4) {
        let a = digit(chunk[0])?;
        let b = digit(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if let Some(c) = digit(chunk[2]) {
            out.push((b << 4) | (c >> 2));
            if let Some(d) = digit(chunk[3]) {
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn dimensions(width: u32, height: u32) -> Option<()> {
    (width > 0
        && height > 0
        && width <= MAX_AXIS
        && height <= MAX_AXIS
        && width.checked_mul(height)? <= MAX_PIXELS)
        .then_some(())
}

fn decode(image: &Image) -> Option<Media> {
    let data = base64(&image.data)?;
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(&data)?;
        Some(Media::Png)
    } else {
        jpeg(&data)?;
        Some(Media::Jpeg)
    }
}

fn png_result<T>(result: std::result::Result<T, png::DecodingError>) -> Option<T> {
    match result {
        Err(png::DecodingError::LimitsExceeded) => std::process::exit(4),
        _ => result.ok(),
    }
}

fn png(data: &[u8]) -> Option<()> {
    let mut compressed = Vec::with_capacity(data.len());
    let mut chunks = data.get(8..)?;
    let ihdr = chunks.get(..16)?;
    if ihdr.get(..8)? != b"\0\0\0\x0dIHDR" {
        return None;
    }
    dimensions(
        u32::from_be_bytes(ihdr[8..12].try_into().ok()?),
        u32::from_be_bytes(ihdr[12..16].try_into().ok()?),
    )?;
    let mut saw_idat = false;
    let mut idat_closed = false;
    loop {
        let length = usize::try_from(u32::from_be_bytes(chunks.get(..4)?.try_into().ok()?)).ok()?;
        let name = chunks.get(4..8)?;
        let payload = chunks.get(8..length.checked_add(8)?)?;
        chunks = chunks.get(length.checked_add(12)?..)?;
        idat_closed |= saw_idat && name != b"IDAT";
        match name {
            b"IDAT" if !idat_closed => {
                saw_idat = true;
                compressed.extend_from_slice(payload);
            }
            b"IDAT" | b"acTL" | b"fcTL" | b"fdAT" | b"zTXt" | b"iCCP" => return None,
            b"iTXt" => {
                let keyword_end = payload.iter().position(|&byte| byte == 0)?;
                if payload.get(keyword_end + 1) != Some(&0) {
                    return None;
                }
            }
            b"IEND" if chunks.is_empty() && length == 0 => break,
            b"IEND" => return None,
            _ => (),
        }
    }
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(data), options);
    decoder.set_limits(png::Limits {
        bytes: 48 * 1024 * 1024,
    });
    let mut reader = png_result(decoder.read_info())?;
    check_png_stream(&compressed, png_raster_size(reader.info()))?;
    let mut output = vec![0; reader.output_buffer_size()?];
    png_result(reader.next_frame(&mut output))?;
    png_result(reader.finish())
}

fn png_raster_size(info: &png::Info<'_>) -> usize {
    if !info.interlaced {
        return info.raw_bytes();
    }
    // Adam7 offsets and strides. Each nonempty pass encodes its own filter bytes.
    const PASSES: [(u32, u32, u32, u32); 7] = [
        (0, 0, 8, 8),
        (4, 0, 8, 8),
        (0, 4, 4, 8),
        (2, 0, 4, 4),
        (0, 2, 2, 4),
        (1, 0, 2, 2),
        (0, 1, 1, 2),
    ];
    PASSES
        .into_iter()
        .map(|(x, y, dx, dy)| {
            let width = info.width.saturating_sub(x).div_ceil(dx);
            let height = info.height.saturating_sub(y).div_ceil(dy);
            if width == 0 {
                0
            } else {
                info.raw_row_length_from_width(width) * height as usize
            }
        })
        .sum()
}

fn check_png_stream(input: &[u8], expected: usize) -> Option<()> {
    // png deliberately ignores bytes after the zlib stream. Consume exactly
    // one stream before validating pixels and chunk checksums with png.
    let mut decoder = flate2::Decompress::new(true);
    let mut scratch = [0; 32 * 1024];
    loop {
        let (used, produced) = (decoder.total_in(), decoder.total_out());
        let status = decoder
            .decompress(
                input.get(used as usize..)?,
                &mut scratch,
                flate2::FlushDecompress::None,
            )
            .ok()?;
        if status == flate2::Status::StreamEnd {
            return (decoder.total_in() == input.len() as u64
                && decoder.total_out() == expected as u64)
                .then_some(());
        }
        if decoder.total_out() > expected as u64
            || (used, produced) == (decoder.total_in(), decoder.total_out())
        {
            return None;
        }
    }
}

fn jpeg(data: &[u8]) -> Option<()> {
    let mut remaining = data.strip_prefix(b"\xff\xd8")?;
    let mut raster = false;
    let mut scan = false;
    let mut metadata = 0;
    loop {
        remaining = remaining.strip_prefix(b"\xff")?;
        while let Some(rest) = remaining.strip_prefix(b"\xff") {
            remaining = rest;
        }
        let (&marker, tail) = remaining.split_first()?;
        if marker == 0xd9 {
            if !tail.is_empty() || !scan {
                return None;
            }
            break;
        }
        let length = usize::from(u16::from_be_bytes(tail.get(..2)?.try_into().ok()?));
        let segment = tail.get(2..length)?;
        remaining = tail.get(length..)?;
        match marker {
            0xc0..=0xc2 if !raster && segment.first() == Some(&8) => {
                let height = u16::from_be_bytes(segment.get(1..3)?.try_into().ok()?);
                let width = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
                dimensions(u32::from(width), u32::from(height))?;
                raster = true;
            }
            0xc4 | 0xdb | 0xdd => (),
            0xe0..=0xef | 0xfe => {
                metadata += length;
                if metadata > MAX_METADATA {
                    return None;
                }
            }
            0xda if raster => {
                scan = true;
                loop {
                    let offset = remaining.iter().position(|&b| b == 0xff)?;
                    let rest = remaining.get(offset + 1..)?;
                    let following = rest.iter().position(|&b| b != 0xff)?;
                    match rest[following] {
                        0 | 0xd0..=0xd7 => remaining = &rest[following + 1..],
                        _ => {
                            remaining = &remaining[offset + following..];
                            break;
                        }
                    }
                }
            }
            _ => return None,
        }
    }
    let mut cursor = Cursor::new(data);
    let mut decoder = jpeg_decoder::Decoder::new(&mut cursor);
    decoder.set_max_decoding_buffer_size(4 * MAX_PIXELS as usize);
    decoder.decode().ok()?;
    (cursor.position() as usize == data.len()).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn png_zlib_stream_consumes_exactly_one_raster() {
        let raster = vec![0; 65_631];
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raster).unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(check_png_stream(&compressed, raster.len()), Some(()));
        assert_eq!(check_png_stream(&compressed, raster.len() - 1), None);
        assert_eq!(
            check_png_stream(&compressed[..compressed.len() - 1], raster.len()),
            None
        );
        assert_eq!(
            check_png_stream(&[compressed.as_slice(), &compressed].concat(), raster.len()),
            None
        );
    }
}
