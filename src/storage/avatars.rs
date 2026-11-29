use async_trait::async_trait;

/// Stores avatar images by key. RustFS implements it in production and a fake in tests.
#[async_trait]
pub trait AvatarStorage: Send + Sync {
    async fn upload(&self, key: &str, content_type: &str, bytes: Vec<u8>) -> anyhow::Result<()>;
    async fn download(&self, key: &str) -> anyhow::Result<AvatarObject>;
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
}

pub struct AvatarObject {
    pub content_type: String,
    pub bytes: Vec<u8>,
}
