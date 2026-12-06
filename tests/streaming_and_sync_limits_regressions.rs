use std::io::Write;
use std::path::PathBuf;

use flate2::write::{GzEncoder, ZlibEncoder};
use flate2::Compression;
use zalo_rust::chat::{md5_hex_file, read_file_chunk};
use zalo_rust::history_sync::{decompress_sync_payload, try_decompress_sync_payload_with_limit};
use zalo_rust::storage_manager::create_unique_file_atomic;

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ctdozlite_issue229_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn streaming_upload_md5_and_chunk_reader_match_full_file() {
    let dir = temp_test_dir("upload_chunks");
    let path = dir.join("multi_chunk.bin");
    let total_len = 2 * 1_048_576 + 123_456;
    let expected: Vec<u8> = (0..total_len).map(|i| ((i * 31) % 256) as u8).collect();
    std::fs::write(&path, &expected).unwrap();

    let streamed_md5 = md5_hex_file(&path).unwrap();
    let expected_md5 = {
        use md5::{Digest, Md5};
        let digest = Md5::digest(&expected);
        digest.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    assert_eq!(streamed_md5, expected_md5);

    let mut file = std::fs::File::open(&path).unwrap();
    let mut chunk_buf = Vec::new();
    let mut reconstructed = Vec::with_capacity(total_len);
    let mut chunk_sizes = Vec::new();
    loop {
        let n = read_file_chunk(&mut file, &mut chunk_buf, 1_048_576).unwrap();
        if n == 0 {
            break;
        }
        chunk_sizes.push(n);
        reconstructed.extend_from_slice(&chunk_buf);
    }

    assert_eq!(chunk_sizes, vec![1_048_576, 1_048_576, 123_456]);
    assert_eq!(reconstructed, expected);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_unique_file_atomic_handles_collisions_without_overwriting() {
    let dir = temp_test_dir("unique_atomic");
    let (mut f1, n1, p1) = create_unique_file_atomic(&dir, "archive.zip").unwrap();
    f1.write_all(b"first").unwrap();
    drop(f1);

    let (mut f2, n2, p2) = create_unique_file_atomic(&dir, "archive.zip").unwrap();
    f2.write_all(b"second").unwrap();
    drop(f2);

    assert_eq!(n1, "archive.zip");
    assert_eq!(n2, "archive (1).zip");
    assert_eq!(std::fs::read(&p1).unwrap(), b"first");
    assert_eq!(std::fs::read(&p2).unwrap(), b"second");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn decompress_sync_payload_accepts_valid_zstd_gzip_zlib_and_raw() {
    let raw = b"hello sync v2 payload repeated repeated repeated".repeat(128);

    let zstd_bytes = zstd::encode_all(std::io::Cursor::new(&raw), 3).unwrap();
    assert_eq!(
        try_decompress_sync_payload_with_limit(&zstd_bytes, raw.len()).unwrap(),
        raw
    );

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&raw).unwrap();
    let gz_bytes = gz.finish().unwrap();
    assert_eq!(
        try_decompress_sync_payload_with_limit(&gz_bytes, raw.len()).unwrap(),
        raw
    );

    let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
    zl.write_all(&raw).unwrap();
    let zl_bytes = zl.finish().unwrap();
    assert_eq!(
        try_decompress_sync_payload_with_limit(&zl_bytes, raw.len()).unwrap(),
        raw
    );

    let plain = b"\x0a\x05hello";
    assert_eq!(decompress_sync_payload(plain), plain);
}

#[test]
fn decompress_sync_payload_rejects_zstd_gzip_and_zlib_bombs_over_limit() {
    let bomb_raw = vec![0u8; 2 * 1024 * 1024];
    let limit = 64 * 1024;

    let zstd_bomb = zstd::encode_all(std::io::Cursor::new(&bomb_raw), 3).unwrap();
    assert!(zstd_bomb.len() < 4096);
    assert!(try_decompress_sync_payload_with_limit(&zstd_bomb, limit).is_err());

    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(&bomb_raw).unwrap();
    let gz_bomb = gz.finish().unwrap();
    assert!(gz_bomb.len() < 8192);
    assert!(try_decompress_sync_payload_with_limit(&gz_bomb, limit).is_err());

    let mut zl = ZlibEncoder::new(Vec::new(), Compression::best());
    zl.write_all(&bomb_raw).unwrap();
    let zl_bomb = zl.finish().unwrap();
    assert!(zl_bomb.len() < 8192);
    assert!(try_decompress_sync_payload_with_limit(&zl_bomb, limit).is_err());
}
