//! A fake-run checkpoint shared by the typed run tests and the wire runner.

use serde_json::Value;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::time::Instant;

pub(crate) struct RunProducerBarrier {
    event: Value,
    file: PathBuf,
    release: bool,
    received_at: Option<Instant>,
}

impl RunProducerBarrier {
    pub(crate) fn new(event: Value, file: PathBuf, release: bool) -> Self {
        Self {
            event,
            file,
            release,
            received_at: None,
        }
    }

    pub(crate) fn observe(&mut self, frame: &Value, received: Instant) -> Result<(), String> {
        if self.received_at.is_some()
            || !self
                .event
                .as_object()
                .expect("an event checkpoint needs named fields")
                .iter()
                .all(|(name, value)| frame.get(name) == Some(value))
        {
            return Ok(());
        }
        if self.release {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&self.file)
                .map_err(|error| format!("release the fake run producer: {error}"))?;
        }
        self.received_at = Some(received);
        Ok(())
    }

    pub(crate) fn check(&self, finished: Instant, result: &Value) -> Result<(), String> {
        if self.received_at.is_none_or(|event| event > finished) {
            return Err("the fake run finished before the live checkpoint".to_owned());
        }
        if !self.release && result["status"] == "succeeded" {
            return Err("the fake run succeeded with its producer held".to_owned());
        }
        if self.file.exists() != self.release {
            return Err("the fake producer release file disagrees with the control".to_owned());
        }
        Ok(())
    }
}
