//! The validator runs in a separate contained invocation of the core.

use crate::system::policy::LocalOnly;
use crate::system::process::StartGate;
use super::{Image, MAX_ENCODED, digit, parse};
use crate::base::failure::{Failure, Result};
use crate::system::process::{Exit, Invocation, RecordMode, Reply, Stop, run_child_with_settlement, settle_orphans};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

pub const FLAG: &str = "--validate-images";
pub const TEMPLATE_FLAG: &str = "--validate-template-images";
const INVALID_MEDIA: i32 = 3;
const BATCH_LIMIT: Duration = Duration::from_secs(5);
const MAX_METADATA: usize = 64 * 1024;

pub const OUTPUT_FLAG: &str = "--validate-output-image";
/// One generated image, which the provider bounds far less than an input.
const OUTPUT_LIMIT: Duration = Duration::from_secs(10);

/// What the PNG check accepts.
pub(crate) struct Policy {
    pub(crate) max_bytes: usize,
    max_axis: u32,
    max_pixels: u32,
    /// Allocations of the helper, of which the decoder gets three quarters.
    budget: usize,
    /// Skip ancillary chunks after their CRC. Animation stays refused.
    ancillary: bool,
    /// Check `tRNS` in full, because it stays in the image that is sent.
    transparency: bool,
}

const INPUT: Policy = Policy {
    max_bytes: super::MAX_BYTES,
    max_axis: 4096,
    max_pixels: 4_194_304,
    budget: 64 * 1024 * 1024,
    ancillary: false,
    transparency: false,
};

/// Template images of image generation. A generated PNG carries ancillary
/// chunks, which are checked here and removed before Codex sees the image.
const TEMPLATE: Policy = Policy { ancillary: true, transparency: true, ..INPUT };

pub(crate) const OUTPUT: Policy = Policy {
    max_bytes: 32 * 1024 * 1024,
    max_axis: 8192,
    max_pixels: 16_777_216,
    budget: 256 * 1024 * 1024,
    ancillary: true,
    transparency: false,
};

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
    Failure::invalid_request("An image is malformed or outside the supported media limits.")
}

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_VALIDATOR_ARGV: Vec<std::ffi::OsString>; }

/// Check the images of a request. `templates` selects the policy of the
/// template images of image generation.
pub(crate) async fn validate(
    images: &[Image],
    templates: bool,
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
    cleanup: &crate::run::operation::RunCleanup<'_>,
) -> Result<Vec<Media>> {
    let executable = std::env::current_exe().map_err(|_| failed())?;
    let argv = vec![executable.into_os_string(), if templates { TEMPLATE_FLAG } else { FLAG }.into()];
    #[cfg(test)]
    let argv = TEST_VALIDATOR_ARGV.try_with(Clone::clone).unwrap_or(argv);
    let reply = std::sync::Mutex::new(None);
    let mut collect = |record: &[u8]| {
        let mut reply = reply.lock().unwrap();
        if record.len() > 100 || reply.is_some() {
            return Err(failed());
        }
        let media: Vec<Media> = serde_json::from_slice(record).map_err(|_| failed())?;
        if media.len() != images.len() {
            return Err(failed());
        }
        *reply = Some(media);
        Ok(Reply::Nothing)
    };
    let batch = (Instant::now() + BATCH_LIMIT).min(deadline);
    let exit = run_child_with_settlement(
        (Invocation {
            argv: &argv,
            cwd,
            input: serde_json::to_vec(images).map_err(|_| failed())?,
            interactive: false,
            records: RecordMode::BoundedJson(1024),
            label: hook_label!("image-validator"),
        }, StartGate::never_in_local_only(local_only, "This image run"), None),
        &mut collect,
        stop,
        batch,
        None,
        &|primary, exit| {
            let failure = validation_failure(primary, exit, reply.lock().unwrap().is_some(), batch == deadline);
            cleanup.image_unsettled(failure.as_ref(), Vec::new());
        },
    )
    .await;
    let reply = reply.into_inner().unwrap();
    let validated = match exit {
        Ok(exit) => match validation_failure(None, Some(&exit), reply.is_some(), batch == deadline) {
            Some(failure) => Err(failure),
            None => reply.ok_or_else(failed),
        },
        Err(error) => Err(validation_failure(Some(&error.into_failure()), None, false, batch == deadline)
            .unwrap_or_else(failed)),
    };
    while settle_orphans(batch.min(Instant::now())).await.is_err() {
        cleanup.image_unsettled(validated.as_ref().err(), Vec::new());
    }
    if cleanup.reported() {
        return Err(validated.err().unwrap_or_else(super::cleanup_failed).into());
    }
    validated.map_err(Into::into)
}

fn validation_failure(primary: Option<&Failure>, exit: Option<&Exit>, received: bool, run_deadline: bool) -> Option<Failure> {
    let failure = primary.cloned().or_else(|| exit.and_then(Exit::incomplete));
    if let Some(failure) = failure {
        return Some(match failure.code {
            "cancelled" => failure,
            "timeout" if run_deadline => failure,
            _ => failed(),
        });
    }
    match (exit.map(|exit| exit.code), received) {
        (Some(0), true) => None,
        (Some(INVALID_MEDIA), false) => Some(invalid_media()),
        _ => Some(failed()),
    }
}

/// Check staged output images in the contained decoder, one per process.
pub(crate) async fn validate_outputs(
    images: &[std::path::PathBuf],
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<(), Failure> {
    let executable = std::env::current_exe().map_err(|_| failed())?;
    let argv = vec![executable.into_os_string(), OUTPUT_FLAG.into()];
    #[cfg(test)]
    let argv = TEST_VALIDATOR_ARGV.try_with(Clone::clone).unwrap_or(argv);
    for image in images {
        let mut accepted = false;
        let exit = crate::system::process::run_child(
            (Invocation {
                argv: &argv,
                cwd,
                input: std::fs::read(image).map_err(|_| failed())?,
                interactive: false,
                records: RecordMode::BoundedJson(1024),
                label: hook_label!("image-validator"),
            }, StartGate::never_in_local_only(local_only, "This image run")),
            &mut |_: &[u8]| {
                accepted = true;
                Ok(Reply::Nothing)
            },
            stop,
            (Instant::now() + OUTPUT_LIMIT).min(deadline),
            None,
        )
        .await;
        if stop.is_set() {
            return Err(Failure::cancelled());
        }
        crate::system::process::check_deadline(deadline)?;
        let finished = matches!(&exit, Ok(exit) if exit.code == 0 && exit.incomplete().is_none());
        if !finished || !accepted {
            return Err(invalid_media());
        }
    }
    Ok(())
}

/// The output check of the contained process: raw PNG bytes on stdin.
pub(super) fn output_helper() -> i32 {
    let mut data = Vec::new();
    if std::io::stdin()
        .take(OUTPUT.max_bytes as u64 + 1)
        .read_to_end(&mut data)
        .is_err()
        || data.len() > OUTPUT.max_bytes
    {
        return INVALID_MEDIA;
    }
    let check = |data: &[u8]| png(data, &OUTPUT);
    if super::budget::within(OUTPUT.budget, check, data.as_slice()).is_none() {
        return INVALID_MEDIA;
    }
    println!("{}", serde_json::to_string(&[Media::Png]).expect("fixed media names"));
    0
}

/// Read the private validator request. Only the MIME types leave this process.
pub(super) fn helper(
    with_budget: fn(fn(&Image) -> Option<Media>, &Image) -> Option<Media>,
    read: fn(&Image) -> Option<Media>,
) -> i32 {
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
                .map(|image| with_budget(read, image))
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

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = chunk.iter().enumerate()
            .fold(0_u32, |bits, (index, byte)| bits | u32::from(*byte) << (16 - 8 * index));
        for index in 0..4 {
            text.push(if index <= chunk.len() {
                char::from(TABLE[(bits >> (18 - 6 * index) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

pub(crate) fn base64(encoded: &str) -> Option<Vec<u8>> {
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

fn dimensions(width: u32, height: u32, policy: &Policy) -> Option<()> {
    (width > 0
        && height > 0
        && width <= policy.max_axis
        && height <= policy.max_axis
        && width.checked_mul(height)? <= policy.max_pixels)
        .then_some(())
}

pub(super) fn decode(image: &Image) -> Option<Media> {
    decode_within(image, &INPUT)
}

pub(super) fn decode_template(image: &Image) -> Option<Media> {
    decode_within(image, &TEMPLATE)
}

/// The checked `images` as image generation sends them: a PNG keeps its
/// critical chunks and `tRNS`, each byte for byte. Nothing is encoded again.
pub(crate) fn without_ancillary(images: &[Image]) -> Vec<Image> {
    images.iter().map(|image| {
        let stripped = base64(&image.data).and_then(|data| strip_png(&data));
        Image { data: stripped.map_or_else(|| image.data.clone(), |data| encode_base64(&data)) }
    }).collect()
}

/// None for anything but a PNG, which then stays as it is.
fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    let mut chunks = data.strip_prefix(PNG_SIGNATURE)?;
    let mut out = PNG_SIGNATURE.to_vec();
    while !chunks.is_empty() {
        let length = usize::try_from(u32::from_be_bytes(chunks.get(..4)?.try_into().ok()?)).ok()?;
        let (chunk, rest) = chunks.split_at_checked(length.checked_add(12)?)?;
        let name = &chunk[4..8];
        // An uppercase first letter marks a critical chunk.
        if name[0] & 0x20 == 0 || name == b"tRNS" {
            out.extend_from_slice(chunk);
        }
        chunks = rest;
    }
    Some(out)
}

fn decode_within(image: &Image, policy: &Policy) -> Option<Media> {
    let data = base64(&image.data)?;
    if data.starts_with(PNG_SIGNATURE) {
        png(&data, policy)?;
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

fn png(data: &[u8], policy: &Policy) -> Option<()> {
    let mut compressed = Vec::with_capacity(data.len());
    let mut chunks = data.get(8..)?;
    let ihdr = chunks.get(..21)?;
    if ihdr.get(..8)? != b"\0\0\0\x0dIHDR" {
        return None;
    }
    dimensions(
        u32::from_be_bytes(ihdr[8..12].try_into().ok()?),
        u32::from_be_bytes(ihdr[12..16].try_into().ok()?),
        policy,
    )?;
    let depth = ihdr[16];
    let color = ihdr[17];
    chunks = chunks.get(25..)?; // IHDR length, name, 13-byte payload, and CRC.
    let mut saw_idat = false;
    // Entries of the palette, none while there is no `PLTE`.
    let mut palette = 0;
    let mut transparent = false;
    loop {
        let length = usize::try_from(u32::from_be_bytes(chunks.get(..4)?.try_into().ok()?)).ok()?;
        let name = chunks.get(4..8)?;
        let payload = chunks.get(8..length.checked_add(8)?)?;
        let crc = chunks.get(length.checked_add(8)?..length.checked_add(12)?)?;
        chunks = chunks.get(length.checked_add(12)?..)?;
        match name {
            b"IDAT" => {
                saw_idat = true;
                compressed.extend_from_slice(payload);
            }
            b"PLTE" if palette == 0 && !saw_idat && !transparent => {
                if !matches!(color, 2 | 3 | 6)
                    || !(3..=768).contains(&length)
                    || length % 3 != 0
                    || (color == 3 && length / 3 > 1usize.checked_shl(u32::from(depth))?)
                {
                    return None;
                }
                palette = length / 3;
            }
            // The decoder keeps a second or misplaced `tRNS` without a word.
            b"tRNS" if policy.transparency => {
                let fits = match color {
                    0 => length == 2,
                    2 => length == 6,
                    3 => (1..=palette).contains(&length),
                    _ => false,
                };
                if transparent || saw_idat || !fits || chunk_crc(name, payload).to_be_bytes() != crc {
                    return None;
                }
                transparent = true;
            }
            b"IEND" if chunks.is_empty() && length == 0 => break,
            // The decoder may tolerate bad ancillary chunks. Inputs keep the
            // qualified subset of raster data and critical PNG chunks.
            _ if policy.ancillary
                && name.first()? & 0x20 != 0
                && !matches!(name, b"acTL" | b"fcTL" | b"fdAT")
                && chunk_crc(name, payload).to_be_bytes() == crc => {}
            _ => return None,
        }
    }
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    // Compressed text and profiles are never expanded.
    options.set_ignore_text_chunk(policy.ancillary);
    options.set_ignore_iccp_chunk(policy.ancillary);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(data), options);
    decoder.set_limits(png::Limits {
        bytes: policy.budget / 4 * 3,
    });
    let mut reader = png_result(decoder.read_info())?;
    check_png_stream(&compressed, png_raster_size(reader.info()))?;
    let mut output = vec![0; reader.output_buffer_size()?];
    let frame = png_result(reader.next_frame(&mut output))?;
    if frame.color_type == png::ColorType::Indexed {
        let entries = reader.info().palette.as_ref()?.len() / 3;
        let depth = usize::from(depth);
        let mask = (1 << depth) - 1;
        for row in output.chunks_exact(frame.line_size) {
            for x in 0..frame.width as usize {
                let bit = x * depth;
                let index = usize::from(row[bit / 8] >> (8 - depth - bit % 8)) & mask;
                if index >= entries {
                    return None;
                }
            }
        }
    }
    png_result(reader.finish())
}

fn chunk_crc(name: &[u8], payload: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(name);
    crc.update(payload);
    crc.sum()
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
                dimensions(u32::from(width), u32::from(height), &INPUT)?;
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
    let options = zune_jpeg::zune_core::options::DecoderOptions::new_safe()
        .set_strict_mode(true)
        .set_max_width(INPUT.max_axis as usize)
        .set_max_height(INPUT.max_axis as usize);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(data), options);
    decoder.decode().ok()?;
    let read = decoder.into_inner().position() as usize;
    // The marker scan already required the final two bytes to be EOI.
    (read == data.len() || read + 2 == data.len()).then_some(())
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

    /// One chunk with its CRC.
    fn chunk(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
        [&length[..], name, payload, &chunk_crc(name, payload).to_be_bytes()].concat()
    }

    fn zlib(raster: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(raster).unwrap();
        encoder.finish().unwrap()
    }

    /// A gray PNG with `extra` chunks before its data.
    fn gray(width: u32, height: u32, extra: &[Vec<u8>], data: Vec<u8>) -> Vec<u8> {
        let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 0, 0, 0, 0]].concat();
        let mut png = [&b"\x89PNG\r\n\x1a\n"[..], &chunk(b"IHDR", &header)].concat();
        png.extend(extra.concat());
        if !data.is_empty() {
            png.extend(chunk(b"IDAT", &data));
        }
        png.extend(chunk(b"IEND", b""));
        png
    }

    fn pixel(extra: &[Vec<u8>]) -> Vec<u8> {
        gray(1, 1, extra, zlib(&[0, 0]))
    }

    #[test]
    fn output_images_skip_checked_ancillary_chunks_only() {
        let credentials = chunk(b"caBX", b"synthetic content credentials");
        let text = chunk(b"zTXt", b"key\0\0broken deflate is never read");
        let profile = chunk(b"iCCP", b"name\0\0broken profile is never read");
        for extra in [vec![credentials.clone()], vec![text], vec![profile]] {
            assert_eq!(png(&pixel(&extra), &OUTPUT), Some(()));
            assert_eq!(png(&pixel(&extra), &INPUT), None);
        }
        let mut wrong = credentials.clone();
        *wrong.last_mut().unwrap() ^= 1;
        for extra in [
            vec![wrong],
            vec![chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0])],
            vec![chunk(b"fcTL", &[0; 26])],
            vec![chunk(b"fdAT", &[0; 8])],
            vec![chunk(b"CRIT", b"")],
        ] {
            assert_eq!(png(&pixel(&extra), &OUTPUT), None);
        }
    }

    #[test]
    fn templates_take_checked_ancillary_chunks_and_lose_them_before_sending() {
        let credentials = chunk(b"caBX", b"synthetic content credentials");
        let transparent = chunk(b"tRNS", &[0, 0]);
        let made = pixel(&[credentials.clone(), transparent.clone(), chunk(b"tEXt", b"key\0value")]);
        assert_eq!(png(&made, &TEMPLATE), Some(()));
        assert_eq!(png(&made, &INPUT), None);
        let sent = without_ancillary(&[Image { data: encode_base64(&made) }]);
        assert_eq!(base64(&sent[0].data).unwrap(), pixel(&[transparent]));
        // Anything else goes out as it came in.
        let jpeg = encode_base64(b"\xff\xd8synthetic");
        assert_eq!(without_ancillary(&[Image { data: jpeg.clone() }])[0].data, jpeg);
        let mut wrong = credentials;
        *wrong.last_mut().unwrap() ^= 1;
        for extra in [wrong, chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0])] {
            assert_eq!(png(&pixel(&[extra]), &TEMPLATE), None);
        }
    }

    #[test]
    fn a_kept_transparency_chunk_has_to_follow_the_specification() {
        // A 1x1 image of one colour type: `before` and `after` surround its data.
        let image = |color: u8, before: &[Vec<u8>], after: &[Vec<u8>]| {
            let samples = [1, 0, 3, 1, 2, 0, 4][usize::from(color)];
            let header = [&1_u32.to_be_bytes()[..], &1_u32.to_be_bytes(), &[8, color, 0, 0, 0]].concat();
            [&PNG_SIGNATURE[..], &chunk(b"IHDR", &header), &before.concat(),
                &chunk(b"IDAT", &zlib(&vec![0; samples + 1])), &after.concat(), &chunk(b"IEND", b"")].concat()
        };
        let trns = |length| chunk(b"tRNS", &vec![0; length]);
        let plte = chunk(b"PLTE", &[0; 6]);
        for (name, data) in [
            ("gray", image(0, &[trns(2)], &[])),
            ("colour", image(2, &[trns(6)], &[])),
            ("indexed", image(3, &[plte.clone(), trns(2)], &[])),
        ] {
            assert_eq!(png(&data, &TEMPLATE), Some(()), "{name}");
        }
        let mut wrong = trns(2);
        *wrong.last_mut().unwrap() ^= 1;
        for (name, data) in [
            ("twice", image(0, &[trns(2), trns(2)], &[])),
            ("after the data", image(0, &[], &[trns(2)])),
            ("wrong CRC", image(0, &[wrong], &[])),
            ("gray length", image(0, &[trns(6)], &[])),
            ("colour length", image(2, &[trns(2)], &[])),
            ("gray with alpha", image(4, &[trns(2)], &[])),
            ("colour with alpha", image(6, &[trns(6)], &[])),
            ("no palette", image(3, &[trns(1)], &[])),
            ("before the palette", image(3, &[trns(1), plte.clone()], &[])),
            ("before a suggested palette", image(2, &[trns(6), plte.clone()], &[])),
            ("more than the palette", image(3, &[plte.clone(), trns(3)], &[])),
            ("empty", image(3, &[plte.clone(), trns(0)], &[])),
        ] {
            assert_eq!(png(&data, &TEMPLATE), None, "{name}");
        }
    }

    #[test]
    fn output_images_have_to_be_whole_and_within_the_limits() {
        let good = pixel(&[]);
        assert_eq!(png(&good, &OUTPUT), Some(()));
        // Real bytes, not only a small header: 16 MiB of pixels.
        let large = gray(4096, 4096, &[], {
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
            encoder.write_all(&vec![0; 4097 * 4096]).unwrap();
            encoder.finish().unwrap()
        });
        assert!(large.len() > 16 * 1024 * 1024);
        assert_eq!((png(&large, &OUTPUT), png(&large, &INPUT)), (Some(()), None));
        // Larger than any input, which the output policy allows.
        let wide = gray(5000, 1, &[], zlib(&[0; 5001]));
        assert_eq!((png(&wide, &OUTPUT), png(&wide, &INPUT)), (Some(()), None));
        let mut bad_crc = good.clone();
        let last_data = bad_crc.len() - 13;
        bad_crc[last_data] ^= 1;
        let refused = [
            ("cut file", good[..good.len() - 5].to_vec()),
            ("wrong CRC", bad_crc),
            ("no IDAT", gray(1, 1, &[], Vec::new())),
            ("zero size", gray(0, 1, &[], zlib(&[0]))),
            ("huge axis", gray(8193, 1, &[], zlib(&[0; 8194]))),
            ("huge area", gray(8192, 8192, &[], zlib(&[0, 0]))),
            ("broken zlib", gray(1, 1, &[], vec![1, 2, 3])),
            ("bomb", gray(1, 1, &[], zlib(&vec![0; 1 << 24]))),
            ("GIF", b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec()),
        ];
        for (name, data) in refused {
            assert_eq!(png(&data, &OUTPUT), None, "{name}");
        }
    }
}
