//! Embed `anvil.manifest` (`longPathAware`, UTF-8 `activeCodePage`, `asInvoker`)
//! and Windows `VS_VERSION_INFO` metadata (`1155dosilicon`) into `anvil.exe`.

fn main() {
    println!("cargo:rerun-if-changed=anvil.manifest");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_manifest_file("anvil.manifest");
    res.set("ProductName", "Anvil");
    res.set(
        "FileDescription",
        "Anvil: portable offline toolchain installer for AI agents",
    );
    res.set("CompanyName", "1155dosilicon");
    res.set("LegalCopyright", "Copyright (c) 1155dosilicon");
    res.compile().expect("failed to compile Windows resources");

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Prevent link.exe from generating a duplicate manifest or invoking mt.exe.
        println!("cargo:rustc-link-arg-bin=anvil=/MANIFEST:NO");
    }
}
