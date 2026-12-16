fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/winglide.ico");
    println!("cargo:rerun-if-env-changed=GITHUB_ACTIONS");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/winglide.ico");
    let version = env!("CARGO_PKG_VERSION");
    res.set("ProductName", "WinGlide")
        .set("FileDescription", "WinGlide Windows Desktop MCP Server & Visual Copilot")
        .set("OriginalFilename", "winglide.exe")
        .set("LegalCopyright", "Copyright (c) 2026 WinGlide Contributors")
        .set("ProductVersion", version)
        .set("FileVersion", version);
    if let Err(err) = res.compile() {
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            panic!("Windows version resource compilation failed: {err}");
        }
        println!("cargo:warning=Windows version resource compilation failed: {err}");
    }
}
