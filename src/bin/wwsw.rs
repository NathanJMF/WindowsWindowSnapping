//! `wwsw.exe`: Zero-console Windows subsystem background daemon entrypoint
//! for Windows Window Snapping (used by logon scheduled tasks).

#![windows_subsystem = "windows"]

use std::process::ExitCode;

fn main() -> ExitCode {
    windows_window_snapping::app::main_entry()
}
