use clap::{Parser, Subcommand};

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
struct Cli {
    /// Path to the configuration file.
    #[arg(long, default_value = "~/.config/limina/config.toml")]
    config: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print connection and focus status.
    Status,
    /// Reload the configuration.
    Reload,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Status) => {
            println!("config: {}", cli.config);
            println!("status: skeleton (not implemented)");
        }
        Some(Command::Reload) => {
            println!("reload requested for {} (not implemented)", cli.config);
        }
        None => println!("limina: use --help"),
    }
}
