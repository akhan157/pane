fn main() {
    // `cfg!` would describe the system this script runs on.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    println!("cargo:rerun-if-changed=csrc/pw_capture.h");
    println!("cargo:rerun-if-changed=csrc/pw_capture.c");
    println!("cargo:rerun-if-changed=csrc/pw_capture_test.c");
    println!("cargo:rerun-if-changed=csrc/vaapi_encode.h");
    println!("cargo:rerun-if-changed=csrc/vaapi_encode.c");
    println!("cargo:rerun-if-changed=csrc/nvenc_encode.h");
    println!("cargo:rerun-if-changed=csrc/nvenc_encode.c");
    println!("cargo:rerun-if-changed=../../protocols/zkde-screencast-unstable-v1.xml");
    println!("cargo:rerun-if-changed=../../protocols/xdg-output-unstable-v1.xml");

    let pw = pkg_config::Config::new()
        .probe("libpipewire-0.3")
        .expect("libpipewire-0.3 development files required");
    let avcodec = pkg_config::Config::new()
        .probe("libavcodec")
        .expect("libavcodec development files required");
    let avutil = pkg_config::Config::new()
        .probe("libavutil")
        .expect("libavutil development files required");
    let libva = pkg_config::Config::new()
        .probe("libva")
        .expect("libva development files required");
    let libva_drm = pkg_config::Config::new()
        .probe("libva-drm")
        .expect("libva-drm development files required");

    let mut build = cc::Build::new();
    build
        .include("csrc")
        .flag_if_supported("-std=gnu11")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Wno-unused-parameter");

    for lib in [&pw, &avcodec, &avutil, &libva, &libva_drm] {
        for inc in &lib.include_paths {
            build.include(inc);
        }
        for (key, val) in &lib.defines {
            if let Some(v) = val {
                build.define(key, v.as_str());
            } else {
                build.define(key, None);
            }
        }
    }

    // Only the unit tests refer to this one, so it does not end up in the programs.
    build
        .clone()
        .file("csrc/pw_capture_test.c")
        .compile("pane_host_video_native_test");
    build
        .file("csrc/pw_capture.c")
        .file("csrc/vaapi_encode.c")
        .file("csrc/nvenc_encode.c")
        .compile("pane_host_video_native");
}
