use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SQLITE3_LIB_DIR");
    if let Ok(directory) = env::var("SQLITE3_LIB_DIR") {
        println!("cargo:rustc-link-search=native={directory}");
    }
}
