//! Windows shows the password page and administrator prompts on a desktop of their own, which no
//! program of the user can see or reach. That is good, and Pane does not change it: the daemon, which
//! talks to the network, stays a program of the user.
//!
//! A small service (`server`) starts a helper for it on request (`helper`). The helper runs as the
//! system, in the session of the user. It has none of the system's privileges and does not count as
//! administrator, but it still is the system, so it does only two things: hand over the picture of that
//! desktop, and press keys and buttons.
//!
//! Who may ask for that:
//! - Only the installed `paned.exe`, which only administrators can replace, and only for its own
//!   session. Programs of the same user can make `paned.exe` do things, so this keeps out others, not
//!   them. What they could do then is limited by the helper, which decides by itself:
//! - While the page for the password has the keyboard, keys and buttons are passed on. That is as good as
//!   sitting in front of it: the password is still needed.
//! - Otherwise only if an administrator chose so when installing. Whoever does gives up some of what the
//!   prompts protect from.
//!
//! Every connection has a time limit for each step, so nobody waits for a process that hangs.
#![cfg(windows)]

mod client;
mod helper;
mod pipe;
pub mod registry;
mod server;
pub mod service;
mod wire;

pub use client::{Hands, Picture, Shown, View, check, is_above, is_apart, shown, watch};
pub use helper::run as help;
pub use server::{install, prompts_allowed, remove, serve};
pub use wire::{Desk, Held};
