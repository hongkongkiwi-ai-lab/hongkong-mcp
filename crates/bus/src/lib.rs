//! Core Hong Kong bus open-data client, rendering, and MCP protocol handlers.

pub mod api;
pub mod mcp;
#[cfg(feature = "native")]
pub mod proxy;
pub mod render;
