use std::env;

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var_os("CARGO_FEATURE_FFI").is_some()
    {
        // Keep the C ABI library relocatable when consumers link by absolute path.
        println!("cargo::rustc-link-arg-cdylib=-Wl,-soname,librust_ethernet_ip.so");
    }

    // Emit build/git metadata for `src/version.rs`. Building from a crates.io
    // tarball has no `.git` directory, so a git failure here must NOT fail the
    // build — `src/version.rs` reads these vars with `option_env!` and falls
    // back to "unknown" when they are absent.
    if let Err(e) = vergen::EmitBuilder::builder()
        .build_timestamp()
        .git_sha(true)
        .git_branch()
        .git_commit_timestamp()
        .emit()
    {
        println!("cargo:warning=vergen build/git metadata unavailable: {e}");
    }
}
