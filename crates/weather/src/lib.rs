//! Hong Kong Observatory weather data library and MCP tool handlers.

pub mod api;
pub mod mcp;
#[cfg(feature = "native")]
pub mod proxy;
#[cfg(feature = "native")]
pub mod render;
pub mod sources;
