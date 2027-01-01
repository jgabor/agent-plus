//! A native window on a Mac, which shows a screen that another thread or
//! another process draws in memory, and passes on your pointer and keys.
//!
//! The window is for macOS alone. [`keymap`], which gives the guest the Mac's
//! keyboard, is plain Rust, which the compositor's tests on Linux take by its
//! path, to check it against libxkbcommon.

#[cfg(target_os = "macos")]
mod appkit;
pub mod keymap;

#[cfg(target_os = "macos")]
pub use appkit::{Desktop, Handle, Pixels, Window, find_desktop};
