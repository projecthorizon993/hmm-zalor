//! High-ratio Zstd memory compression and bounded caches for long-running sessions.
//!
//! Keeps idle RAM flat over multi-day uptime by compressing cold text/JSON payloads with a
//! pre-seeded Zstd dictionary, capping in-memory cache entry/byte budgets, and trimming
//! inactive thread message windows back to SQLite-backed paging.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::io::Read;
use std::sync::LazyLock;

/// Default Zstd compression level for cold in-memory text and JSON blobs.
pub const DEFAULT_ZSTD_LEVEL: i32 = 9;

/// Default maximum decompressed payload size (8 MiB) to guard against compression bombs.
pub const MAX_DECOMPRESSED_BYTES: usize = 8 * 1024 * 1024;

/// Minimum raw byte length before attempting Zstd compression.
const MIN_COMPRESS_LEN: usize = 64;

/// Static raw-content Zstd dictionary seeded with frequent Zalo protocol JSON keys,
/// CDN URL fragments, and Vietnamese document/chat terms to boost short-payload ratios.
const ZALO_TEXT_DICT: &[u8] = concat!(
    r#"{"msgId":"","cliMsgId":"","uidFrom":"","idTo":"","msgType":"webchat","ts":"",""#,
    r#""content":"","params":"","dName":"","status":0,"actionId":"","globalMsgId":"","#,
    r#""link_url":"https://","link_title":"","link_desc":"","link_thumb":"https://","#,
    r#""link_src":"","photo_original_url":"https://","oa_card":{"title":"","desc":"","#,
    r#""reply_to_id":"","reply_to_sender":"","reply_to_text":"","vanished":true,"#,
    r#""is_starred":true,"is_pinned":true,"sendBubbleMessage","chat.photo","chat.sticker","#,
    r#""chat.recommended","chat.voice","chat.video.msg","chat.ecard","chat.undo","#,
    r#""share.file","https://f",".zdn.vn/","https://s120-ava-talk.zadn.vn/","https://b-f"#,
    r#"","width":,"height":,"fileSize":,"duration":,"checksum":"","href":"","thumb":"","#,
    "Người dùng Zalo Tin nhắn đã thu hồi Hình ảnh Tệp đính kèm Đường dẫn ",
    "không được trong của các với cho này như một người thời gian tài liệu "
)
.as_bytes();
static ENCODER_DICT: LazyLock<zstd::dict::EncoderDictionary<'static>> =
    LazyLock::new(|| zstd::dict::EncoderDictionary::copy(ZALO_TEXT_DICT, DEFAULT_ZSTD_LEVEL));

static DECODER_DICT: LazyLock<zstd::dict::DecoderDictionary<'static>> =
    LazyLock::new(|| zstd::dict::DecoderDictionary::copy(ZALO_TEXT_DICT));

/// Compress `data` using the pre-seeded Zstd dictionary at [`DEFAULT_ZSTD_LEVEL`].
pub fn compress_zstd_dict(data: &[u8]) -> Option<Vec<u8>> {
    let mut enc = zstd::stream::Encoder::with_prepared_dictionary(Vec::new(), &ENCODER_DICT).ok()?;
    std::io::Write::write_all(&mut enc, data).ok()?;
    enc.finish().ok()
}

/// Decompress dictionary-encoded Zstd bytes, failing closed if output exceeds `max_out`.
pub fn decompress_zstd_dict(data: &[u8], max_out: usize) -> Option<Vec<u8>> {
    let dec = zstd::stream::Decoder::with_prepared_dictionary(data, &DECODER_DICT).ok()?;
    let limit = (max_out as u64).saturating_add(1);
    let mut out = Vec::new();
    dec.take(limit).read_to_end(&mut out).ok()?;
    if out.len() > max_out {
        return None;
    }
    Some(out)
}

/// Compress `data` with standard Zstd (no external dictionary) at `level`.
pub fn compress_zstd(data: &[u8], level: i32) -> Option<Vec<u8>> {
    zstd::stream::encode_all(data, level).ok()
}

/// Decompress standard Zstd bytes, failing closed if output exceeds `max_out`.
pub fn decompress_zstd(data: &[u8], max_out: usize) -> Option<Vec<u8>> {
    let dec = zstd::stream::Decoder::new(data).ok()?;
    let limit = (max_out as u64).saturating_add(1);
    let mut out = Vec::new();
    dec.take(limit).read_to_end(&mut out).ok()?;
    if out.len() > max_out {
        return None;
    }
    Some(out)
}

/// Compact UTF-8 string storage that transparently Zstd-compresses payloads `>= 64` bytes
/// whenever compression reduces heap footprint.
#[derive(Clone, Debug)]
pub enum CompactText {
    Plain(Box<[u8]>),
    ZstdDict {
        raw_len: usize,
        bytes: Box<[u8]>,
    },
}

impl CompactText {
    /// Store `text` in its most compact heap representation.
    pub fn from_str(text: &str) -> Self {
        let raw = text.as_bytes();
        if raw.len() >= MIN_COMPRESS_LEN {
            if let Some(compressed) = compress_zstd_dict(raw) {
                if compressed.len() < raw.len() {
                    return Self::ZstdDict {
                        raw_len: raw.len(),
                        bytes: compressed.into_boxed_slice(),
                    };
                }
            }
        }
        Self::Plain(raw.to_vec().into_boxed_slice())
    }

    /// Reconstruct the original UTF-8 text on demand.
    pub fn decompress(&self) -> Option<String> {
        match self {
            Self::Plain(bytes) => String::from_utf8(bytes.to_vec()).ok(),
            Self::ZstdDict { raw_len, bytes } => {
                let cap = (*raw_len).min(MAX_DECOMPRESSED_BYTES);
                let out = decompress_zstd_dict(bytes, cap)?;
                String::from_utf8(out).ok()
            }
        }
    }

    /// Bytes currently occupied on the heap by this entry.
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::Plain(bytes) => bytes.len(),
            Self::ZstdDict { bytes, .. } => bytes.len(),
        }
    }

    /// Uncompressed UTF-8 byte length of the stored text.
    pub fn raw_len(&self) -> usize {
        match self {
            Self::Plain(bytes) => bytes.len(),
            Self::ZstdDict { raw_len, .. } => *raw_len,
        }
    }

    /// Returns `true` when this entry is stored in Zstd-compressed form.
    pub fn is_compressed(&self) -> bool {
        matches!(self, Self::ZstdDict { .. })
    }
}

/// Insertion-ordered bounded key-value cache enforcing both entry count and byte limits.
#[derive(Debug)]
pub struct BoundedCache<K, V> {
    max_entries: usize,
    max_bytes: usize,
    used_bytes: usize,
    entries: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V> BoundedCache<K, V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            used_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Insert or replace `key`, evicting oldest entries until entry and byte budgets hold.
    /// Returns the number of evicted entries.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> usize {
        self.remove(&key);
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.entries.insert(key.clone(), (value, bytes));
        self.order.push_back(key);

        let mut evicted = 0usize;
        while self.entries.len() > self.max_entries
            || (self.used_bytes > self.max_bytes && self.entries.len() > 1)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, sz)) = self.entries.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(sz);
                evicted += 1;
            }
        }
        self.maybe_shrink();
        evicted
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(v, _)| v)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let (val, sz) = self.entries.remove(key)?;
        self.used_bytes = self.used_bytes.saturating_sub(sz);
        self.order.retain(|k| k != key);
        Some(val)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
        self.used_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    fn maybe_shrink(&mut self) {
        if self.entries.capacity() > 64 && self.entries.capacity() > self.entries.len() * 4 {
            self.entries.shrink_to_fit();
            self.order.shrink_to_fit();
        }
    }
}

/// Zstd-compressed bounded text cache for document previews and cold text blobs in GUI RAM.
#[derive(Debug)]
pub struct CompressedTextCache {
    inner: BoundedCache<String, CompactText>,
}

impl CompressedTextCache {
    pub fn new(max_entries: usize, max_compressed_bytes: usize) -> Self {
        Self {
            inner: BoundedCache::new(max_entries, max_compressed_bytes),
        }
    }

    pub fn insert(&mut self, key: String, text: &str) {
        let compact = CompactText::from_str(text);
        let bytes = key.len().saturating_add(compact.heap_bytes());
        self.inner.insert(key, compact, bytes);
    }

    pub fn get_text(&self, key: &str) -> Option<String> {
        self.inner
            .entries
            .get(key)
            .and_then(|(blob, _)| blob.decompress())
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.inner.entries.contains_key(key)
    }

    pub fn remove(&mut self, key: &str) -> bool {
        if let Some((_, sz)) = self.inner.entries.remove(key) {
            self.inner.used_bytes = self.inner.used_bytes.saturating_sub(sz);
            self.inner.order.retain(|k| k != key);
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.inner.used_bytes()
    }
}

/// Trim inactive threads to at most `max_inactive_msgs` newest messages in RAM and shrink
/// their backing vectors. Returns the IDs of trimmed threads so callers can clear
/// `history_reached_start` and reload older pages from SQLite on demand.
pub fn trim_inactive_threads(
    threads: &mut [crate::chat::Thread],
    active_thread_id: Option<&str>,
    max_inactive_msgs: usize,
) -> Vec<String> {
    let mut trimmed_ids = Vec::new();
    for thread in threads.iter_mut() {
        if active_thread_id == Some(thread.id.as_str()) {
            continue;
        }
        if thread.messages.len() > max_inactive_msgs {
            let drop_count = thread.messages.len() - max_inactive_msgs;
            thread.messages.drain(..drop_count);
            thread.messages.shrink_to_fit();
            trimmed_ids.push(thread.id.clone());
        } else if thread.messages.capacity() > max_inactive_msgs.saturating_mul(2).max(64) {
            thread.messages.shrink_to_fit();
        }
    }
    trimmed_ids
}

/// Cap an arbitrary `HashMap` to `max_entries` (keeping `keep_key` when present) and release
/// excess bucket capacity back to the allocator.
pub fn cap_hash_map<K: Eq + Hash + Clone, V>(
    map: &mut HashMap<K, V>,
    max_entries: usize,
    keep_key: Option<&K>,
) -> usize {
    if map.len() <= max_entries {
        return 0;
    }
    let to_remove = map.len() - max_entries;
    let victims: Vec<K> = map
        .keys()
        .filter(|k| keep_key != Some(*k))
        .take(to_remove)
        .cloned()
        .collect();
    let removed = victims.len();
    for k in victims {
        map.remove(&k);
    }
    map.shrink_to_fit();
    removed
}

/// Cap a `HashSet` to `max_entries` by clearing half when above budget and shrinking capacity.
pub fn cap_hash_set<K: Eq + Hash + Clone>(set: &mut HashSet<K>, max_entries: usize) -> usize {
    if set.len() <= max_entries {
        return 0;
    }
    let to_remove = set.len() - (max_entries / 2).max(1);
    let victims: Vec<K> = set.iter().take(to_remove).cloned().collect();
    let removed = victims.len();
    for k in victims {
        set.remove(&k);
    }
    set.shrink_to_fit();
    removed
}

/// Ask the OS allocator / virtual memory manager to reclaim cold working-set pages
/// (e.g. idle GPU shader compiler DLLs and freed heap arenas) without losing data.
/// Rate-limited to at most once every 15 seconds unless `force` is `true`.
pub fn trim_process_memory(force: bool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_TRIM_SECS: AtomicU64 = AtomicU64::new(0);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if !force {
        let prev = LAST_TRIM_SECS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 15 {
            return;
        }
    }
    LAST_TRIM_SECS.store(now, Ordering::Relaxed);

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetProcessWorkingSetSize,
        };
        // SAFETY: Passing `usize::MAX` for both min and max asks Windows to trim cold pages
        // from the current process working set into the standby/compressed memory pool.
        unsafe {
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }

    #[cfg(target_os = "linux")]
    {
        // SAFETY: `malloc_trim(0)` releases free top-of-heap arenas back to the OS on glibc.
        #[cfg(target_env = "gnu")]
        unsafe {
            extern "C" {
                fn malloc_trim(pad: usize) -> i32;
            }
            let _ = malloc_trim(0);
        }
    }
}
