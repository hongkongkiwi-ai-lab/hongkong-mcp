//! `hklcsd-mcp` — Hong Kong LCSD MCP server over stdio.
//!
//! Run without arguments to speak MCP on stdio. `--version` and `--help` are
//! answered directly so the installer can compare the installed version against a
//! release tag without starting a server.

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "hklcsd-mcp",
    version,
    about = "An MCP server for Hong Kong LCSD beaches, pools, parks and leisure facilities",
    long_about = "An MCP server for Hong Kong LCSD beaches, pools, parks and leisure facilities.\n\n\
                  With no arguments it speaks MCP over stdio.\n\
                  Use `hklcsd mcp --host <HOST> --port <PORT>` (or `--bind <ADDRESS>`) for the streamable HTTP transport."
)]
struct Cli {
    /// Outbound proxy URL (http://, https://, socks5://, socks5h://). Overrides HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/SOCKS_PROXY/MCP_PROXY.
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
    /// Comma-separated host/domain bypass list. Overrides NO_PROXY/no_proxy.
    #[arg(long, value_name = "LIST")]
    no_proxy: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    hklcsd::proxy::set_cli_overrides(cli.proxy, cli.no_proxy);
    let client = hklcsd::api::Client::new()?;
    hklcsd::mcp::serve_blocking(client)
}
