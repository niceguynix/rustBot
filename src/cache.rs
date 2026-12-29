//! Local audio cache.
//!
//! The first play of a song streams live from `yt-dlp` as before, while its
//! audio is tee'd into a cache file; once the track finishes cleanly the file
//! is finalized into `<cache>/<key>.<ext>`. Later plays of the same song read
//! straight from the file — no `yt-dlp` audio process, instant start, and a
//! seekable source (looping and seeking then work natively).
//!
//! Songs are keyed by YouTube video ID when the URL is a YouTube link, and by
//! a stable hash of the URL for any other site `yt-dlp` supports.
//!
//! Supported environment variables:
//!
//! - `YTDLP_CACHE_DIR`: cache directory (default `./cache`). Set to `off`,
//!   `none`, or `disabled` to turn caching off. On Docker, point it at a
//!   mounted volume so the cache survives redeploys.
//! - `YTDLP_CACHE_MAX_MB`: total size cap in MiB (default 2048). When the cap
//!   is exceeded, the least-recently-played files are evicted.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Suffix of an in-progress (partial) cache download.
const PART_SUFFIX: &str = ".part";

/// Cache directory used when `YTDLP_CACHE_DIR` is unset.
const DEFAULT_DIR: &str = "cache";

/// Size cap (MiB) used when `YTDLP_CACHE_MAX_MB` is unset.
const DEFAULT_MAX_MB: u64 = 2048;

/// Whether a `YTDLP_CACHE_DIR` value asks for caching to be off.
fn is_disabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "disabled" | "no"
    )
}

/// A size-capped directory of cached song audio files.
#[derive(Clone)]
pub struct AudioCache {
    dir: PathBuf,
    max_bytes: u64,
}

impl AudioCache {
    /// Builds the cache from the environment; `None` when caching is disabled
    /// or the directory cannot be created.
    pub fn from_env() -> Option<AudioCache> {
        let dir = match std::env::var("YTDLP_CACHE_DIR") {
            Ok(value) if !value.trim().is_empty() => {
                let value = value.trim().to_owned();
                if is_disabled(&value) {
                    tracing::info!("audio cache disabled via YTDLP_CACHE_DIR");
                    return None;
                }
                PathBuf::from(value)
            }
            _ => PathBuf::from(DEFAULT_DIR),
        };
        let max_bytes = std::env::var("YTDLP_CACHE_MAX_MB")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_MB)
            .saturating_mul(1024 * 1024);

        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::warn!(
                %error,
                path = %dir.display(),
                "could not create audio cache directory; caching disabled"
            );
            return None;
        }

        // A previous run may have been killed mid-download (redeploy, crash):
        // stale partial files would block future caching of that song, because
        // [`AudioCache::writer`] refuses to open a file that already exists.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_partial = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(PART_SUFFIX));
                if is_partial {
                    let _ = std::fs::remove_file(path);
                }
            }
        }

        tracing::info!(
            path = %dir.display(),
            max_mb = max_bytes / (1024 * 1024),
            "audio cache enabled"
        );
        Some(Self { dir, max_bytes })
    }

    /// The finalized cache file for `key`, if one exists. Refreshes the file's
    /// mtime so eviction treats a played song as recently used (LRU).
    pub fn find(&self, key: &str) -> Option<PathBuf> {
        let prefix = format!("{key}.");
        let entries = std::fs::read_dir(&self.dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|name| name.to_str());
            if !name.is_some_and(|name| name.starts_with(&prefix))
                || name.is_some_and(|name| name.ends_with(PART_SUFFIX))
            {
                continue;
            }
            // LRU touch: mark this song as just played so eviction keeps it.
            if let Ok(file) = std::fs::File::open(&path) {
                let _ = file.set_modified(SystemTime::now());
            }
            return Some(path);
        }
        None
    }

    /// Opens an in-progress download for `key` (the `.part` file). `None` when
    /// a download is already in progress: the caller then streams live without
    /// caching, rather than interleaving two writers into one file.
    pub fn writer(&self, key: &str) -> Option<CacheWriter> {
        let path = self.part_path(key);
        // create_new: exactly one writer per song, with no check-then-open race.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()?;
        Some(CacheWriter {
            cache: self.clone(),
            key: key.to_owned(),
            file,
            path,
        })
    }

    fn part_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}{PART_SUFFIX}"))
    }

    /// Closes a completed download and moves it into the cache, picking the
    /// container extension by sniffing the file's first bytes. Evicts when the
    /// cap is exceeded. `Ok(None)` when the download produced nothing.
    fn finalize(&self, key: &str, part: &Path) -> std::io::Result<Option<PathBuf>> {
        let mut head = [0u8; 16];
        let head_len = {
            use std::io::Read;
            std::fs::File::open(part)?.read(&mut head)?
        };
        // An empty download never becomes a cache entry.
        if head_len == 0 {
            let _ = std::fs::remove_file(part);
            return Ok(None);
        }

        let extension = sniff_extension(&head[..head_len]);
        let final_path = self.dir.join(format!("{key}.{extension}"));
        // Another play may have finalized the same song first; keep that copy.
        if final_path.exists() {
            let _ = std::fs::remove_file(part);
            return Ok(Some(final_path));
        }
        std::fs::rename(part, &final_path)?;
        self.evict();
        Ok(Some(final_path))
    }

    /// Deletes least-recently-played files until the directory fits the cap.
    fn evict(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|name| name.to_str());
            if !path.is_file() || name.is_some_and(|name| name.ends_with(PART_SUFFIX)) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            // Unreadable mtimes sort as oldest, so they are evicted first.
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(metadata.len());
            files.push((path, metadata.len(), modified));
        }
        if total <= self.max_bytes {
            return;
        }
        files.sort_by_key(|(_, _, modified)| *modified);
        for (path, size, _) in files {
            if total <= self.max_bytes {
                break;
            }
            // A file currently playing may resist deletion on Windows; skip it.
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
    }
}

/// An in-progress cache download: the bytes `yt-dlp` streams to Songbird are
/// appended here while the track plays.
pub struct CacheWriter {
    cache: AudioCache,
    key: String,
    file: std::fs::File,
    path: PathBuf,
}

impl CacheWriter {
    /// Best-effort append — a full or broken disk must never break playback.
    pub fn write(&mut self, data: &[u8]) {
        let _ = self.file.write_all(data);
    }

    /// Closes the download and, on success, finalizes it into the cache.
    /// Returns the finalized path when the song became cached.
    pub fn finish(self, success: bool) -> Option<PathBuf> {
        let CacheWriter {
            cache,
            key,
            file,
            path,
        } = self;
        // Close before renaming: Windows refuses to rename an open file.
        drop(file);
        if !success {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        match cache.finalize(&key, &path) {
            Ok(finalized) => {
                if let Some(path) = &finalized {
                    tracing::debug!(path = %path.display(), "track cached");
                }
                finalized
            }
            Err(error) => {
                tracing::warn!(%error, "could not finalize cached track");
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Discards an incomplete download (track skipped, stopped, or the bot
    /// disconnected before it ended).
    pub fn discard(self) {
        let _ = std::fs::remove_file(self.path);
    }
}

/// A stable cache key for a track: the YouTube video ID for YouTube links
/// (readable, and the same video maps to the same key across watch/shorts/
/// youtu.be domains), otherwise a 128-bit hash of the URL for any other site.
pub fn cache_key(page_url: &str) -> String {
    match youtube_video_id(page_url) {
        Some(id) => id,
        None => fnv128_hex(page_url.as_bytes()),
    }
}

/// Extracts the 11-character video ID from the common YouTube URL shapes
/// (`watch?v=`, `youtu.be/`, `/shorts/`, `/embed/`, `/live/`, `/v/`).
fn youtube_video_id(url: &str) -> Option<String> {
    // Strip the scheme and any fragment; split host from path.
    let url = url.split_once("://").map_or(url, |(_, rest)| rest);
    let url = url.split_once('#').map_or(url, |(before, _)| before);
    let (host, rest) = url.split_once('/').unwrap_or((url, ""));
    let host = host.to_ascii_lowercase();

    if host == "youtu.be" {
        let id = rest.split('/').next()?.split('?').next()?;
        return valid_video_id(id);
    }
    if !host.ends_with("youtube.com") {
        return None;
    }

    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, query),
        None => (rest, ""),
    };
    // /watch?v=ID — the param may sit anywhere in the query string.
    for pair in query.split('&') {
        if let Some(id) = pair.strip_prefix("v=") {
            if let Some(id) = valid_video_id(id) {
                return Some(id);
            }
        }
    }
    // /shorts/ID, /embed/ID, /live/ID, /v/ID
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    if matches!(
        segments.next(),
        Some("shorts") | Some("embed") | Some("live") | Some("v")
    ) && let Some(id) = segments.next()
    {
        return valid_video_id(id);
    }
    None
}

/// YouTube video IDs are exactly 11 characters of `[A-Za-z0-9_-]`.
fn valid_video_id(candidate: &str) -> Option<String> {
    let candidate = candidate.trim();
    (candidate.len() == 11
        && candidate
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
    .then(|| candidate.to_owned())
}

/// 128-bit FNV-1a (two interleaved 64-bit streams with different offsets) as
/// hex. `std`'s `DefaultHasher` is randomized per process, so it cannot key
/// files across restarts; FNV-1a is deterministic and dependency-free.
fn fnv128_hex(bytes: &[u8]) -> String {
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut first: u64 = 0xcbf2_9ce4_8422_2325;
    let mut second: u64 = 0x8422_2325_cbf2_9ce4;
    for &byte in bytes {
        first = (first ^ u64::from(byte)).wrapping_mul(PRIME);
        second = (second ^ u64::from(byte)).wrapping_mul(PRIME);
    }
    format!("{first:016x}{second:016x}")
}

/// Picks a file extension from the container's magic bytes. The extension is
/// cosmetic — Songbird probes the content when playing — but it keeps the
/// cache directory human-readable.
fn sniff_extension(head: &[u8]) -> &'static str {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        "webm" // EBML header: webm/matroska, YouTube's usual audio container
    } else if head.len() >= 8 && head[4..8] == [b'f', b't', b'y', b'p'] {
        "m4a" // ISO base media: mp4/m4a
    } else if head.starts_with(b"OggS") {
        "ogg"
    } else if head.starts_with(b"ID3") || head.first().is_some_and(|byte| byte & 0xE0 == 0xE0) {
        "mp3" // ID3-tagged or raw MP3 frame sync
    } else {
        "bin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_youtube_ids_from_common_urls() {
        assert_eq!(
            cache_key("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            cache_key("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=43s"),
            "dQw4w9WgXcQ"
        );
        assert_eq!(cache_key("https://youtu.be/dQw4w9WgXcQ"), "dQw4w9WgXcQ");
        assert_eq!(
            cache_key("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            cache_key("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            "dQw4w9WgXcQ"
        );
        // Non-ID-shaped paths are not treated as YouTube keys.
        assert_ne!(
            cache_key("https://www.youtube.com/playlist?list=PL123"),
            cache_key("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        );
    }

    #[test]
    fn hashes_other_urls_stably() {
        let first = cache_key("https://soundcloud.com/artist/track");
        assert_eq!(first, cache_key("https://soundcloud.com/artist/track"));
        assert_eq!(first.len(), 32);
        assert_ne!(first, cache_key("https://soundcloud.com/artist/other"));
    }

    #[test]
    fn sniffs_container_extensions() {
        assert_eq!(sniff_extension(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0]), "webm");
        let mut m4a = [0u8; 12];
        m4a[4..8].copy_from_slice(b"ftyp");
        assert_eq!(sniff_extension(&m4a), "m4a");
        assert_eq!(sniff_extension(b"OggS\x00\x00"), "ogg");
        assert_eq!(sniff_extension(b"ID3\x04\x00\x00"), "mp3");
        assert_eq!(sniff_extension(&[0xFF, 0xFB, 0x90, 0x00]), "mp3");
        assert_eq!(sniff_extension(b"RIFF"), "bin");
    }
}
