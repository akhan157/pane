//! Windows shows the password page and administrator prompts on a desktop of their own, which no
//! program of the user can see or reach. That is good, and Pane does not change it: the daemon, which
//! talks to the network, stays a program of the user.
//!
//! A small service (`server`) starts a helper for it on request (`helper`). The helper runs as the
//! system, in the session of the user and without any special rights. It can do two things: hand
//! over the picture of that desktop, and press keys and buttons.
//!
//! Who may ask for that:
//! - Only the installed `paned.exe`, which only administrators can replace.
//! - While the PC is locked, keys and buttons are always passed on. That is as good as sitting in
//!   front of it: the password is still needed.
//! - Otherwise only if an administrator chose so when installing. Programs of the user can make
//!   `paned.exe` do things, so whoever chooses this gives up some of what the prompts protect from.
#![cfg(windows)]

mod client;
mod helper;
mod pipe;
pub mod registry;
mod server;
pub mod service;
mod wire;

pub use client::{Hands, Picture, Shown, View, is_above, is_apart, shown, watch};
pub use helper::run as help;
pub use server::{install, remove, serve};
pub use wire::{Desk, Held};
