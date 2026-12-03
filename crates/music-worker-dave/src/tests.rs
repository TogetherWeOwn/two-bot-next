#![cfg(test)]
use std::{env, fs, os::unix::fs::DirBuilderExt, process::Command, time::SystemTime};

use super::*;

#[test]
fn native_abi_handles_welcome_and_encryption_failures() {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let dir = env::temp_dir().join(format!("music-worker-dave-{}-{now}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let path = dir.join("libdave.so");
    assert!(Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&path)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/dave.c"
        ))
        .status()
        .unwrap()
        .success());
    // SAFETY: this test built the trusted fixture using the expected ABI.
    let api = unsafe { Api::bind(libloading::Library::new(&path).unwrap()) }.unwrap();
    fs::remove_dir_all(dir).unwrap();
    // SAFETY: the fixture invokes this exact callback signature synchronously.
    unsafe { (api.log_sink)(discard_log) };
    let mut session = Session::with_api(Box::leak(Box::new(api)), 5, 7, 9).unwrap();
    session.recognize(6, true).unwrap();
    session.recognize(6, false).unwrap();
    assert!(!session.ready());
    assert!(session.protect(&[1]).is_err());
    assert!(session.external_sender(&[]).is_err());
    session.external_sender(&[4]).unwrap();
    assert_eq!(session.package().unwrap(), [5]);
    assert!(session.proposals(&[0]).unwrap().is_empty());
    assert_eq!(session.proposals(&[1]).unwrap(), [5]);
    assert!(session.advance(false, &[2]).is_err());
    assert!(session.advance(false, &[3]).is_err());
    session.welcome(&[1]).unwrap();
    assert!(session.ready());
    assert!(session.protect(&[0]).is_err());
    assert_eq!(session.protect(&[1, 2, 3]).unwrap(), [1, 2, 3, 9]);
    assert_eq!(session.proposals(&[1]).unwrap(), [5]);
    session.advance(false, &[1]).unwrap();
    session.advance(false, &[3]).unwrap();
}
