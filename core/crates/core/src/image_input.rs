//! Image request envelopes are checked before any route or media probe.

use crate::failure::Failure;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) mod validator;

pub use validator::FLAG as VALIDATOR_FLAG;

/// Run the contained decoder entry point from the core executable.
pub fn validator_entry() -> i32 {
    validator::helper(budget::decode)
}

mod budget;
pub use budget::DecoderAllocator;

pub(crate) const FEATURE: &str = "image_input";
const MAX_BYTES: usize = 1_048_576;
const MAX_ENCODED: usize = 1_572_864;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Image {
    pub(crate) data: String,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Image").finish_non_exhaustive()
    }
}

fn digit(byte: u8) -> Option<u8> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

fn decoded_size(encoded: &[u8]) -> Option<usize> {
    if encoded.is_empty() || encoded.len() % 4 != 0 {
        return None;
    }
    let padding = encoded
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'=')
        .count();
    let (body, _) = encoded.split_at(encoded.len() - padding);
    if padding > 2 || !body.iter().all(|&byte| digit(byte).is_some()) {
        return None;
    }
    let spare = match padding {
        1 => 0b11,
        2 => 0b1111,
        _ => 0,
    };
    if digit(*body.last()?)? & spare != 0 {
        return None;
    }
    Some(encoded.len() / 4 * 3 - padding)
}

pub(crate) fn parse(raw: Option<&Value>) -> Result<Vec<Image>, ()> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let images: Vec<Image> = serde_json::from_str(raw.as_str().ok_or(())?).map_err(|_| ())?;
    if !(1..=4).contains(&images.len()) {
        return Err(());
    }
    let mut total = 0;
    for image in &images {
        total += image.data.len();
        if total > MAX_ENCODED
            || !decoded_size(image.data.as_bytes()).is_some_and(|size| size <= MAX_BYTES)
        {
            return Err(());
        }
    }
    Ok(images)
}

pub(crate) fn cleanup_failed() -> Failure {
    Failure::new(
        "image_cleanup_failed",
        "Image processing could not be fully cleaned up.",
    )
}

pub(crate) fn unsupported() -> Failure {
    Failure::new(
        "unsupported_input",
        "Image input has no live-qualified route for this request.",
    )
}

/// Claude replaced or converted an attachment before inference.
pub(crate) fn not_accepted() -> Failure {
    Failure::new(
        "unsupported_input",
        "Claude did not accept the images unchanged and the prompt was not sent. \
         Attach valid PNG or JPEG images of at most 2,000 pixels per side and 500 KiB.",
    )
}
