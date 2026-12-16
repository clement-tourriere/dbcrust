//! Embed the Windows application icon (resource ID 1, loaded at runtime by
//! `rune::set_app_icon_resource(1)`) and PE version info on Windows builds.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/brand/dbcrust.ico");

    #[cfg(windows)]
    if std::env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some(std::ffi::OsStr::new("windows")) {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/brand/dbcrust.ico", "1")
            .set("ProductName", "DBCrust")
            .set(
                "FileDescription",
                "DBCrust — Native multi-engine database workbench",
            )
            .set("CompanyName", "DBCrust Authors")
            .set("LegalCopyright", "MIT License, the DBCrust authors")
            .set("OriginalFilename", "DBCrust.exe");
        if let Err(error) = res.compile() {
            panic!("failed to compile Windows resource file: {error}");
        }
    }
}
