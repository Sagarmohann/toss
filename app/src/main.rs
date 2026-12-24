// Keeps an extra console window away on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    // "Toss.app/Contents/MacOS/toss-app mcp" is the whole setup an agent needs on a Mac. On Windows a program
    // with a window can't talk to a console, so toss.exe lies next to it there.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if cfg!(not(windows)) && toss_core::cli::knows(&args) {
        return toss_core::cli::main(args);
    }
    toss_app::run();
    ExitCode::SUCCESS
}
