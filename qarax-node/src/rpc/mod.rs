#[allow(clippy::result_large_err)]
pub mod node {
    tonic::include_proto!("node");

    impl std::fmt::Debug for VmSecrets {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("VmSecrets(..)")
        }
    }
}
