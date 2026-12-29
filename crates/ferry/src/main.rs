//! `hkferry` — Hong Kong ferry ETAs and timetables CLI and MCP server.

mod mcp_http;
mod render;
mod update;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use hongkong_ferry_skill::api::{self, Client, Operator};
use hongkong_ferry_skill::{mcp, proxy};

#[derive(Parser)]
#[command(
    name = "hkferry",
    version,
    about = "Hong Kong ferry ETAs and timetables — CLI and MCP server",
    arg_required_else_help = true
)]
struct Cli {
    /// Print machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    /// Outbound proxy URL (http://, https://, socks5://, socks5h://). Overrides MCP_PROXY/HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/SOCKS_PROXY.
    #[arg(long, global = true, value_name = "URL")]
    proxy: Option<String>,

    /// Comma-separated host/domain bypass list. Overrides NO_PROXY/no_proxy.
    #[arg(long, global = true, value_name = "LIST")]
    no_proxy: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List routes for one operator or both
    Routes {
        /// hkkf, sunferry, or all
        #[arg(long, default_value = "all")]
        operator: String,
    },
    /// Live next sailings
    #[command(alias = "next")]
    Eta {
        /// hkkf or sunferry
        operator: String,
        /// Route id, code, timetable slug or name substring
        route: String,
        /// outbound or inbound (HKKF only; default outbound)
        #[arg(long, short)]
        direction: Option<String>,
    },
    /// Published timetable
    #[command(alias = "schedule")]
    Timetable {
        /// hkkf or sunferry
        operator: String,
        /// Route id, code, timetable slug or name substring
        route: String,
        /// outbound or inbound (HKKF only; default outbound)
        #[arg(long, short)]
        direction: Option<String>,
    },
    /// Update this binary using the method it was installed with
    Update {
        /// Only report the current version, latest release and install method
        #[arg(long)]
        check: bool,
        /// Reinstall even when the current version is up to date
        #[arg(long)]
        force: bool,
    },
    /// Run the MCP server over stdio
    Mcp,
    /// Run the MCP Streamable HTTP server (/mcp and /health)
    #[command(alias = "mcp-http")]
    Serve {
        /// Bind address (use 0.0.0.0 inside containers)
        #[arg(long, env = "HKFERRY_HOST", default_value = "127.0.0.1")]
        host: String,
        /// TCP port to listen on
        #[arg(long, env = "HKFERRY_PORT", default_value_t = 8080)]
        port: u16,
        /// Optional Bearer / X-API-Key required on /mcp (required on non-loopback binds unless --allow-unauthenticated)
        #[arg(long, env = "MCP_API_KEY")]
        api_key: Option<String>,
        /// Explicitly allow binding to a non-loopback address without an API key
        #[arg(long, env = "MCP_ALLOW_UNAUTHENTICATED")]
        allow_unauthenticated: bool,
        /// Additional allowed Origin header values (comma-separated, e.g. <https://app.example.com>)
        #[arg(long, env = "MCP_ALLOWED_ORIGINS", value_delimiter = ',')]
        allowed_origins: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    proxy::set_cli_overrides(cli.proxy, cli.no_proxy);
    let client = Client::new()?;

    if let Command::Mcp = cli.command {
        return mcp::serve(client).await;
    }

    if let Command::Serve {
        host,
        port,
        api_key,
        allow_unauthenticated,
        allowed_origins,
    } = cli.command
    {
        let api_key = api_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return mcp_http::serve(
            client,
            &host,
            port,
            api_key,
            allow_unauthenticated,
            &allowed_origins,
        )
        .await;
    }

    match cli.command {
        Command::Routes { operator } => {
            let routes = if operator.eq_ignore_ascii_case("all") {
                client.all_routes().await?
            } else {
                client.routes(Operator::parse(&operator)?).await?
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&routes)?);
            } else {
                println!("{}", render::routes(&routes));
            }
        }
        Command::Eta {
            operator,
            route,
            direction,
        } => {
            let operator = Operator::parse(&operator)?;
            let directions = ["outbound", "inbound"];
            if let Some(direction) = &direction
                && !directions.contains(&direction.as_str())
            {
                bail!("--direction must be outbound or inbound");
            }
            let routes = client.routes(operator).await?;
            let route = api::find_route(&routes, &route).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown {} route '{route}'; run `hkferry routes --operator {}`",
                    operator.label(),
                    operator.label()
                )
            })?;
            let report = client.eta(operator, route, direction.as_deref()).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", render::eta(&report));
            }
        }
        Command::Timetable {
            operator,
            route,
            direction,
        } => {
            let operator = Operator::parse(&operator)?;
            let directions = ["outbound", "inbound"];
            if let Some(direction) = &direction
                && !directions.contains(&direction.as_str())
            {
                bail!("--direction must be outbound or inbound");
            }
            let routes = client.routes(operator).await?;
            let route = api::find_route(&routes, &route).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown {} route '{route}'; run `hkferry routes --operator {}`",
                    operator.label(),
                    operator.label()
                )
            })?;
            let report = client
                .timetable(operator, route, direction.as_deref())
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", render::timetable(&report));
            }
        }
        Command::Update { check, force } => {
            update::run(check, force)?;
        }
        Command::Mcp | Command::Serve { .. } => unreachable!(),
    }
    Ok(())
}
