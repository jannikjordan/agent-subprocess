//! What "local only" adds to the wire: the two wishes a client may set on any
//! request, and the `local_only_status` question.

use super::Inbound;
use crate::providers::{Shape, parse_object};
use crate::rules::local_only;
use crate::system::policy::{Asked, LocalOnly, Source};
use crate::wire::fields::is_wire_id;
use crate::wire::members::{Field, Members, plain};
use serde_json::{Value, json};

const WISHES: &[Field] = &[plain("local_only"), plain("require_local_only")];

/// The wishes of one request frame. A repeated or non-boolean one, or a frame
/// whose members cannot be read, is an error: a wish must never get lost.
pub(in crate::wire) fn wishes(line: &[u8]) -> Result<Asked, ()> {
    let text = std::str::from_utf8(line).map_err(|_| ())?;
    let mut repeated = false;
    let frame = Members {
        fields: WISHES,
        repeated: Some(&mut repeated),
        presence_only: false,
    }
    .read(text)
    .filter(|_| !repeated)
    .ok_or(())?;
    let wish = |name| match frame.get(name) {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or(()),
    };
    Ok(Asked {
        local_only: wish("local_only")?,
        require: wish("require_local_only")?,
    })
}

/// Nothing is passed over: an unknown member or a repeated key makes the whole
/// frame invalid. The wishes themselves are read by [`wishes`].
pub(super) fn parse_local_status_frame(text: &str) -> Inbound {
    let read = || {
        let frame = parse_object(text, &Shape::Unique)?;
        let known = ["type", "id", "local_only", "require_local_only"];
        if !frame.keys().all(|name| known.contains(&name.as_str())) {
            return None;
        }
        let id = frame.get("id")?.as_str().filter(|id| is_wire_id(id))?;
        Some(Inbound::LocalOnlyStatus(id.to_owned()))
    };
    read().unwrap_or(Inbound::Invalid)
}

/// The `local_only` frame that answers a `local_only_status`.
pub(crate) fn local_status_answer(id: &str, asked: Asked) -> Value {
    let (on, source, error) = match LocalOnly::decide(asked) {
        Ok(LocalOnly::Off) => (false, None, None),
        Ok(LocalOnly::On(Source::Policy)) => (true, Some("policy"), None),
        Ok(LocalOnly::On(Source::Client)) => (true, Some("client"), None),
        Err(failure) => (false, None, Some(failure.to_json())),
    };
    json!({
        "type": "local_only",
        "id": id,
        "on": on,
        "source": source,
        "error": error,
        "functions": local_only::rows(on),
    })
}
