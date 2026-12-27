//! `hkjc-mcp` — Hong Kong Jockey Club MCP server (stdio and streamable HTTP).

use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
#[command(
    name = "hkjc-mcp",
    version,
    about = "Hong Kong Jockey Club MCP server (stdio by default, or streamable HTTP with --http / --host / --port)"
)]
struct Cli {
    /// Upstream proxy URL (http://, https://, socks5://, socks5h://, socks4://, socks4a://).
    /// Overrides MCP_PROXY, HTTP_PROXY, HTTPS_PROXY, ALL_PROXY, SOCKS_PROXY.
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,

    /// Comma-separated hosts/CIDRs to bypass the proxy. Overrides NO_PROXY / no_proxy.
    #[arg(long, value_name = "LIST")]
    no_proxy: Option<String>,

    /// Serve streamable HTTP at this address instead of stdio
    #[arg(
        long,
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:8765"
    )]
    http: Option<String>,

    /// Host to bind when serving over HTTP (implies HTTP mode)
    #[arg(long, value_name = "HOST")]
    host: Option<String>,

    /// Port to bind when serving over HTTP (implies HTTP mode)
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,

    /// Bearer token / API key required by the HTTP transport (also MCP_API_KEY / HKJC_MCP_TOKEN)
    #[arg(long = "api-key", alias = "token", value_name = "KEY")]
    api_key: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    hkjc::proxy::set_cli_overrides(cli.proxy, cli.no_proxy);
    let client = hkjc::api::Client::new()?;

    let address = if cli.host.is_some() || cli.port.is_some() {
        Some(format!(
            "{}:{}",
            cli.host.as_deref().unwrap_or("127.0.0.1"),
            cli.port.unwrap_or(8765)
        ))
    } else {
        cli.http
    };

    match address {
        Some(address) => {
            let token = cli
                .api_key
                .or_else(|| std::env::var("MCP_API_KEY").ok())
                .or_else(|| std::env::var("HKJC_MCP_TOKEN").ok())
                .filter(|value| !value.is_empty());
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(hkjc::mcp::serve_http(client, &address, token))
        }
        None => hkjc::mcp::serve_blocking(client),
    }
}
