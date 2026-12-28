/// Embeds the icon and version details that Explorer shows.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "OpenClipStore")
        .set("FileDescription", "OpenClipStore")
        .set("LegalCopyright", "Copyright (c) 2026 flashfennec22")
        .compile()
        .expect("could not embed the icon");
}
