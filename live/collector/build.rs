fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    config.type_attribute(
        ".",
        "#[derive(serde::Serialize)] #[serde(rename_all = \"camelCase\")]",
    );
    config.field_attribute(".nix_ci_build.v1.Event.log_chunk", "#[serde(skip)]");
    tonic_prost_build::configure()
        .build_client(false)
        .codec_path("crate::rpc::codec::Bounded")
        .compile_with_config(
            config,
            &["../../proto/nix_ci_build/v1/reporting.proto"],
            &["../../proto"],
        )?;
    Ok(())
}
