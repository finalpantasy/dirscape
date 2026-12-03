//! Embeds the Dirscape icon and version info in the Windows executable. No-op elsewhere.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon/dirscape.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/icon/dirscape.ico");
    res.set("ProductName", "Dirscape");
    res.set("FileDescription", "Dirscape disk space map and file search");
    if let Err(e) = res.compile() {
        // A missing resource compiler must not break the build; the exe just has no icon.
        println!("cargo:warning=Windows icon not embedded: {e}");
    }
}
