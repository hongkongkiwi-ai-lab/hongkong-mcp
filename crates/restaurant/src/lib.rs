//! Core library for Hong Kong restaurant licences, OpenRice search, and Foodpanda listings.

pub mod api;
pub mod mcp;
#[cfg(feature = "native")]
pub mod proxy;
#[cfg(feature = "native")]
pub mod render;
#[cfg(feature = "native")]
pub mod serve_http;
pub mod sources;
#[cfg(feature = "native")]
pub mod update;
