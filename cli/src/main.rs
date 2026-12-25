use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "seam",
    version,
    about = "List, search, and continue local AI coding sessions in any harness",
    after_help = seam_cli::HARNESSES
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Keep a persistent search cache at this path, so `query` (and the MCP
    /// search tool) re-read only the sessions that changed since the last
    /// run. Without it every run parses every session afresh.
    #[arg(
        long,
        global = true,
        env = "SEAM_CACHE",
        value_name = "PATH",
        value_hint = clap::ValueHint::FilePath
    )]
    cache: Option<std::path::PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Lib(seam_cli::Command),
    /// Print the shell integration (add `eval "$(seam init zsh)"` to your shell config)
    ///
    /// Completions, plus ctrl+shift+r to pick a session recorded in the
    /// current folder.
    Init {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Shell {
    Zsh,
    Bash,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        return seam_cli::pick();
    };
    let command = match command {
        Command::Init { shell } => {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &shell_init(shell));
            return std::process::ExitCode::SUCCESS;
        }
        Command::Lib(seam_cli::Command::Completion { shell }) => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "seam", &mut script);
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &script);
            return std::process::ExitCode::SUCCESS;
        }
        Command::Lib(command) => command,
    };
    seam_cli::run(seam_cli::Cli {
        command,
        cache: cli.cache,
    })
}

fn shell_init(shell: Shell) -> Vec<u8> {
    let (completion_shell, guard, picker) = match shell {
        Shell::Zsh => (
            clap_complete::Shell::Zsh,
            Some(("if (( $+functions[compdef] )); then\n", "fi\n")),
            include_str!("../shell/init.zsh"),
        ),
        Shell::Bash => (
            clap_complete::Shell::Bash,
            None,
            include_str!("../shell/init.bash"),
        ),
    };
    let mut out = Vec::new();
    if let Some((open, _)) = guard {
        out.extend_from_slice(open.as_bytes());
    }
    clap_complete::generate(completion_shell, &mut Cli::command(), "seam", &mut out);
    if let Some((_, close)) = guard {
        out.extend_from_slice(close.as_bytes());
    }
    out.extend_from_slice(b"\n");
    out.extend_from_slice(picker.as_bytes());
    out
}
