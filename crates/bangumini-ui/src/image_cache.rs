//! 封面图片后台下载、磁盘缓存、SQLite `image_cache` 持久化与 `Arc<RenderImage>` 内存缓存。
//!
//! 行为对齐 `src-tauri/src/lib.rs` (`cache_image` / `delete_cached_files`) 与 `src/components/CachedImage.tsx`：
//! - 仅缓存 HTTP(S) 且非占位图 URL（复用 `bangumini_core::cache::is_useful_image_url`）；
//! - 使用 `ProxyHolder` 客户端，`User-Agent: Bangumini/1.0`，单文件上限 20 MiB；
//! - 落盘至 `%LOCALAPPDATA%\com.bangumini.app\covers\{hash:016x}.{ext}` 并持久化到 SQLite `image_cache`；
//! - 解码为 BGRA `Arc<gpui::RenderImage>` 并做进程内内存缓存；按 URL 去重避免重复下载。

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use bangumini_core::api::ProxyHolder;
use bangumini_core::cache::{
    CachedImageRecord, SqliteCache, current_time_ms, is_useful_image_url,
};
use bangumini_core::traits::{CoreError, CoreResult};
use gpui_kit::RenderImage;
use image::{Frame, ImageDecoder, ImageFormat, ImageReader};
use reqwest::header::CONTENT_TYPE;
use tokio::sync::{Semaphore, watch};
use url::Url;

pub const MAX_COVER_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_CONCURRENT_COVER_DOWNLOADS: usize = 6;
const COVER_RETRY_MS: i64 = 30_000;
const COVER_USER_AGENT: &str = "Bangumini/1.0";

/// 进程内封面状态。
#[derive(Clone)]
pub enum CoverState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

impl std::fmt::Debug for CoverState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loading => f.write_str("CoverState::Loading"),
            Self::Ready(img) => f.debug_tuple("CoverState::Ready").field(&img.id).finish(),
            Self::Failed => f.write_str("CoverState::Failed"),
        }
    }
}

fn hash_url(value: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub fn extension_from_url(remote_url: &str) -> Option<String> {
    let url = Url::parse(remote_url).ok()?;
    let segment = url.path_segments()?.next_back()?;
    let ext = segment.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "bmp" | "svg" => Some(ext),
        _ => None,
    }
}

pub fn extension_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
    let value = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    match value.as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/avif" => Some("avif"),
        "image/bmp" => Some("bmp"),
        "image/svg+xml" => Some("svg"),
        _ => None,
    }
}

/// 将图片原始字节解码为 GPUI D3D11 所需 BGRA `Arc<RenderImage>`。
pub fn decode_render_image(bytes: &[u8]) -> CoreResult<Arc<RenderImage>> {
    let format = image::guess_format(bytes)
        .map_err(|e| CoreError::Validation(format!("unsupported cover image format: {e}")))?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.no_limits();
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| CoreError::Validation(format!("failed to create image decoder: {e}")))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut dynamic = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| CoreError::Validation(format!("failed to decode cover image: {e}")))?;
    dynamic.apply_orientation(orientation);

    let mut rgba = dynamic.into_rgba8();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let _ = ImageFormat::Png;
    Ok(Arc::new(RenderImage::new(vec![Frame::new(rgba)])))
}

/// 安全清理过期缓存图片文件（仅删除位于 `covers_dir` 内部的文件）。
pub async fn delete_cached_files(covers_dir: &Path, local_paths: Vec<String>) {
    let base_dir = tokio::fs::canonicalize(covers_dir)
        .await
        .unwrap_or_else(|_| covers_dir.to_path_buf());
    for local_path in local_paths {
        let path = PathBuf::from(local_path);
        let Ok(canonical) = tokio::fs::canonicalize(&path).await else {
            continue;
        };
        if !canonical.starts_with(&base_dir) {
            continue;
        }
        let _ = tokio::fs::remove_file(canonical).await;
    }
}

/// 封面下载、磁盘持久化与 GPUI `RenderImage` 内存缓存服务。
pub struct CoverImageCache {
    covers_dir: PathBuf,
    db: SqliteCache,
    proxy_holder: Arc<ProxyHolder>,
    download_semaphore: Arc<Semaphore>,
    memory_images: StdMutex<HashMap<String, Arc<RenderImage>>>,
    memory_paths: StdMutex<HashMap<String, PathBuf>>,
    failed_urls: StdMutex<HashMap<String, i64>>,
    in_flight: StdMutex<HashMap<String, watch::Receiver<Option<Result<Arc<RenderImage>, ()>>>>>,
}

impl CoverImageCache {
    pub fn new(covers_dir: PathBuf, db: SqliteCache, proxy_holder: Arc<ProxyHolder>) -> Self {
        Self::with_max_concurrent_downloads(
            covers_dir,
            db,
            proxy_holder,
            MAX_CONCURRENT_COVER_DOWNLOADS,
        )
    }

    pub fn with_max_concurrent_downloads(
        covers_dir: PathBuf,
        db: SqliteCache,
        proxy_holder: Arc<ProxyHolder>,
        max_concurrent_downloads: usize,
    ) -> Self {
        Self {
            covers_dir,
            db,
            proxy_holder,
            download_semaphore: Arc::new(Semaphore::new(max_concurrent_downloads.max(1))),
            memory_images: StdMutex::new(HashMap::new()),
            memory_paths: StdMutex::new(HashMap::new()),
            failed_urls: StdMutex::new(HashMap::new()),
            in_flight: StdMutex::new(HashMap::new()),
        }
    }

    pub fn covers_dir(&self) -> &Path {
        &self.covers_dir
    }

    /// 同步读取内存中的已解码封面（UI 渲染阶段零阻塞调用）。
    pub fn get_cached(&self, remote_url: &str) -> CoverState {
        if !is_useful_image_url(Some(remote_url)) {
            return CoverState::Failed;
        }
        if let Some(img) = self
            .memory_images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_url)
            .cloned()
        {
            return CoverState::Ready(img);
        }
        // 短暂抑制失败请求，冷却后允许下次渲染重新调度。
        let mut failed = self.failed_urls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&since) = failed.get(remote_url) {
            if (0..COVER_RETRY_MS).contains(&current_time_ms().saturating_sub(since)) {
                return CoverState::Failed;
            }
            failed.remove(remote_url);
        }
        CoverState::Loading
    }

    pub fn has_in_flight(&self, remote_url: &str) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(remote_url)
    }

    /// 确保加载并解码指定 URL 的封面（去重并发请求；优先读取 SQLite + 磁盘缓存，缺失或损坏时回源下载）。
    pub async fn load_or_fetch(&self, remote_url: &str) -> CoreResult<Arc<RenderImage>> {
        if !is_useful_image_url(Some(remote_url)) {
            return Err(CoreError::Validation("not a useful image URL".to_string()));
        }

        if let Some(img) = self
            .memory_images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_url)
            .cloned()
        {
            return Ok(img);
        }

        let existing_rx = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_url)
            .cloned();
        if let Some(mut rx) = existing_rx {
            return wait_in_flight(&mut rx).await;
        }

        let (tx, rx) = watch::channel(None);
        let race_rx = {
            let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(remote_url).cloned() {
                Some(existing)
            } else {
                guard.insert(remote_url.to_string(), rx);
                None
            }
        };
        if let Some(mut existing) = race_rx {
            return wait_in_flight(&mut existing).await;
        }

        let res = self.load_or_fetch_inner(remote_url).await;
        {
            let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(remote_url);
        }
        match &res {
            Ok(img) => {
                self.failed_urls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(remote_url);
                self.memory_images
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(remote_url.to_string(), img.clone());
                let _ = tx.send(Some(Ok(img.clone())));
            }
            Err(_) => {
                self.failed_urls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(remote_url.to_string(), current_time_ms());
                let _ = tx.send(Some(Err(())));
            }
        }
        res
    }

    async fn load_or_fetch_inner(&self, remote_url: &str) -> CoreResult<Arc<RenderImage>> {
        let parsed = Url::parse(remote_url)
            .map_err(|e| CoreError::Validation(format!("invalid image URL: {e}")))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(CoreError::Validation(
                "Only HTTP(S) image URLs can be cached".to_string(),
            ));
        }

        // 1. 尝试命中内存路径或 SQLite image_cache -> 读取并解码本地文件
        let cached_path = self
            .memory_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(remote_url)
            .cloned()
            .or_else(|| {
                self.db
                    .read_cached_image(remote_url)
                    .ok()
                    .flatten()
                    .map(|rec| PathBuf::from(rec.local_path))
            });

        if let Some(path) = &cached_path {
            if let Some(image) = read_local_cover(path).await {
                self.memory_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(remote_url.to_string(), path.clone());
                return Ok(image);
            }
            self.memory_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(remote_url);
            let _ = self.db.delete_cached_image(remote_url);
        }

        // Tauri 与原生版共用 URL 哈希命名；索引丢失或迁移后路径失效时先恢复本地文件。
        // 文件扩展名由响应类型决定，不一定与 URL 一致。
        let stem = format!("{:016x}", hash_url(remote_url));
        for ext in ["jpg", "png", "webp", "gif", "bmp", "jpeg", "img"] {
            let path = self.covers_dir.join(format!("{stem}.{ext}"));
            if cached_path.as_ref() == Some(&path) {
                continue;
            }
            if let Some(image) = read_local_cover(&path).await {
                self.remember_path(remote_url, path);
                return Ok(image);
            }
        }

        // 2. 下载到 %LOCALAPPDATA%\com.bangumini.app\covers\{hash:016x}.{ext}（受并发上限保护）
        let (content_type, bytes) = {
            let _download_permit = self
                .download_semaphore
                .acquire()
                .await
                .map_err(|_| CoreError::Cancelled)?;
            let client = self.proxy_holder.client()?;
            let response = client
                .get(parsed)
                .timeout(std::time::Duration::from_secs(15))
                .header("User-Agent", COVER_USER_AGENT)
                .send()
                .await
                .map_err(|e| CoreError::Network(format!("image request failed: {e}")))?;

            if !response.status().is_success() {
                return Err(CoreError::Network(format!(
                    "Image request failed: {}",
                    response.status()
                )));
            }

            if let Some(len) = response.content_length()
                && len as usize > MAX_COVER_BYTES
            {
                return Err(CoreError::Validation(
                    "Image is too large to cache".to_string(),
                ));
            }

            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = response
                .bytes()
                .await
                .map_err(|e| CoreError::Network(format!("image read failed: {e}")))?;
            if bytes.len() > MAX_COVER_BYTES {
                return Err(CoreError::Validation(
                    "Image is too large to cache".to_string(),
                ));
            }
            (content_type, bytes)
        };

        let ext = extension_from_content_type(content_type.as_deref())
            .map(str::to_string)
            .or_else(|| extension_from_url(remote_url))
            .unwrap_or_else(|| "img".to_string());
        let local_path = self.covers_dir.join(format!("{stem}.{ext}"));

        let bytes_vec = bytes.to_vec();
        let decode_bytes = bytes_vec.clone();
        let rendered = tokio::task::spawn_blocking(move || decode_render_image(&decode_bytes))
            .await
            .map_err(|e| CoreError::Other(e.to_string()))??;

        // 持久化失败时仍把已解码的图片交给当前窗口。
        if tokio::fs::create_dir_all(&self.covers_dir).await.is_ok()
            && tokio::fs::write(&local_path, &bytes_vec).await.is_ok()
        {
            self.remember_path(remote_url, local_path);
        }
        Ok(rendered)
    }

    fn remember_path(&self, remote_url: &str, local_path: PathBuf) {
        let local_path_str = local_path.to_string_lossy().into_owned();
        let _ = self.db.write_cached_image(&CachedImageRecord {
            remote_url: remote_url.to_string(),
            local_path: local_path_str,
            updated_at: current_time_ms(),
        });

        self.memory_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote_url.to_string(), local_path);
    }

    pub fn clear_memory_cache(&self) {
        self.memory_images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.memory_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.failed_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn insert_memory_image_for_test(
        &self,
        remote_url: &str,
        image: Arc<RenderImage>,
    ) {
        self.failed_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(remote_url);
        self.memory_images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote_url.to_string(), image);
    }

    #[cfg(test)]
    pub(crate) fn mark_failed_for_test(&self, remote_url: &str) {
        self.memory_images
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(remote_url);
        self.failed_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(remote_url.to_string(), current_time_ms());
    }
}

async fn read_local_cover(path: &Path) -> Option<Arc<RenderImage>> {
    let file = tokio::fs::metadata(path).await.ok()?;
    if !file.is_file() || file.len() > MAX_COVER_BYTES as u64 {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    tokio::task::spawn_blocking(move || decode_render_image(&bytes))
        .await
        .ok()?
        .ok()
}

async fn wait_in_flight(
    rx: &mut watch::Receiver<Option<Result<Arc<RenderImage>, ()>>>,
) -> CoreResult<Arc<RenderImage>> {
    loop {
        if let Some(res) = rx.borrow_and_update().clone() {
            return res.map_err(|()| CoreError::Network("cover download failed".to_string()));
        }
        if rx.changed().await.is_err() {
            return Err(CoreError::Network("cover download cancelled".to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use image::{ImageBuffer, Rgba};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "bangumini-img-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_1x1_png() -> Vec<u8> {
        let img = ImageBuffer::from_pixel(1, 1, Rgba([0x12u8, 0x34, 0x56, 0xff]));
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn decodes_png_into_bgra_render_image() {
        let png = make_1x1_png();
        let render = decode_render_image(&png).unwrap();
        assert_eq!(render.frame_count(), 1);
        let bytes = render.as_bytes(0).unwrap();
        // RGBA [0x12, 0x34, 0x56, 0xff] -> BGRA [0x56, 0x34, 0x12, 0xff]
        assert_eq!(bytes, &[0x56, 0x34, 0x12, 0xff]);
    }

    #[tokio::test]
    async fn offline_cover_recovers_missing_index_and_retries_after_failure() {
        let dir = TempDir::new("offline");
        let db = SqliteCache::open_in_memory().unwrap();
        let cache = CoverImageCache::new(dir.0.clone(), db.clone(), Arc::default());
        let url = "http://127.0.0.1:0/cover.jpg";
        let path = dir.0.join(format!("{:016x}.png", hash_url(url)));
        std::fs::write(&path, make_1x1_png()).unwrap();

        cache.load_or_fetch(url).await.expect("use existing cover offline");
        assert!(matches!(cache.get_cached(url), CoverState::Ready(_)));
        let record = db.read_cached_image(url).unwrap().unwrap();
        assert_eq!(Path::new(&record.local_path), path);

        cache.mark_failed_for_test(url);
        assert!(matches!(cache.get_cached(url), CoverState::Failed));
        cache.failed_urls.lock().unwrap().insert(url.into(), 0);
        assert!(matches!(cache.get_cached(url), CoverState::Loading));
    }

    #[tokio::test]
    async fn offline_cover_survives_access_time_write_failure() {
        let dir = TempDir::new("read-only");
        let db = SqliteCache::open_in_memory().unwrap();
        let cache = CoverImageCache::new(dir.0.clone(), db.clone(), Arc::default());
        let url = "http://127.0.0.1:0/cover.jpg";
        let path = dir.0.join("existing.jpg");
        std::fs::write(&path, make_1x1_png()).unwrap();
        db.write_cached_image(&CachedImageRecord {
            remote_url: url.into(),
            local_path: path.to_string_lossy().into_owned(),
            updated_at: current_time_ms(),
        })
        .unwrap();
        db.with_connection(|conn| {
            conn.execute_batch("PRAGMA query_only = ON").unwrap();
            Ok(())
        })
        .unwrap();
        cache.load_or_fetch(url).await.expect("read-only cache hit");
        assert!(matches!(cache.get_cached(url), CoverState::Ready(_)));
    }

    #[tokio::test]
    async fn downloads_persists_sqlite_and_deduplicates_and_cleans_up() {
        let dir = TempDir::new("cover");
        let covers_dir = dir.0.join("covers");
        let db = SqliteCache::open_in_memory().unwrap();
        let proxy = Arc::new(ProxyHolder::default());
        let cache = Arc::new(CoverImageCache::new(covers_dir.clone(), db.clone(), proxy));

        let png = make_1x1_png();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let png_srv = png.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                png_srv.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&png_srv).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let url = format!("http://{addr}/cover/123.jpg");
        let (r1, r2) = tokio::join!(cache.load_or_fetch(&url), cache.load_or_fetch(&url));
        let img1 = r1.unwrap();
        let img2 = r2.unwrap();
        assert_eq!(img1.id, img2.id);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.await.unwrap();

        let rec = db.read_cached_image(&url).unwrap().unwrap();
        assert!(rec.local_path.ends_with(".png"));
        assert!(Path::new(&rec.local_path).is_file());

        // 清空内存缓存后再次读取，应直接命中本地磁盘而不发网络请求
        cache.clear_memory_cache();
        let img3 = cache.load_or_fetch(&url).await.unwrap();
        assert_eq!(img3.frame_count(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 占位图与非 HTTP(S) URL 必须被拒绝
        assert!(
            cache
                .load_or_fetch("https://bgm.tv/img/no_image.png")
                .await
                .is_err()
        );
        assert!(cache.load_or_fetch("file:///C:/test.png").await.is_err());

        // delete_cached_files 只删除 covers_dir 内的文件
        let outside = dir.0.join("outside.png");
        std::fs::write(&outside, b"keep").unwrap();
        delete_cached_files(
            &covers_dir,
            vec![
                rec.local_path.clone(),
                outside.to_string_lossy().into_owned(),
            ],
        )
        .await;
        assert!(!Path::new(&rec.local_path).exists());
        assert!(outside.is_file());
    }

    #[tokio::test]
    async fn download_semaphore_bounds_concurrent_remote_cover_fetches() {
        let dir = TempDir::new("cover-limit");
        let covers_dir = dir.0.join("covers");
        let db = SqliteCache::open_in_memory().unwrap();
        let proxy = Arc::new(ProxyHolder::default());
        let cache = Arc::new(CoverImageCache::with_max_concurrent_downloads(
            covers_dir,
            db,
            proxy,
            2,
        ));

        let png = make_1x1_png();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_srv = active.clone();
        let peak_srv = peak.clone();
        let server = tokio::spawn(async move {
            let mut handles = Vec::new();
            for _ in 0..6 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let a = active_srv.clone();
                let p = peak_srv.clone();
                let body = png.clone();
                handles.push(tokio::spawn(async move {
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(cur, Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(std::time::Duration::from_millis(35)).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                    a.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        });

        let mut tasks = Vec::new();
        for idx in 0..6 {
            let c = cache.clone();
            let url = format!("http://{addr}/cover/{idx}.png");
            tasks.push(tokio::spawn(async move { c.load_or_fetch(&url).await }));
        }
        for t in tasks {
            assert!(t.await.unwrap().is_ok());
        }
        server.await.unwrap();
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "peak cover downloads {} exceeded limit 2",
            peak.load(Ordering::SeqCst)
        );
    }
}
