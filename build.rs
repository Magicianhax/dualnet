//! Puts the icons, version details and manifest into the .exe.

fn main() {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=build.rs");
    // The resource compiler only runs on Windows. Elsewhere the code can still
    // be checked, just not linked.
    if !cfg!(windows) {
        return;
    }
    winresource::WindowsResource::new()
        .set("ProductName", "dualnet")
        .set("FileDescription", "dualnet")
        .set("LegalCopyright", "Copyright (c) 2026 Magicianhax. MIT License.")
        .set_icon_with_id("assets/on.ico", "1")
        .set_icon_with_id("assets/off.ico", "2")
        .set_manifest_file("assets/app.manifest")
        .compile()
        .expect("resources");
}
