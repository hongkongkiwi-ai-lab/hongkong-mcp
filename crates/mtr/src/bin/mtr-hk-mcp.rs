use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "mtr-hk-mcp", version, about = "Hong Kong MTR MCP stdio server")]
struct Args {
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
    if let Err(error) = mtr_hk::server::run_stdio().await {
        eprintln!("mtr-hk-mcp: {error}");
        std::process::exit(1);
    }
}
