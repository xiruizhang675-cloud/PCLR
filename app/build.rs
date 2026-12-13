fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("material".into());
    slint_build::compile_with_config("ui/main.slint", config)
        .expect("Failed to compile Material Design 3 Slint UI");
}
