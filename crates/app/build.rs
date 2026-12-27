use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=cu-icon.res");
    let res = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("cu-icon.res");
    if res.exists() {
        println!("cargo:rustc-link-arg={}", res.display());
    }
}
