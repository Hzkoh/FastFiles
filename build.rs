//! Embeds the icon in the exe, for Explorer, the title bar and the taskbar.

fn main() {
    println!("cargo:rerun-if-changed=assets/fastfiles_bolt.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        winresource::WindowsResource::new()
            // The number is used again in `winfs::set_window_icon`.
            .set_icon_with_id("assets/fastfiles_bolt.ico", "1")
            .set("ProductName", "FastFiles")
            .set("FileDescription", "FastFiles")
            .set("LegalCopyright", "Copyright (c) 2026 Hzkoh, MIT License")
            .compile()
            .expect("could not embed the icon; is the Windows SDK installed?");
    }
}
