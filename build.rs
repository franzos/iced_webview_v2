fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // The build script of cef-dll-sys copies libcef.so into the profile directory, but may run
    // after this one.
    if std::env::var("CARGO_FEATURE_CEF").is_ok() {
        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            if let Some(profile_dir) = std::path::Path::new(&out_dir).ancestors().nth(3) {
                // Reaches the examples and tests of this package, not the apps that use it.
                println!("cargo:rustc-link-arg=-Wl,-rpath,{}", profile_dir.display());
            }
        }
    }
}
