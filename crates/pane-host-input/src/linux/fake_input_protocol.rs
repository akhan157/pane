//! Bindings for `org_kde_kwin_fake_input` version 6. Published crates stop at version 5, which cannot
//! type characters that are missing from the keyboard layout.
#![allow(
    clippy::all,
    non_upper_case_globals,
    non_camel_case_types,
    unused,
    missing_docs
)]

use wayland_client;
use wayland_client::protocol::*;

pub mod __interfaces {
    use wayland_client::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("./protocols/fake-input.xml");
}
use self::__interfaces::*;

wayland_scanner::generate_client_code!("./protocols/fake-input.xml");
