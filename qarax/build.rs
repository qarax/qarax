fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Secrets aren't for logs.
    tonic_prost_build::configure()
        .skip_debug([".node.VmSecrets", ".node.VmSecret"])
        .compile_protos(&["../proto/node.proto"], &["../proto"])?;

    Ok(())
}
