//! Send-only bindings to the worker image's pinned libdave C API.

use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_uint, c_void, CString},
    ptr::{self, NonNull},
    rc::Rc,
    slice,
    sync::OnceLock,
};

use libloading::Library;

#[derive(Clone, Copy, Debug)]
pub struct Error;

const LIBDAVE: &str = "/opt/dave/lib/libdave.so";
const AUDIO: c_uint = 0;
const OPUS: c_uint = 1;
type Raw = *mut c_void;
type Destroy = unsafe extern "C" fn(Raw);
type Failed = extern "C" fn(*const c_char, *const c_char, Raw);
type Log = extern "C" fn(c_uint, *const c_char, c_int, *const c_char);

macro_rules! api {
    ($($name:ident: ($signature:ty) => $symbol:literal),+ $(,)?) => {
        struct Api { _library: Library, $( $name: $signature ),+ }

        impl Api {
            /// Opens the image's pinned libdave: the only library a release build opens.
            unsafe fn load() -> Result<Self, Error> {
                // SAFETY: the pinned library has this ABI.
                unsafe { Self::bind(Library::new(LIBDAVE).map_err(|_| Error)?) }
            }

            unsafe fn bind(library: Library) -> Result<Self, Error> {
                // SAFETY: the caller supplies the pinned library or a trusted
                // test fixture with the same ABI. The library stays loaded.
                unsafe {
                    $(let $name = *library.get::<$signature>($symbol).map_err(|_| Error)?;)+
                    Ok(Self { _library: library, $($name),+ })
                }
            }
        }
    };
}

api! {
    log_sink: (unsafe extern "C" fn(Log)) => b"daveSetLogSinkCallback",
    session_new: (unsafe extern "C" fn(Raw, *const c_char, Failed, Raw) -> Raw) => b"daveSessionCreate",
    session_free: (Destroy) => b"daveSessionDestroy",
    init: (unsafe extern "C" fn(Raw, u16, u64, *const c_char)) => b"daveSessionInit",
    add: (unsafe extern "C" fn(Raw, *const c_char)) => b"daveSessionAddRecognizedUser",
    remove: (unsafe extern "C" fn(Raw, *const c_char)) => b"daveSessionRemoveRecognizedUser",
    sender: (unsafe extern "C" fn(Raw, *const u8, usize)) => b"daveSessionSetExternalSender",
    package: (unsafe extern "C" fn(Raw, *mut *mut u8, *mut usize)) => b"daveSessionGetMarshalledKeyPackage",
    proposals: (unsafe extern "C" fn(Raw, *const u8, usize, *mut *mut u8, *mut usize)) => b"daveSessionProcessProposals",
    commit: (unsafe extern "C" fn(Raw, *const u8, usize) -> Raw) => b"daveSessionProcessCommit",
    commit_failed: (unsafe extern "C" fn(Raw) -> bool) => b"daveCommitResultIsFailed",
    commit_ignored: (unsafe extern "C" fn(Raw) -> bool) => b"daveCommitResultIsIgnored",
    commit_free: (Destroy) => b"daveCommitResultDestroy",
    welcome: (unsafe extern "C" fn(Raw, *const u8, usize) -> Raw) => b"daveSessionProcessWelcome",
    welcome_free: (Destroy) => b"daveWelcomeResultDestroy",
    ratchet: (unsafe extern "C" fn(Raw, *const c_char) -> Raw) => b"daveSessionGetKeyRatchet",
    ratchet_free: (Destroy) => b"daveKeyRatchetDestroy",
    encryptor_new: (unsafe extern "C" fn() -> Raw) => b"daveEncryptorCreate",
    encryptor_free: (Destroy) => b"daveEncryptorDestroy",
    set_ratchet: (unsafe extern "C" fn(Raw, Raw)) => b"daveEncryptorSetKeyRatchet",
    set_passthrough: (unsafe extern "C" fn(Raw, bool)) => b"daveEncryptorSetPassthroughMode",
    assign: (unsafe extern "C" fn(Raw, u32, c_uint)) => b"daveEncryptorAssignSsrcToCodec",
    capacity: (unsafe extern "C" fn(Raw, c_uint, usize) -> usize) => b"daveEncryptorGetMaxCiphertextByteSize",
    encrypt: (unsafe extern "C" fn(Raw, c_uint, u32, *const u8, usize, *mut u8, usize, *mut usize) -> c_uint) => b"daveEncryptorEncrypt",
    free: (Destroy) => b"daveFree",
}

extern "C" fn discard_log(_: c_uint, _: *const c_char, _: c_int, _: *const c_char) {}

extern "C" fn mark_failed(_: *const c_char, _: *const c_char, context: Raw) {
    // SAFETY: libdave calls this synchronously on the session's thread with the
    // shared Cell the session owns. The callback never reads the diagnostic text.
    unsafe { (*context.cast::<Cell<bool>>()).set(true) };
}

struct Owned(NonNull<c_void>, Destroy);

impl Owned {
    fn new(raw: Raw, free: Destroy) -> Result<Self, Error> {
        Ok(Self(NonNull::new(raw).ok_or(Error)?, free))
    }

    fn ptr(&self) -> Raw {
        self.0.as_ptr()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the unique handle is paired with its C destructor at creation.
        unsafe { (self.1)(self.ptr()) };
    }
}

struct Output(*mut u8, usize, Destroy);

impl Output {
    fn copy(&self) -> Result<Vec<u8>, Error> {
        if self.1 == 0 {
            return Ok(Vec::new());
        }
        if self.0.is_null() || self.1 > isize::MAX as usize {
            return Err(Error);
        }
        // SAFETY: libdave allocated and initialized exactly this many bytes.
        Ok(unsafe { slice::from_raw_parts(self.0, self.1) }.to_vec())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: daveFree accepts null and otherwise frees the library's output.
        unsafe { (self.2)(self.0.cast()) };
    }
}

/// The session and its callbacks stay on their creating thread.
/// The session handle drops before its failure callback context.
pub struct Session {
    session: Owned,
    encryptor: Owned,
    failed: Rc<Cell<bool>>,
    api: &'static Api,
    user: CString,
    ssrc: u32,
    keyed: bool,
}

/// The process-wide library. The first session or fixture load decides it.
static API: OnceLock<Option<Api>> = OnceLock::new();

/// Install the discarding log sink once, before any session exists.
fn quiet(api: Api) -> Api {
    // SAFETY: the sink matches the callback ABI and outlives the library.
    unsafe { (api.log_sink)(discard_log) };
    api
}

impl Session {
    pub fn new(user: u64, channel: u64, ssrc: u32) -> Result<Self, Error> {
        let api = API
            .get_or_init(|| {
                // SAFETY: only the pinned image build installs this absolute path.
                unsafe { Api::load() }.ok().map(quiet)
            })
            .as_ref()
            .ok_or(Error)?;
        Self::with_api(api, user, channel, ssrc)
    }

    fn with_api(api: &'static Api, user: u64, channel: u64, ssrc: u32) -> Result<Self, Error> {
        let failed = Rc::new(Cell::new(false));
        let user = CString::new(user.to_string()).map_err(|_| Error)?;
        // SAFETY: the callback context is stable until session destruction. The
        // user ID is a C string and libdave copies it synchronously.
        let (session, encryptor) = unsafe {
            let session = Owned::new(
                (api.session_new)(
                    ptr::null_mut(),
                    ptr::null(),
                    mark_failed,
                    Rc::as_ptr(&failed).cast_mut().cast(),
                ),
                api.session_free,
            )?;
            (api.init)(session.ptr(), 1, channel, user.as_ptr());
            let encryptor = Owned::new((api.encryptor_new)(), api.encryptor_free)?;
            (api.assign)(encryptor.ptr(), ssrc, OPUS);
            (api.set_passthrough)(encryptor.ptr(), false);
            (session, encryptor)
        };
        let result = Self {
            session,
            encryptor,
            failed,
            api,
            user,
            ssrc,
            keyed: false,
        };
        result.check()?;
        Ok(result)
    }

    fn check(&self) -> Result<(), Error> {
        if self.failed.replace(false) {
            Err(Error)
        } else {
            Ok(())
        }
    }

    pub fn recognize(&mut self, user: u64, present: bool) -> Result<(), Error> {
        let user = CString::new(user.to_string()).map_err(|_| Error)?;
        let update = if present {
            self.api.add
        } else {
            self.api.remove
        };
        // SAFETY: the session is live and the user string lasts through the call.
        unsafe { update(self.session.ptr(), user.as_ptr()) };
        self.check()
    }

    pub fn external_sender(&mut self, contents: &[u8]) -> Result<(), Error> {
        // SAFETY: the live session reads exactly the supplied slice during the call.
        unsafe { (self.api.sender)(self.session.ptr(), contents.as_ptr(), contents.len()) };
        self.check()
    }

    pub fn package(&mut self) -> Result<Vec<u8>, Error> {
        let mut out = Output(ptr::null_mut(), 0, self.api.free);
        // SAFETY: the session is live and both output slots are writable.
        unsafe { (self.api.package)(self.session.ptr(), &mut out.0, &mut out.1) };
        self.check()?;
        let bytes = out.copy()?;
        if bytes.is_empty() {
            Err(Error)
        } else {
            Ok(bytes)
        }
    }

    pub fn proposals(&mut self, contents: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = Output(ptr::null_mut(), 0, self.api.free);
        // SAFETY: input and output slots are valid for this synchronous call.
        unsafe {
            (self.api.proposals)(
                self.session.ptr(),
                contents.as_ptr(),
                contents.len(),
                &mut out.0,
                &mut out.1,
            )
        };
        self.check()?;
        out.copy()
    }

    /// Apply a commit or welcome. `Ok(false)` means libdave ignored the
    /// commit: the installed key and any pending transition stay as they are.
    pub fn advance(&mut self, welcome: bool, contents: &[u8]) -> Result<bool, Error> {
        if welcome {
            return self.welcome(contents).map(|()| true);
        }
        let api = self.api;
        // SAFETY: the live session reads the slice synchronously. The result
        // is live until its matching destructor runs.
        unsafe {
            let commit = Owned::new(
                (api.commit)(self.session.ptr(), contents.as_ptr(), contents.len()),
                api.commit_free,
            )?;
            // libdave may report an ignored commit through the failure callback too.
            // An ignored commit, such as one in flight across a group reset, keeps
            // whatever key the session has, or none.
            let reported = self.failed.replace(false);
            if (api.commit_ignored)(commit.ptr()) {
                return Ok(false);
            }
            if reported || (api.commit_failed)(commit.ptr()) {
                return Err(Error);
            }
        }
        self.install_ratchet().map(|()| true)
    }

    pub fn welcome(&mut self, contents: &[u8]) -> Result<(), Error> {
        // SAFETY: the live session reads the slice synchronously. The result
        // handle uses the matching destructor and drops before the session.
        let _welcome = unsafe {
            Owned::new(
                (self.api.welcome)(self.session.ptr(), contents.as_ptr(), contents.len()),
                self.api.welcome_free,
            )?
        };
        self.install_ratchet()
    }

    fn install_ratchet(&mut self) -> Result<(), Error> {
        self.check()?;
        let api = self.api;
        // SAFETY: the live session reads the user string; the encryptor copies the ratchet.
        unsafe {
            let ratchet = Owned::new(
                (api.ratchet)(self.session.ptr(), self.user.as_ptr()),
                api.ratchet_free,
            )?;
            (api.set_ratchet)(self.encryptor.ptr(), ratchet.ptr());
        }
        self.check()?;
        self.keyed = true;
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.keyed
    }

    pub fn protect(&mut self, opus: &[u8]) -> Result<Vec<u8>, Error> {
        if !self.keyed || opus.is_empty() || opus.len() > 1275 {
            return Err(Error);
        }
        // SAFETY: the live encryptor reads the slice and writes only within the
        // initialized output slice and its length slot.
        unsafe {
            let handle = self.encryptor.ptr();
            let capacity = (self.api.capacity)(handle, AUDIO, opus.len());
            if capacity <= opus.len() || capacity > 2048 {
                return Err(Error);
            }
            let mut out = vec![0; capacity];
            let mut written = 0;
            if (self.api.encrypt)(
                handle,
                AUDIO,
                self.ssrc,
                opus.as_ptr(),
                opus.len(),
                out.as_mut_ptr(),
                capacity,
                &mut written,
            ) != 0
                || written <= opus.len()
                || written > capacity
            {
                return Err(Error);
            }
            out.truncate(written);
            Ok(out)
        }
    }
}

// Release builds never contain the fixture loader, even with every feature on.
#[cfg(all(any(test, feature = "fixture"), debug_assertions, target_os = "linux"))]
mod fixture;
#[cfg(all(feature = "fixture", debug_assertions, target_os = "linux"))]
pub use fixture::use_fixture;

#[cfg(all(test, debug_assertions, target_os = "linux"))]
mod tests;
