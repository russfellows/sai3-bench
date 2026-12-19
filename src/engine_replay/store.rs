//! Storage behind engine replay: a small trait, the s3dlio implementation and an in-memory one
//! for tests.

use crate::workload::{get_or_create_store, StoreCache};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use s3dlio::object_error::{object_error, ObjectErrorKind};
use s3dlio::receive_progress::ReceiveProgress;
use s3dlio::ObjectStore;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tracing::warn;

/// What engine replay needs of a store.
#[async_trait]
pub trait EngineStore: Send + Sync {
    /// Read the whole object into `dst`, whose length is the object's size.
    async fn read_into(&self, uri: &str, dst: &mut [u8]) -> Result<()>;
    /// Write the object.
    async fn write(&self, uri: &str, data: Bytes) -> Result<()>;
    /// Delete the object.
    async fn delete(&self, uri: &str) -> Result<()>;
    /// The size of the object from its metadata, `None` if it does not exist. Reads no data.
    async fn size_of(&self, uri: &str) -> Result<Option<u64>>;
    /// The names (relative to `folder_uri`) of the objects directly in a folder; a folder that
    /// does not exist has none. Reads no data.
    async fn names_in(&self, folder_uri: &str) -> Result<Vec<String>>;
    /// Calls on `uri` may block their thread in a system call (a local file): they run in a blocking thread, so that
    /// their time limit can fire.
    fn blocks_its_thread(&self, _uri: &str) -> bool {
        false
    }
}

/// s3dlio-backed storage (`file://`, `direct://`, `s3://`, `az://`, `gs://`).
///
/// Reads go through `ObjectStore::get_into`, into the caller's buffer. If a store answers
/// `Unsupported`, reads of that store fall back to `get()` (and a copy), and this is said once.
pub struct S3dlioStore {
    cache: StoreCache,
    said_fallback: AtomicBool,
    fallbacks: AtomicU64,
}

impl S3dlioStore {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(Mutex::new(HashMap::new())),
            said_fallback: AtomicBool::new(false),
            fallbacks: AtomicU64::new(0),
        }
    }

    /// Read through `get_into`, or through `get` and a copy where that is unsupported.
    async fn read_from(&self, store: &dyn ObjectStore, uri: &str, dst: &mut [u8]) -> Result<()> {
        let progress = ReceiveProgress::new();
        match store.get_into(uri, dst, &progress).await {
            Ok(()) => Ok(()),
            Err(e) if kind_of(&e) == Some(ObjectErrorKind::Unsupported) => {
                if !self.said_fallback.swap(true, Ordering::Relaxed) {
                    warn!("get_into is not supported for {uri}: reading with get() and a copy instead (said once)");
                }
                self.fallbacks.fetch_add(1, Ordering::Relaxed);
                let data = store
                    .get(uri)
                    .await
                    .with_context(|| format!("Failed to get object from URI: {uri}"))?;
                if data.len() != dst.len() {
                    bail!(
                        "object {uri} has {} bytes, the trace has {}",
                        data.len(),
                        dst.len()
                    );
                }
                dst.copy_from_slice(&data);
                Ok(())
            }
            Err(e) => Err(e).with_context(|| format!("Failed to get object from URI: {uri}")),
        }
    }

    /// Reads that used `get()` because `get_into` is unsupported.
    pub fn fallback_reads(&self) -> u64 {
        self.fallbacks.load(Ordering::Relaxed)
    }
}

impl Default for S3dlioStore {
    fn default() -> Self {
        Self::new()
    }
}

fn kind_of(e: &anyhow::Error) -> Option<ObjectErrorKind> {
    object_error(e).map(|o| o.kind)
}

#[async_trait]
impl EngineStore for S3dlioStore {
    fn blocks_its_thread(&self, uri: &str) -> bool {
        uri.starts_with("file://") || uri.starts_with("direct://")
    }

    async fn read_into(&self, uri: &str, dst: &mut [u8]) -> Result<()> {
        let store = get_or_create_store(uri, &self.cache)?;
        self.read_from(store.as_ref().as_ref(), uri, dst).await
    }

    async fn write(&self, uri: &str, data: Bytes) -> Result<()> {
        let store = get_or_create_store(uri, &self.cache)?;
        store
            .put(uri, data)
            .await
            .with_context(|| format!("Failed to put object to URI: {uri}"))
    }

    async fn delete(&self, uri: &str) -> Result<()> {
        let store = get_or_create_store(uri, &self.cache)?;
        store
            .delete(uri)
            .await
            .with_context(|| format!("Failed to delete object from URI: {uri}"))
    }

    async fn size_of(&self, uri: &str) -> Result<Option<u64>> {
        let store = get_or_create_store(uri, &self.cache)?;
        match store.stat(uri).await {
            Ok(m) => Ok(Some(m.size)),
            Err(e) if kind_of(&e) == Some(ObjectErrorKind::NotFound) => Ok(None),
            Err(e) => {
                // A store that does not type its errors: a missing object is still missing.
                let text = format!("{e:#}").to_lowercase();
                if text.contains("not found")
                    || text.contains("no such file")
                    || text.contains("does not exist")
                    || text.contains("notfound")
                {
                    Ok(None)
                } else {
                    Err(e).with_context(|| format!("Failed to stat {uri}"))
                }
            }
        }
    }

    async fn names_in(&self, folder_uri: &str) -> Result<Vec<String>> {
        let store = get_or_create_store(folder_uri, &self.cache)?;
        let prefix = format!("{}/", folder_uri.trim_end_matches('/'));
        match store.list(&prefix, false).await {
            Ok(uris) => Ok(uris
                .into_iter()
                .filter_map(|u| u.strip_prefix(&prefix).map(str::to_string))
                .filter(|n| !n.is_empty())
                .collect()),
            Err(e) => {
                let text = format!("{e:#}").to_lowercase();
                if kind_of(&e) == Some(ObjectErrorKind::NotFound)
                    || text.contains("not found")
                    || text.contains("no such file")
                    || text.contains("does not exist")
                {
                    Ok(Vec::new())
                } else {
                    Err(e).with_context(|| format!("Failed to list {folder_uri}"))
                }
            }
        }
    }
}

/// A store in memory, for tests. Operations take `delay` each.
#[derive(Default)]
pub struct MemoryStore {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    pub delay: std::time::Duration,
    /// URIs whose writes fail
    pub fail_writes: Mutex<Vec<String>>,
    /// URIs whose reads never return
    pub hang_reads: Mutex<Vec<String>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, uri: &str, data: Vec<u8>) {
        self.objects.lock().unwrap().insert(uri.to_string(), data);
    }

    pub fn get(&self, uri: &str) -> Option<Vec<u8>> {
        self.objects.lock().unwrap().get(uri).cloned()
    }

    pub fn uris(&self) -> Vec<String> {
        let mut v: Vec<String> = self.objects.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    async fn pause(&self) {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
    }
}

#[async_trait]
impl EngineStore for MemoryStore {
    async fn read_into(&self, uri: &str, dst: &mut [u8]) -> Result<()> {
        self.pause().await;
        if self.hang_reads.lock().unwrap().iter().any(|u| u == uri) {
            std::future::pending::<()>().await;
        }
        let objects = self.objects.lock().unwrap();
        let data = objects
            .get(uri)
            .ok_or_else(|| anyhow!("{uri}: not found"))?;
        if data.len() != dst.len() {
            bail!("{uri}: has {} bytes, expected {}", data.len(), dst.len());
        }
        dst.copy_from_slice(data);
        Ok(())
    }

    async fn write(&self, uri: &str, data: Bytes) -> Result<()> {
        self.pause().await;
        if self.fail_writes.lock().unwrap().iter().any(|u| u == uri) {
            bail!("{uri}: write refused");
        }
        self.objects
            .lock()
            .unwrap()
            .insert(uri.to_string(), data.to_vec());
        Ok(())
    }

    async fn delete(&self, uri: &str) -> Result<()> {
        self.pause().await;
        self.objects
            .lock()
            .unwrap()
            .remove(uri)
            .map(|_| ())
            .ok_or_else(|| anyhow!("{uri}: not found"))
    }

    async fn size_of(&self, uri: &str) -> Result<Option<u64>> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(uri)
            .map(|d| d.len() as u64))
    }

    async fn names_in(&self, folder_uri: &str) -> Result<Vec<String>> {
        let prefix = format!("{}/", folder_uri.trim_end_matches('/'));
        Ok(self
            .uris()
            .into_iter()
            .filter_map(|u| u.strip_prefix(&prefix).map(str::to_string))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::{self, Stream};
    use s3dlio::object_store::{ObjectMetadata, ObjectWriter};
    use std::pin::Pin;

    /// A store that has only `get`: `get_into` keeps the trait's default, which answers Unsupported.
    struct GetOnly(Vec<u8>);

    #[async_trait]
    impl ObjectStore for GetOnly {
        async fn get(&self, _uri: &str) -> Result<Bytes> {
            Ok(Bytes::from(self.0.clone()))
        }
        async fn get_range(&self, _: &str, _: u64, _: Option<u64>) -> Result<Bytes> {
            bail!("not used")
        }
        async fn put(&self, _: &str, _: Bytes) -> Result<()> {
            bail!("not used")
        }
        async fn put_multipart(&self, _: &str, _: Bytes, _: Option<usize>) -> Result<()> {
            bail!("not used")
        }
        async fn list(&self, _: &str, _: bool) -> Result<Vec<String>> {
            bail!("not used")
        }
        fn list_stream<'a>(
            &'a self,
            _: &'a str,
            _: bool,
        ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
            Box::pin(stream::empty())
        }
        async fn stat(&self, _: &str) -> Result<ObjectMetadata> {
            bail!("not used")
        }
        async fn delete(&self, _: &str) -> Result<()> {
            bail!("not used")
        }
        async fn delete_batch(&self, _: &[String]) -> Result<()> {
            bail!("not used")
        }
        async fn delete_prefix(&self, _: &str) -> Result<()> {
            bail!("not used")
        }
        async fn create_container(&self, _: &str) -> Result<()> {
            bail!("not used")
        }
        async fn delete_container(&self, _: &str) -> Result<()> {
            bail!("not used")
        }
        async fn get_writer(&self, _: &str) -> Result<Box<dyn ObjectWriter>> {
            bail!("not used")
        }
    }

    #[tokio::test]
    async fn a_store_without_get_into_is_read_with_get_and_a_copy() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let raw = GetOnly(data.clone());
        let store = S3dlioStore::new();
        let mut dst = vec![0u8; 5000];
        store.read_from(&raw, "x://a/b", &mut dst).await.unwrap();
        store.read_from(&raw, "x://a/b", &mut dst).await.unwrap();
        assert_eq!(dst, data);
        assert_eq!(store.fallback_reads(), 2);
        let mut short = vec![0u8; 4999];
        let e = store.read_from(&raw, "x://a/b", &mut short).await;
        assert!(format!("{:#}", e.unwrap_err()).contains("has 5000 bytes, the trace has 4999"));
    }
}
