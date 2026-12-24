fn main() {
    println!("cargo:rerun-if-changed=csrc/decode.c");
    let av = pkg_config::probe_library("libavcodec").unwrap();
    pkg_config::probe_library("libavutil").unwrap();
    cc::Build::new().file("csrc/decode.c").includes(av.include_paths).flag("-O2").compile("bench_decode");
}
