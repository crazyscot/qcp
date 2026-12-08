// this needs to exist to make OUT_DIR visible
fn main() {
    // Bodge: Ensure build script output exists. Silences a warning from cargo nextest.
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let output_file = std::path::Path::new(&out_dir)
        .parent()
        .unwrap()
        .join("output");
    std::fs::write(&output_file, "").unwrap();
}
