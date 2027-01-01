//! The wire protocol between an SDK and the core: frames in, events out.

mod events;
pub(crate) mod fields;
mod frames;
mod members;
mod output;
pub(crate) mod protocol;
mod queue;
mod reader;
mod writer;
