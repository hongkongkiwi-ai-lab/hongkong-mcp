//! Core Hong Kong cross-border data client, rendering, and MCP protocol handlers.

pub mod api;
pub mod mcp;
#[cfg(feature = "native")]
pub mod mcp_http;
#[cfg(feature = "native")]
pub mod proxy;
pub mod render;
pub mod sources;
#[cfg(feature = "native")]
pub mod update;
