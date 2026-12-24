use slint_build::{CompilerConfiguration, EmbedResourcesKind};

fn main() {
    let config = CompilerConfiguration::new()
        .with_style("fluent".into())
        .embed_resources(EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).expect("app.slint");

    // Only a Windows PC has the tool for it. Releases are built on one.
    println!("cargo:rerun-if-changed=../../packaging/windows/pane.ico");
    if cfg!(windows) {
        winresource::WindowsResource::new()
            .set_icon("../../packaging/windows/pane.ico")
            .set("ProductName", "Pane")
            .set("FileDescription", "Pane")
            .compile()
            .expect("icon and version");
    }
}
