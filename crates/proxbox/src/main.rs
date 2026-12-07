//! proxbox: disposable Linux boxes on Proxmox VE.

mod cli;
mod init;
mod paths;
mod serve;
mod settings;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "proxbox", version, about = "Disposable Linux boxes on Proxmox VE")]
struct Cli {
    /// Context (cluster) to use. Default: the current context.
    #[arg(long, global = true, env = "PROXBOX_CONTEXT")]
    context: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save a node URL and a Proxmox API token as a context.
    Login(cli::LoginArgs),
    /// Create a box and print its ID.
    Create(cli::CreateArgs),
    /// List your boxes.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete a box by ID or name.
    Delete {
        /// Box ID or name.
        id: String,
    },
    /// Set up proxbox on this Proxmox cluster (run once, as root, on any node).
    Init(init::InitArgs),
    /// Run the node service (started by proxbox.service).
    Serve,
    #[command(name = "__front", hide = true)]
    Front,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Cli::parse();
    let context = args.context.as_deref();
    let result = match args.command {
        Command::Login(login) => cli::login(login).await,
        Command::Create(create) => cli::create(context, create).await,
        Command::List { json } => cli::list(context, json).await,
        Command::Delete { id } => cli::delete(context, &id).await,
        Command::Init(init) => init::run(&init),
        Command::Serve => serve::run().await,
        Command::Front => serve::front::run().await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
