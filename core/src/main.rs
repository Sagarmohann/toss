//! Toss without a window, for servers, for scripts and for AI agents.

fn main() -> std::process::ExitCode {
    toss_core::cli::main(std::env::args().skip(1).collect())
}
