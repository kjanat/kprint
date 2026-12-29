//! Contracts for embedding a host. Implementations live in kprint-platform
//! and frontends supply filesystem, output, interaction and compiler services.
#[macro_use]
pub mod environment;
pub mod compiler;
pub mod download_waits;
pub mod editor_policy;
pub mod options;
pub mod revision_routes;
pub mod selection;
pub mod ui;
