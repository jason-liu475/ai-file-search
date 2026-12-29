//! Audited native operations that cannot live in the unsafe-free application crates.

#[cfg(windows)]
pub mod usn;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use watch::{DirectoryWatch, WatchEvent};
#[cfg(windows)]
pub use windows::{create_private_pipe, current_user_sid, verify_private_pipe_client};
