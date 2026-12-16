/// A build dependency counts even if the final executable does not reference it.
fn main() {
    #[cfg(feature = "build")]
    println!("cargo:rustc-env=SAMPLE={}", producer::SAMPLE);
}
