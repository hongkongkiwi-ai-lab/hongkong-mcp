//! Hong Kong Jockey Club horse racing and Mark Six, as a library.

pub mod api;
pub mod csv;
#[cfg(feature = "native")]
pub mod history;
pub mod lang;
pub mod mcp;
pub mod model;
#[cfg(feature = "native")]
pub mod proxy;
pub mod queries;
pub mod render;
pub mod sources;
#[cfg(feature = "native")]
pub mod watch;
