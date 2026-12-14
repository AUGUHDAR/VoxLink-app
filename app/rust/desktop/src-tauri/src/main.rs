#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod business;
mod commands;
mod desktop;
mod lang;

fn main() {
    if let Err(error) = commands::run() {
        eprintln!("VoxLink desktop failed: {error}");
        std::process::exit(1);
    }
}
