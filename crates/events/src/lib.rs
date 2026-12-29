//! Core Hong Kong LCSD cultural programmes client, rendering, and MCP protocol handlers.

pub mod api;
#[cfg(feature = "native")]
pub mod http;
pub mod mcp;
#[cfg(feature = "native")]
pub mod proxy;
pub mod render;
pub mod sources;
#[cfg(feature = "native")]
pub mod update;
