use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=res/termielle.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("res")
            .join("termielle.manifest");
        println!("cargo:rustc-link-arg-bin=termielle-app=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=termielle-app=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
