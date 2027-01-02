fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=PulsarApi.proto");
    println!("cargo:rerun-if-changed=build.rs");

    let mut config = prost_build::Config::new();
    #[cfg(feature = "protobuf-src")]
    config.protoc_executable(protobuf_src::protoc());

    config.compile_protos(&["./PulsarApi.proto"], &["./"])
}
