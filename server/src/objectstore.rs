
use crate::backup::S3Client;
use crate::config::{Remote, StoreBackend};
use crate::error::{ApiError, ApiResult};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

#[derive(Clone)]
pub enum ObjectStore {
    Local,
    S3(Box<S3Client>),
}

impl ObjectStore {
    pub async fn new(backend: &StoreBackend, s3: &Remote) -> ApiResult<Self> {
        match backend {
            StoreBackend::Local => Ok(ObjectStore::Local),
            StoreBackend::S3 => {
                let client = S3Client::from_config(s3).map_err(|e| ApiError::Internal(e.into()))?;
                client.ensure_bucket().await.map_err(|e| ApiError::Internal(e.into()))?;
                Ok(ObjectStore::S3(Box::new(client)))
            }
        }
    }

    pub async fn put(&self, key: &str, bytes: Vec<u8>) -> ApiResult<()> {
        match self {
            ObjectStore::Local => {
                let path = Path::new(key).to_path_buf();
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                tokio::fs::create_dir_all(&parent)
                    .await
                    .map_err(|e| ApiError::Internal(e.into()))?;
                tokio::task::spawn_blocking(move || write_durably(&parent, &path, &bytes))
                    .await
                    .map_err(|e| ApiError::Internal(e.into()))?
                    .map_err(|e| ApiError::Internal(e.into()))
            }            ObjectStore::S3(s3) => s3.put_bytes(key, bytes).await.map_err(|e| ApiError::Internal(e.into())),
        }
    }

    /// Persists bytes that are already on local disk at `from` without holding
    /// them in memory where avoidable: the local backend renames, the S3
    /// backend streams the file (multipart for large ones). The source file is
    /// left in place; the caller owns its cleanup.
    pub async fn put_from_file(&self, key: &str, from: &Path) -> ApiResult<()> {
        match self {
            ObjectStore::Local => {
                let path = Path::new(key).to_path_buf();
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                tokio::fs::create_dir_all(&parent)
                    .await
                    .map_err(|e| ApiError::Internal(e.into()))?;
                // Same volume is the normal case: a rename, atomic and free.
                if tokio::fs::rename(from, &path).await.is_ok() {
                    // fsync is blocking and can be slow: keep it off the async workers.
                    let sync_dir = parent.clone();
                    tokio::task::spawn_blocking(move || {
                        if let Ok(dir) = std::fs::File::open(&sync_dir) {
                            if let Err(err) = dir.sync_all() {
                                tracing::debug!(target: crate::logcat::MEDIA, %err, dir = %sync_dir.display(), "could not fsync object store directory");
                            }
                        }
                    })
                    .await
                    .map_err(|e| ApiError::Internal(e.into()))?;
                    return Ok(());
                }
                // Cross-device staging: read it back and write durably.
                let bytes = tokio::fs::read(from).await.map_err(|e| ApiError::Internal(e.into()))?;
                tokio::task::spawn_blocking(move || write_durably(&parent, &path, &bytes))
                    .await
                    .map_err(|e| ApiError::Internal(e.into()))?
                    .map_err(|e| ApiError::Internal(e.into()))
            }
            ObjectStore::S3(s3) => s3
                .upload_file(key, from, None)
                .await
                .map_err(|e| ApiError::Internal(e.into())),
        }
    }

    pub async fn get(&self, key: &str) -> ApiResult<Vec<u8>> {
        match self {
            ObjectStore::Local => tokio::fs::read(key).await.map_err(|e| ApiError::Internal(e.into())),
            ObjectStore::S3(s3) => s3.get_bytes(key).await.map_err(|e| ApiError::Internal(e.into())),
        }
    }

    pub async fn delete(&self, key: &str) -> ApiResult<()> {
        match self {
            ObjectStore::Local => match tokio::fs::remove_file(key).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(ApiError::Internal(e.into())),
            },
            ObjectStore::S3(s3) => s3.delete(key).await.map_err(|e| ApiError::Internal(e.into())),
        }
    }

    pub async fn get_range(&self, key: &str, start: u64, end: u64) -> ApiResult<Vec<u8>> {
        match self {
            ObjectStore::Local => {
                let mut file = tokio::fs::File::open(key).await.map_err(|e| ApiError::Internal(e.into()))?;
                file.seek(std::io::SeekFrom::Start(start)).await.map_err(|e| ApiError::Internal(e.into()))?;
                let len = usize::try_from(end - start + 1).map_err(|e| ApiError::Internal(e.into()))?;
                let mut bytes = vec![0; len];
                file.read_exact(&mut bytes).await.map_err(|e| ApiError::Internal(e.into()))?;
                Ok(bytes)
            }
            ObjectStore::S3(s3) => {
                s3.get_bytes_range(key, start, end).await.map_err(|e| ApiError::Internal(e.into()))
            }
        }
    }

    /// Streams a whole object without buffering it in memory. A short local
    /// file is rejected before any bytes are sent, so callers can still turn
    /// truncation into a 404 before HTTP headers go out.
    pub async fn get_stream(&self, key: &str, expected_size: u64) -> ApiResult<axum::body::Body> {
        match self {
            ObjectStore::Local => {
                let file = tokio::fs::File::open(key).await.map_err(|e| ApiError::Internal(e.into()))?;
                let size = file.metadata().await.map_err(|e| ApiError::Internal(e.into()))?.len();
                if size < expected_size {
                    return Err(ApiError::Internal(
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!("object {key} truncated: expected {expected_size} bytes, found {size}"),
                        )
                        .into(),
                    ));
                }
                let stream = ReaderStream::with_capacity(file.take(expected_size), 64 * 1024);
                Ok(axum::body::Body::from_stream(stream))
            }
            ObjectStore::S3(s3) => s3.get_stream(key).await.map_err(|e| ApiError::Internal(e.into())),
        }
    }

    /// Streams an inclusive byte range (S3 semantics) without buffering it in memory.
    pub async fn get_range_stream(&self, key: &str, start: u64, end: u64) -> ApiResult<axum::body::Body> {
        match self {
            ObjectStore::Local => {
                if end < start {
                    return Err(ApiError::Internal(
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid range: {start}..={end}"),
                        )
                        .into(),
                    ));
                }
                let len = end - start + 1;
                let mut file = tokio::fs::File::open(key).await.map_err(|e| ApiError::Internal(e.into()))?;
                let size = file.metadata().await.map_err(|e| ApiError::Internal(e.into()))?.len();
                if size <= end {
                    return Err(ApiError::Internal(
                        std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!("object {key} truncated: range {start}..={end} exceeds {size} bytes"),
                        )
                        .into(),
                    ));
                }
                file.seek(SeekFrom::Start(start)).await.map_err(|e| ApiError::Internal(e.into()))?;
                let stream = ReaderStream::with_capacity(file.take(len), 64 * 1024);
                Ok(axum::body::Body::from_stream(stream))
            }
            ObjectStore::S3(s3) => s3
                .get_stream_range(key, start, end)
                .await
                .map_err(|e| ApiError::Internal(e.into())),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, ObjectStore::Local)
    }
}

pub async fn write_atomically(path: &Path, bytes: &[u8]) -> ApiResult<()> {
    ObjectStore::Local.put(&path.to_string_lossy(), bytes.to_vec()).await
}

fn write_durably(parent: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let stem = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = parent.join(format!(
        ".tmp-{}-{}-{stem}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    let staged = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        // Contents before name; reversing loses data on crash.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if staged.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return staged;
    }

    if let Ok(dir) = std::fs::File::open(parent) {
        if let Err(err) = dir.sync_all() {
            tracing::debug!(target: crate::logcat::MEDIA, %err, dir = %parent.display(), "could not fsync object store directory");
        }    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn write(&self, name: &str, data: &[u8]) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, data).unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("telium-objectstore-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }

    async fn collect(body: axum::body::Body) -> Vec<u8> {
        axum::body::to_bytes(body, usize::MAX).await.expect("collect stream").to_vec()
    }

    fn pattern() -> Vec<u8> {
        // Larger than the 64 KiB reader-stream capacity, so several chunks are read.
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn get_stream_sends_the_whole_object() {
        let dir = scratch();
        let data = pattern();
        let key = dir.write("whole", &data);
        let body = ObjectStore::Local.get_stream(&key, data.len() as u64).await.unwrap();
        assert_eq!(collect(body).await, data);
    }

    #[tokio::test]
    async fn get_range_stream_sends_the_inclusive_range() {
        let dir = scratch();
        let data = pattern();
        let key = dir.write("range", &data);
        for (start, end) in [(0, 0), (100, 260), (65_530, 65_540), (199_999, 199_999)] {
            let body = ObjectStore::Local.get_range_stream(&key, start, end).await.unwrap();
            assert_eq!(
                collect(body).await,
                data[start as usize..=end as usize].to_vec(),
                "range {start}..={end}"
            );
        }
    }

    #[tokio::test]
    async fn truncated_files_are_rejected_before_streaming() {
        let dir = scratch();
        let key = dir.write("short", b"0123456789");
        assert!(ObjectStore::Local.get_stream(&key, 11).await.is_err());
        assert!(ObjectStore::Local.get_range_stream(&key, 0, 10).await.is_err());
        assert!(ObjectStore::Local.get_range_stream(&key, 4, 2).await.is_err());

        // Reads that fit the file still work, including a zero-byte stream.
        let body = ObjectStore::Local.get_stream(&key, 10).await.unwrap();
        assert_eq!(collect(body).await, b"0123456789".to_vec());
        let body = ObjectStore::Local.get_stream(&key, 0).await.unwrap();
        assert!(collect(body).await.is_empty());
        let body = ObjectStore::Local.get_range_stream(&key, 2, 5).await.unwrap();
        assert_eq!(collect(body).await, b"2345".to_vec());
    }
}
