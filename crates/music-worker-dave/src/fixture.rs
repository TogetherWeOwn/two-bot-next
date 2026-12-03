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
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::SystemTime,
};

use libloading::Library;

use super::{quiet, Api, Error, API};

/// Whether the process-wide library slot holds the fixture.
static LOADED: AtomicBool = AtomicBool::new(false);
/// Serializes installs, so a concurrent caller sees the winner's result.
static INSTALL: Mutex<()> = Mutex::new(());

/// Build and load the fake library so every later [`super::Session::new`]
/// uses it. Fails if the process already chose any other library; a failed
/// build leaves the slot empty for a later attempt.
pub fn use_fixture() -> Result<(), Error> {
    let _install = INSTALL.lock().map_err(|_| Error)?;
    if !LOADED.load(Ordering::Acquire) && API.get().is_none() {
        let api = load()?;
        if API.set(Some(api)).is_ok() {
            LOADED.store(true, Ordering::Release);
        }
    }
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
    // Others may not rename entries in the temp parent: unless it is sticky (as
    // /tmp is), only this process's user and own group may write to it, so the
    // directory created below stays this process's.
    let parent = env::temp_dir();
    let (temp, me) = (fs::metadata(&parent), fs::metadata("/proc/self"));
    let (temp, me) = (temp.map_err(|_| Error)?, me.map_err(|_| Error)?);
    let shared = temp.mode() & 0o002 != 0 || (temp.mode() & 0o020 != 0 && temp.gid() != me.gid());
    if temp.mode() & 0o1000 == 0 && (shared || ![0, me.uid()].contains(&temp.uid())) {
        return Err(Error);
    }
    let dir = parent.join(format!("music-worker-dave-{}-{now}", process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|_| Error)?;
    let created = fs::symlink_metadata(&dir).map_err(|_| Error)?;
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
        // The descriptor must be this process's regular file at that very entry,
        // not a symlink's target, in the directory created above rather than a
        // swapped one, before anything changes its mode.
        let owner = fs::metadata("/proc/self").map_err(|_| Error)?.uid();
        let parent = fs::symlink_metadata(&dir).map_err(|_| Error)?;
        let entry = fs::symlink_metadata(&path).map_err(|_| Error)?;
        let opened = file.metadata().map_err(|_| Error)?;
        let same = |a: &fs::Metadata, b: &fs::Metadata| (a.dev(), a.ino()) == (b.dev(), b.ino());
        if !parent.is_dir()
            || !same(&parent, &created)
            || !entry.is_file()
            || !same(&entry, &opened)
            || opened.uid() != owner
        {
            return Err(Error);
        }
        file.set_permissions(fs::Permissions::from_mode(0o500))
            .map_err(|_| Error)?;
        if file.metadata().map_err(|_| Error)?.mode() & 0o022 != 0 {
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
