fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    #[cfg(target_env = "msvc")]
    {
        let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("app.manifest");
        println!("cargo:rustc-link-arg-bin=rust-everything=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=rust-everything=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
