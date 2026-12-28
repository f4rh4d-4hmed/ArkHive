fn main() {
    // Sidecar binaries are named `<tool>-<target triple>`; dev builds need the triple to find them.
    println!("cargo:rustc-env=ARKHIVE_TARGET={}", std::env::var("TARGET").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
}
