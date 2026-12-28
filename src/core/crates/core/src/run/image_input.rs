//! Image request envelopes are checked before any route or media probe.

use crate::base::failure::Failure;
use crate::system::process::{Stop, StopHandle};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

pub(crate) mod validator;

pub use validator::FLAG as VALIDATOR_FLAG;
pub use validator::OUTPUT_FLAG as OUTPUT_VALIDATOR_FLAG;
pub use validator::TEMPLATE_FLAG as TEMPLATE_VALIDATOR_FLAG;

/// Run the contained decoder entry point from the core executable.
pub fn validator_entry() -> i32 {
    validator::helper(budget::decode, validator::decode)
}

/// The same entry point for the template images of image generation.
pub fn template_validator_entry() -> i32 {
    validator::helper(budget::decode, validator::decode_template)
}

/// Run the decoder of one generated image from the core executable.
pub fn output_validator_entry() -> i32 {
    validator::output_helper()
}

mod budget;
pub use budget::DecoderAllocator;

pub(crate) const FEATURE: &str = "image_input";
use crate::rules::run_rules::table::{MAX_IMAGE_BASE64_BYTES as MAX_ENCODED, MAX_IMAGE_BYTES as MAX_BYTES, MAX_IMAGE_COUNT};
/// Time from launch until the CLI has to accept the images or report its usage.
const ACCEPTANCE_LIMIT: Duration = Duration::from_secs(30);

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_ACCEPTANCE_LIMIT: Duration; }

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
    if !(1..=MAX_IMAGE_COUNT).contains(&images.len()) {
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
        crate::rules::run_rules::table::IMAGE_CLEANUP_MESSAGE,
    )
}

/// The text of a request no image route takes, also as `feature_status` says it.
pub(crate) const NO_ROUTE: &str = "Image input has no live-qualified route for this request.";

pub(crate) fn unsupported() -> Failure {
    refused(NO_ROUTE)
}

/// The CLI cannot take these images, and the prompt was not sent.
pub(crate) fn refused(message: impl Into<String>) -> Failure {
    Failure::new("unsupported_input", message)
}

/// Run a held turn under its own stop signal, so that a CLI that never gets to
/// the prompt is stopped before the run deadline. `expire` gives up on a turn
/// that is still held and returns whether it was.
pub(crate) async fn within_acceptance<T>(
    run: impl Future<Output = T>,
    expire: impl Fn() -> bool,
    hold: StopHandle,
    stop: &Stop,
) -> T {
    #[cfg(test)]
    let limit = TEST_ACCEPTANCE_LIMIT.try_with(|limit| *limit).unwrap_or(ACCEPTANCE_LIMIT);
    #[cfg(not(test))]
    let limit = ACCEPTANCE_LIMIT;
    let watch = async {
        let mut requested = tokio::time::timeout(limit, stop.wait()).await.is_ok();
        if !requested {
            requested = expire();
        }
        if !requested {
            stop.wait().await;
        }
        hold.request(stop.reason().unwrap_or(crate::system::process::StopReason::Cancel));
        std::future::pending::<std::convert::Infallible>().await
    };
    tokio::select! {
        biased;
        result = run => result,
        never = watch => match never {},
    }
}
