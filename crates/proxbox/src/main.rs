//! proxbox: disposable Linux boxes on Proxmox VE.

mod cli;
mod digest;
mod firewall;
mod init;
mod mcp;
mod paths;
mod remote;
mod serve;
mod settings;
mod ui;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "proxbox",
    version,
    about = "Disposable Linux boxes on Proxmox VE, for people and AI agents",
    styles = ui::HELP_STYLES,
    after_help = ui::EXAMPLES,
)]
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
    /// Delete every box of your token.
    Sweep {
        /// Do not ask first.
        #[arg(long, short)]
        yes: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a command in a box; exits with the command's exit code.
    #[command(after_help = ui::EXEC_EXAMPLES)]
    Exec(remote::ExecArgs),
    /// Open a login shell in a box on a terminal, like `exec -it BOX bash`.
    Shell {
        /// Box ID or name.
        id: String,
        /// User name or uid in the box. Default: root.
        #[arg(long)]
        user: Option<String>,
    },
    /// Copy a local file, a directory (-r) or an archive's contents
    /// (--extract) into a box.
    Push(remote::PushArgs),
    /// Copy a file, or a directory (-r), out of a box.
    Pull(remote::PullArgs),
    /// Set up proxbox on this Proxmox cluster (run once, as root, on any node).
    Init(init::InitArgs),
    /// Serve the box tools to an MCP client: over stdio with the current
    /// context, or over HTTP with --listen.
    Mcp(mcp::McpArgs),
    /// Run the node service (started by proxbox.service).
    Serve,
    #[command(name = "__front", hide = true)]
    Front,
}

fn main() -> ExitCode {
    // The file helper joins a box's user namespace, which only a
    // single-threaded process may do: it must run before the runtime
    // starts its threads.
    let mut raw = std::env::args();
    if raw.nth(1).as_deref() == Some(serve::boxfs::HELPER_ARG) {
        serve::boxfs::helper_main(&raw.next().unwrap_or_default());
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            ui::error(&anyhow::anyhow!("cannot start the async runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run())
}

async fn run() -> ExitCode {
    let args = Cli::parse();
    let context = args.context.as_deref();
    let result = match args.command {
        Command::Login(login) => cli::login(login).await,
        Command::Create(create) => cli::create(context, create).await,
        Command::List { json } => cli::list(context, json).await,
        Command::Delete { id } => cli::delete(context, &id).await,
        Command::Sweep { yes, json } => cli::sweep(context, yes, json).await,
        Command::Exec(exec) => return exit_code(remote::exec(context, exec).await),
        Command::Shell { id, user } => return exit_code(remote::shell(context, id, user).await),
        Command::Push(push) => remote::push(context, push).await,
        Command::Pull(pull) => remote::pull(context, pull).await,
        Command::Init(init) => init::run(&init),
        Command::Mcp(args) => mcp::run(context, args).await,
        Command::Serve => serve::run().await,
        Command::Front => serve::front::run().await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            ui::error(&e);
            ExitCode::FAILURE
        }
    }
}

/// The command's own exit code; 255 when proxbox itself failed, as ssh
/// does, so the two stay apart.
fn exit_code(result: anyhow::Result<i32>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(255)),
        Err(e) => {
            ui::error(&e);
            ExitCode::from(255)
        }
    }
}
