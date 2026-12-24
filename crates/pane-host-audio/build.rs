fn main() {
    // `cfg!` would describe the system this script runs on.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    println!("cargo:rerun-if-changed=csrc/pw_audio.c");
    let pw = pkg_config::probe_library("libpipewire-0.3")
        .expect("libpipewire-0.3 development files required");
    cc::Build::new()
        .file("csrc/pw_audio.c")
        .includes(&pw.include_paths)
        .flag_if_supported("-std=gnu11")
        .warnings(false)
        .compile("pane_host_audio_native");
    // Must follow the static library that needs it.
    println!("cargo:rustc-link-lib=pipewire-0.3");
}
