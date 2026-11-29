//! Windows Window Snapping (`wws`): Ubuntu-style keyboard and 9-zone mouse
//! window snapping with smooth DWM reveal animations using exclusively
//! documented, update-safe Win32/DWM APIs.

pub mod animator;
pub mod app;
pub mod core;
pub mod mouse;
pub mod win32;
