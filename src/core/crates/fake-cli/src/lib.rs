//! Pieces shared by the scripted binaries `fake-cli` and `fake-core`: the
//! scenario file, the steps both understand, stdio handling, process
//! lineage, the protocol schemas and the scripted interactive session. `executable` serves the test suites.

mod command;
pub mod executable;
pub mod lineage;
pub mod scenario;
pub mod schemas;
pub mod session;
mod staging;
pub mod stdio;
pub mod steps;
