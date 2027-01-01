//! Upgrading a runtime must leave every overlapping pathname continuously usable.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use wright::database::{InstalledDb, SessionContext};
use wright::package::archive;
use wright::plan::manifest::PlanManifest;
use wright::transaction;

const LOADER: &str = "ld-linux-x86-64.so.2";
const LIBRARY: &str = "libc.so.6";
const ALIAS: &str = "runtime-link";

fn runtime_archive(archives: &Path, release: u32, target: &str) -> PathBuf {
    let manifest = PlanManifest::parse(&format!(
        r#"
name = "test-runtime"
version = "1.0.0"
release = {release}
description = "Synthetic runtime"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
script = "true"
"#
    ))
    .unwrap();
    let stage = tempfile::tempdir().unwrap();
    let lib = stage.path().join("usr/lib");
    fs::create_dir_all(&lib).unwrap();
    fs::write(lib.join(LOADER), format!("loader-{release}")).unwrap();
    fs::set_permissions(lib.join(LOADER), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(lib.join(LIBRARY), format!("library-{release}")).unwrap();
    symlink(target, lib.join(ALIAS)).unwrap();
    archive::create_package(stage.path(), &manifest, archives, None).unwrap()
}

fn watch_directory(dir: &Path) -> File {
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: inotify_init1 returns a fresh owned descriptor on success.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(
        fd >= 0,
        "inotify_init1: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: File takes sole ownership of the valid descriptor above.
    let watch = unsafe { File::from_raw_fd(fd) };
    let events = libc::IN_MOVED_FROM | libc::IN_DELETE | libc::IN_MOVED_TO;
    // SAFETY: watch owns the live fd and path is a valid C string.
    let wd = unsafe { libc::inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), events) };
    assert!(
        wd >= 0,
        "inotify_add_watch: {}",
        std::io::Error::last_os_error()
    );
    watch
}

// The kernel queues directory events synchronously, even for gaps too short
// for a concurrent reader to observe. An atomic rename over an existing name
// emits MOVED_TO for that name, never a prior DELETE or MOVED_FROM.
fn assert_continuous_replacement(mut watch: File) {
    let mut buffer = [0u8; 4096];
    let mut replaced = std::collections::HashSet::new();
    loop {
        let count = match watch.read(&mut buffer) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            other => other.unwrap(),
        };
        assert_ne!(count, 0);
        let mut bytes = &buffer[..count];
        while !bytes.is_empty() {
            let (header, rest) = bytes.split_at(size_of::<libc::inotify_event>());
            // SAFETY: a complete kernel event header is present, possibly unaligned.
            let event = unsafe {
                header
                    .as_ptr()
                    .cast::<libc::inotify_event>()
                    .read_unaligned()
            };
            assert_eq!(event.mask & (libc::IN_Q_OVERFLOW | libc::IN_IGNORED), 0);
            let (name, next) = rest.split_at(event.len as usize);
            bytes = next;
            let name = name.split(|&b| b == 0).next().unwrap();
            for live in [LOADER, LIBRARY, ALIAS] {
                if name == live.as_bytes() {
                    assert_eq!(
                        event.mask,
                        libc::IN_MOVED_TO,
                        "{live} disappeared during upgrade"
                    );
                    replaced.insert(live);
                }
            }
        }
    }
    assert_eq!(replaced.len(), 3);
}

#[tokio::test]
async fn upgrade_replaces_live_files_and_symlink_without_a_gap() {
    let root = tempfile::tempdir().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let archives = tempfile::tempdir().unwrap();
    let old = runtime_archive(archives.path(), 1, LOADER);
    let new = runtime_archive(archives.path(), 2, LIBRARY);
    let db = InstalledDb::open_in_memory().await.unwrap();
    let session = SessionContext {
        id: "live".into(),
        command: "test".into(),
    };
    transaction::install_package(
        &db,
        &old,
        root.path(),
        false,
        session.clone(),
        ledger.path(),
    )
    .await
    .unwrap();

    let lib = root.path().join("usr/lib");
    let mut running = File::open(lib.join(ALIAS)).unwrap();
    let watch = watch_directory(&lib);
    transaction::upgrade_package(&db, &new, root.path(), false, false, session, ledger.path())
        .await
        .unwrap();
    assert_continuous_replacement(watch);

    let mut previous = String::new();
    running.read_to_string(&mut previous).unwrap();
    assert_eq!(
        previous, "loader-1",
        "old descriptors must retain old bytes"
    );
    assert_eq!(fs::read_to_string(lib.join(LOADER)).unwrap(), "loader-2");
    assert_eq!(fs::read_link(lib.join(ALIAS)).unwrap(), Path::new(LIBRARY));
    assert_eq!(fs::read_to_string(lib.join(ALIAS)).unwrap(), "library-2");
}
