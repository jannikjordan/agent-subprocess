//! A text that a child was given and that its output must not carry on.

use super::STDERR_SAMPLE;
use std::borrow::Cow;

/// What stands where the text was.
const MARKER: &[u8] = b"[key removed]";

/// The forms the text can take in output: as given and as inside a JSON string.
/// The default hides nothing. It has no text form of its own.
#[derive(Clone, Default)]
pub(crate) struct Secret(Vec<Vec<u8>>);

impl Secret {
    pub(crate) fn new(text: Option<&str>) -> Self {
        let Some(text) = text else {
            return Self::default();
        };
        let mut forms = vec![text.as_bytes().to_vec()];
        if let Ok(quoted) = serde_json::to_string(text) {
            let escaped = &quoted.as_bytes()[1..quoted.len() - 1];
            if escaped != text.as_bytes() {
                forms.insert(0, escaped.to_vec());
            }
        }
        Self(forms)
    }

    /// `output` with the marker in every place of the text.
    pub(crate) fn mask<'a>(&self, output: &'a [u8]) -> Cow<'a, [u8]> {
        self.0.iter().fold(Cow::Borrowed(output), |output, form| {
            if !output.windows(form.len()).any(|window| window == form) {
                return output;
            }
            let (mut masked, mut at) = (Vec::with_capacity(output.len()), 0);
            while at < output.len() {
                if output[at..].starts_with(form) {
                    masked.extend_from_slice(MARKER);
                    at += form.len();
                } else {
                    masked.push(output[at]);
                    at += 1;
                }
            }
            Cow::Owned(masked)
        })
    }

    /// [`Self::mask`] for a kept start of a stream, which can end inside the text.
    pub(crate) fn mask_sample(&self, mut sample: Vec<u8>) -> Vec<u8> {
        if sample.len() >= STDERR_SAMPLE {
            let cut = self.0.iter()
                .filter_map(|form| (1..form.len()).rev().find(|&length| sample.ends_with(&form[..length])))
                .max();
            sample.truncate(sample.len() - cut.unwrap_or(0));
        }
        self.mask(&sample).into_owned()
    }
}
