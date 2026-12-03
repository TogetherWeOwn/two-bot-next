#![cfg(test)]
use super::*;

#[test]
fn native_abi_handles_welcome_and_encryption_failures() {
    fixture::use_fixture().unwrap();
    let mut session = Session::new(5, 7, 9).unwrap();
    // Recognition is a set: repeats do not change it.
    session.recognize(6, true).unwrap();
    session.recognize(6, true).unwrap();
    assert_eq!(session.package().unwrap(), [5, 0, 1]);
    session.recognize(6, false).unwrap();
    session.recognize(6, false).unwrap();
    assert!(!session.ready());
    assert!(session.protect(&[1]).is_err());
    assert!(session.external_sender(&[]).is_err());
    session.external_sender(&[4]).unwrap();
    assert_eq!(session.package().unwrap(), [5, 1, 0]);
    // Before a group exists or proposals queue, an ignored commit (also flagged
    // through the callback) installs nothing.
    assert!(!session.advance(false, &[3]).unwrap());
    assert!(!session.ready());
    assert!(session.proposals(&[0]).unwrap().is_empty());
    assert_eq!(session.proposals(&[1]).unwrap(), [5, 1, 0]);
    assert!(session.advance(false, &[2]).is_err());
    // A failed commit keeps the proposals queued, so a stray commit still fails.
    assert!(session.advance(false, &[3]).is_err());
    session.welcome(&[1]).unwrap();
    assert!(session.ready());
    assert!(session.protect(&[0]).is_err());
    assert_eq!(session.protect(&[1, 2, 3]).unwrap(), [1, 2, 3, 9]);
    assert_eq!(session.proposals(&[1]).unwrap(), [5, 1, 0]);
    assert!(session.advance(false, &[1]).unwrap());
    // Once the group exists, libdave fails a commit it cannot apply.
    assert!(session.advance(false, &[3]).is_err());
}
