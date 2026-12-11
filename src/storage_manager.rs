//! Zalo-style 3-tier local data storage manager:
//! 1. Media (`<storage_root>/media/<uin>/{photos,videos,files,voices}`)
//! 2. Cache (`<storage_root>/cache/<uin>` + shared cache)
//! 3. System (`accounts/*_history.db`, session & settings JSONs)

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCategory {
    Photos,
    Videos,
    Files,
    Voices,
}

impl MediaCategory {
    pub fn folder_name(self) -> &'static str {
        match self {
            Self::Photos => "photos",
            Self::Videos => "videos",
            Self::Files => "files",
            Self::Voices => "voices",
        }
    }

    pub fn label_vi(self) -> &'static str {
        match self {
            Self::Photos => "Ảnh",
            Self::Videos => "Video",
            Self::Files => "File đính kèm",
            Self::Voices => "Tin nhắn thoại",
        }
    }

    pub fn from_filename(name: &str) -> Self {
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.trim().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "jxl" | "avif" | "ico" => {
                Self::Photos
            }
            "mp4" | "mov" | "webm" | "mkv" | "m4v" | "avi" => Self::Videos,
            "aac" | "amr" | "m4a" | "mp3" | "ogg" | "opus" | "wav" | "flac" => Self::Voices,
            _ => Self::Files,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StorageSnapshot {
    pub storage_root: PathBuf,
    pub drive_label: String,
    pub disk_total_bytes: u64,
    pub disk_free_bytes: u64,
    pub media_photos_bytes: u64,
    pub media_videos_bytes: u64,
    pub media_files_bytes: u64,
    pub media_voices_bytes: u64,
    pub media_other_bytes: u64,
    pub media_total_bytes: u64,
    pub cache_bytes: u64,
    pub system_bytes: u64,
    pub zalo_total_bytes: u64,
    pub updated_at_label: String,
}

static CUSTOM_STORAGE_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);
static SCAN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LATEST_SNAPSHOT: Mutex<Option<StorageSnapshot>> = Mutex::new(None);
static DOWNLOAD_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

const MEDIA_EXTENSIONS: [&str; 12] = [
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "heic", "mp4", "mov", "webm", "mkv", "m4v",
];

/// Resolve the configured user download directory path without creating directories.
/// Trims `configured`; empty values fall back to [`crate::account_manager::os_downloads_dir`].
pub fn resolve_user_download_dir_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        crate::account_manager::os_downloads_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

/// Resolve and ensure the user download directory exists as a real directory.
///
/// # Errors
/// Returns a Vietnamese error message containing the target path when the path already exists
/// as a non-directory (including regular files or broken/file symlinks) or cannot be created.
pub fn ensure_user_download_dir(configured: &str) -> Result<PathBuf, String> {
    let dir = resolve_user_download_dir_path(configured);
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() {
            match std::fs::metadata(&dir) {
                Ok(target_meta) if target_meta.is_dir() => {}
                _ => {
                    return Err(format!(
                        "Đường dẫn tải về không phải là thư mục: {}",
                        dir.display()
                    ));
                }
            }
        } else if !meta.is_dir() {
            return Err(format!(
                "Đường dẫn tải về không phải là thư mục: {}",
                dir.display()
            ));
        }
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Không thể tạo thư mục tải về ({}): {e}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!(
            "Đường dẫn tải về không phải là thư mục: {}",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Ensure the configured user download directory exists and accepts new files via an atomic
/// unique write probe so read-only or unwritable targets fail fast before downloading.
///
/// # Errors
/// Returns a Vietnamese error message when the directory cannot be created, is not a directory,
/// or rejects creating a temporary probe file.
pub fn ensure_writable_download_dir(configured: &str) -> Result<PathBuf, String> {
    let dir = ensure_user_download_dir(configured)?;
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = DOWNLOAD_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe_path = dir.join(format!(".ctdozlite_dl_probe_{pid}_{seq}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe_path)
        {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe_path);
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Không thể ghi vào thư mục tải về ({}): {e}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "Không thể kiểm tra quyền ghi vào thư mục tải về ({})",
        dir.display()
    ))
}

/// Pick a safe flat file name for saved media: uses `hint` when it already carries a known media
/// extension, else the URL's last path segment, else `zalo_<ts>.<ext>` derived from `content_type`.
pub fn sanitize_media_file_name(hint: &str, url: &str, content_type: &str, ts: i64) -> String {
    fn media_ext(name: &str) -> Option<&str> {
        let (stem, ext) = name.rsplit_once('.')?;
        (!stem.is_empty() && MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
            .then_some(ext)
    }
    fn sanitize(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        cleaned.trim().trim_matches('.').to_string()
    }

    let hint = sanitize(hint);
    if media_ext(&hint).is_some() {
        return hint;
    }
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let segment = sanitize(path.rsplit(['/', '\\']).next().unwrap_or_default());
    if media_ext(&segment).is_some() {
        return segment;
    }
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/heic" => "heic",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        m if m.starts_with("video/") => "mp4",
        _ => "jpg",
    };
    format!("zalo_{ts}.{ext}")
}

/// Copy an existing local file (such as a cached video) into the configured user download
/// directory using atomic unique naming without overwriting existing files.
///
/// # Errors
/// Returns a Vietnamese error message when the download directory is invalid/unwritable,
/// `file_name` is unsafe, `src_path` cannot be opened, or copying fails.
pub fn copy_file_to_user_download_dir(
    src_path: &Path,
    configured_download_dir: &str,
    file_name: &str,
) -> Result<(String, String), String> {
    use std::io::Write;

    let target_dir = ensure_writable_download_dir(configured_download_dir)?;
    let mut src = std::fs::File::open(src_path)
        .map_err(|e| format!("Không thể đọc tập tin nguồn: {e}"))?;
    let (mut dest, final_name, dest_path) = create_unique_file_atomic(&target_dir, file_name)?;
    if let Err(e) = std::io::copy(&mut src, &mut dest).and_then(|_| dest.flush()) {
        drop(dest);
        let _ = std::fs::remove_file(&dest_path);
        return Err(format!("Không thể lưu tập tin: {e}"));
    }
    Ok((final_name, dest_path.display().to_string()))
}

/// Configure the custom storage root from `AppSettings`. Empty string = current data directory.
pub fn set_storage_root(custom: &str) {
    let trimmed = custom.trim();
    let next = if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    };
    if let Ok(mut guard) = CUSTOM_STORAGE_ROOT.write() {
        *guard = next;
    }
}

/// Active storage root where `media/` and `cache/` live.
pub fn storage_root() -> PathBuf {
    if let Ok(guard) = CUSTOM_STORAGE_ROOT.read() {
        if let Some(ref custom) = *guard {
            return custom.clone();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Root folder holding all per-account media (`<storage_root>/media`).
pub fn media_root() -> PathBuf {
    storage_root().join("media")
}

/// Per-account media folder (`<storage_root>/media/<uin>` or `<storage_root>/media/shared`).
pub fn media_account_dir(uin: &str) -> PathBuf {
    let bucket = if crate::account_manager::is_safe_uin(uin) {
        uin
    } else {
        "shared"
    };
    media_root().join(bucket)
}

/// Ensure all 4 media category subdirectories exist for `uin` and return the requested category folder.
pub fn ensure_media_category_dir(uin: &str, category: MediaCategory) -> PathBuf {
    let base = media_account_dir(uin);
    for cat in [
        MediaCategory::Photos,
        MediaCategory::Videos,
        MediaCategory::Files,
        MediaCategory::Voices,
    ] {
        let _ = std::fs::create_dir_all(base.join(cat.folder_name()));
    }
    base.join(category.folder_name())
}

/// Ensure all 4 media category subdirectories exist for `uin` and return `<storage_root>/media/<uin>`.
pub fn ensure_media_account_dir(uin: &str) -> PathBuf {
    let _ = ensure_media_category_dir(uin, MediaCategory::Photos);
    media_account_dir(uin)
}

/// Root folder holding temporary caches (`<storage_root>/cache`).
pub fn cache_root() -> PathBuf {
    storage_root().join("cache")
}

/// Per-account cache directory (`<storage_root>/cache/<uin>` or `<storage_root>/cache/shared`).
pub fn cache_dir_for(uin: &str) -> PathBuf {
    let bucket = if crate::account_manager::is_safe_uin(uin) {
        uin
    } else {
        "shared"
    };
    cache_root().join(bucket)
}

/// Move `media/` and `cache/` from the previous storage root into `new_root`, then activate `new_root`.
pub fn relocate_storage_root(new_root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(new_root)
        .map_err(|e| format!("Không thể tạo thư mục lưu trữ mới: {e}"))?;
    let probe = new_root.join(".zalo_storage_probe");
    std::fs::write(&probe, b"ok")
        .map_err(|e| format!("Thư mục mới không có quyền ghi: {e}"))?;
    let _ = std::fs::remove_file(&probe);

    let old_root = storage_root();
    relocate_storage_dirs(&old_root, new_root)?;
    set_storage_root(&new_root.display().to_string());
    Ok(())
}

fn canonicalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in missing.iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Move `media/` and `cache/` from `old_root` into `new_root`, rejecting nested paths and
/// preserving all source data if any copy fails or encounters an existing destination file.
pub fn relocate_storage_dirs(old_root: &Path, new_root: &Path) -> Result<(), String> {
    let old_canon = canonicalize_for_compare(old_root);
    let new_canon = canonicalize_for_compare(new_root);

    if old_canon != new_canon {
        if new_canon.starts_with(&old_canon) || old_canon.starts_with(&new_canon) {
            return Err(
                "Thư mục lưu trữ mới không được lồng bên trong hoặc chứa thư mục hiện tại."
                    .to_string(),
            );
        }
        let mut copied_sources = Vec::new();
        for sub in ["media", "cache"] {
            let src = old_root.join(sub);
            let dst = new_root.join(sub);
            if src.is_dir() {
                copy_dir_recursive(&src, &dst)
                    .map_err(|e| format!("Không thể sao chép thư mục {sub}: {e}"))?;
                copied_sources.push(src);
            } else {
                std::fs::create_dir_all(&dst)
                    .map_err(|e| format!("Không thể tạo thư mục {sub}: {e}"))?;
            }
        }
        for src in copied_sources {
            let _ = std::fs::remove_dir_all(&src);
        }
    } else {
        std::fs::create_dir_all(new_root.join("media"))
            .map_err(|e| format!("Không thể tạo thư mục media: {e}"))?;
        std::fs::create_dir_all(new_root.join("cache"))
            .map_err(|e| format!("Không thể tạo thư mục cache: {e}"))?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let src_path = entry.path();
        let dest_path = dst.join(entry.file_name());
        if ty.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("Không hỗ trợ liên kết tượng trưng: {}", src_path.display()),
            ));
        }
        if ty.is_dir() {
            copy_dir_recursive(&src_path, &dest_path)?;
        } else if ty.is_file() {
            if dest_path.exists() || dest_path.symlink_metadata().is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("Tập tin đích đã tồn tại: {}", dest_path.display()),
                ));
            }
            std::fs::copy(&src_path, &dest_path)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("Không hỗ trợ mục: {}", src_path.display()),
            ));
        }
    }
    Ok(())
}

fn validate_atomic_file_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
    {
        return Err("Tên tập tin không hợp lệ".to_string());
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err("Tên tập tin không hợp lệ".to_string()),
    }
}

/// Atomically create a unique empty file in `target_dir` for `name` (appending ` (1)`, ` (2)`, ...
/// before the extension on collision) using `create_new(true)`.
/// Returns `(open_file, final_name, dest_path)`.
///
/// # Errors
/// Returns an error if `name` is empty or contains traversal/path-separator characters,
/// if `target_dir` cannot be created, or if file creation fails.
pub fn create_unique_file_atomic(
    target_dir: &Path,
    name: &str,
) -> Result<(std::fs::File, String, PathBuf), String> {
    validate_atomic_file_name(name)?;
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("Không thể tạo thư mục lưu file: {e}"))?;

    let (stem, ext) = match name.rfind('.') {
        Some(dot_idx) if dot_idx > 0 && dot_idx + 1 < name.len() => {
            (&name[..dot_idx], Some(&name[dot_idx + 1..]))
        }
        _ => (name, None),
    };

    for suffix_idx in 0_u32..=10_000 {
        let final_name = if suffix_idx == 0 {
            name.to_string()
        } else {
            match ext {
                Some(e) => format!("{stem} ({suffix_idx}).{e}"),
                None => format!("{stem} ({suffix_idx})"),
            }
        };
        let dest_path = target_dir.join(&final_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest_path)
        {
            Ok(file) => return Ok((file, final_name, dest_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Không thể ghi tập tin: {e}")),
        }
    }

    Err("Không thể tạo tên tập tin duy nhất sau 10000 lần thử".to_string())
}

/// Atomically create a unique file in `target_dir` for `name` (appending ` (1)`, ` (2)`, ...
/// before the extension on collision) and write `bytes`. Returns `(final_name, full_path)`.
pub fn write_unique_file_atomic(
    target_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(String, String), String> {
    use std::io::Write;

    let (mut file, final_name, dest_path) = create_unique_file_atomic(target_dir, name)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&dest_path);
        return Err(format!("Không thể ghi tập tin: {e}"));
    }
    Ok((final_name, dest_path.display().to_string()))
}

/// Delete all temporary cache files (`cache/`, legacy `stickers_cache/`, and `accounts/*/media_cache/`).
/// Returns total bytes freed.
pub fn clear_all_caches() -> u64 {
    let mut freed = 0u64;
    let c_root = cache_root();
    freed += clear_dir_contents(&c_root);
    let _ = std::fs::create_dir_all(&c_root);

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let legacy_shared = cwd.join("stickers_cache");
    if legacy_shared.is_dir() {
        freed += clear_dir_contents(&legacy_shared);
        let _ = std::fs::remove_dir_all(&legacy_shared);
    }
    let accounts = cwd.join("accounts");
    if let Ok(entries) = std::fs::read_dir(&accounts) {
        for entry in entries.flatten() {
            let legacy_mc = entry.path().join("media_cache");
            if legacy_mc.is_dir() {
                freed += clear_dir_contents(&legacy_mc);
                let _ = std::fs::remove_dir_all(&legacy_mc);
            }
        }
    }
    freed
}

/// Default automatic disk budget for temporary cache files (`cache/`): 64 MiB.
pub const DEFAULT_CACHE_DISK_BUDGET: u64 = 64 * 1024 * 1024;

/// Evict oldest files (by modification time) in `cache/` until total size is at or below
/// `max_bytes`. Returns total bytes freed.
pub fn prune_cache_to_budget(max_bytes: u64) -> u64 {
    let root = cache_root();
    if !root.is_dir() {
        return 0;
    }
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    collect_cache_files(&root, &mut files, &mut total);
    if total <= max_bytes {
        return 0;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    let mut freed = 0u64;
    for (path, len, _) in files {
        if total.saturating_sub(freed) <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            freed = freed.saturating_add(len);
        }
    }
    freed
}

fn collect_cache_files(
    dir: &Path,
    out: &mut Vec<(PathBuf, u64, std::time::SystemTime)>,
    total: &mut u64,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_cache_files(&path, out, total);
        } else if meta.is_file() {
            let len = meta.len();
            *total = total.saturating_add(len);
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            out.push((path, len, mtime));
        }
    }
}

fn clear_dir_contents(dir: &Path) -> u64 {
    let mut freed = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = path.symlink_metadata() {
            if meta.is_dir() {
                freed += clear_dir_contents(&path);
                let _ = std::fs::remove_dir(&path);
            } else if meta.is_file() {
                let len = meta.len();
                if std::fs::remove_file(&path).is_ok() {
                    freed += len;
                }
            }
        }
    }
    freed
}

pub fn is_scanning() -> bool {
    SCAN_IN_PROGRESS.load(Ordering::Acquire)
}

pub fn latest_snapshot() -> Option<StorageSnapshot> {
    LATEST_SNAPSHOT.lock().ok().and_then(|g| g.clone())
}

/// Trigger a background disk scan if none is currently running.
pub fn trigger_scan() {
    if SCAN_IN_PROGRESS
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    std::thread::spawn(|| {
        let snap = compute_snapshot();
        if let Ok(mut guard) = LATEST_SNAPSHOT.lock() {
            *guard = Some(snap);
        }
        SCAN_IN_PROGRESS.store(false, Ordering::Release);
    });
}

fn compute_snapshot() -> StorageSnapshot {
    let root = storage_root();
    let _ = std::fs::create_dir_all(root.join("media"));
    let _ = std::fs::create_dir_all(root.join("cache"));

    let active = crate::account_manager::active_uin();
    if !active.is_empty() {
        let _ = ensure_media_account_dir(&active);
    }

    let drive_label = extract_drive_label(&root);
    let (disk_total_bytes, disk_free_bytes) = disk_space_for_path(&root).unwrap_or((0, 0));

    // 1. Media breakdown across all accounts under `<storage_root>/media`
    let mut media_photos_bytes = 0u64;
    let mut media_videos_bytes = 0u64;
    let mut media_files_bytes = 0u64;
    let mut media_voices_bytes = 0u64;
    let mut media_other_bytes = 0u64;

    let m_root = root.join("media");
    if let Ok(acc_entries) = std::fs::read_dir(&m_root) {
        for acc in acc_entries.flatten() {
            let acc_path = acc.path();
            if acc_path.is_dir() {
                if let Ok(sub_entries) = std::fs::read_dir(&acc_path) {
                    for sub in sub_entries.flatten() {
                        let sp = sub.path();
                        let name = sub.file_name().to_string_lossy().to_ascii_lowercase();
                        if sp.is_dir() {
                            let sz = dir_size(&sp);
                            match name.as_str() {
                                "photos" => media_photos_bytes += sz,
                                "videos" => media_videos_bytes += sz,
                                "files" => media_files_bytes += sz,
                                "voices" => media_voices_bytes += sz,
                                _ => media_other_bytes += sz,
                            }
                        } else if let Ok(meta) = sp.symlink_metadata() {
                            if meta.is_file() {
                                media_other_bytes += meta.len();
                            }
                        }
                    }
                }
            } else if let Ok(meta) = acc_path.symlink_metadata() {
                if meta.is_file() {
                    media_other_bytes += meta.len();
                }
            }
        }
    }

    let media_total_bytes = media_photos_bytes
        + media_videos_bytes
        + media_files_bytes
        + media_voices_bytes
        + media_other_bytes;

    let mut cache_bytes = dir_size(&root.join("cache"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    cache_bytes += dir_size(&cwd.join("stickers_cache"));
    if let Ok(entries) = std::fs::read_dir(cwd.join("accounts")) {
        for entry in entries.flatten() {
            let legacy_mc = entry.path().join("media_cache");
            if legacy_mc.is_dir() {
                cache_bytes += dir_size(&legacy_mc);
            }
        }
    }

    // 3. System data size (SQLite DBs, WAL/SHM, sessions, configs, sync keys)
    let mut system_bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(&cwd) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if let Ok(meta) = p.symlink_metadata() {
                if meta.is_file()
                    && (name.ends_with(".db")
                        || name.ends_with(".db-wal")
                        || name.ends_with(".db-shm")
                        || name.ends_with(".sqlite")
                        || name.ends_with(".json"))
                {
                    system_bytes += meta.len();
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(cwd.join("accounts")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(meta) = p.symlink_metadata() {
                if meta.is_file() {
                    system_bytes += meta.len();
                } else if meta.is_dir() {
                    // Count account dir excluding legacy `media_cache` (already counted in cache)
                    if let Ok(sub) = std::fs::read_dir(&p) {
                        for item in sub.flatten() {
                            if item.file_name() == "media_cache" {
                                continue;
                            }
                            let ip = item.path();
                            if ip.is_dir() {
                                system_bytes += dir_size(&ip);
                            } else if let Ok(im) = ip.symlink_metadata() {
                                if im.is_file() {
                                    system_bytes += im.len();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let zalo_total_bytes = media_total_bytes + cache_bytes + system_bytes;
    let updated_at_label = chrono::Local::now().format("%H:%M - %d/%m/%Y").to_string();

    StorageSnapshot {
        storage_root: root,
        drive_label,
        disk_total_bytes,
        disk_free_bytes,
        media_photos_bytes,
        media_videos_bytes,
        media_files_bytes,
        media_voices_bytes,
        media_other_bytes,
        media_total_bytes,
        cache_bytes,
        system_bytes,
        zalo_total_bytes,
        updated_at_label,
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = p.symlink_metadata() {
            if meta.is_dir() {
                total += dir_size(&p);
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

fn extract_drive_label(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if clean.len() >= 2 && clean.as_bytes()[1] == b':' {
        return format!("({}:)", (clean.as_bytes()[0] as char).to_ascii_uppercase());
    }
    format!("({})", path.display())
}

fn disk_space_for_path(path: &Path) -> Option<(u64, u64)> {
    let target = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = target.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut total_free,
            )
        };
        if ok != 0 && total > 0 {
            return Some((total, free_avail));
        }
        None
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(target.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
            let frsize = if stat.f_frsize > 0 {
                stat.f_frsize as u64
            } else {
                stat.f_bsize as u64
            };
            let total = (stat.f_blocks as u64).saturating_mul(frsize);
            let free = (stat.f_bavail as u64).saturating_mul(frsize);
            if total > 0 {
                return Some((total, free));
            }
        }
        None
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = target;
        None
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", b / GB)
    } else if bytes >= 10 * 1024 * 1024 {
        format!("{:.0} MB", b / MB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", b / MB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn normalize_windows_explorer_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('"') || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('/', "\\");
    let stripped = if let Some(unc) = replaced.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        replaced
    };
    let clean = if stripped.len() > 3 {
        stripped.trim_end_matches('\\').to_string()
    } else {
        stripped
    };
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

pub fn windows_explorer_select_arg(path: &str) -> Option<String> {
    normalize_windows_explorer_path(path).map(|clean| format!("/select,\"{clean}\""))
}

pub fn try_open_in_file_manager(path: &Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(path);
    #[cfg(target_os = "windows")]
    let res = {
        let target = normalize_windows_explorer_path(&path.to_string_lossy())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        std::process::Command::new("explorer").arg(target).spawn()
    };
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(path).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(path).spawn();
    res.map(|_| ())
        .map_err(|e| format!("Không thể mở thư mục ({}): {e}", path.display()))
}

pub fn open_in_file_manager(path: &Path) {
    let _ = try_open_in_file_manager(path);
}
