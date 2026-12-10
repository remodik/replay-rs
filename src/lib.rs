pub mod audio;
mod clip_rename;
pub mod config;
pub mod encoders;
pub mod gui;
pub mod instance;
pub mod media;
pub mod overlay;
pub mod pipeline;
pub mod platform;
pub mod player;
pub mod player_view;
#[cfg(target_os = "linux")]
pub mod portal;
pub mod recorder;
pub mod ringbuf;
pub mod saver;
pub mod service;
#[cfg(target_os = "linux")]
pub mod shortcuts;
#[cfg(windows)]
#[path = "shortcuts_windows.rs"]
pub mod shortcuts;
pub mod thumbs;
#[cfg(target_os = "linux")]
pub mod tray;
pub mod trim;
