use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "mtr-hk-mcp-http",
    version,
    about = "Hong Kong MTR MCP Streamable HTTP/SSE server"
)]
struct Args {
    /// Host IP to bind (overrides host from MTR_HTTP_ADDR, default 0.0.0.0).
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
    /// TCP port to listen on (overrides port from MTR_HTTP_ADDR / PORT, default 8080).
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// Static API key required on /mcp (overrides MCP_API_KEY / MTR_MCP_API_KEY).
    #[arg(long, value_name = "KEY")]
    api_key: Option<String>,
    /// Proxy URL (http, https, socks5, socks5h) overriding all proxy env vars.
    #[arg(long, value_name = "URL")]
    proxy: Option<String>,
    /// Comma-separated hosts/domains to bypass proxy, overriding NO_PROXY.
    #[arg(long, value_name = "LIST")]
    no_proxy: Option<String>,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    mtr_hk::proxy::set_cli_overrides(args.proxy, args.no_proxy);
    let addr = match mtr_hk::server::resolve_http_addr(args.host.as_deref(), args.port) {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("mtr-hk-mcp-http: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = mtr_hk::server::run_http_with_api_key(addr, args.api_key).await {
        eprintln!("mtr-hk-mcp-http: {error}");
        std::process::exit(1);
    }
}
