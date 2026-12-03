//! Test support: the fake libdave C ABI in `tests/fixtures/dave.c`.
#![cfg(debug_assertions)]

use std::{
    env, fs,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    process,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};

use libloading::Library;

use super::{quiet, Api, Error, API};

/// Whether the process-wide library slot holds the fixture.
static LOADED: AtomicBool = AtomicBool::new(false);

/// Build and load the fake library so every later [`super::Session::new`]
/// uses it. Fails if the process already chose any other library.
pub fn use_fixture() -> Result<(), Error> {
    API.get_or_init(|| {
        let api = load().ok();
        LOADED.store(api.is_some(), Ordering::Release);
        api
    });
    if LOADED.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(Error)
    }
}

fn load() -> Result<Api, Error> {
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .map_err(|_| Error)?
        .as_nanos();
    let dir = env::temp_dir().join(format!("music-worker-dave-{}-{now}", process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|_| Error)?;
    let path = dir.join("libdave.so");
    let built = Command::new("cc")
        .env("TMPDIR", &dir)
        .args(["-shared", "-fPIC", "-o"])
        .arg(&path)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dave.c"
        ))
        .status()
        .is_ok_and(|status| status.success());
    // Load through a descriptor to the file this process built and only it can
    // write, so a renamed or swapped directory cannot change what loads.
    let api = built.then(|| {
        let file = fs::File::open(&path).map_err(|_| Error)?;
        file.set_permissions(fs::Permissions::from_mode(0o500))
            .map_err(|_| Error)?;
        let built = file.metadata().map_err(|_| Error)?;
        let owner = fs::metadata("/proc/self").map_err(|_| Error)?.uid();
        if built.uid() != owner || built.mode() & 0o022 != 0 {
            return Err(Error);
        }
        let pinned = format!("/proc/self/fd/{}", file.as_raw_fd());
        // SAFETY: the descriptor holds the trusted fixture just built with the expected ABI.
        unsafe { Library::new(pinned) }
            .map_err(|_| Error)
            .and_then(|library| unsafe { Api::bind(library) })
    });
    let _ = fs::remove_dir_all(&dir);
    api.ok_or(Error)?.map(quiet)
}
