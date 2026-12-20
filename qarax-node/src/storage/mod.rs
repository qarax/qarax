pub mod block;
pub mod files;
pub mod lease;
pub mod local;
pub mod nfs;

use std::collections::HashMap;
use std::sync::Arc;

use crate::rpc::node::StoragePoolKind;

/// Abstraction over storage backends (Local, NFS, BLOCK): each knows how to
/// make a pool accessible on a host (attach/detach).
#[tonic::async_trait]
pub trait StorageBackend: Send + Sync {
    /// Make this pool accessible on the host.
    async fn attach(&self, pool_id: &str, config_json: &str) -> anyhow::Result<String>;

    /// Reverse of attach.
    async fn detach(&self, pool_id: &str, config_json: &str) -> anyhow::Result<()>;
}

/// Registry of storage backends keyed by pool kind.
#[derive(Default)]
pub struct StorageBackendRegistry {
    backends: HashMap<i32, Arc<dyn StorageBackend>>,
}

impl StorageBackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, kind: StoragePoolKind, backend: Arc<dyn StorageBackend>) {
        self.backends.insert(kind as i32, backend);
    }

    pub fn get(&self, kind: StoragePoolKind) -> Option<&Arc<dyn StorageBackend>> {
        self.backends.get(&(kind as i32))
    }
}
