fn main() {
    println!("cargo:rerun-if-changed=src/macos_auth.m");
    println!("cargo:rerun-if-changed=src/macos_preview.m");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/macos_auth.m")
            .file("src/macos_preview.m")
            .flag("-fobjc-arc")
            .compile("phone_mcp_macos_native");
        println!("cargo:rustc-link-lib=framework=LocalAuthentication");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=QuartzCore");
    }
}
