//! `hkevents` — LCSD cultural programmes CLI and MCP server.

use std::sync::Arc;

use anyhow::{Result, bail};
use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use hongkong_events_skill::{api, http, mcp, proxy, render, update};

use api::{Client, Filter};

#[derive(Parser)]
#[command(
    name = "hkevents",
    version,
    about = "Hong Kong LCSD cultural programmes — CLI and MCP server",
    arg_required_else_help = true
)]
struct Cli {
    /// Print machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    /// Outbound proxy URL (http://, https://, socks5://, socks5h://, socks4://, socks4a://). Overrides MCP_PROXY/HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/SOCKS_PROXY.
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
    /// Upcoming cultural programmes
    #[command(alias = "upcoming")]
    List {
        /// First date to include, YYYY-MM-DD (default today)
        #[arg(long)]
        from: Option<String>,
        /// Number of days to include (default 30; 0 means all)
        #[arg(long, short, default_value_t = 30)]
        days: i64,
        /// Venue name substring
        #[arg(long, short)]
        venue: Option<String>,
        /// Free-text search in title, description and presenter
        #[arg(long, short)]
        query: Option<String>,
        /// Only programmes whose price says Free
        #[arg(long)]
        free: bool,
        /// Only these source slugs (comma-separated; default all compiled in)
        #[arg(long, value_delimiter = ',')]
        source: Vec<String>,
        /// Maximum rows (default 30; 0 means all)
        #[arg(long, short, default_value_t = 30)]
        limit: usize,
    },
    /// List the event sources compiled into this binary
    Sources,
    /// Full details for one programme id
    Show {
        /// Programme id from `list`
        id: String,
    },
    /// List LCSD venues
    Venues {
        /// Venue name or district substring
        #[arg(long, short)]
        query: Option<String>,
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
    /// Run the MCP server over Streamable HTTP (/mcp and /health)
    #[command(alias = "http")]
    Serve {
        /// Listen host (use 0.0.0.0 inside Docker / Apple Container)
        #[arg(long, env = "MCP_HOST", default_value = "127.0.0.1")]
        host: String,
        /// Listen port
        #[arg(long, env = "MCP_PORT", default_value_t = 8787)]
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

fn parse_date(value: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|_| anyhow::anyhow!("date must be YYYY-MM-DD, got {value:?}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    proxy::set_cli_overrides(cli.proxy, cli.no_proxy);
    let client = Client::new()?;

    match cli.command {
        Command::Mcp => return mcp::serve(client).await,
        Command::Serve {
            host,
            port,
            api_key,
            allow_unauthenticated,
            allowed_origins,
        } => {
            let api_key = api_key
                .or_else(|| std::env::var("HKEVENTS_API_KEY").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            return http::serve(
                Arc::new(client),
                &host,
                port,
                api_key,
                allow_unauthenticated,
                &allowed_origins,
            )
            .await;
        }
        Command::List {
            from,
            days,
            venue,
            query,
            free,
            source,
            limit,
        } => {
            let from = match from {
                Some(value) => parse_date(&value)?,
                None => api::hong_kong_today(),
            };
            if days < 0 {
                bail!("--days must be zero or positive");
            }
            let to = if days == 0 {
                None
            } else {
                Some(from + chrono::Days::new(days as u64))
            };
            let index = client.load(days).await?;
            for warning in &index.warnings {
                eprintln!("warning: {warning}");
            }
            let events = api::filter_events(
                &index.events,
                &Filter {
                    from: Some(from),
                    to,
                    venue,
                    query,
                    sources: source,
                    free_only: free,
                    limit,
                },
            );
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else {
                println!("{}", render::list(&events));
            }
        }
        Command::Show { id } => {
            let index = client.load(365).await?;
            for warning in &index.warnings {
                eprintln!("warning: {warning}");
            }
            let event = index
                .events
                .iter()
                .find(|event| event.id == id)
                .ok_or_else(|| anyhow::anyhow!("no programme with id {id}"))?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(event)?);
            } else {
                println!("{}", render::show(event));
            }
        }
        Command::Venues { query } => {
            let index = client.load(0).await?;
            for warning in &index.warnings {
                eprintln!("warning: {warning}");
            }
            let mut venues = index.venues;
            if let Some(query) = &query {
                let needle = query.to_lowercase();
                venues.retain(|venue| {
                    venue.name_en.to_lowercase().contains(&needle) || venue.name_zh.contains(query)
                });
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&venues)?);
            } else {
                println!("{}", render::venues(&venues));
            }
        }
        Command::Sources => {
            let sources = Client::sources();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&sources)?);
            } else {
                for source in sources {
                    println!("{:<12} {}", source.name, source.kind);
                }
            }
        }
        Command::Update { check, force } => {
            update::run(check, force)?;
        }
    }
    Ok(())
}
