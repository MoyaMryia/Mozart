use clap::Parser;
use mozart_core::config::Config;
use mozart_finder::server::{serve_unix, AppState};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "mozart-finder", about = "Mozart AI weight finder and staging service")]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    print_config: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let path = Config::resolve_path(args.config.as_deref());
    let config = Config::load_from(path.as_deref())?;

    if args.print_config {
        println!("{}", mozart_finder::config_description(&config)?);
        return Ok(());
    }

    let finder_cfg = config.effective_finder();
    if !finder_cfg.enabled {
        eprintln!("mozart-finder is disabled in configuration ([finder].enabled = false)");
        return Ok(());
    }

    let socket_path = config.finder_socket();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let state = AppState::from_config(&config, path)?;
        serve_unix(state, socket_path).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}
