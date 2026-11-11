// Regenerate include/vffs.h from the API (cbindgen).
fn main() {
    println!("cargo::rerun-if-changed=src/lib.rs");
    println!("cargo::rerun-if-changed=cbindgen.toml");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let cfg = cbindgen::Config::from_file(format!("{dir}/cbindgen.toml")).expect("cbindgen.toml");
    match cbindgen::Builder::new().with_crate(&dir).with_config(cfg).generate() {
        Ok(b) => {
            b.write_to_file(format!("{dir}/include/vffs.h"));
        }
        // Don't fail the build on a parse hiccup; the checked-in header stays.
        Err(e) => println!("cargo::warning=cbindgen: {e}"),
    }
}
