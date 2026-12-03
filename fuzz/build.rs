//! Gives every binary here the app's own manifest (`../res/app.manifest`), so the code
//! compiled from `../src` runs under the same process settings it ships with. The one
//! that matters is `longPathAware`: without it, a Win32 call handed a path past
//! MAX_PATH (document.rs's `ReplaceFileW`) fails with ERROR_PATH_NOT_FOUND, and
//! `a_file_with_a_long_name_can_be_saved_over` failed here while passing in the app's
//! own tests, whose binary gets the manifest from the root build.rs.
//!
//! Embedded with the MSVC linker's own options rather than a resource compiler, so the
//! fuzz crate needs no build dependency for it.

fn main() {
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../res/app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
}
