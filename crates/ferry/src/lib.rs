//! Core library for Hong Kong ferry routes, live ETAs, timetables, and MCP dispatch.

pub mod api;
pub mod mcp;
#[cfg(feature = "native")]
pub mod proxy;
pub mod sources;
