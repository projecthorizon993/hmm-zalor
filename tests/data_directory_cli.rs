//! Process-level storage checks without touching a real session or HOME.
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ctdozlite-cli-test-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap();
        let canon = path.canonicalize().unwrap();
        #[cfg(windows)]
        let canon = PathBuf::from(
            canon
                .to_str()
                .unwrap_or_default()
                .strip_prefix(r"\\?\")
                .unwrap_or(canon.to_str().unwrap_or_default()),
        );
        Self(canon)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};
    use std::path::Path;
    use std::process::Output;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    struct Storage {
        fixture: Fixture,
        local: PathBuf,
    }

    impl Storage {
        fn new() -> Self {
            let fixture = Fixture::new();
            let local = fixture.0.join("local");
            Self { fixture, local }
        }

        fn config(&self) -> PathBuf {
            self.local.join("ctdozlite").join("storage.json")
        }

        fn fallback(&self) -> PathBuf {
            self.local.join("Programs").join("ctdozlite")
        }

        fn write_config(&self, data: &[u8]) {
            let config = self.config();
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(config, data).unwrap();
        }

        fn settings(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.config()).unwrap()).unwrap()
        }

        fn run(&self, cwd: &Path, args: &[&str]) -> Output {
            Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
                .env("LOCALAPPDATA", &self.local)
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap()
        }

        fn succeeds(&self, cwd: &Path, args: &[&str]) -> PathBuf {
            let result = self.run(cwd, args);
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            PathBuf::from(String::from_utf8(result.stdout).unwrap().trim())
        }

        fn installed_dir(&self) -> PathBuf {
            let old = self.fixture.0.join("old");
            fs::create_dir_all(&old).unwrap();
            old
        }
    }

    fn deny_file_creation(dir: &Path) {
        let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let result = Command::new(system_root.join("System32").join("icacls.exe"))
            .arg(dir)
            .args(["/deny", "*S-1-1-0:(WD)"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "icacls: {} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn unusable_default_profile_selects_fallback() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        fs::create_dir_all(old.join("profiles")).unwrap();
        fs::write(old.join("profiles").join("test"), b"path collision").unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":false}"#);

        assert_eq!(
            storage.succeeds(&old, &["--profile", "test", "--print-data-dir"]),
            storage.fallback().join("profiles").join("test")
        );
        assert!(old.join("profiles").join("test").is_file());
    }

    #[test]
    fn saved_directory_is_used_for_a_profile_after_cwd_changes() {
        let storage = Storage::new();
        let root = &storage.fixture.0;
        let other = storage.installed_dir();
        storage.succeeds(root, &["--set-data-dir", "saved"]);
        assert_eq!(
            storage.succeeds(&other, &["--profile", "test", "--print-data-dir"]),
            root.join("saved").join("profiles").join("test")
        );
    }

    #[test]
    fn one_run_override_does_not_change_saved_directory() {
        let storage = Storage::new();
        let root = &storage.fixture.0;
        storage.succeeds(root, &["--set-data-dir", "saved"]);
        assert_eq!(
            storage.succeeds(root, &["--data-dir", "override", "--print-data-dir"]),
            root.join("override")
        );
        assert_eq!(
            storage.succeeds(root, &["--print-data-dir"]),
            root.join("saved")
        );
    }

    #[test]
    fn reset_restores_the_working_directory_default() {
        let storage = Storage::new();
        let root = &storage.fixture.0;
        storage.succeeds(root, &["--set-data-dir", "saved"]);
        storage.succeeds(root, &["--reset-data-dir"]);
        assert_eq!(storage.succeeds(root, &["--print-data-dir"]), *root);
    }

    #[test]
    fn reset_recovers_malformed_json() {
        let storage = Storage::new();
        let root = &storage.fixture.0;
        storage.write_config(b"{ broken");
        storage.succeeds(root, &["--reset-data-dir"]);
        assert_eq!(storage.succeeds(root, &["--print-data-dir"]), *root);
    }

    #[test]
    fn reset_preserves_readable_copy_preference_for_a_relative_path() {
        let storage = Storage::new();
        storage.write_config(br#"{"directory":"relative","remember_copy":true}"#);
        storage.succeeds(&storage.fixture.0, &["--reset-data-dir"]);
        assert!(storage.settings()["directory"].is_null());
        assert_eq!(storage.settings()["remember_copy"], true);
    }

    #[test]
    fn set_replaces_an_invalid_directory_field() {
        let storage = Storage::new();
        let root = &storage.fixture.0;
        storage.write_config(br#"{"directory":17,"remember_copy":false}"#);
        storage.succeeds(root, &["--set-data-dir", "fixed"]);
        assert_eq!(
            storage.succeeds(root, &["--print-data-dir"]),
            root.join("fixed")
        );
        assert_eq!(storage.settings()["remember_copy"], false);
    }

    #[test]
    fn reset_surfaces_settings_read_errors() {
        let storage = Storage::new();
        fs::create_dir_all(storage.config()).unwrap();
        assert!(!storage
            .run(&storage.fixture.0, &["--reset-data-dir"])
            .status
            .success());
        assert!(storage.config().is_dir());
    }

    #[test]
    fn writable_default_is_rejected_while_a_migration_holds_the_lock() {
        let storage = Storage::new();
        fs::create_dir_all(storage.fallback()).unwrap();
        fs::create_dir_all(storage.config().parent().unwrap()).unwrap();
        let guard = File::create(storage.config().with_extension("lock")).unwrap();
        guard.try_lock().unwrap();

        let output = storage.run(&storage.fallback(), &["--print-data-dir"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Không khóa được"));
    }

    #[test]
    fn empty_installation_saves_fallback_without_prompting() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        deny_file_creation(&old);
        assert_eq!(
            storage.succeeds(&old, &["--print-data-dir"]),
            storage.fallback()
        );
        assert!(storage.config().is_file());
    }

    #[test]
    fn remembered_fresh_choice_skips_the_prompt() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        fs::write(old.join("session.json"), b"fixture").unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":false}"#);
        deny_file_creation(&old);

        assert_eq!(
            storage.succeeds(&old, &["--print-data-dir"]),
            storage.fallback()
        );
        assert!(old.join("session.json").is_file());
        assert!(!storage.fallback().join("session.json").exists());
    }

    #[test]
    fn cli_does_not_prompt_or_save_when_a_choice_is_required() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        fs::write(old.join("session.json"), b"fixture").unwrap();
        deny_file_creation(&old);

        let result = storage.run(&old, &["--print-data-dir"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Cần chọn cách xử lý"));
        assert!(!storage.config().exists());
    }

    #[test]
    fn automatic_copy_preserves_originals_profiles_and_installer_files_on_long_paths() {
        let mut storage = Storage::new();
        // Keep the selected profile short enough for SetCurrentDirectoryW, while the
        // staging component and database filename take publication beyond MAX_PATH.
        let fallback_len = storage.fallback().as_os_str().encode_wide().count();
        let component_len = 238_usize
            .checked_sub(fallback_len + 1)
            .expect("Windows temporary directory must leave room for the fixture");
        storage.local.push("x".repeat(component_len));
        let old = storage.installed_dir();
        let profile = Path::new("profiles").join("example");
        fs::create_dir_all(old.join(&profile)).unwrap();
        fs::write(old.join(&profile).join("session.json"), b"profile").unwrap();
        fs::write(old.join("zalo_history.db-wal"), b"fixture").unwrap();
        fs::create_dir_all(storage.fallback()).unwrap();
        fs::write(storage.fallback().join("ctdozlite.exe"), b"installer").unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":true}"#);
        deny_file_creation(&old.join(&profile));

        let selected = storage.succeeds(&old, &["--profile", "example", "--print-data-dir"]);
        assert_eq!(selected, storage.fallback().join(&profile));
        assert_eq!(fs::read(selected.join("session.json")).unwrap(), b"profile");
        assert_eq!(
            fs::read(storage.fallback().join("zalo_history.db-wal")).unwrap(),
            b"fixture"
        );
        assert!(old.join("zalo_history.db-wal").is_file());
        assert_eq!(
            fs::read(storage.fallback().join("ctdozlite.exe")).unwrap(),
            b"installer"
        );
    }

    #[test]
    fn automatic_copy_rejects_a_preexisting_sqlite_journal() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        fs::write(old.join("zalo_history.db"), b"source").unwrap();
        fs::create_dir_all(storage.fallback()).unwrap();
        let journal = storage.fallback().join("ZALO_HISTORY.DB-JOURNAL");
        fs::write(&journal, b"unrelated").unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":true}"#);
        deny_file_creation(&old);

        let result = storage.run(&old, &["--print-data-dir"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Thư mục mới đã có dữ liệu"));
        assert_eq!(fs::read(journal).unwrap(), b"unrelated");
        assert!(!storage.fallback().join("zalo_history.db").exists());
        assert!(storage.settings()["directory"].is_null());
    }

    #[test]
    fn failed_copy_leaves_no_published_files() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        let database = old.join("zalo_history.db");
        fs::write(&database, b"fixture").unwrap();
        fs::write(old.join("session.json"), b"fixture").unwrap();
        let _guard = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&database)
            .unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":true}"#);
        deny_file_creation(&old);

        assert!(!storage.run(&old, &["--print-data-dir"]).status.success());
        assert_eq!(fs::read_dir(storage.fallback()).unwrap().count(), 0);
        assert!(storage.settings()["directory"].is_null());
    }

    #[test]
    fn failed_settings_commit_rolls_back_published_files() {
        let storage = Storage::new();
        let old = storage.installed_dir();
        fs::write(old.join("session.json"), b"fixture").unwrap();
        fs::write(old.join("theme.json"), b"fixture").unwrap();
        storage.write_config(br#"{"directory":null,"remember_copy":true}"#);
        let guard = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(storage.config())
            .unwrap();
        deny_file_creation(&old);

        let result = storage.run(&old, &["--print-data-dir"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Cannot replace session"));
        assert_eq!(fs::read_dir(storage.fallback()).unwrap().count(), 0);
        drop(guard);
        assert!(storage.settings()["directory"].is_null());
        assert_eq!(
            storage.succeeds(&old, &["--print-data-dir"]),
            storage.fallback()
        );
    }
}

#[test]
fn explicit_storage_is_stable_and_invalid_directory_fails_before_network() {
    let fixture = Fixture::new();
    let data = fixture.0.join("explicit-data");
    let result = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
        .args([
            "--data-dir",
            data.to_str().unwrap(),
            "--print-data-dir",
            "--logout",
        ])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        data.to_str().unwrap()
    );
    std::fs::write(data.join("keep.fixture"), b"retained fixture").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
        .args([
            "--data-dir",
            data.to_str().unwrap(),
            "--print-data-dir",
            "--logout",
        ])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        std::fs::read(data.join("keep.fixture")).unwrap(),
        b"retained fixture"
    );
    let bad = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
        .args([
            "--data-dir",
            data.join("keep.fixture").to_str().unwrap(),
            "--print-data-dir",
            "--logout",
        ])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(bad.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("thư mục dữ liệu"));
    assert_eq!(
        std::fs::read(data.join("keep.fixture")).unwrap(),
        b"retained fixture"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn finder_bundle_with_root_cwd_selects_private_application_support() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let bundle = fixture.0.join("Fixture.app/Contents/MacOS");
    std::fs::create_dir_all(&bundle).unwrap();
    let executable = bundle.join("ctdozlite");
    std::fs::copy(env!("CARGO_BIN_EXE_ctdozlite"), &executable).unwrap();
    let home = fixture.0.join("home");
    std::fs::create_dir(&home).unwrap();
    let expected = home.join("Library/Application Support/ctdozlite");
    for _ in 0..2 {
        let result = Command::new(&executable)
            .args(["--print-data-dir", "--logout"])
            .env("HOME", &home)
            .current_dir("/")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            expected.to_str().unwrap()
        );
        assert_eq!(
            std::fs::metadata(&expected).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(expected.join("session.fixture"), b"retained fixture").unwrap();
    }
    assert_eq!(
        std::fs::read(expected.join("session.fixture")).unwrap(),
        b"retained fixture"
    );
    assert!(!std::fs::read_dir(&expected).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .contains("storage-probe")));
}

#[test]
fn default_cli_storage_and_version_does_not_prepare_storage() {
    eprintln!(
        "CARGO_BIN_EXE_ctdozlite={}",
        env!("CARGO_BIN_EXE_ctdozlite")
    );
    let fixture = Fixture::new();
    // Never let a test resolve (or migrate into) the developer's real HOME.
    let fake_home = Fixture::new();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctdozlite"));
    command
        .args(["--print-data-dir", "--logout"])
        .current_dir(&fixture.0);
    #[cfg(target_os = "linux")]
    command
        .env("HOME", &fake_home.0)
        .env("XDG_DATA_HOME", fake_home.0.join("xdg"));
    #[cfg(windows)]
    command.env("LOCALAPPDATA", &fake_home.0);
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout_path = std::path::PathBuf::from(String::from_utf8_lossy(&result.stdout).trim());
    #[cfg(target_os = "macos")]
    let expected = {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .expect("HOME environment variable required on macOS");
        home.join("Library/Application Support/ctdozlite")
    };
    #[cfg(target_os = "linux")]
    let expected = fake_home.0.join("xdg/ctdozlite");
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let expected = fixture.0.clone();

    assert_eq!(
        stdout_path.canonicalize().unwrap_or(stdout_path),
        expected.canonicalize().unwrap_or_else(|_| expected.clone())
    );
    let data = fixture.0.join("not-created");
    let result = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
        .args(["--version", "--data-dir", data.to_str().unwrap()])
        .env_remove("HOME")
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        format!("ctdozlite v{}", env!("CARGO_PKG_VERSION"))
    );
    assert!(!data.exists());
    assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 0);
}

#[test]
fn malformed_storage_options_fail_before_startup() {
    let fixture = Fixture::new();
    for args in [
        vec!["--data-dir"],
        vec!["--data-dir="],
        vec!["--data-dir=a", "--data-dir=b"],
        vec!["--data-dir", "--logout"],
        vec!["--data-dir", "-d"],
        vec!["--data-dir", "-v"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
            .args(&args)
            .arg("--logout")
            .env_remove("HOME")
            .current_dir(&fixture.0)
            .output()
            .unwrap();
        assert!(!result.status.success(), "accepted {args:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("--data-dir"));
    }
    assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 0);
}

#[test]
#[cfg(target_os = "macos")]
fn bundled_version_does_not_create_application_support_or_require_home() {
    let fixture = Fixture::new();
    let bundle = fixture.0.join("Fixture.app/Contents/MacOS");
    std::fs::create_dir_all(&bundle).unwrap();
    let executable = bundle.join("ctdozlite");
    std::fs::copy(env!("CARGO_BIN_EXE_ctdozlite"), &executable).unwrap();
    let home = fixture.0.join("home-not-created");
    let result = Command::new(&executable)
        .arg("--version")
        .env("HOME", &home)
        .current_dir("/")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(!home.exists(), "--version created Application Support");
    let result = Command::new(&executable)
        .arg("--version")
        .env_remove("HOME")
        .current_dir("/")
        .output()
        .unwrap();
    assert!(result.status.success());
}

#[test]
fn relative_storage_is_private_and_unrelated_cwd_state_is_untouched() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("session.json"), b"existing fixture").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ctdozlite"))
        .args(["--data-dir=relative-data", "--print-data-dir", "--logout"])
        .env_remove("HOME")
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        fixture.0.join("relative-data").to_str().unwrap()
    );
    assert_eq!(
        std::fs::read(fixture.0.join("session.json")).unwrap(),
        b"existing fixture"
    );
    assert_eq!(
        std::fs::read_dir(fixture.0.join("relative-data"))
            .unwrap()
            .count(),
        0
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(fixture.0.join("relative-data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}
