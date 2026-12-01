use async_trait::async_trait;

/// Stores objects by key: user and group avatars and message attachments. RustFS implements it in
/// production and a fake in tests.
#[async_trait]
pub trait ObjectStorage: Send + Sync {
    async fn upload(&self, key: &str, content_type: &str, bytes: Vec<u8>) -> anyhow::Result<()>;
    async fn download(&self, key: &str) -> anyhow::Result<StoredObject>;
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
}

pub struct StoredObject {
    pub content_type: String,
    pub bytes: Vec<u8>,
}
