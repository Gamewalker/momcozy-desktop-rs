//! Embeds the app icon into the Windows executable.
fn main() {
    println!("cargo:rerun-if-changed=../packaging/icon/icon.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("../packaging/icon/icon.ico")
            .compile()
            .expect("embed the Windows icon");
    }
}
