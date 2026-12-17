//! Named-pipe transport for Windows endpoints (`\\.\pipe\` namespace): byte-mode duplex instances,
//! local-only, clients waiting while every instance is busy (Node's `net` on Windows); implements
//! the shared [`TransportListener`] / [`TransportStream`] / [`BlockingTransportStream`] contracts.
//! Endpoint naming lives in `pa-daemon::platform`.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::runtime::Runtime;
use tokio::sync::Mutex as AsyncMutex;

use super::transport::BlockingTransportStream;

/// `winerror.h` `ERROR_PIPE_BUSY`: the pipe name exists but no instance is
/// listening (pinned constant, no windows-sys dependency).
const ERROR_PIPE_BUSY: i32 = 231;
/// Busy-pipe poll interval; Node's clients wait the same way.
const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Overall cap on busy-pipe waiting, so a wedged server surfaces as an
/// error instead of hanging the caller.
const BUSY_RETRY_DEADLINE: Duration = Duration::from_secs(10);

/// A listening named-pipe endpoint. One instance waits for the next client at all times; `accept`
/// connects that instance and has already created its replacement, so the pipe name stays
/// connectable - the named-pipe equivalent of a backlog.
pub(crate) struct NamedPipeListener {
    name: String,
    security: PipeSecurity,
    /// The instance currently listening for the next client.
    pending: AsyncMutex<Option<NamedPipeServer>>,
}

impl NamedPipeListener {
    /// Create the first pipe instance at `name`. `first_pipe_instance`
    /// fails when another process owns the name (a live Unix socket blocking
    /// `bind`); a stale pipe cannot exist - instances die with their process.
    pub(crate) fn bind(name: &str) -> io::Result<Self> {
        let security = PipeSecurity::current_user()?;
        let first = security.create(ServerOptions::new().first_pipe_instance(true), name)?;
        Ok(Self {
            name: name.to_string(),
            security,
            pending: AsyncMutex::new(Some(first)),
        })
    }

    /// Hand the next client a connected server instance. The next instance is created before
    /// waiting, so a creation failure surfaces first; two instances listen while this call waits,
    /// keeping clients off the busy path.
    pub(crate) async fn accept(&self) -> io::Result<NamedPipeServer> {
        let mut pending = self.pending.lock().await;
        let next = self
            .security
            .create(&mut ServerOptions::new(), &self.name)?;
        let server = pending
            .replace(next)
            .expect("a listening instance is always kept ready");
        server.connect().await?;
        Ok(server)
    }
}

/// The security of every pipe instance: owned by the user that started the daemon, with full access
/// for that user, `SYSTEM`, and Administrators, protected from inheritance. Without the DACL
/// Windows applies its default pipe DACL, which grants Everyone and Anonymous Logon read access.
/// Without the explicit owner an elevated daemon's pipe is owned by Administrators (its token's
/// default owner), and clients verify the owner on connect.
struct PipeSecurity {
    /// NUL-terminated UTF-16 SDDL, turned into a security descriptor per instance so no raw
    /// pointer outlives the synchronous `CreateNamedPipeW` call.
    sddl: Vec<u16>,
}

impl PipeSecurity {
    fn current_user() -> io::Result<Self> {
        let sid = winapi::current_user_sid()?;
        Ok(Self {
            sddl: winapi::wide(&format!(
                "O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)"
            )),
        })
    }

    fn create(&self, options: &mut ServerOptions, name: &str) -> io::Result<NamedPipeServer> {
        let descriptor = winapi::SecurityDescriptor::from_sddl(&self.sddl)?;
        let mut attributes = descriptor.attributes();
        // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES whose descriptor lives in
        // `descriptor`; both outlive this synchronous call, and CreateNamedPipeW copies the DACL.
        unsafe {
            options
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    std::ptr::from_mut(&mut attributes).cast(),
                )
        }
    }
}

/// The token and security-descriptor surface of advapi32/kernel32, as a hand-declared extern wall
/// (repo policy: pinned constants and externs, no windows-sys dependency).
mod winapi {
    // The Win32 header names stay verbatim: the pinned-constants wall mirrors them.
    #![allow(non_snake_case)]

    use std::ffi::c_void;
    use std::io;
    use std::ptr::null_mut;

    /// `winnt.h` `TOKEN_QUERY`.
    const TOKEN_QUERY: u32 = 0x0008;
    /// `winnt.h` `TOKEN_INFORMATION_CLASS::TokenUser`.
    const TOKEN_USER_CLASS: i32 = 1;
    /// `sddl.h` `SDDL_REVISION_1`.
    const SDDL_REVISION_1: u32 = 1;
    /// `winerror.h` `ERROR_INSUFFICIENT_BUFFER`.
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    /// `accctrl.h` `SE_OBJECT_TYPE::SE_KERNEL_OBJECT`.
    const SE_KERNEL_OBJECT: i32 = 6;
    /// `winnt.h` `OWNER_SECURITY_INFORMATION`.
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;

    pub(super) type Handle = *mut c_void;

    /// `minwinbase.h` `SECURITY_ATTRIBUTES`.
    #[repr(C)]
    pub(super) struct SecurityAttributes {
        nLength: u32,
        lpSecurityDescriptor: *mut c_void,
        bInheritHandle: i32,
    }

    /// `winnt.h` `SID_AND_ATTRIBUTES`, the layout of `TOKEN_USER`.
    #[repr(C)]
    struct SidAndAttributes {
        Sid: *mut c_void,
        Attributes: u32,
    }

    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        #[cfg(test)]
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: i32,
            information: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn GetSecurityInfo(
            handle: Handle,
            object_type: i32,
            information: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        #[cfg(test)]
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *mut c_void,
            revision: u32,
            information: u32,
            sddl: *mut *mut u16,
            length: *mut u32,
        ) -> i32;
    }

    struct OwnedHandle(Handle);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by this module and is closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Memory the OS allocated with `LocalAlloc` on our behalf.
    struct LocalMemory(*mut c_void);

    impl Drop for LocalMemory {
        fn drop(&mut self) {
            // SAFETY: the pointer came from a LocalAlloc-ing API and is freed exactly once.
            unsafe { LocalFree(self.0) };
        }
    }

    impl LocalMemory {
        /// The NUL-terminated UTF-16 string this allocation holds.
        fn to_string_lossy(&self) -> String {
            let text = self.0.cast::<u16>();
            let mut len = 0;
            // SAFETY: the API that produced this allocation wrote a NUL-terminated wide string.
            while unsafe { *text.add(len) } != 0 {
                len += 1;
            }
            // SAFETY: the `len` units before the terminator are initialized.
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) })
        }
    }

    /// A self-relative security descriptor built from SDDL.
    pub(super) struct SecurityDescriptor(LocalMemory);

    impl SecurityDescriptor {
        /// Parse NUL-terminated UTF-16 `sddl`.
        pub(super) fn from_sddl(sddl: &[u16]) -> io::Result<Self> {
            debug_assert_eq!(sddl.last(), Some(&0), "SDDL must be NUL-terminated");
            let mut descriptor = null_mut();
            // SAFETY: `sddl` is NUL-terminated; on success `descriptor` owns a LocalAlloc'd
            // descriptor.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &raw mut descriptor,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(LocalMemory(descriptor)))
        }

        /// Non-inheritable attributes that point at this descriptor; valid while `self` lives.
        pub(super) fn attributes(&self) -> SecurityAttributes {
            SecurityAttributes {
                // `SECURITY_ATTRIBUTES` is 24 bytes.
                #[allow(clippy::cast_possible_truncation)]
                nLength: std::mem::size_of::<SecurityAttributes>() as u32,
                lpSecurityDescriptor: self.0 .0,
                bInheritHandle: 0,
            }
        }
    }

    /// NUL-terminated UTF-16 for a Win32 wide-string argument.
    pub(super) fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The string SID of this process's token user.
    pub(super) fn current_user_sid() -> io::Result<String> {
        let mut token = null_mut();
        // SAFETY: the current-process pseudo-handle needs no closing; on success `token` owns a
        // handle that `OwnedHandle` closes.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(token);
        let mut length = 0;
        // SAFETY: a null, zero-length buffer only asks for the required size.
        unsafe { GetTokenInformation(token.0, TOKEN_USER_CLASS, null_mut(), 0, &raw mut length) };
        let size_error = io::Error::last_os_error();
        if size_error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(size_error);
        }
        // `usize` elements keep the buffer pointer-aligned for `TOKEN_USER`.
        let mut buffer = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: `buffer` holds at least `length` writable bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TOKEN_USER_CLASS,
                buffer.as_mut_ptr().cast(),
                length,
                &raw mut length,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success the buffer starts with a `TOKEN_USER` whose SID points into it.
        let sid = unsafe { (*buffer.as_ptr().cast::<SidAndAttributes>()).Sid };
        // SAFETY: `sid` stays valid while `buffer` lives.
        unsafe { sid_string(sid) }
    }

    /// The string SID of the owner of the kernel object behind `handle`, which must be open with
    /// `READ_CONTROL`.
    pub(super) fn owner_sid(handle: Handle) -> io::Result<String> {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: on success `descriptor` owns a LocalAlloc'd descriptor and `owner` points into
        // it.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &raw mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &raw mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status.cast_signed()));
        }
        let _descriptor = LocalMemory(descriptor);
        // SAFETY: `owner` points into `_descriptor`, which outlives the call.
        unsafe { sid_string(owner) }
    }

    /// # Safety
    ///
    /// `sid` must point at a valid SID.
    unsafe fn sid_string(sid: *mut c_void) -> io::Result<String> {
        let mut string = null_mut();
        // SAFETY: the caller guarantees `sid`; on success `string` owns a LocalAlloc'd string.
        if unsafe { ConvertSidToStringSidW(sid, &raw mut string) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalMemory(string.cast()).to_string_lossy())
    }

    /// The DACL of the listening instance at pipe `name`, as SDDL. Opening the pipe connects to
    /// that instance.
    #[cfg(test)]
    pub(super) fn pipe_dacl(name: &str) -> io::Result<String> {
        /// `winnt.h` `READ_CONTROL`.
        const READ_CONTROL: u32 = 0x0002_0000;
        /// `fileapi.h` `OPEN_EXISTING`.
        const OPEN_EXISTING: u32 = 3;
        /// `handleapi.h` `INVALID_HANDLE_VALUE`.
        const INVALID_HANDLE_VALUE: Handle = std::ptr::without_provenance_mut(usize::MAX);

        let name = wide(name);
        // SAFETY: `name` is NUL-terminated; no security attributes or template handle.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                READ_CONTROL,
                0,
                null_mut(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle(handle);
        let mut dacl = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: `handle` is open with READ_CONTROL; on success `descriptor` owns a
        // LocalAlloc'd descriptor and `dacl` points into it.
        let status = unsafe {
            GetSecurityInfo(
                handle.0,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &raw mut dacl,
                null_mut(),
                &raw mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status.cast_signed()));
        }
        dacl_sddl(&LocalMemory(descriptor))
    }

    /// `sddl` after a round trip through the OS, in the spelling `pipe_dacl` reads back.
    #[cfg(test)]
    pub(super) fn normalized_dacl(sddl: &str) -> io::Result<String> {
        dacl_sddl(&SecurityDescriptor::from_sddl(&wide(sddl))?.0)
    }

    /// `winnt.h` `DACL_SECURITY_INFORMATION`.
    #[cfg(test)]
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

    #[cfg(test)]
    fn dacl_sddl(descriptor: &LocalMemory) -> io::Result<String> {
        let mut sddl = null_mut();
        // SAFETY: `descriptor` holds a valid descriptor; on success `sddl` owns a LocalAlloc'd
        // string.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &raw mut sddl,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalMemory(sddl.cast()).to_string_lossy())
    }
}

/// Open a client connection to a local pipe owned by the current user; a busy pipe
/// (`ERROR_PIPE_BUSY`) is retried until the server frees one (Node's clients wait the same way
/// through libuv's connect machinery). A pipe owned by anyone else is closed before a byte is
/// sent: the default pipe names are fixed, so another local user can create them first.
pub(crate) async fn connect(name: &str) -> io::Result<NamedPipeClient> {
    ensure_local_pipe(name)?;
    let deadline = tokio::time::Instant::now() + BUSY_RETRY_DEADLINE;
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => {
                verify_server_owner(&client, name)?;
                return Ok(client);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
            Err(error) => return Err(error),
        }
        if tokio::time::Instant::now() + BUSY_RETRY_INTERVAL > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("named pipe {name} stayed busy for more than {BUSY_RETRY_DEADLINE:?}"),
            ));
        }
        tokio::time::sleep(BUSY_RETRY_INTERVAL).await;
    }
}

/// Refuse anything but a pipe in the local namespace (`\\.\pipe\<name>` or
/// `\\?\pipe\<name>`), such as a remote `\\server\pipe\<name>`. Separators are refused in
/// `<name>` because Win32 normalizes `..` in `\\.\` paths.
fn ensure_local_pipe(name: &str) -> io::Result<()> {
    let lowered = name.to_ascii_lowercase();
    let local = [r"\\.\pipe\", r"\\?\pipe\"].iter().any(|prefix| {
        lowered
            .strip_prefix(prefix)
            .is_some_and(|pipe| !pipe.is_empty() && !pipe.contains(['\\', '/']))
    });
    if local {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(r"named pipe {name} is not a local \\.\pipe\ name"),
        ))
    }
}

fn verify_server_owner(client: &NamedPipeClient, name: &str) -> io::Result<()> {
    let owner = winapi::owner_sid(client.as_raw_handle());
    let user = winapi::current_user_sid();
    match (owner, user) {
        (Ok(owner), Ok(user)) => ensure_owned_by(&owner, &user, name),
        (Err(error), _) | (_, Err(error)) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cannot verify the owner of named pipe {name}: {error}"),
        )),
    }
}

/// `owner` and `user` are canonical string SIDs (`ConvertSidToStringSidW` output).
fn ensure_owned_by(owner: &str, user: &str, name: &str) -> io::Result<()> {
    if owner == user {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("named pipe {name} is owned by {owner}, not the current user {user}"),
        ))
    }
}

/// State shared by the read and write halves of a blocking client: one pipe handle driven by a
/// dedicated single-threaded runtime, because std exposes no read deadline for named pipes; the
/// runtime gives `set_read_timeout` a real bounded wait.
struct BlockingPipeState {
    runtime: DropSafeRuntime,
    client: AsyncMutex<NamedPipeClient>,
    /// Read deadline for pending reads; `None` blocks indefinitely.
    read_timeout: Mutex<Option<Duration>>,
}

/// A blocking named-pipe client for one-shot command surfaces (the CLI
/// daemon client). Cloning shares the underlying connection.
pub(crate) struct BlockingPipeClient {
    name: String,
    state: Arc<BlockingPipeState>,
}

impl std::fmt::Debug for BlockingPipeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingPipeClient")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Run `work` to completion without nesting `Runtime::block_on`.
///
/// `Runtime::block_on` panics with "Cannot start a runtime from within a
/// runtime" when the calling thread already drives a Tokio runtime, so a
/// caller inside one gets the work done on a short-lived helper thread
/// instead of panicking (discussion #4594's named-pipe path).
fn block_outside_runtime<T>(work: impl FnOnce() -> T + Send) -> T
where
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_err() {
        return work();
    }
    std::thread::scope(|scope| {
        scope
            .spawn(work)
            .join()
            .expect("the named-pipe helper thread must not panic")
    })
}

/// A current-thread runtime that can be dropped from inside a Tokio context.
///
/// Dropping a `Runtime` from within an async context panics ("Cannot drop a
/// runtime in a context where blocking is not allowed") — the destructor-side
/// sibling of the nested-`block_on` panic `block_outside_runtime` avoids — so
/// when a Tokio context is present the shutdown runs on a short-lived helper
/// thread.
struct DropSafeRuntime(Option<Runtime>);

impl DropSafeRuntime {
    fn new_current_thread() -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self(Some(runtime)))
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.0
            .as_ref()
            .expect("the runtime lives until the drop")
            .block_on(future)
    }
}

impl Drop for DropSafeRuntime {
    fn drop(&mut self) {
        let Some(runtime) = self.0.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        std::thread::scope(|scope| {
            scope.spawn(move || drop(runtime));
        });
    }
}

impl BlockingPipeClient {
    /// Connect to the pipe at `name`, blocking until connected.
    pub(crate) fn connect(name: &str) -> io::Result<Self> {
        let dial = name.to_string();
        let state = block_outside_runtime(move || {
            let runtime = DropSafeRuntime::new_current_thread()?;
            let client = runtime.block_on(connect(&dial))?;
            Ok::<_, io::Error>(BlockingPipeState {
                runtime,
                client: AsyncMutex::new(client),
                read_timeout: Mutex::new(None),
            })
        })?;
        Ok(Self {
            name: name.to_string(),
            state: Arc::new(state),
        })
    }

    /// Duplicate this handle so reads and writes can proceed on separate
    /// owned halves of the same connection.
    pub(crate) fn try_clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            state: Arc::clone(&self.state),
        }
    }

    /// One blocking read, bounded by the configured deadline when present.
    fn read_bounded(&self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = *self
            .state
            .read_timeout
            .lock()
            .map_err(|_| io::Error::other("read deadline lock poisoned"))?;
        let state = Arc::clone(&self.state);
        block_outside_runtime(move || {
            let read = async { state.client.lock().await.read(buf).await };
            match timeout {
                Some(timeout) => match state
                    .runtime
                    // Construct the timer only after entering this client's runtime.
                    .block_on(async { tokio::time::timeout(timeout, read).await })
                {
                    Ok(result) => result,
                    // Cancelled reads leave the buffer untouched; callers treat
                    // the deadline as an empty poll, like Unix `SO_RCVTIMEO`.
                    Err(_elapsed) => Err(io::ErrorKind::TimedOut.into()),
                },
                None => state.runtime.block_on(read),
            }
        })
    }
}

impl std::io::Read for BlockingPipeClient {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_bounded(buf)
    }
}

impl std::io::Write for BlockingPipeClient {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let state = Arc::clone(&self.state);
        block_outside_runtime(move || {
            state
                .runtime
                .block_on(async { state.client.lock().await.write(buf).await })
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        let state = Arc::clone(&self.state);
        block_outside_runtime(move || {
            state
                .runtime
                .block_on(async { state.client.lock().await.flush().await })
        })
    }
}

impl BlockingTransportStream for BlockingPipeClient {
    fn try_clone_box(&self) -> io::Result<Box<dyn BlockingTransportStream>> {
        Ok(Box::new(self.try_clone()))
    }

    fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        *self
            .state
            .read_timeout
            .lock()
            .map_err(|_| io::Error::other("read deadline lock poisoned"))? = Some(timeout);
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    //! Round-trips through the public transport API. Windows-only; the sandbox verifies compilation
    //! for the cross target, a real Windows runner executes them.

    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::super::transport::{bind_transport, connect_blocking, connect_transport};
    use super::{
        connect, ensure_owned_by, winapi, BlockingPipeClient, NamedPipeListener, ERROR_PIPE_BUSY,
    };

    /// Unique pipe name per test process (parallel binaries must not
    /// collide in the global `\.\pipe\` namespace).
    fn test_pipe(tag: &str) -> PathBuf {
        PathBuf::from(format!(
            r"\\.\pipe\prime-agent-pa-types-test-{}-{tag}",
            std::process::id()
        ))
    }

    fn pipe_name(tag: &str) -> String {
        test_pipe(tag)
            .to_str()
            .expect("UTF-8 pipe name")
            .to_string()
    }

    /// The ACE list of a DACL in SDDL, after the `D:` control flags.
    fn aces(dacl: &str) -> &str {
        &dacl[dacl.find('(').unwrap_or(dacl.len())..]
    }

    /// Windows maps the generic `GA` grant to `FA` (`FILE_ALL_ACCESS`) when it assigns the
    /// descriptor to the pipe.
    fn assert_hardened(dacl: &str) {
        let sid = winapi::current_user_sid().expect("token user SID");
        let expected =
            winapi::normalized_dacl(&format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)"))
                .expect("normalize expected DACL");
        assert!(dacl.starts_with("D:P"), "DACL must be protected: {dacl}");
        assert!(
            !dacl.contains(";WD)") && !dacl.contains(";AN)"),
            "DACL must not grant Everyone or Anonymous Logon: {dacl}"
        );
        assert_eq!(
            aces(dacl),
            aces(&expected),
            "pipe DACL {dacl}, expected {expected}"
        );
    }

    #[tokio::test]
    async fn bound_pipe_carries_a_protected_owner_only_dacl() {
        let name = pipe_name("dacl-bind");
        let _listener = NamedPipeListener::bind(&name).expect("bind");
        assert_hardened(&winapi::pipe_dacl(&name).expect("read pipe DACL"));
    }

    #[tokio::test]
    async fn accept_replacement_instance_carries_the_same_dacl() {
        let name = pipe_name("dacl-accept");
        let listener = NamedPipeListener::bind(&name).expect("bind");
        let client_name = name.clone();
        let client = tokio::spawn(async move { connect(&client_name).await.expect("connect") });
        let _server = listener.accept().await.expect("accept");
        let _client = client.await.expect("client task");
        assert_hardened(&winapi::pipe_dacl(&name).expect("read replacement DACL"));
        let busy = winapi::pipe_dacl(&name).expect_err("only the replacement instance listened");
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY), "{busy}");
    }

    #[tokio::test]
    async fn bound_pipe_is_owned_by_the_current_user() {
        let name = pipe_name("owner");
        let listener = NamedPipeListener::bind(&name).expect("bind");
        let client_name = name.clone();
        let client = tokio::spawn(async move { connect(&client_name).await.expect("connect") });
        let _server = listener.accept().await.expect("accept");
        let client = client.await.expect("client task");
        let owner = winapi::owner_sid(std::os::windows::io::AsRawHandle::as_raw_handle(&client))
            .expect("pipe owner");
        assert_eq!(owner, winapi::current_user_sid().expect("token user SID"));
    }

    #[test]
    fn blocking_connect_verifies_the_owner_of_its_own_listener() {
        let name = pipe_name("blocking-owner");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let server_name = name.clone();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("server runtime");
            runtime.block_on(async move {
                let listener = NamedPipeListener::bind(&server_name).expect("bind");
                ready_tx.send(()).expect("listener ready");
                listener.accept().await.expect("accept");
            });
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("listener ready");
        BlockingPipeClient::connect(&name).expect("blocking connect");
        server.join().expect("server thread");
    }

    #[test]
    fn a_pipe_owned_by_another_sid_is_refused() {
        let user = "S-1-5-21-1004336348-1177238915-682003330-1001";
        let error = ensure_owned_by(
            "S-1-5-21-1004336348-1177238915-682003330-1002",
            user,
            r"\\.\pipe\prime-agent-daemon",
        )
        .expect_err("another user's pipe");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let error = ensure_owned_by("S-1-5-32-544", user, r"\\.\pipe\prime-agent-daemon")
            .expect_err("an Administrators-owned pipe");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        ensure_owned_by(user, user, r"\\.\pipe\prime-agent-daemon").expect("own pipe");
    }

    #[test]
    fn non_local_pipe_names_are_refused_before_dialing() {
        for name in [
            r"\\other-host\pipe\prime-agent-daemon",
            r"\\.\UNC\other-host\pipe\prime-agent-daemon",
            r"\\.\pipe\..\UNC\other-host\pipe\prime-agent-daemon",
            r"\\.\pipe\",
        ] {
            let error = BlockingPipeClient::connect(name).expect_err(name);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{name}");
        }
        let error = connect_blocking(std::path::Path::new(
            r"\\other-host\pipe\prime-agent-daemon",
        ))
        .expect_err("remote pipe");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn pipe_roundtrip_through_public_api() {
        let path = test_pipe("async-roundtrip");
        let listener = bind_transport(&path).await.expect("bind");
        let connect_path = path.clone();
        let client =
            tokio::spawn(async move { connect_transport(&connect_path).await.expect("connect") });
        let server = listener.accept().await.expect("accept");
        let client = client.await.expect("client task");
        let (mut client_read, mut client_write) = client.split();
        let (mut server_read, mut server_write) = server.split();
        server_write.write_all(b"ping").await.expect("server write");
        let mut buf = [0u8; 4];
        client_read.read_exact(&mut buf).await.expect("client read");
        assert_eq!(&buf, b"ping");
        client_write.write_all(b"pong").await.expect("client write");
        let mut buf = [0u8; 4];
        server_read.read_exact(&mut buf).await.expect("server read");
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn second_bind_on_a_live_pipe_name_fails() {
        let path = test_pipe("bind-conflict");
        let _listener = bind_transport(&path).await.expect("first bind");
        let error = bind_transport(&path)
            .await
            .err()
            .expect("a live pipe name must not be rebindable");
        assert!(
            error.to_string().to_lowercase().contains("denied"),
            "first-instance conflict, got: {error}"
        );
    }

    #[test]
    fn blocking_client_deadline_then_roundtrip() {
        let path = test_pipe("blocking-roundtrip");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let server_path = path.clone();

        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("server runtime");
            runtime.block_on(async move {
                let listener = bind_transport(&server_path).await.expect("bind");
                ready_tx.send(()).expect("listener ready");
                let server = listener.accept().await.expect("accept");
                let (mut reader, mut writer) = server.split();
                reply_rx.await.expect("release reply");
                writer.write_all(b"hello").await.expect("server write");
                let mut buf = [0u8; 4];
                reader.read_exact(&mut buf).await.expect("server read");
                assert_eq!(&buf, b"echo");
            });
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("listener ready");
        let mut stream = connect_blocking(&path).expect("blocking connect");
        stream
            .set_read_timeout(Duration::from_millis(50))
            .expect("deadline");
        let mut buf = [0u8; 5];
        assert_eq!(
            stream
                .read(&mut buf)
                .expect_err("reply is held back")
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        reply_tx.send(()).expect("release reply");
        stream
            .set_read_timeout(Duration::from_secs(5))
            .expect("roundtrip deadline");
        stream.read_exact(&mut buf).expect("client read");
        assert_eq!(&buf, b"hello");
        stream.write_all(b"echo").expect("client write");
        stream.flush().expect("client flush");
        server.join().expect("server thread");
    }

    #[test]
    fn blocking_connect_to_missing_pipe_reports_not_found() {
        let path = test_pipe("missing");
        let error = connect_blocking(&path).expect_err("no listener owns this pipe name");
        // The CLI maps NotFound to Node's `connect ENOENT <path>` error text.
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    /// Discussion #4594: a synchronous daemon probe dialed from inside a
    /// Tokio runtime used to panic with "Cannot start a runtime from within a
    /// runtime" at `Runtime::block_on`. The blocking client must answer
    /// (here: `NotFound`, no listener owns the name) instead of panicking.
    #[tokio::test]
    async fn blocking_connect_inside_a_runtime_reports_missing_pipes() {
        let path = test_pipe("in-runtime-missing");
        let error =
            connect_blocking(&path).expect_err("no listener owns this pipe name, and no panic");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    /// The same nested-runtime hazard covers the blocking client's reads and
    /// writes, not just its connect: a full round trip driven from inside a
    /// `#[tokio::test]` must complete without panicking.
    #[tokio::test]
    async fn blocking_client_round_trips_from_inside_a_tokio_runtime() {
        let path = test_pipe("in-runtime-roundtrip");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let server_path = path.clone();

        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("server runtime");
            runtime.block_on(async move {
                let listener = bind_transport(&server_path).await.expect("bind");
                ready_tx.send(()).expect("listener ready");
                let server = listener.accept().await.expect("accept");
                let (mut reader, mut writer) = server.split();
                writer.write_all(b"hello").await.expect("server write");
                let mut buf = [0u8; 4];
                reader.read_exact(&mut buf).await.expect("server read");
                assert_eq!(&buf, b"echo");
            });
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("listener ready");
        let mut stream = connect_blocking(&path).expect("blocking connect inside the runtime");
        stream
            .set_read_timeout(Duration::from_secs(5))
            .expect("deadline");
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).expect("client read");
        assert_eq!(&buf, b"hello");
        stream.write_all(b"echo").expect("client write");
        stream.flush().expect("client flush");
        server.join().expect("server thread");
    }
}
