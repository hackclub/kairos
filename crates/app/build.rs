fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon = "../../packaging/icons/kairos.ico";
        println!("cargo:rerun-if-changed={icon}");
        let mut about = winresource::WindowsResource::new();
        about.set_icon(icon).set("FileDescription", "Kairos").set("ProductName", "Kairos");
        about.compile().expect("the icon goes in");
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-light".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).expect("the screens compile");
}
