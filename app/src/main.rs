// Keeps an extra console window away on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    toss_app::run()
}
