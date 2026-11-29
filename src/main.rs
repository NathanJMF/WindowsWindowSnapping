//! `wws.exe`: Console CLI entrypoint for Windows Window Snapping.

use std::process::ExitCode;

fn main() -> ExitCode {
    windows_window_snapping::app::main_entry()
}
