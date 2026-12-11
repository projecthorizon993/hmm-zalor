use std::io::Write;
use std::path::{Path, PathBuf};

use tempfile::tempdir;
use zalo_rust::account_manager::os_downloads_dir;
use zalo_rust::chat::resolve_attachment_file_name;
use zalo_rust::storage_manager::{
    cache_dir_for, copy_file_to_user_download_dir, create_unique_file_atomic,
    ensure_media_category_dir, ensure_user_download_dir, ensure_writable_download_dir,
    resolve_user_download_dir_path, sanitize_media_file_name, set_storage_root,
    windows_explorer_select_arg, MediaCategory,
};

struct StorageRootReset;

impl Drop for StorageRootReset {
    fn drop(&mut self) {
        set_storage_root("");
    }
}

#[test]
fn resolves_custom_dir_when_configured_with_surrounding_whitespace() {
    let tmp = tempdir().unwrap();
    let custom = tmp.path().join("custom_dl");
    let raw = format!("  {}  ", custom.display());

    let resolved = resolve_user_download_dir_path(&raw);
    assert_eq!(resolved, custom);

    let ensured = ensure_writable_download_dir(&raw).unwrap();
    assert_eq!(ensured, custom);
    assert!(ensured.is_dir());
}

#[test]
fn auto_creates_nested_dir_when_configured_dir_missing() {
    let tmp = tempdir().unwrap();
    let nested = tmp.path().join("level1").join("level2").join("received");
    assert!(!nested.exists());

    let created = ensure_writable_download_dir(&nested.display().to_string()).unwrap();
    assert_eq!(created, nested);
    assert!(nested.is_dir());
}

#[test]
fn falls_back_to_os_downloads_dir_when_config_empty_or_whitespace() {
    let expected = os_downloads_dir();
    assert_eq!(resolve_user_download_dir_path(""), expected);
    assert_eq!(resolve_user_download_dir_path("   \t\n  "), expected);
}

#[test]
fn returns_explicit_error_when_configured_path_is_existing_file() {
    let tmp = tempdir().unwrap();
    let blocking_file = tmp.path().join("not_a_dir.txt");
    std::fs::write(&blocking_file, b"occupied").unwrap();
    let configured = blocking_file.display().to_string();

    let err = ensure_user_download_dir(&configured).unwrap_err();
    assert!(
        err.contains(&configured),
        "expected error to contain target path, got: {err}"
    );

    let writable_err = ensure_writable_download_dir(&configured).unwrap_err();
    assert!(
        writable_err.contains(&configured),
        "expected writable check error to contain target path, got: {writable_err}"
    );
}

#[test]
fn creates_unique_numbered_file_when_filename_collides() {
    let tmp = tempdir().unwrap();
    let (mut first, name1, path1) = create_unique_file_atomic(tmp.path(), "report.pdf").unwrap();
    first.write_all(b"v1").unwrap();
    drop(first);

    let (mut second, name2, path2) = create_unique_file_atomic(tmp.path(), "report.pdf").unwrap();
    second.write_all(b"v2").unwrap();
    drop(second);

    assert_eq!(name1, "report.pdf");
    assert_eq!(name2, "report (1).pdf");
    assert_eq!(path1.parent(), Some(tmp.path()));
    assert_eq!(path2.parent(), Some(tmp.path()));
    assert_eq!(std::fs::read(&path1).unwrap(), b"v1");
    assert_eq!(std::fs::read(&path2).unwrap(), b"v2");
}

#[test]
fn rejects_unsafe_filename_when_traversal_or_separator_passed() {
    let tmp = tempdir().unwrap();
    for bad in [
        "",
        ".",
        "..",
        "../evil.mp4",
        "..\\evil.mp4",
        "nested/file.txt",
        "nested\\file.txt",
        "bad\0name.txt",
    ] {
        let res = create_unique_file_atomic(tmp.path(), bad);
        assert!(res.is_err(), "expected rejection for filename: {bad:?}");
    }
}

#[test]
fn sanitizes_traversal_filename_when_saving_media_or_attachment() {
    let tmp = tempdir().unwrap();

    let media_name = sanitize_media_file_name("../../evil.mp4", "", "video/mp4", 1_700_000_000);
    assert!(!media_name.contains('/'));
    assert!(!media_name.contains('\\'));
    assert_ne!(media_name, ".");
    assert_ne!(media_name, "..");
    let (_, _, media_path) = create_unique_file_atomic(tmp.path(), &media_name).unwrap();
    assert_eq!(media_path.parent(), Some(tmp.path()));

    let doc_name = resolve_attachment_file_name(Some("../../secret.docx"), "", "");
    assert!(!doc_name.contains('/'));
    assert!(!doc_name.contains('\\'));
    let (_, _, doc_path) = create_unique_file_atomic(tmp.path(), &doc_name).unwrap();
    assert_eq!(doc_path.parent(), Some(tmp.path()));
}

#[test]
fn strips_windows_path_prefix_when_url_has_backslashes_and_hint_empty() {
    let from_win_path = sanitize_media_file_name(
        "",
        r"C:\Users\user-1\media\videos\clip.mp4",
        "video/mp4",
        1_700_000_002,
    );
    assert_eq!(from_win_path, "clip.mp4");

    let fallback = sanitize_media_file_name("Video", "", "video/mp4", 1_700_000_002);
    assert_eq!(fallback, "zalo_1700000002.mp4");
}

#[test]
fn copies_cached_video_flat_without_overwrite_when_custom_dir_configured() {
    let cache_tmp = tempdir().unwrap();
    let dl_tmp = tempdir().unwrap();
    let cached_src = cache_tmp.path().join("zlite_video_deadbeef.mp4");
    std::fs::write(&cached_src, b"video-bytes-1").unwrap();

    let configured = dl_tmp.path().display().to_string();
    let clean_name = sanitize_media_file_name("../../clip.mp4", "", "video/mp4", 1_700_000_001);

    let (name1, saved1) =
        copy_file_to_user_download_dir(&cached_src, &configured, &clean_name).unwrap();
    let saved1_path = PathBuf::from(&saved1);
    assert_eq!(saved1_path.parent(), Some(dl_tmp.path()));
    assert_eq!(std::fs::read(&saved1_path).unwrap(), b"video-bytes-1");

    std::fs::write(&cached_src, b"video-bytes-2").unwrap();
    let (name2, saved2) =
        copy_file_to_user_download_dir(&cached_src, &configured, &clean_name).unwrap();
    let saved2_path = PathBuf::from(&saved2);
    assert_ne!(name1, name2);
    assert!(name2.contains(" (1).mp4"));
    assert_eq!(saved2_path.parent(), Some(dl_tmp.path()));
    assert_eq!(std::fs::read(&saved1_path).unwrap(), b"video-bytes-1");
    assert_eq!(std::fs::read(&saved2_path).unwrap(), b"video-bytes-2");
}

#[test]
fn fails_without_creating_dest_when_cached_copy_target_is_file() {
    let src_tmp = tempdir().unwrap();
    let bad_tmp = tempdir().unwrap();
    let cached_src = src_tmp.path().join("cached.mp4");
    std::fs::write(&cached_src, b"payload").unwrap();

    let blocking_file = bad_tmp.path().join("blocking_target");
    std::fs::write(&blocking_file, b"existing").unwrap();

    let err = copy_file_to_user_download_dir(
        &cached_src,
        &blocking_file.display().to_string(),
        "clip.mp4",
    )
    .unwrap_err();
    assert!(err.contains(&blocking_file.display().to_string()));
    assert_eq!(std::fs::read(&blocking_file).unwrap(), b"existing");
}

#[test]
fn keeps_internal_storage_cache_separate_when_user_download_dir_changes() {
    let storage_tmp = tempdir().unwrap();
    let dl_tmp = tempdir().unwrap();
    let _reset = StorageRootReset;
    set_storage_root(&storage_tmp.path().display().to_string());

    let internal_videos = ensure_media_category_dir("100001", MediaCategory::Videos);
    let internal_cache = cache_dir_for("100001");
    assert!(internal_videos.starts_with(storage_tmp.path().join("media").join("100001")));
    assert!(internal_cache.starts_with(storage_tmp.path().join("cache").join("100001")));

    let cached_video = internal_videos.join("zlite_video_abc.mp4");
    std::fs::write(&cached_video, b"cached-stream").unwrap();

    let dl_dir = dl_tmp.path().join("my_downloads");
    let (_, saved_path) =
        copy_file_to_user_download_dir(&cached_video, &dl_dir.display().to_string(), "holiday.mp4")
            .unwrap();

    let saved = Path::new(&saved_path);
    assert_eq!(saved.parent(), Some(dl_dir.as_path()));
    assert!(!saved.starts_with(storage_tmp.path()));
    assert!(!internal_videos.join("holiday.mp4").exists());
}

#[test]
fn formats_explorer_select_arg_when_path_has_spaces_slashes_or_verbatim_prefix() {
    assert_eq!(
        windows_explorer_select_arg(r"D:\Zalo Data\Zalo File\ghi_chú_16h04_27_08 (2).txt")
            .as_deref(),
        Some(r#"/select,"D:\Zalo Data\Zalo File\ghi_chú_16h04_27_08 (2).txt""#)
    );
    assert_eq!(
        windows_explorer_select_arg("D:/Zalo Data/Zalo File/report.pdf").as_deref(),
        Some(r#"/select,"D:\Zalo Data\Zalo File\report.pdf""#)
    );
    assert_eq!(
        windows_explorer_select_arg(r"\\?\D:\Zalo Data\file.txt").as_deref(),
        Some(r#"/select,"D:\Zalo Data\file.txt""#)
    );
}

#[test]
fn rejects_explorer_select_arg_when_path_empty_or_contains_quote() {
    assert_eq!(windows_explorer_select_arg("   "), None);
    assert_eq!(windows_explorer_select_arg(r#"D:\bad"path\a.txt"#), None);
}
