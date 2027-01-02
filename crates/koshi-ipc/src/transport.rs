//! Framed messages over the local control socket.
//!
//! One running Koshi binds a [`Listener`](crate::transport::Listener); each
//! caller opens a [`Connection`](crate::transport::Connection) to it. On Unix
//! the socket is a Unix domain socket at a filesystem path; on Windows it is
//! a named pipe addressed by bare name (`koshi-…`, which the OS serves as
//! `\\.\pipe\koshi-…`). Both sides speak the same frame shape: a 4-byte
//! big-endian length, then that many bytes of JSON encoding one message from
//! [`protocol`](crate::protocol).
//!
//! Bit 31 of the length marks a binary frame, whose payload is raw bytes, and
//! bits 0 to 30 hold the payload's byte count. A JSON frame has bit 31 clear.
//! [`FrameWriter::send_binary`](crate::transport::FrameWriter::send_binary)
//! writes one, and
//! [`FrameReader::recv_message_or_binary`](crate::transport::FrameReader::recv_message_or_binary)
//! and
//! [`Connection::recv_message_or_binary`](crate::transport::Connection::recv_message_or_binary)
//! read JSON and binary frames alike. Every other read takes JSON frames
//! only, and a binary frame there is
//! [`IpcError::UnexpectedBinaryFrame`](crate::error::IpcError::UnexpectedBinaryFrame).
//!
//! Example — the payload `01 02 03` travels as `80 00 00 03 01 02 03`.
//!
//! A binary frame with an empty payload, `80 00 00 00`, is a keepalive frame.
//! [`FrameWriter::start_keepalive`](crate::transport::FrameWriter::start_keepalive)
//! writes one when the writer is silent for the interval it names and its
//! side still works: its reader waits for a frame, or its work finished a
//! step ([`WorkProgress`](crate::transport::WorkProgress)). A
//! [`FrameReader`](crate::transport::FrameReader) that
//! [`FrameReader::skip_keepalive_frames`](crate::transport::FrameReader::skip_keepalive_frames)
//! set up reads past each one. Every other reader takes it as a binary frame.
//!
//! [`Connection::is_peer_same_user`](crate::transport::Connection::is_peer_same_user)
//! reports whether a connected peer runs as the same OS user this process
//! does.
//! [`Connection::connect_to_own_server_within`](crate::transport::Connection::connect_to_own_server_within)
//! connects only to a server of the same OS user, and closes any other
//! connection before it writes a byte.
//!
//! A received length prefix is checked against
//! [`MAX_FRAME_BYTE_COUNT`](crate::transport::MAX_FRAME_BYTE_COUNT) before the payload
//! buffer is allocated: a length over it is refused after four bytes are
//! read.
//!
//! [`Connection::create_read_closer`](crate::transport::Connection::create_read_closer)
//! hands out a [`ReadCloser`](crate::transport::ReadCloser): the handle another
//! thread holds to end the reading side of a connection while the thread
//! serving it is blocked reading. The writing side is left alone.
//! [`Connection::create_connection_closer`](crate::transport::Connection::create_connection_closer)
//! hands out a [`ConnectionCloser`](crate::transport::ConnectionCloser), which
//! ends both sides.
//!
//! [`FrameReader::set_deadline`](crate::transport::FrameReader::set_deadline) and
//! [`FrameWriter::set_deadline`](crate::transport::FrameWriter::set_deadline)
//! end each read and write of a split connection by the moment they name.
//! [`FrameReader::set_idle_timeout`](crate::transport::FrameReader::set_idle_timeout)
//! and
//! [`FrameWriter::set_idle_timeout`](crate::transport::FrameWriter::set_idle_timeout)
//! end each socket call that gets or takes no byte for the time they name.
//!
//! The frame shape is not tied to the local socket.
//! [`build_frame_halves`](crate::transport::build_frame_halves) puts it on any other pair
//! of byte streams, such as the two halves of a TLS stream, and
//! [`Connection::split_raw`](crate::transport::Connection::split_raw) hands
//! back a local socket's two halves with no frame shape read off them, for
//! carrying somebody else's frames through.
//!
//! Dropping either end of a connection closes it at once, on every platform.
//! The peer still reads every byte written before the close, then the end of
//! the stream. A caller that writes and closes its end before the listener
//! accepts still has its bytes read once the listener accepts.

#[cfg(windows)]
use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
use std::net::{SocketAddr, TcpStream};
use std::ops::Deref;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
#[cfg(windows)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
#[cfg(windows)]
use std::sync::Condvar;
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use interprocess::local_socket as socket;
#[cfg(unix)]
use interprocess::local_socket::traits::Listener as _;
#[cfg(unix)]
use interprocess::local_socket::traits::Stream as _;
use interprocess::local_socket::traits::StreamCommon as _;
#[cfg(unix)]
use interprocess::local_socket::{ConnectOptions, ListenerOptions};
#[cfg(windows)]
use interprocess::os::windows::named_pipe::{
    local_socket as pipe_socket, pipe_mode, DuplexPipeStream,
};
#[cfg(windows)]
use interprocess::os::windows::security_descriptor::{AsSecurityDescriptor, SecurityDescriptor};
#[cfg(unix)]
use interprocess::ConnectWaitMode;
use serde::de::DeserializeOwned;
use serde::Serialize;
#[cfg(windows)]
use widestring::{U16CStr, U16CString};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{
    DuplicateHandle, LocalFree, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_FAILED,
};
#[cfg(windows)]
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT,
    SE_KERNEL_OBJECT,
};
#[cfg(windows)]
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, ImpersonateAnonymousToken, RevertToSelf, TokenOwner, TokenUser,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
};
#[cfg(windows)]
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, NMPWAIT_WAIT_FOREVER, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThread, OpenEventW, OpenProcess, OpenProcessToken,
    QueueUserAPC, SetEvent, WaitForMultipleObjects, WaitForSingleObject, EVENT_MODIFY_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, THREAD_SET_CONTEXT,
};
#[cfg(windows)]
use windows_sys::Win32::System::IO::{CancelIo, CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::error::IpcError;
use crate::tls::SendQueueWatch;
#[cfg(unix)]
use crate::tls::{read_socket_bytes_before, PolledSocketReader};
use crate::wire::{has_exactly_json_fields, Answer};

/// The largest frame payload either side sends or accepts: 16 MiB, for JSON
/// and binary frames alike. A received length over it is refused before the
/// payload is allocated; a message that encodes past it is refused with
/// nothing written.
pub const MAX_FRAME_BYTE_COUNT: u32 = 16 * 1024 * 1024;

/// Bit 31 of a frame's length prefix: set on a binary frame, clear on a JSON
/// frame.
pub(crate) const BINARY_FRAME_FLAG: u32 = 1 << 31;

/// One frame [`FrameReader::recv_message_or_binary`] reads.
#[derive(Debug, PartialEq, Eq)]
pub enum ReceivedFrame<Message> {
    /// A JSON frame, parsed as `Message`.
    Message(Message),
    /// The payload of a binary frame.
    Binary(Vec<u8>),
}

/// The rights a caller opens a pipe end with: `FILE_GENERIC_READ` and
/// `FILE_WRITE_DATA`, `0x0012008b`. It holds no `FILE_APPEND_DATA` (`0x4`),
/// the bit `FILE_GENERIC_WRITE` holds and `FILE_CREATE_PIPE_INSTANCE` shares.
#[cfg(windows)]
const PIPE_CALLER_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

/// Map a control-socket address — the string an endpoint file stores — to the
/// Unix socket-file path it names.
#[cfg(unix)]
fn resolve_socket_name(socket_address: &str) -> io::Result<socket::Name<'_>> {
    use interprocess::local_socket::{GenericFilePath, ToFsName};
    socket_address.to_fs_name::<GenericFilePath>()
}

/// The Windows path of the named pipe at a control-socket address:
/// `\\.\pipe\<socket_address>`, as the NUL-terminated wide string the
/// Windows API takes.
///
/// Example: `koshi-router` gives `\\.\pipe\koshi-router`.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] when `socket_address` holds a NUL
/// character.
#[cfg(windows)]
fn format_pipe_path(socket_address: &str) -> io::Result<U16CString> {
    U16CString::from_str(format!(r"\\.\pipe\{socket_address}")).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the pipe name holds a NUL character",
        )
    })
}

/// The server end of the control socket: binds the address and accepts one
/// [`Connection`] per caller.
///
/// Dropping the listener releases the address; on Unix the socket file is
/// unlinked.
#[derive(Debug)]
pub struct Listener {
    /// The Unix domain socket bound at the address.
    #[cfg(unix)]
    socket_listener: socket::Listener,
    /// The named pipe instances created at the address.
    #[cfg(windows)]
    pipe_listener: NamedPipeListener,
}

impl Listener {
    /// Bind `socket_address` and start listening. Fails if the address is already
    /// bound, does not fit the platform's socket namespace, or the OS
    /// refuses.
    pub fn bind(socket_address: &str) -> Result<Listener, IpcError> {
        #[cfg(unix)]
        {
            let platform_socket_name =
                resolve_socket_name(socket_address).map_err(convert_io_error)?;
            let socket_listener = ListenerOptions::new()
                .name(platform_socket_name)
                .create_sync()
                .map_err(convert_io_error)?;
            Ok(Listener { socket_listener })
        }
        #[cfg(windows)]
        {
            let access = build_pipe_access()?;
            let pipe_listener =
                NamedPipeListener::bind(socket_address, access).map_err(convert_io_error)?;
            Ok(Listener { pipe_listener })
        }
    }

    /// Block until a caller connects, then hand back that connection.
    ///
    /// A caller that connected, wrote and closed its end before this call is
    /// handed back too: its bytes are read, then the end of the stream.
    pub fn accept(&self) -> Result<Connection, IpcError> {
        #[cfg(unix)]
        let socket_stream = self.socket_listener.accept().map_err(convert_io_error)?;
        #[cfg(windows)]
        let socket_stream = self.pipe_listener.accept().map_err(convert_io_error)?;
        Ok(Connection::from_socket_stream(socket_stream))
    }
}

/// The size Windows is asked to reserve for each direction of a pipe
/// instance's buffer: 512 bytes. Windows takes it as a hint.
#[cfg(windows)]
const PIPE_BUFFER_BYTE_COUNT: u32 = 512;

/// One pending overlapped connect of a pipe listener, registered while
/// its accept thread waits in `GetOverlappedResult` so another thread
/// can cancel it. The listening instance handle and the overlapped
/// structure live in the accept thread's `wait_for_pipe_caller` call;
/// the registration clears under the same lock before that call ends,
/// and the canceller holds the lock across the cancel call, so both
/// pointers are valid for every use.
#[cfg(windows)]
#[derive(Debug)]
struct PendingPipeConnect {
    /// The listening instance handle the connect pends on.
    instance_handle: std::os::windows::io::RawHandle,
    /// The accept thread's overlapped structure for the pending connect.
    overlapped: *mut OVERLAPPED,
}

// SAFETY: the registration lock discipline above keeps both pointers
// valid from registration until the accept thread clears it after the
// overlapped operation completes.
#[cfg(windows)]
unsafe impl Send for PendingPipeConnect {}

/// Whether a pipe listener stopped accepting, and the connect its accept
/// thread waits on. One lock holds both: a stop that lands before an
/// accept registers its connect is seen by that registration.
#[cfg(windows)]
#[derive(Debug, Default)]
struct PipeAcceptState {
    /// [`NamedPipeListener::stop_accepting`] ran: every accept after it
    /// fails, and a connect registered after it is cancelled at once.
    is_stopped: bool,
    /// The connect an accept thread waits on, while one waits.
    pending_connect: Option<PendingPipeConnect>,
}

/// The server end of a Windows named pipe. One instance at a time waits for
/// the next caller; [`accept`](Self::accept) hands that instance out once a
/// caller opens it and creates the instance the caller after it opens.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct NamedPipeListener {
    /// `\\.\pipe\<socket_address>`, as Windows takes a path.
    pipe_path: U16CString,
    /// The security descriptor every instance is created with.
    access: SecurityDescriptor,
    /// The instance the next caller opens.
    listening_instance: Mutex<OwnedHandle>,
    /// The stop flag and the pending connect a stop cancels.
    accept_state: Mutex<PipeAcceptState>,
}

#[cfg(windows)]
impl NamedPipeListener {
    /// Create the first instance of `\\.\pipe\<socket_address>`, with
    /// `access`.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] when `socket_address` holds a NUL
    /// character. Otherwise the failure of creating the instance, which
    /// includes another process already having an instance of the pipe.
    pub(crate) fn bind(
        socket_address: &str,
        access: SecurityDescriptor,
    ) -> io::Result<NamedPipeListener> {
        let pipe_path = format_pipe_path(socket_address)?;
        let listening_instance = create_pipe_instance(&pipe_path, &access, true)?;
        Ok(NamedPipeListener {
            pipe_path,
            access,
            listening_instance: Mutex::new(listening_instance),
            accept_state: Mutex::new(PipeAcceptState::default()),
        })
    }

    /// A listener whose next-caller instance is `carried_instance`, a pipe
    /// instance handle duplicated into this process from the process that
    /// created the pipe at `socket_address` (the part after `\\.\pipe\`).
    /// The first [`accept`](Self::accept) hands that instance out and
    /// creates the next one with this account's access, as a bound listener
    /// does.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] when `socket_address` holds a NUL
    /// character. Otherwise the failure of building this account's access
    /// descriptor.
    pub(crate) fn from_carried_instance(
        carried_instance: OwnedHandle,
        socket_address: &str,
    ) -> io::Result<NamedPipeListener> {
        let pipe_path = format_pipe_path(socket_address)?;
        let access =
            build_pipe_access().map_err(|ipc_error| io::Error::other(ipc_error.to_string()))?;
        Ok(NamedPipeListener {
            pipe_path,
            access,
            listening_instance: Mutex::new(carried_instance),
            accept_state: Mutex::new(PipeAcceptState::default()),
        })
    }

    /// The pipe name this listener serves: the part of its path after
    /// `\\.\pipe\`.
    #[must_use]
    pub(crate) fn get_pipe_name(&self) -> String {
        let pipe_path_text = self.pipe_path.to_string_lossy();
        match pipe_path_text.strip_prefix(r"\\.\pipe\") {
            Some(pipe_name) => pipe_name.to_string(),
            None => pipe_path_text.to_string(),
        }
    }

    /// The handle value of the instance the next caller opens now.
    #[must_use]
    pub(crate) fn get_current_listening_instance_handle_value(&self) -> u64 {
        let listening_instance = self
            .listening_instance
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        listening_instance.as_raw_handle() as u64
    }

    /// Stop accepting: every accept from now on fails with
    /// `ERROR_OPERATION_ABORTED`. The pending connect an accept thread
    /// waits on is cancelled, and a connect an accept registers after
    /// this call is cancelled at once, so a blocked or starting accept
    /// ends for certain.
    pub(crate) fn stop_accepting(&self) {
        let mut accept_state = self
            .accept_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        accept_state.is_stopped = true;
        if let Some(pending_connect) = accept_state.pending_connect.as_ref() {
            // SAFETY: the accept thread registered this overlapped
            // structure and clears the registration under this same
            // lock only after its wait on it ends, so the structure
            // outlives this call. `CancelIoEx` marks the operation
            // for cancellation in this process, from any thread.
            unsafe {
                CancelIoEx(pending_connect.instance_handle, pending_connect.overlapped);
            }
        }
    }

    /// Clear a stop asked for with [`stop_accepting`](Self::stop_accepting):
    /// the next accept waits for a caller again. The caller holds that no
    /// accept runs on this listener.
    pub(crate) fn clear_accept_stop(&self) {
        self.accept_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .is_stopped = false;
    }

    /// Block until a caller opens the listening instance. Then wrap a second
    /// handle to the opened instance as a stream with [`wrap_pipe_handle`],
    /// create the instance the next caller opens, and hand the stream out.
    ///
    /// A caller that opened the instance, wrote and closed its end before this
    /// call counts as connected: the stream reads its bytes, then the end of
    /// the stream.
    ///
    /// # Errors
    /// The failure of the wait, of copying the opened instance's handle, of
    /// [`wrap_pipe_handle`], or of creating the next instance. On each one
    /// the opened instance stays the listening one, and the next call hands it
    /// out without a wait.
    pub(crate) fn accept(&self) -> io::Result<socket::Stream> {
        let mut listening_instance = self
            .listening_instance
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        wait_for_pipe_caller(&listening_instance, &self.accept_state)?;
        let socket_stream = wrap_pipe_handle(listening_instance.try_clone()?)?;
        let next_instance = match create_pipe_instance(&self.pipe_path, &self.access, false) {
            Ok(next_instance) => next_instance,
            Err(create_error) => {
                mark_written_bytes_flushed(&socket_stream);
                return Err(create_error);
            }
        };
        *listening_instance = next_instance;
        drop(listening_instance);
        Ok(socket_stream)
    }
}

/// Open the caller's end of the named pipe at `socket_address`, overlapped,
/// with [`PIPE_CALLER_ACCESS`], and with the impersonation level
/// `SECURITY_IDENTIFICATION`: the server may read this process's user, and
/// cannot act as it. While every instance holds a caller the listener has not
/// accepted (`ERROR_PIPE_BUSY`), wait with `WaitNamedPipeW` for a free
/// instance, for the time left until `connect_wait_duration` after the first
/// attempt, and open again.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] when `socket_address` holds a NUL
/// character. The failure `CreateFileW` reports for anything but a busy pipe,
/// such as `ERROR_FILE_NOT_FOUND` when no pipe has that name. The failure
/// `WaitNamedPipeW` reports, such as `ERROR_SEM_TIMEOUT` when no instance
/// came free in the time left. [`io::ErrorKind::TimedOut`] when less than 1 ms
/// is left before a wait.
#[cfg(windows)]
fn open_pipe_caller_end(
    socket_address: &str,
    connect_wait_duration: Duration,
) -> io::Result<OwnedHandle> {
    let connect_deadline = Instant::now() + connect_wait_duration;
    let pipe_path = format_pipe_path(socket_address)?;
    loop {
        // SAFETY: `pipe_path` is NUL-terminated, and `CreateFileW` accepts NULL
        // security attributes and a NULL template.
        let pipe_handle = unsafe {
            CreateFileW(
                pipe_path.as_ptr(),
                PIPE_CALLER_ACCESS,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if pipe_handle != INVALID_HANDLE_VALUE {
            // SAFETY: `pipe_handle` is the valid handle that `CreateFileW`
            // returned, and nothing else owns it.
            return Ok(unsafe { OwnedHandle::from_raw_handle(pipe_handle) });
        }
        let open_error = io::Error::last_os_error();
        if open_error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(open_error);
        }
        let remaining_duration = connect_deadline.saturating_duration_since(Instant::now());
        if remaining_duration < MINIMUM_STEP_REMAINING_DURATION {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let wait_milliseconds = u32::try_from(remaining_duration.as_millis())
            .unwrap_or(u32::MAX)
            .min(NMPWAIT_WAIT_FOREVER - 1);
        // SAFETY: `pipe_path` is NUL-terminated.
        if unsafe { WaitNamedPipeW(pipe_path.as_ptr(), wait_milliseconds) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
}

/// Wrap `pipe_handle`, a caller's end or an instance of a named pipe, as a
/// byte-mode local socket stream that keeps `pipe_handle`.
///
/// `interprocess` opens the pipe once more while it wraps a handle
/// (`ReOpenFile` with `GENERIC_READ | GENERIC_WRITE`). When that open
/// succeeds, it connects a new caller end to a free instance of the pipe, and
/// the stream keeps that end in place of `pipe_handle`. The wrap runs while
/// this thread impersonates the anonymous logon token, and the pipe refuses
/// that open with `ERROR_ACCESS_DENIED`.
///
/// # Errors
/// The failure of impersonating the anonymous logon token, or of reading the
/// pipe's flags.
///
/// # Panics
/// Panics when `RevertToSelf` fails and this thread still impersonates the
/// anonymous logon token.
#[cfg(windows)]
fn wrap_pipe_handle(pipe_handle: OwnedHandle) -> io::Result<socket::Stream> {
    // SAFETY: `GetCurrentThread` gives this thread's pseudo handle, which
    // needs no closing.
    if unsafe { ImpersonateAnonymousToken(GetCurrentThread()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let wrap_outcome = DuplexPipeStream::<pipe_mode::Bytes>::try_from(pipe_handle);
    assert!(
        // SAFETY: `RevertToSelf` takes no arguments.
        unsafe { RevertToSelf() } != 0,
        "RevertToSelf failed: the thread still impersonates the anonymous logon token"
    );
    let pipe_stream = wrap_outcome?;
    Ok(socket::Stream::from(pipe_socket::Stream::from(pipe_stream)))
}

/// Create one instance of the named pipe at `pipe_path`: duplex, byte mode,
/// overlapped, callers on other machines refused, any number of instances.
/// It carries `access`. With `is_first_instance` the creation fails when any
/// process already has an instance of the pipe.
///
/// # Errors
/// The failure `CreateNamedPipeW` reports.
#[cfg(windows)]
fn create_pipe_instance(
    pipe_path: &U16CStr,
    access: &SecurityDescriptor,
    is_first_instance: bool,
) -> io::Result<OwnedHandle> {
    let security_attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("SECURITY_ATTRIBUTES is a few bytes long"),
        lpSecurityDescriptor: access.as_sd().cast_mut(),
        bInheritHandle: 0,
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if is_first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `pipe_path` is NUL-terminated, and `security_attributes` and the
    // descriptor in `access` live for the call.
    let pipe_instance = unsafe {
        CreateNamedPipeW(
            pipe_path.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTE_COUNT,
            PIPE_BUFFER_BYTE_COUNT,
            0,
            &security_attributes,
        )
    };
    if pipe_instance == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe_instance` is the valid handle that `CreateNamedPipeW`
    // returned, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(pipe_instance) })
}

/// Block until a caller opens `pipe_instance`. A caller that opened it before
/// this call counts at once, also when it has closed its end since: Windows
/// reports `ERROR_PIPE_CONNECTED` for the one, `ERROR_NO_DATA` for the other.
///
/// A wait that starts after [`NamedPipeListener::stop_accepting`], or a
/// connect that stop cancels, fails with `ERROR_OPERATION_ABORTED`.
///
/// # Errors
/// The failure of creating the wait's event, of `ConnectNamedPipe`, or of the
/// wait.
#[cfg(windows)]
fn wait_for_pipe_caller(
    pipe_instance: &OwnedHandle,
    accept_state: &Mutex<PipeAcceptState>,
) -> io::Result<()> {
    if accept_state
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
        .is_stopped
    {
        return Err(io::Error::from_raw_os_error(ERROR_OPERATION_ABORTED as i32));
    }
    // SAFETY: `CreateEventW` accepts NULL security attributes and a NULL name.
    let connect_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if connect_event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `connect_event` is the non-NULL handle that `CreateEventW`
    // returned, and nothing else owns it.
    let connect_event = unsafe { OwnedHandle::from_raw_handle(connect_event) };
    // SAFETY: an all-zero `OVERLAPPED` is valid.
    let mut connect_overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    connect_overlapped.hEvent = connect_event.as_raw_handle();
    // SAFETY: `pipe_instance` is open, and `connect_overlapped` outlives the
    // connect: a pending connect ends in `GetOverlappedResult` below, which
    // waits for it.
    if unsafe { ConnectNamedPipe(pipe_instance.as_raw_handle(), &mut connect_overlapped) } != 0 {
        return Ok(());
    }
    let connect_error = io::Error::last_os_error();
    let connect_error_code = connect_error
        .raw_os_error()
        .and_then(|error_code| u32::try_from(error_code).ok());
    match connect_error_code {
        Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA) => return Ok(()),
        Some(ERROR_IO_PENDING) => {}
        _ => return Err(connect_error),
    }
    // Register the pending connect so a stop can cancel it, or cancel it
    // here when a stop already landed. The registration clears below,
    // after the wait ends, while this call's instance handle and
    // overlapped structure still live.
    {
        let mut locked_accept_state = accept_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if locked_accept_state.is_stopped {
            // SAFETY: `pipe_instance` is open and `connect_overlapped`
            // belongs to its pending connect, which the wait below ends.
            unsafe {
                CancelIoEx(
                    pipe_instance.as_raw_handle(),
                    std::ptr::addr_of_mut!(connect_overlapped),
                );
            }
        } else {
            locked_accept_state.pending_connect = Some(PendingPipeConnect {
                instance_handle: pipe_instance.as_raw_handle(),
                overlapped: std::ptr::addr_of_mut!(connect_overlapped),
            });
        }
    }
    let mut transferred_byte_count: u32 = 0;
    // SAFETY: `connect_overlapped` belongs to the pending connect, and
    // `transferred_byte_count` is a writable `u32`.
    let is_connected = unsafe {
        GetOverlappedResult(
            pipe_instance.as_raw_handle(),
            &connect_overlapped,
            &mut transferred_byte_count,
            1,
        )
    } != 0;
    {
        let mut locked_accept_state = accept_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if locked_accept_state
            .pending_connect
            .as_ref()
            .is_some_and(|pending| pending.overlapped == std::ptr::addr_of_mut!(connect_overlapped))
        {
            locked_accept_state.pending_connect = None;
        }
    }
    if !is_connected {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How long [`Connection::connect`] waits for the connect to complete: 2
/// seconds. On Unix the connect completes once the OS has queued it for the
/// listener. On Windows the connect waits for a free pipe instance: a named
/// pipe whose instances all hold callers the listener has not accepted keeps
/// the connect waiting until the listener accepts. After this long the connect
/// ends with a timed-out error.
pub const CONNECT_WAIT_DURATION: std::time::Duration = std::time::Duration::from_secs(2);

/// Connect a TCP stream to `socket_address`, waiting at most
/// `connect_timeout_duration`, then read its peer address.
///
/// On Windows, a socket that [`TcpStream::connect_timeout`] connected gives
/// clones that report it not connected, and fail `shutdown`, until the first
/// peer address read on it. After this function returns, every clone of the
/// stream shuts down.
///
/// # Errors
/// The connect failure, or the peer address failure, that the operating
/// system reports.
pub fn connect_tcp_stream(
    socket_address: &SocketAddr,
    connect_timeout_duration: Duration,
) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(socket_address, connect_timeout_duration)?;
    stream.peer_addr()?;
    Ok(stream)
}

/// How long a dial waits on one address before it also dials the next one:
/// 250 ms, the connection attempt delay RFC 8305 section 5 recommends.
pub const CONNECTION_ATTEMPT_DELAY_DURATION: Duration = Duration::from_millis(250);

/// Why [`run_staggered_attempts`] connected nothing.
#[derive(Debug)]
pub(crate) struct StaggeredAttemptsFailure<AttemptFailure> {
    /// One entry per target, in the order of the targets: the failure of its
    /// attempt, or `None` for an attempt that did not start or did not end
    /// before the deadline.
    pub(crate) attempt_failures: Vec<Option<AttemptFailure>>,
    /// Whether the deadline passed. `false` when every attempt failed before
    /// it.
    pub(crate) has_deadline_passed: bool,
}

/// Run `attempt_connection` for each of `targets`, and hand back the index of
/// the first target that connected, with its connection.
///
/// Each attempt runs on its own thread, and is given the time left until
/// `deadline` when it starts. The attempts start in the order of `targets`:
/// the next one starts when an attempt fails, or `attempt_delay` after the one
/// before it started, whichever comes first. Every attempt already started
/// keeps running. No attempt starts after one connected. A connection that
/// opens after the first one is dropped.
///
/// `convert_thread_start_error` gives the failure of an attempt whose thread
/// did not start.
///
/// Example: two targets, a delay of 250 ms, and a first target that never
/// answers. The second attempt starts 250 ms in and connects, and the result
/// names index 1.
///
/// # Errors
/// [`StaggeredAttemptsFailure`] when every attempt failed, and when
/// `deadline` passed first.
pub(crate) fn run_staggered_attempts<Target, Connected, AttemptFailure>(
    targets: Vec<Target>,
    attempt_delay: Duration,
    deadline: Instant,
    convert_thread_start_error: fn(io::Error) -> AttemptFailure,
    attempt_connection: impl Fn(&Target, Duration) -> Result<Connected, AttemptFailure>
        + Send
        + Sync
        + 'static,
) -> Result<(usize, Connected), StaggeredAttemptsFailure<AttemptFailure>>
where
    Target: Send + 'static,
    Connected: Send + 'static,
    AttemptFailure: Send + 'static,
{
    let attempt_connection = Arc::new(attempt_connection);
    let (attempt_result_sender, attempt_result_receiver) = mpsc::channel();
    let mut attempt_failures: Vec<Option<AttemptFailure>> = targets.iter().map(|_| None).collect();
    let mut waiting_targets = targets.into_iter().enumerate().peekable();
    let mut running_attempt_count = 0;
    let mut next_attempt_at = Instant::now();
    loop {
        let current_time = Instant::now();
        let remaining_duration = deadline.saturating_duration_since(current_time);
        if remaining_duration.is_zero() {
            return Err(StaggeredAttemptsFailure {
                attempt_failures,
                has_deadline_passed: true,
            });
        }
        if current_time >= next_attempt_at {
            if let Some((target_index, target)) = waiting_targets.next() {
                let thread_attempt_connection = Arc::clone(&attempt_connection);
                let thread_attempt_result_sender = attempt_result_sender.clone();
                let attempt_thread = std::thread::Builder::new()
                    .name("koshi-dial".to_string())
                    .spawn(move || {
                        let attempt_result = thread_attempt_connection(&target, remaining_duration);
                        let _ = thread_attempt_result_sender.send((target_index, attempt_result));
                    });
                if let Err(thread_start_error) = attempt_thread {
                    let _ = attempt_result_sender.send((
                        target_index,
                        Err(convert_thread_start_error(thread_start_error)),
                    ));
                }
                running_attempt_count += 1;
                next_attempt_at = current_time + attempt_delay;
                continue;
            }
        }
        if running_attempt_count == 0 && waiting_targets.peek().is_none() {
            return Err(StaggeredAttemptsFailure {
                attempt_failures,
                has_deadline_passed: false,
            });
        }
        let wait_until = if waiting_targets.peek().is_some() {
            next_attempt_at.min(deadline)
        } else {
            deadline
        };
        match attempt_result_receiver
            .recv_timeout(wait_until.saturating_duration_since(current_time))
        {
            Ok((target_index, Ok(connected))) => return Ok((target_index, connected)),
            Ok((target_index, Err(attempt_failure))) => {
                running_attempt_count -= 1;
                next_attempt_at = Instant::now();
                if next_attempt_at < deadline {
                    attempt_failures[target_index] = Some(attempt_failure);
                }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }
}

/// Connect to the first of `resolved_server_addresses` that accepts before
/// `deadline`, and hand back that socket with the address it reached.
///
/// The addresses are dialled in the order RFC 8305 section 4 gives: the family
/// of the first address first, then the two families taking turns. The next
/// dial starts when a dial fails, or [`CONNECTION_ATTEMPT_DELAY_DURATION`]
/// after the one before it started, whichever comes first
/// (`run_staggered_attempts`). The first socket that connects is handed back
/// with `TCP_NODELAY` set: each write goes out at once, without waiting for the
/// peer to acknowledge the write before it (Nagle's algorithm). A socket that
/// connects after it is closed.
///
/// Example: `laptop.example:7654` gives `[2001:db8::20]:7654` and
/// `192.0.2.20:7654`, and nothing answers on IPv6. The IPv4 dial starts
/// 250 ms in and connects, while the IPv6 dial still waits.
///
/// `server_address` names the target in the errors.
/// `resolved_server_addresses` holds at least one address.
///
/// # Errors
/// [`IpcError::ConnectTimedOut`] when no time is left before the first dial,
/// or when no dial connected by `deadline`. When every dial failed before
/// `deadline`, the failure of the dial to the first address:
/// [`IpcError::ConnectRefused`] for a refused connection,
/// [`IpcError::ConnectTimedOut`] for a connect the operating system timed out,
/// and [`IpcError::Transport`] naming any other failure. A socket that
/// connected and refuses `TCP_NODELAY` is [`IpcError::Transport`] naming
/// that refusal.
pub fn connect_first_reachable_address(
    server_address: &str,
    resolved_server_addresses: Vec<SocketAddr>,
    deadline: Instant,
) -> Result<(TcpStream, SocketAddr), IpcError> {
    let dial_addresses = order_addresses_by_family(resolved_server_addresses);
    let dial_result = run_staggered_attempts(
        dial_addresses.clone(),
        CONNECTION_ATTEMPT_DELAY_DURATION,
        deadline,
        |thread_start_error| thread_start_error,
        connect_tcp_stream,
    );
    match dial_result {
        Ok((dial_index, socket)) => {
            socket
                .set_nodelay(true)
                .map_err(|nodelay_error| IpcError::Transport {
                    error_detail: format!(
                        "the connection to {server_address} refused TCP_NODELAY: {nodelay_error}"
                    ),
                })?;
            Ok((socket, dial_addresses[dial_index]))
        }
        Err(dial_failure) => {
            let first_address_error = dial_failure.attempt_failures.into_iter().next().flatten();
            match first_address_error {
                Some(first_address_error) if !dial_failure.has_deadline_passed => {
                    Err(convert_dial_error(server_address, &first_address_error))
                }
                _ => Err(IpcError::ConnectTimedOut {
                    server_address: server_address.to_string(),
                }),
            }
        }
    }
}

/// The error a failed dial to `server_address` gives, from `dial_error`:
/// [`IpcError::ConnectRefused`] for a refused connection,
/// [`IpcError::ConnectTimedOut`] for a connect the operating system timed out,
/// and [`IpcError::Transport`] naming any other failure.
fn convert_dial_error(server_address: &str, dial_error: &io::Error) -> IpcError {
    match dial_error.kind() {
        io::ErrorKind::ConnectionRefused => IpcError::ConnectRefused {
            server_address: server_address.to_string(),
        },
        io::ErrorKind::TimedOut => IpcError::ConnectTimedOut {
            server_address: server_address.to_string(),
        },
        _ => IpcError::Transport {
            error_detail: format!("{server_address} could not be reached: {dial_error}"),
        },
    }
}

/// `resolved_server_addresses` in the order a dial tries them, as RFC 8305
/// section 4 orders them: the family of the first address first, then the two
/// families taking turns, each family in the order the lookup gave.
///
/// Example: `[2001:db8::1, 2001:db8::2, 192.0.2.1, 192.0.2.2]` (each with
/// its port) gives `[2001:db8::1, 192.0.2.1, 2001:db8::2, 192.0.2.2]`.
pub(crate) fn order_addresses_by_family(
    resolved_server_addresses: Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    let Some(first_address) = resolved_server_addresses.first() else {
        return Vec::new();
    };
    let is_first_family_ipv6 = first_address.is_ipv6();
    let (first_family_addresses, other_family_addresses): (Vec<SocketAddr>, Vec<SocketAddr>) =
        resolved_server_addresses
            .into_iter()
            .partition(|resolved_server_address| {
                resolved_server_address.is_ipv6() == is_first_family_ipv6
            });
    let mut first_family_iterator = first_family_addresses.into_iter();
    let mut other_family_iterator = other_family_addresses.into_iter();
    let mut ordered_addresses = Vec::new();
    loop {
        let first_family_address = first_family_iterator.next();
        let other_family_address = other_family_iterator.next();
        if first_family_address.is_none() && other_family_address.is_none() {
            return ordered_addresses;
        }
        ordered_addresses.extend(first_family_address);
        ordered_addresses.extend(other_family_address);
    }
}

/// Connect a caller end to the named pipe `\\.\pipe\<pipe_name>`, waiting
/// at most `connect_wait_duration` for a free pipe instance, and hand it
/// back as a forward stream socket. Windows only.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] when `pipe_name` holds a NUL character,
/// [`io::ErrorKind::TimedOut`] when no instance frees within the wait, and
/// the pipe open failure otherwise.
#[cfg(windows)]
pub fn connect_forward_pipe_stream(
    pipe_name: &str,
    connect_wait_duration: Duration,
) -> io::Result<crate::forward_stream::StreamSocket> {
    open_pipe_caller_end(pipe_name, connect_wait_duration)
        .and_then(wrap_pipe_handle)
        .map(crate::forward_stream::StreamSocket::from_named_pipe_stream)
}

/// One open control-socket connection. Both ends hold one: a caller's comes
/// from [`Connection::connect`], the server's from [`Listener::accept`].
#[derive(Debug)]
pub struct Connection {
    socket_stream: WritableSocketEnd,
    /// Set by [`ReadCloser::close`]. Every read after it reports
    /// [`IpcError::Disconnected`] without touching the socket.
    is_read_closed: Arc<AtomicBool>,
    /// The pipe's read direction, shared with the reading half this
    /// connection splits into and with every [`ReadCloser`] taken from it.
    #[cfg(windows)]
    pipe_read_watch: Arc<PipeDirectionWatch>,
}

impl Connection {
    /// Wrap a connected stream, with its read direction open.
    fn from_socket_stream(socket_stream: socket::Stream) -> Connection {
        #[cfg(windows)]
        let socket::Stream::NamedPipe(pipe_stream) = &socket_stream;
        #[cfg(windows)]
        let pipe_read_watch = Arc::new(PipeDirectionWatch::from_pipe_handle(PipeHandle(
            pipe_stream.inner().as_handle().as_raw_handle(),
        )));
        Connection {
            socket_stream: WritableSocketEnd::from_socket_stream(socket_stream),
            is_read_closed: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            pipe_read_watch,
        }
    }

    /// Connect to the listener at `socket_address`, waiting at most [`CONNECT_WAIT_DURATION`]
    /// for the connect to complete, as [`connect_within`](Self::connect_within) does.
    pub fn connect(socket_address: &str) -> Result<Connection, IpcError> {
        Connection::connect_within(socket_address, CONNECT_WAIT_DURATION)
    }

    /// Connect to the listener at `socket_address`, waiting at most
    /// `connect_wait_duration` for the connect to complete. No listener behind
    /// the address — a leftover file whose process is gone, or nothing there
    /// at all — is [`IpcError::NoListener`]; a wait that runs out is
    /// [`IpcError::Transport`] carrying the timed-out error's words.
    ///
    /// On Windows the connect opens the pipe `\\.\pipe\<socket_address>`.
    ///
    /// Example: a Windows pipe whose one instance holds a caller the listener
    /// has not accepted gives a second caller [`IpcError::Transport`] after
    /// `connect_wait_duration`.
    pub fn connect_within(
        socket_address: &str,
        connect_wait_duration: Duration,
    ) -> Result<Connection, IpcError> {
        #[cfg(unix)]
        let connect_outcome = {
            let platform_socket_name =
                resolve_socket_name(socket_address).map_err(convert_io_error)?;
            ConnectOptions::new()
                .name(platform_socket_name)
                .wait_mode(ConnectWaitMode::Timeout(connect_wait_duration))
                .connect_sync()
        };
        #[cfg(windows)]
        let connect_outcome =
            open_pipe_caller_end(socket_address, connect_wait_duration).and_then(wrap_pipe_handle);
        let socket_stream = connect_outcome
            .map_err(|connect_error| convert_connect_error(socket_address, connect_error))?;
        Ok(Connection::from_socket_stream(socket_stream))
    }

    /// Connect to the listener at `socket_address` as
    /// [`connect_within`](Self::connect_within) does, and keep the connection
    /// only when this process's OS user serves it. Nothing is written before
    /// the check, and a connection that fails it is closed.
    ///
    /// On Unix the server's user is the effective user id the socket reports
    /// for the listening process, as [`is_peer_same_user`](Self::is_peer_same_user)
    /// reads it. On Windows it is the owner of the pipe: the user that created
    /// the pipe's first instance, or the user its security descriptor names.
    /// [`bind`](Listener::bind) names this process's user.
    ///
    /// # Errors
    /// What `connect_within` gives, the failure of reading the server's user,
    /// and [`IpcError::PeerIsOtherUser`] naming `socket_address` when another
    /// user serves it.
    ///
    /// Example: on Windows, another user who created the pipe
    /// `\\.\pipe\koshi-<session id>` while that session restarts gives
    /// [`IpcError::PeerIsOtherUser`].
    pub fn connect_to_own_server_within(
        socket_address: &str,
        connect_wait_duration: Duration,
    ) -> Result<Connection, IpcError> {
        #[cfg(unix)]
        {
            let connection = Connection::connect_within(socket_address, connect_wait_duration)?;
            if !connection.is_peer_same_user()? {
                return Err(IpcError::PeerIsOtherUser {
                    socket_address: socket_address.to_string(),
                });
            }
            Ok(connection)
        }
        #[cfg(windows)]
        {
            let pipe_handle = open_pipe_caller_end(socket_address, connect_wait_duration)
                .map_err(|connect_error| convert_connect_error(socket_address, connect_error))?;
            if !is_pipe_owned_by_own_user(&pipe_handle)? {
                return Err(IpcError::PeerIsOtherUser {
                    socket_address: socket_address.to_string(),
                });
            }
            let socket_stream = wrap_pipe_handle(pipe_handle)
                .map_err(|connect_error| convert_connect_error(socket_address, connect_error))?;
            Ok(Connection::from_socket_stream(socket_stream))
        }
    }

    /// Send one message as one frame. Blocks until the bytes are handed to
    /// the OS.
    pub fn send<Message: Serialize>(&mut self, message: &Message) -> Result<(), IpcError> {
        write_message(&mut self.socket_stream, message).map(|_| ())
    }

    /// Read one frame and parse its message as `Message`. Blocks until a
    /// whole frame arrives. A connection whose read direction is closed reports
    /// [`IpcError::Disconnected`].
    pub fn recv<Message: DeserializeOwned>(&mut self) -> Result<Message, IpcError> {
        if self.is_read_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        read_message(&mut self.build_frame_source(), false)
    }

    /// Read one frame and parse it as an [`Answer`] carrying `Response`, as
    /// [`parse_answer`] does. Blocks until a whole frame arrives. A connection
    /// whose read direction is closed reports [`IpcError::Disconnected`].
    pub fn recv_answer<Response: DeserializeOwned>(
        &mut self,
    ) -> Result<Answer<Response>, IpcError> {
        if self.is_read_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        read_answer(&mut self.build_frame_source(), false)
    }

    /// Read one frame: a JSON frame parsed as `Message`, or a binary frame's
    /// payload. Blocks until a whole frame arrives. A connection whose read
    /// direction is closed reports [`IpcError::Disconnected`].
    pub fn recv_message_or_binary<Message: DeserializeOwned>(
        &mut self,
    ) -> Result<ReceivedFrame<Message>, IpcError> {
        if self.is_read_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        read_message_or_binary(&mut self.build_frame_source(), false)
    }

    /// The reader this connection's frames are read through: the socket on
    /// Unix, and on Windows the pipe with each read run through the
    /// connection's `PipeDirectionWatch`.
    fn build_frame_source(&mut self) -> impl Read + '_ {
        #[cfg(unix)]
        {
            PolledSocketReader(get_unix_stream(&self.socket_stream))
        }
        #[cfg(windows)]
        {
            WatchedPipeReader {
                socket_stream: &mut self.socket_stream,
                pipe_read_watch: &self.pipe_read_watch,
            }
        }
    }

    /// Take the handle on this connection's read direction, for another thread
    /// to close with while this one reads.
    ///
    /// The socket is duplicated; the handle stays usable after the connection
    /// is split, moved to another thread or dropped. One connection may hand
    /// out several; each closes the same read direction.
    ///
    /// # Errors
    /// Returns the failure of duplicating the socket.
    pub fn create_read_closer(&self) -> Result<ReadCloser, IpcError> {
        Ok(ReadCloser {
            is_closed: Arc::clone(&self.is_read_closed),
            #[cfg(unix)]
            duplicated_socket: Arc::new(duplicate_unix_socket(&self.socket_stream)?),
            #[cfg(windows)]
            pipe_read_watch: Arc::clone(&self.pipe_read_watch),
        })
    }

    /// Take the handle on both directions of this connection, for another
    /// thread to close with while this connection reads or writes, as
    /// [`create_read_closer`](Self::create_read_closer) takes the handle on
    /// its read direction.
    ///
    /// # Errors
    /// Returns the failure of duplicating the socket.
    pub fn create_connection_closer(&self) -> Result<ConnectionCloser, IpcError> {
        Ok(ConnectionCloser {
            read_closer: self.create_read_closer()?,
            #[cfg(windows)]
            pipe_write_watch: Arc::clone(&self.socket_stream.pipe_write_watch),
        })
    }

    /// Report whether the peer process runs as the same OS user as this
    /// process: on Unix its effective user id, which the socket reports. On
    /// Windows the pipe reports the peer's process id, and the user is read
    /// from that process's token.
    ///
    /// Failing to learn the peer's identity is an error. On Windows that
    /// includes a peer process of another user: opening it fails with
    /// `ERROR_ACCESS_DENIED`.
    pub fn is_peer_same_user(&self) -> Result<bool, IpcError> {
        #[cfg(unix)]
        {
            let peer_user_id = self.read_peer_user_id()?;
            // SAFETY: `geteuid` takes no arguments and always succeeds.
            let effective_user_id = unsafe { libc::geteuid() };
            Ok(peer_user_id == effective_user_id)
        }
        #[cfg(windows)]
        {
            let peer_process_handle = self.open_peer_process()?;
            let peer_token_buffer =
                read_token_information_buffer(peer_process_handle.as_raw_handle(), TokenUser)?;
            let own_token_buffer =
                // SAFETY: `GetCurrentProcess` takes no arguments and gives a
                // pseudo handle that needs no closing.
                read_token_information_buffer(unsafe { GetCurrentProcess() }, TokenUser)?;
            // SAFETY: both buffers were filled for `TokenUser` and live for the
            // call.
            Ok(unsafe {
                EqualSid(
                    get_user_sid_from_token_buffer(&peer_token_buffer),
                    get_user_sid_from_token_buffer(&own_token_buffer),
                )
            } != 0)
        }
    }

    /// The process id of the peer process, when the platform reports it.
    ///
    /// Returns `None` when the OS cannot read the peer credentials or reports
    /// no process id for the peer.
    pub fn get_peer_process_id(&self) -> Option<u32> {
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            let socket_stream = self.socket_stream.socket_stream.as_deref()?;
            let duplicated_socket = duplicate_unix_socket(socket_stream).ok()?;
            let mut peer_pid: libc::pid_t = 0;
            let mut peer_pid_size = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            // SAFETY: The call writes one `pid_t` to `peer_pid` and sets
            // `peer_pid_size` to the bytes written. `duplicated_socket` is a
            // live Unix socket descriptor for the duration of the call.
            let peer_pid_query_result = unsafe {
                libc::getsockopt(
                    duplicated_socket.as_raw_fd(),
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    (&mut peer_pid as *mut libc::pid_t).cast(),
                    &mut peer_pid_size,
                )
            };
            if peer_pid_query_result != 0 || peer_pid <= 0 {
                return None;
            }
            u32::try_from(peer_pid).ok()
        }
        #[cfg(not(target_os = "macos"))]
        {
            let socket_stream = self.socket_stream.socket_stream.as_ref()?;
            let peer_credentials = socket_stream.peer_creds().ok()?;
            let peer_pid = peer_credentials.pid()?;
            #[cfg(unix)]
            {
                u32::try_from(peer_pid).ok()
            }
            #[cfg(windows)]
            {
                Some(peer_pid)
            }
        }
    }

    /// The account of the peer process as text that names it on this machine:
    /// `uid:<effective user id>` on Unix, such as `uid:1000`, and the user's
    /// SID on Windows, such as `S-1-5-21-1-2-3-1001`. Two connections of one
    /// account give the same text.
    ///
    /// # Errors
    /// The failure of learning the peer's identity, as for
    /// [`is_peer_same_user`](Self::is_peer_same_user).
    pub fn read_peer_account_id(&self) -> Result<String, IpcError> {
        #[cfg(unix)]
        {
            Ok(format!("uid:{}", self.read_peer_user_id()?))
        }
        #[cfg(windows)]
        {
            format_process_user_sid(self.open_peer_process()?.as_raw_handle())
        }
    }

    /// The effective user id the socket reports for the peer process.
    ///
    /// # Errors
    /// The failure of reading the socket's peer credentials, or credentials
    /// that hold no user id.
    #[cfg(unix)]
    fn read_peer_user_id(&self) -> Result<libc::uid_t, IpcError> {
        let credentials = self.socket_stream.peer_creds().map_err(convert_io_error)?;
        credentials.euid().ok_or_else(|| IpcError::Transport {
            error_detail: "the socket reported no peer user id".to_string(),
        })
    }

    /// A handle on the peer process that the pipe reports, open for
    /// `PROCESS_QUERY_LIMITED_INFORMATION`.
    ///
    /// # Errors
    /// The failure of reading the pipe's peer process id, or of opening that
    /// process: `ERROR_ACCESS_DENIED` for a process of another user.
    #[cfg(windows)]
    fn open_peer_process(&self) -> Result<OwnedHandle, IpcError> {
        let credentials = self.socket_stream.peer_creds().map_err(convert_io_error)?;
        let process_id = credentials.pid().ok_or_else(|| IpcError::Transport {
            error_detail: "the pipe reported no peer process id".to_string(),
        })?;
        // SAFETY: `OpenProcess` takes its arguments by value and reads no
        // memory.
        let peer_process_handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
        if peer_process_handle.is_null() {
            return Err(convert_io_error(io::Error::last_os_error()));
        }
        // SAFETY: `peer_process_handle` is the non-NULL handle that
        // `OpenProcess` returned, and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(peer_process_handle) })
    }

    /// Split the connection into its reading and its writing half; one
    /// thread reads frames while another writes them. Both halves speak the
    /// same frame shape the whole connection did.
    ///
    /// The connection is consumed: after this, [`send`](Self::send) and
    /// [`recv`](Self::recv) are the halves' own methods.
    ///
    /// Neither half starts with a deadline or an idle timeout.
    /// [`FrameReader::set_deadline`] and [`FrameWriter::set_deadline`] give
    /// a deadline, and [`FrameReader::set_idle_timeout`] and
    /// [`FrameWriter::set_idle_timeout`] give an idle timeout.
    #[must_use]
    pub fn split(self) -> (FrameReader, FrameWriter) {
        let (reader_half, writer_half) = self.socket_stream.split();
        (
            FrameReader {
                reader_half: Box::new(LocalSocketReader::from_socket_stream(
                    reader_half,
                    #[cfg(windows)]
                    self.pipe_read_watch,
                )),
                is_closed: self.is_read_closed,
                is_keepalive_skipped: false,
                work_progress: None,
            },
            FrameWriter::from_writer_half(Box::new(LocalSocketWriter::from_socket_stream(
                writer_half,
            ))),
        )
    }

    /// Write `request_bytes`, then read until `answer_bytes` is full, with no
    /// frame shape, and close the connection. Both end by `deadline`.
    ///
    /// # Errors
    /// [`io::ErrorKind::TimedOut`] once `deadline` passes,
    /// [`io::ErrorKind::UnexpectedEof`] when the peer closes before
    /// `answer_bytes` is full, and every other failure of the write or the read.
    pub fn exchange_bytes_before(
        self,
        request_bytes: &[u8],
        answer_bytes: &mut [u8],
        deadline: Instant,
    ) -> io::Result<()> {
        let (reader_half, writer_half) = self.socket_stream.split();
        let mut reader = LocalSocketReader::from_socket_stream(
            reader_half,
            #[cfg(windows)]
            self.pipe_read_watch,
        );
        let mut writer = LocalSocketWriter::from_socket_stream(writer_half);
        reader.set_deadline(Some(deadline));
        writer.set_deadline(Some(deadline));
        writer.write_all(request_bytes)?;
        reader.read_exact(answer_bytes)
    }

    /// Split the connection into its reading and its writing half, with no
    /// framing: each half carries the bytes as they arrive and as they are
    /// written.
    ///
    /// The connection is consumed.
    #[must_use]
    pub fn split_raw(self) -> (RawReader, RawWriter) {
        let (reader_half, writer_half) = self.socket_stream.split();
        (
            RawReader {
                socket_stream: reader_half,
                #[cfg(windows)]
                pipe_read_watch: self.pipe_read_watch,
            },
            RawWriter(writer_half),
        )
    }
}

/// A local socket end this process writes to: a whole [`Connection`]'s
/// socket, or one half of a split one.
///
/// The socket is held in an [`Arc`], so the reading half and the writing half
/// use the same socket. Dropping the end closes it at once, unless the other
/// half still holds it. On Windows the drop first marks the bytes written to
/// the named pipe end as flushed
/// ([`mark_written_bytes_flushed`]), and `interprocess` then closes the pipe
/// with no wait. The peer still reads every byte written before the close,
/// then the end of the stream.
///
/// Example: a session drops its end of a client's connection right after it
/// writes `Detached`. The drop returns before the client reads anything, and
/// the client still reads `Detached`, then the end of the stream.
#[derive(Debug)]
struct WritableSocketEnd {
    /// The socket. `None` only once [`split`](Self::split) took it.
    socket_stream: Option<Arc<socket::Stream>>,
    /// The pipe's write direction, shared with every [`ConnectionCloser`].
    /// Each write runs through it ([`PipeDirectionWatch::run_pipe_step`]).
    #[cfg(windows)]
    pipe_write_watch: Arc<PipeDirectionWatch>,
}

impl WritableSocketEnd {
    /// Hold `socket_stream`, with its write direction open.
    fn from_socket_stream(socket_stream: socket::Stream) -> Self {
        #[cfg(windows)]
        let socket::Stream::NamedPipe(pipe_stream) = &socket_stream;
        #[cfg(windows)]
        let pipe_write_watch = Arc::new(PipeDirectionWatch::from_pipe_handle(PipeHandle(
            pipe_stream.inner().as_handle().as_raw_handle(),
        )));
        WritableSocketEnd {
            socket_stream: Some(Arc::new(socket_stream)),
            #[cfg(windows)]
            pipe_write_watch,
        }
    }

    /// Share the socket with a reading half, and keep this end for writing.
    fn split(mut self) -> (Arc<socket::Stream>, WritableSocketEnd) {
        let socket_stream = self
            .socket_stream
            .take()
            .expect("the socket is held until the end is split");
        let recv_stream = Arc::clone(&socket_stream);
        (
            recv_stream,
            WritableSocketEnd {
                socket_stream: Some(socket_stream),
                #[cfg(windows)]
                pipe_write_watch: Arc::clone(&self.pipe_write_watch),
            },
        )
    }
}

impl Deref for WritableSocketEnd {
    type Target = socket::Stream;

    fn deref(&self) -> &socket::Stream {
        self.socket_stream
            .as_ref()
            .expect("the socket is held until the end is split")
    }
}

impl Write for WritableSocketEnd {
    /// Write `write_bytes` to the socket, as [`write_to_socket_end`] states.
    fn write(&mut self, write_bytes: &[u8]) -> io::Result<usize> {
        write_to_socket_end(self, write_bytes)
    }

    /// Return `Ok` at once: a write hands its bytes to the OS, and this end
    /// holds none of them.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &WritableSocketEnd {
    /// Write `write_bytes` to the socket, as [`write_to_socket_end`] states.
    fn write(&mut self, write_bytes: &[u8]) -> io::Result<usize> {
        write_to_socket_end(self, write_bytes)
    }

    /// Return `Ok` at once: a write hands its bytes to the OS, and this end
    /// holds none of them.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write `write_bytes` to the socket of `socket_end`. On Windows the write
/// runs through the pipe's write direction
/// ([`PipeDirectionWatch::run_pipe_step`]): a write direction a
/// [`ConnectionCloser`] closed fails with
/// [`build_write_direction_closed_error`].
fn write_to_socket_end(socket_end: &WritableSocketEnd, write_bytes: &[u8]) -> io::Result<usize> {
    let mut socket_stream: &socket::Stream = socket_end;
    #[cfg(unix)]
    {
        socket_stream.write(write_bytes)
    }
    #[cfg(windows)]
    {
        socket_end.pipe_write_watch.run_pipe_step(
            || socket_stream.write(write_bytes),
            build_write_direction_closed_error,
        )
    }
}

#[cfg(windows)]
impl Drop for WritableSocketEnd {
    /// Mark the bytes written to the end as flushed. The end then closes with
    /// no wait.
    fn drop(&mut self) {
        if let Some(socket_stream) = &self.socket_stream {
            mark_written_bytes_flushed(socket_stream);
        }
    }
}

/// Mark every byte written to `socket_stream`'s named pipe end as flushed.
/// Dropping the pipe then closes it at once.
#[cfg(windows)]
fn mark_written_bytes_flushed(socket_stream: &socket::Stream) {
    let socket::Stream::NamedPipe(pipe_stream) = socket_stream;
    pipe_stream.inner().assume_flushed();
}

/// A stream half that can be told when its reads and writes must give up.
pub trait Deadlined: Send {
    /// Every read and write after this finishes by `deadline`, or blocks for as long
    /// as it takes when `deadline` is `None`.
    fn set_deadline(&mut self, deadline: Option<Instant>);

    /// Every socket call after this that gets or takes no byte for
    /// `idle_timeout` ends with a timeout, or waits for as long as it takes
    /// when `idle_timeout` is `None`. A half that makes several socket calls
    /// for one read or write gives each socket call its own `idle_timeout`.
    /// Each socket call ends by the instant [`compute_step_deadline`] gives
    /// when it starts.
    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>);

    /// A second handle on the TCP send queue of a half that writes to a TCP
    /// socket through TLS. `None` for every other half.
    fn watch_send_queue(&self) -> Option<SendQueueWatch> {
        None
    }
}

/// The least time left a step under a deadline starts with: 1 ms. Less time
/// left than this counts as no time left.
const MINIMUM_STEP_REMAINING_DURATION: Duration = Duration::from_millis(1);

/// The time left until `deadline`. A read or write under `deadline` runs out
/// of time once this fails.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time` when
/// less than 1 ms is left.
pub fn compute_remaining_duration_until(deadline: Instant) -> io::Result<Duration> {
    let remaining_duration = deadline.saturating_duration_since(Instant::now());
    if remaining_duration < MINIMUM_STEP_REMAINING_DURATION {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "this step ran out of time",
        ));
    }
    Ok(remaining_duration)
}

/// The instant one socket call that starts now must end by: the earlier of
/// `deadline` and the time now plus `idle_timeout`, or `None` when neither
/// limits it. An `idle_timeout` too large to add to the time now limits
/// nothing.
///
/// Example: a deadline 10 seconds away and a 30-second idle timeout give the
/// deadline. A deadline 60 seconds away and the same idle timeout give the
/// time now plus 30 seconds.
#[must_use]
pub fn compute_step_deadline(
    deadline: Option<Instant>,
    idle_timeout: Option<Duration>,
) -> Option<Instant> {
    let idle_deadline =
        idle_timeout.and_then(|idle_timeout| Instant::now().checked_add(idle_timeout));
    match (deadline, idle_deadline) {
        (Some(deadline), Some(idle_deadline)) => Some(deadline.min(idle_deadline)),
        (Some(deadline), None) => Some(deadline),
        (None, idle_deadline) => idle_deadline,
    }
}

/// The reading half of a split local socket [`Connection`]. A read under a
/// deadline or an idle timeout ends by the earlier of the deadline and the
/// time the read starts plus the idle timeout; a read with neither blocks for
/// as long as it takes.
///
/// A read that runs out of time is [`io::ErrorKind::TimedOut`] with the text
/// `this step ran out of time`.
struct LocalSocketReader {
    /// Dropped before `socket_stream`: its thread stops before the pipe closes.
    #[cfg(windows)]
    pipe_step_canceller: PipeStepCanceller,
    /// The pipe's read direction, shared with the connection's
    /// [`ReadCloser`]s.
    #[cfg(windows)]
    pipe_read_watch: Arc<PipeDirectionWatch>,
    /// The socket, shared with the connection's writing half.
    socket_stream: Arc<socket::Stream>,
    /// When every read must be finished by, or `None` for no limit.
    deadline: Option<Instant>,
    /// The longest one read waits for a byte, or `None` for no limit.
    idle_timeout: Option<Duration>,
}

impl LocalSocketReader {
    /// A reader over `socket_stream` with no deadline and no idle timeout. On
    /// Windows each read runs through `pipe_read_watch`, the read direction of
    /// the pipe `socket_stream` reads.
    fn from_socket_stream(
        socket_stream: Arc<socket::Stream>,
        #[cfg(windows)] pipe_read_watch: Arc<PipeDirectionWatch>,
    ) -> LocalSocketReader {
        LocalSocketReader {
            #[cfg(windows)]
            pipe_step_canceller: PipeStepCanceller::from_pipe_handle(pipe_read_watch.pipe_handle),
            #[cfg(windows)]
            pipe_read_watch,
            socket_stream,
            deadline: None,
            idle_timeout: None,
        }
    }
}

impl Deadlined for LocalSocketReader {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.idle_timeout = idle_timeout;
    }
}

impl Read for LocalSocketReader {
    /// Read from the socket. Under a deadline or an idle timeout the read ends
    /// by the instant [`compute_step_deadline`] gives when it starts.
    ///
    /// On Unix the read waits in `poll` ([`read_socket_bytes_before`]). On
    /// Windows the read runs while
    /// `PipeStepCanceller` watches that instant, and runs through the pipe's
    /// `PipeDirectionWatch`: a read direction a [`ReadCloser`] closed gives
    /// `Ok(0)`.
    ///
    /// # Errors
    /// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time`
    /// once that instant is reached; otherwise the read's own failure.
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        let step_deadline = compute_step_deadline(self.deadline, self.idle_timeout);
        #[cfg(unix)]
        {
            read_socket_bytes_before(
                get_unix_stream(&self.socket_stream),
                read_buffer,
                step_deadline,
            )
        }
        #[cfg(windows)]
        {
            let Some(step_deadline) = step_deadline else {
                return self.pipe_read_watch.run_pipe_step(
                    || {
                        let mut socket_stream = &*self.socket_stream;
                        socket_stream.read(read_buffer)
                    },
                    || Ok(0),
                );
            };
            let socket_stream = &*self.socket_stream;
            let pipe_read_watch = &self.pipe_read_watch;
            self.pipe_step_canceller
                .run_pipe_step_until(step_deadline, || {
                    pipe_read_watch.run_pipe_step(
                        || {
                            let mut socket_stream_reference = socket_stream;
                            socket_stream_reference.read(read_buffer)
                        },
                        || Ok(0),
                    )
                })
        }
    }
}

/// The writing half of a split local socket [`Connection`]. A write under a
/// deadline or an idle timeout ends by the earlier of the deadline and the
/// time the write starts plus the idle timeout; a write with neither blocks
/// for as long as it takes.
///
/// A write that runs out of time is [`io::ErrorKind::TimedOut`] with the text
/// `this step ran out of time`.
struct LocalSocketWriter {
    /// Dropped before `socket_stream`: its thread stops before the pipe closes.
    #[cfg(windows)]
    pipe_step_canceller: PipeStepCanceller,
    /// The socket, shared with the connection's reading half.
    socket_stream: WritableSocketEnd,
    /// When every write must be finished by, or `None` for no limit.
    deadline: Option<Instant>,
    /// The longest one write waits for the socket to take a byte, or `None`
    /// for no limit.
    idle_timeout: Option<Duration>,
}

impl LocalSocketWriter {
    /// A writer over `socket_stream` with no deadline and no idle timeout.
    fn from_socket_stream(socket_stream: WritableSocketEnd) -> LocalSocketWriter {
        #[cfg(windows)]
        let socket::Stream::NamedPipe(pipe_stream) = &*socket_stream;
        LocalSocketWriter {
            #[cfg(windows)]
            pipe_step_canceller: PipeStepCanceller::from_pipe_handle(PipeHandle(
                pipe_stream.inner().as_handle().as_raw_handle(),
            )),
            socket_stream,
            deadline: None,
            idle_timeout: None,
        }
    }
}

impl Deadlined for LocalSocketWriter {
    /// Store `deadline`. On Unix `None` also clears the socket's send timeout;
    /// a failure to clear it is ignored.
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        #[cfg(unix)]
        if deadline.is_none() {
            let _ = self.socket_stream.set_send_timeout(None);
        }
    }

    /// Store `idle_timeout`. On Unix `None` also clears the socket's send
    /// timeout; a failure to clear it is ignored.
    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.idle_timeout = idle_timeout;
        #[cfg(unix)]
        if idle_timeout.is_none() {
            let _ = self.socket_stream.set_send_timeout(None);
        }
    }
}

impl Write for LocalSocketWriter {
    /// Write to the socket. Under a deadline or an idle timeout the write ends
    /// by the instant [`compute_step_deadline`] gives when it starts.
    ///
    /// On Unix each attempt first sets the socket's send timeout to the time
    /// left, and a timed-out attempt ([`is_io_timeout`]) is made again with
    /// the new time left. A timeout the socket refuses leaves the attempt to
    /// run without it: macOS refuses it on a socket whose peer has closed, and
    /// a write there fails at once. On Windows the write runs while
    /// `PipeStepCanceller` watches that instant.
    ///
    /// # Errors
    /// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time`
    /// once that instant is reached; otherwise the write's own failure.
    fn write(&mut self, write_bytes: &[u8]) -> io::Result<usize> {
        let Some(step_deadline) = compute_step_deadline(self.deadline, self.idle_timeout) else {
            return self.socket_stream.write(write_bytes);
        };
        let socket_stream = &self.socket_stream;
        #[cfg(unix)]
        {
            let mut socket_stream_reference = socket_stream;
            loop {
                let remaining_duration = compute_remaining_duration_until(step_deadline)?;
                let _ = socket_stream.set_send_timeout(Some(remaining_duration));
                match socket_stream_reference.write(write_bytes) {
                    Err(write_error) if is_io_timeout(&write_error) => {}
                    write_outcome => return write_outcome,
                }
            }
        }
        #[cfg(windows)]
        {
            self.pipe_step_canceller
                .run_pipe_step_until(step_deadline, || {
                    let mut socket_stream_reference = socket_stream;
                    socket_stream_reference.write(write_bytes)
                })
        }
    }

    /// Return `Ok` at once, as [`WritableSocketEnd`]'s flush does.
    fn flush(&mut self) -> io::Result<()> {
        self.socket_stream.flush()
    }
}

/// The id the next pipe step on any thread of this process takes. Ids start
/// at 1 and count up.
#[cfg(windows)]
static NEXT_PIPE_STEP_ID: AtomicUsize = AtomicUsize::new(1);

#[cfg(windows)]
thread_local! {
    /// The pipe step running on this thread, or `None` between steps.
    static RUNNING_PIPE_STEP: Cell<Option<PipeStep>> = const { Cell::new(None) };
    /// This thread's own handle with the `THREAD_SET_CONTEXT` right, opened
    /// at the thread's first pipe step and closed when the thread ends.
    static PIPE_STEP_THREAD_HANDLE: RefCell<Option<OwnedHandle>> = const { RefCell::new(None) };
}

/// A named pipe's handle, carried to the thread of a [`PipeStepCanceller`]
/// and held by a [`PipeDirectionWatch`] and by the pipe step running on a thread.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PipeHandle(pub(crate) HANDLE);

// SAFETY: a pipe handle names a kernel object; any thread of the process may
// hold it. Only the thread that runs a step on the pipe passes it to
// `CancelIo`.
#[cfg(windows)]
unsafe impl Send for PipeHandle {}

// SAFETY: the handle is only ever copied and passed by value to `CancelIo`.
#[cfg(windows)]
unsafe impl Sync for PipeHandle {}

/// A thread's own handle with the `THREAD_SET_CONTEXT` right, as
/// `PIPE_STEP_THREAD_HANDLE` holds it.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PipeStepThreadHandle(HANDLE);

// SAFETY: a thread handle names a kernel object; any thread of the process
// may pass it to `QueueUserAPC`.
#[cfg(windows)]
unsafe impl Send for PipeStepThreadHandle {}

// SAFETY: the handle is only ever passed by value to `QueueUserAPC`, which
// any thread may call at the same time as another.
#[cfg(windows)]
unsafe impl Sync for PipeStepThreadHandle {}

/// One read or write on a named pipe, as `RUNNING_PIPE_STEP` holds it on the
/// thread that runs it.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PipeStep {
    /// The pipe the step reads or writes.
    pipe_handle: PipeHandle,
    /// The step's id, from `NEXT_PIPE_STEP_ID`.
    step_id: usize,
}

/// What another thread cancels one pipe step with
/// ([`queue_pipe_step_cancel`]): the thread that runs the step, and the
/// step's id.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PipeStepTarget {
    /// The thread that runs the step.
    thread_handle: PipeStepThreadHandle,
    /// The step's id, from `NEXT_PIPE_STEP_ID`.
    step_id: usize,
}

/// The pipe step recorded as running on this thread from [`start_pipe_step`]
/// until the guard that recorded it drops.
#[cfg(windows)]
struct PipeStepGuard {
    /// What cancels the step.
    pipe_step_target: PipeStepTarget,
    /// Whether this guard recorded the step, and clears it when it drops.
    is_recording_guard: bool,
}

#[cfg(windows)]
impl Drop for PipeStepGuard {
    /// Clear the step this guard recorded. A guard that found the step
    /// already running clears nothing.
    fn drop(&mut self) {
        if self.is_recording_guard {
            RUNNING_PIPE_STEP.with(|running_pipe_step| running_pipe_step.set(None));
        }
    }
}

/// Record a step on `pipe_handle` as running on this thread, and return the
/// guard that holds what cancels it. A step already running on this thread
/// keeps its id: a read under a deadline that also runs through the pipe's
/// read direction is one step.
///
/// # Errors
/// The failure of `DuplicateHandle` when this thread's own handle is opened,
/// at the thread's first pipe step.
#[cfg(windows)]
fn start_pipe_step(pipe_handle: PipeHandle) -> io::Result<PipeStepGuard> {
    let thread_handle = resolve_pipe_step_thread_handle()?;
    if let Some(running_pipe_step) = RUNNING_PIPE_STEP.with(Cell::get) {
        return Ok(PipeStepGuard {
            pipe_step_target: PipeStepTarget {
                thread_handle,
                step_id: running_pipe_step.step_id,
            },
            is_recording_guard: false,
        });
    }
    let step_id = NEXT_PIPE_STEP_ID.fetch_add(1, Ordering::Relaxed);
    RUNNING_PIPE_STEP.with(|running_pipe_step| {
        running_pipe_step.set(Some(PipeStep {
            pipe_handle,
            step_id,
        }));
    });
    Ok(PipeStepGuard {
        pipe_step_target: PipeStepTarget {
            thread_handle,
            step_id,
        },
        is_recording_guard: true,
    })
}

/// This thread's own handle with the `THREAD_SET_CONTEXT` right, from
/// `PIPE_STEP_THREAD_HANDLE`, opened with `DuplicateHandle` on the first
/// call on this thread.
///
/// # Errors
/// The failure of `DuplicateHandle`.
#[cfg(windows)]
fn resolve_pipe_step_thread_handle() -> io::Result<PipeStepThreadHandle> {
    PIPE_STEP_THREAD_HANDLE.with(|pipe_step_thread_handle| {
        let mut opened_thread_handle = pipe_step_thread_handle.borrow_mut();
        if let Some(thread_handle) = opened_thread_handle.as_ref() {
            return Ok(PipeStepThreadHandle(thread_handle.as_raw_handle()));
        }
        let mut duplicated_thread_handle: HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` and `GetCurrentThread` give pseudo
        // handles that are always valid, and `duplicated_thread_handle` is a
        // valid place for the new handle.
        let is_duplicated = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentThread(),
                GetCurrentProcess(),
                &mut duplicated_thread_handle,
                THREAD_SET_CONTEXT,
                0,
                0,
            )
        };
        if is_duplicated == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `DuplicateHandle` succeeded, so the handle is open and
        // owned by nothing else.
        let thread_handle = unsafe { OwnedHandle::from_raw_handle(duplicated_thread_handle) };
        let raw_thread_handle = PipeStepThreadHandle(thread_handle.as_raw_handle());
        *opened_thread_handle = Some(thread_handle);
        Ok(raw_thread_handle)
    })
}

/// Queue [`cancel_running_pipe_step`] on the thread of `pipe_step_target`,
/// with the step's id. The call runs when that thread next waits in an
/// alertable wait, the wait each pipe read and write runs in.
///
/// The caller holds the lock under which the step is recorded as running.
#[cfg(windows)]
fn queue_pipe_step_cancel(pipe_step_target: PipeStepTarget) {
    // SAFETY: the step is recorded as running under the lock the caller
    // holds, so its thread runs, and the thread's handle in
    // `PIPE_STEP_THREAD_HANDLE` is open.
    unsafe {
        QueueUserAPC(
            Some(cancel_running_pipe_step),
            pipe_step_target.thread_handle.0,
            pipe_step_target.step_id,
        )
    };
}

/// The call [`queue_pipe_step_cancel`] queues. When the step running on this
/// thread has the id `step_id`, `CancelIo` cancels the reads and writes this
/// thread started on that step's pipe, and they end with
/// `ERROR_OPERATION_ABORTED`. Any other step, or no step, is left running.
#[cfg(windows)]
unsafe extern "system" fn cancel_running_pipe_step(step_id: usize) {
    let Ok(Some(running_pipe_step)) = RUNNING_PIPE_STEP.try_with(Cell::get) else {
        return;
    };
    if running_pipe_step.step_id == step_id {
        // SAFETY: the step runs on this thread, so the half that owns its
        // pipe is borrowed, and the handle is open.
        unsafe { CancelIo(running_pipe_step.pipe_handle.0) };
    }
}

/// What a [`PipeStepCanceller`] and its thread share.
#[cfg(windows)]
#[derive(Default)]
struct PipeStepWatch {
    /// The step running now under a deadline, or `None` while no step under
    /// a deadline runs.
    running_deadlined_step: Option<DeadlinedPipeStep>,
    /// Set when the half is dropped; the thread then ends without touching the
    /// pipe again.
    is_half_dropped: bool,
}

/// A pipe step under a deadline, as [`PipeStepWatch`] holds it.
#[cfg(windows)]
struct DeadlinedPipeStep {
    /// When the step must be finished by.
    deadline: Instant,
    /// What cancels the step.
    pipe_step_target: PipeStepTarget,
    /// Set once the thread has queued the step's cancel.
    is_cancel_queued: bool,
}

/// The canceller of one named pipe half's steps: a thread that queues the
/// cancel of the step running on the half ([`queue_pipe_step_cancel`]) once
/// its deadline passes.
///
/// The cancel ends only that step's read or write. A read or write the other
/// half of the same pipe waits in keeps waiting.
///
/// The thread starts with the first step under a deadline, and ends once the
/// half is dropped.
#[cfg(windows)]
struct PipeStepCanceller {
    /// The pipe the half's steps run on.
    pipe_handle: PipeHandle,
    /// The step running now and whether the half is dropped, with the signal
    /// that wakes the thread when either changes.
    shared_step_watch: Arc<(Mutex<PipeStepWatch>, Condvar)>,
    /// Whether the thread runs.
    is_thread_started: bool,
}

#[cfg(windows)]
impl PipeStepCanceller {
    /// A canceller for `pipe_handle`, with no thread started.
    fn from_pipe_handle(pipe_handle: PipeHandle) -> PipeStepCanceller {
        PipeStepCanceller {
            pipe_handle,
            shared_step_watch: Arc::new((Mutex::new(PipeStepWatch::default()), Condvar::new())),
            is_thread_started: false,
        }
    }

    /// Run `run_step` on the pipe so that it ends by `deadline`: the thread
    /// cancels it once the deadline passes.
    ///
    /// # Errors
    /// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time`
    /// when less than 1 ms is left before the step, or when the step fails with
    /// less than 1 ms left; otherwise the failure of starting the thread or of
    /// recording the step ([`start_pipe_step`]), or the step's own failure.
    fn run_pipe_step_until<StepOutput>(
        &mut self,
        deadline: Instant,
        run_step: impl FnOnce() -> io::Result<StepOutput>,
    ) -> io::Result<StepOutput> {
        compute_remaining_duration_until(deadline)?;
        self.start_canceller_thread()?;
        let pipe_step_guard = start_pipe_step(self.pipe_handle)?;
        self.set_running_deadlined_step(Some(DeadlinedPipeStep {
            deadline,
            pipe_step_target: pipe_step_guard.pipe_step_target,
            is_cancel_queued: false,
        }));
        let step_outcome = run_step();
        self.set_running_deadlined_step(None);
        drop(pipe_step_guard);
        if step_outcome.is_err() {
            compute_remaining_duration_until(deadline)?;
        }
        step_outcome
    }

    /// Start the thread, once.
    ///
    /// # Errors
    /// Returns the failure of starting the thread.
    fn start_canceller_thread(&mut self) -> io::Result<()> {
        if self.is_thread_started {
            return Ok(());
        }
        let shared_step_watch = Arc::clone(&self.shared_step_watch);
        std::thread::Builder::new()
            .name("koshi-pipe-deadline".to_string())
            .spawn(move || run_pipe_step_canceller(&shared_step_watch))?;
        self.is_thread_started = true;
        Ok(())
    }

    /// Record `running_deadlined_step` as the step running now under a
    /// deadline, and wake the thread.
    fn set_running_deadlined_step(&self, running_deadlined_step: Option<DeadlinedPipeStep>) {
        let (step_watch, step_watch_changed) = &*self.shared_step_watch;
        step_watch
            .lock()
            .expect("pipe step watch")
            .running_deadlined_step = running_deadlined_step;
        step_watch_changed.notify_one();
    }
}

#[cfg(windows)]
impl Drop for PipeStepCanceller {
    /// Mark the half dropped and wake the thread, which ends without touching
    /// the pipe again.
    fn drop(&mut self) {
        let (step_watch, step_watch_changed) = &*self.shared_step_watch;
        step_watch.lock().expect("pipe step watch").is_half_dropped = true;
        step_watch_changed.notify_one();
    }
}

/// The body of a [`PipeStepCanceller`]'s thread: wait for a step under a
/// deadline, then queue its cancel ([`queue_pipe_step_cancel`]) once its
/// deadline has passed, once per step. Ends once the half is dropped.
///
/// The cancel is queued while the watch is locked, so it is never queued for
/// a step that has already ended.
#[cfg(windows)]
fn run_pipe_step_canceller(shared_step_watch: &(Mutex<PipeStepWatch>, Condvar)) {
    let (step_watch, step_watch_changed) = shared_step_watch;
    let mut step_watch_guard = step_watch.lock().expect("pipe step watch");
    while !step_watch_guard.is_half_dropped {
        let mut wait_duration = None;
        if let Some(running_deadlined_step) = &mut step_watch_guard.running_deadlined_step {
            let now = Instant::now();
            if now < running_deadlined_step.deadline {
                wait_duration = Some(running_deadlined_step.deadline - now);
            } else if !running_deadlined_step.is_cancel_queued {
                queue_pipe_step_cancel(running_deadlined_step.pipe_step_target);
                running_deadlined_step.is_cancel_queued = true;
            }
        }
        step_watch_guard = match wait_duration {
            None => step_watch_changed
                .wait(step_watch_guard)
                .expect("pipe step watch"),
            Some(wait_duration) => {
                step_watch_changed
                    .wait_timeout(step_watch_guard, wait_duration)
                    .expect("pipe step watch")
                    .0
            }
        };
    }
}

/// What one pausable pipe step reports when it ends
/// ([`PipeDirectionWatch::run_pausable_pipe_step`]).
#[cfg(windows)]
#[derive(Debug)]
pub(crate) enum PausablePipeStepOutcome {
    /// The step finished: this many bytes moved, from the overlapped
    /// result. Zero on a read means the end of the stream.
    Completed(usize),
    /// A pause cancelled the step after it moved this many bytes, from
    /// the overlapped result. More than zero.
    MovedBeforePause(usize),
    /// A pause cancelled the step while it waited, or the direction stood
    /// paused before the step started: no byte moved.
    PausedWhileWaiting,
    /// The step failed with this error.
    Failed(io::Error),
}

/// One direction of a named pipe, its reads or its writes, shared by every
/// handle that runs a step in that direction or closes it. The read
/// direction is shared by the [`Connection`], the reading half it splits into,
/// and every [`ReadCloser`] and [`ConnectionCloser`] taken from it. The write
/// direction is shared by the connection's writing end and every
/// [`ConnectionCloser`].
///
/// Each step on the pipe in this direction runs through
/// [`run_pipe_step`](Self::run_pipe_step).
/// [`close_direction`](Self::close_direction) ends the step that runs at that
/// moment, and every step from then on gives the closed outcome its caller
/// names: `Ok(0)`, the end of the stream, for a read, and a `BrokenPipe`
/// failure for a write ([`build_write_direction_closed_error`]).
///
/// Example: a session's reading thread waits in a read on a client's pipe, and
/// the session's writing thread closes the read direction. The read ends with
/// `Ok(0)`, and the reading thread sees the end of the stream.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct PipeDirectionWatch {
    /// The pipe the steps run on.
    pipe_handle: PipeHandle,
    /// Whether the direction is closed and which step runs, under one lock.
    direction_state: Mutex<PipeDirectionState>,
}

/// What a [`PipeDirectionWatch`] holds under its lock.
#[cfg(windows)]
#[derive(Debug, Default)]
struct PipeDirectionState {
    /// Set by [`PipeDirectionWatch::close_direction`]; never cleared.
    is_direction_closed: bool,
    /// Set by [`PipeDirectionWatch::pause_direction`]; never cleared. A
    /// paused watch belongs to a process image that is ending or has
    /// handed its socket over; no step runs on it again.
    is_direction_paused: bool,
    /// What cancels the step that runs on the pipe in this direction, or
    /// `None` while no step runs.
    running_step: Option<PipeStepTarget>,
}

#[cfg(windows)]
impl PipeDirectionWatch {
    /// A watch over one direction of `pipe_handle`, open and with no step
    /// running.
    pub(crate) fn from_pipe_handle(pipe_handle: PipeHandle) -> PipeDirectionWatch {
        PipeDirectionWatch {
            pipe_handle,
            direction_state: Mutex::new(PipeDirectionState::default()),
        }
    }

    /// Run `run_step`, one read or write on the pipe. A direction closed
    /// before the step starts gives `build_closed_outcome()` and runs no step.
    /// A step that ends while the direction is closed gives
    /// `build_closed_outcome()`, whatever it read, wrote or failed with.
    ///
    /// # Errors
    /// The failure of recording the step ([`start_pipe_step`]), the closed
    /// outcome, or the step's own failure.
    pub(crate) fn run_pipe_step(
        &self,
        run_step: impl FnOnce() -> io::Result<usize>,
        build_closed_outcome: impl Fn() -> io::Result<usize>,
    ) -> io::Result<usize> {
        let pipe_step_guard = {
            let mut direction_state = self.lock_direction_state();
            if direction_state.is_direction_closed {
                return build_closed_outcome();
            }
            let pipe_step_guard = start_pipe_step(self.pipe_handle)?;
            direction_state.running_step = Some(pipe_step_guard.pipe_step_target);
            pipe_step_guard
        };
        let step_outcome = run_step();
        let mut direction_state = self.lock_direction_state();
        direction_state.running_step = None;
        drop(pipe_step_guard);
        if direction_state.is_direction_closed {
            return build_closed_outcome();
        }
        step_outcome
    }

    /// Pause the direction, and return at once. A step that runs is cancelled
    /// on its own thread ([`queue_pipe_step_cancel`]); the step reports the
    /// bytes it moved before the cancel through
    /// [`PausablePipeStepOutcome::MovedBeforePause`] when it ran through
    /// [`run_pausable_pipe_step`](Self::run_pausable_pipe_step), never the
    /// closed outcome. A step in the other direction keeps running until
    /// its own pause.
    pub(crate) fn pause_direction(&self) {
        let mut direction_state = self.lock_direction_state();
        direction_state.is_direction_paused = true;
        if let Some(running_step) = direction_state.running_step {
            queue_pipe_step_cancel(running_step);
        }
    }

    /// Whether [`pause_direction`](Self::pause_direction) ran.
    #[must_use]
    pub(crate) fn is_direction_paused(&self) -> bool {
        self.lock_direction_state().is_direction_paused
    }

    /// Run `run_step`, one pausable read or write on the pipe, and return
    /// the outcome the step itself reports. A direction closed before the
    /// step starts gives `build_closed_outcome()` and runs no step. A step
    /// that completed before a pause reports its full count through
    /// [`PausablePipeStepOutcome::Completed`].
    ///
    /// # Errors
    /// The failure of recording the step ([`start_pipe_step`]).
    pub(crate) fn run_pausable_pipe_step(
        &self,
        run_step: impl FnOnce() -> PausablePipeStepOutcome,
        build_closed_outcome: impl Fn() -> PausablePipeStepOutcome,
    ) -> io::Result<PausablePipeStepOutcome> {
        let pipe_step_guard = {
            let mut direction_state = self.lock_direction_state();
            if direction_state.is_direction_closed {
                return Ok(build_closed_outcome());
            }
            if direction_state.is_direction_paused {
                return Ok(PausablePipeStepOutcome::PausedWhileWaiting);
            }
            let pipe_step_guard = start_pipe_step(self.pipe_handle)?;
            direction_state.running_step = Some(pipe_step_guard.pipe_step_target);
            pipe_step_guard
        };
        let step_outcome = run_step();
        let mut direction_state = self.lock_direction_state();
        direction_state.running_step = None;
        let is_direction_closed = direction_state.is_direction_closed;
        drop(direction_state);
        drop(pipe_step_guard);
        if is_direction_closed {
            return Ok(build_closed_outcome());
        }
        Ok(step_outcome)
    }

    /// Close the direction, and return at once. A step that runs is cancelled
    /// on its own thread ([`queue_pipe_step_cancel`]), and ends with the
    /// closed outcome. A step in the other direction keeps running.
    pub(crate) fn close_direction(&self) {
        let mut direction_state = self.lock_direction_state();
        direction_state.is_direction_closed = true;
        if let Some(running_step) = direction_state.running_step {
            queue_pipe_step_cancel(running_step);
        }
    }

    /// Lock the watch's state.
    ///
    /// # Panics
    /// When a thread panicked while it held the lock.
    fn lock_direction_state(&self) -> MutexGuard<'_, PipeDirectionState> {
        self.direction_state.lock().expect("pipe direction watch")
    }
}

/// The failure of a write on a pipe whose write direction a
/// [`ConnectionCloser`] closed: `BrokenPipe` with the text `the write
/// direction is closed`.
#[cfg(windows)]
pub(crate) fn build_write_direction_closed_error() -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the write direction is closed",
    ))
}

/// A whole [`Connection`]'s pipe, read with each read run through the
/// connection's [`PipeDirectionWatch`].
#[cfg(windows)]
struct WatchedPipeReader<'connection> {
    /// The connection's pipe.
    socket_stream: &'connection socket::Stream,
    /// The connection's read direction.
    pipe_read_watch: &'connection PipeDirectionWatch,
}

#[cfg(windows)]
impl Read for WatchedPipeReader<'_> {
    /// Read from the pipe, as [`PipeDirectionWatch::run_pipe_step`] states.
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        self.pipe_read_watch.run_pipe_step(
            || {
                let mut socket_stream = self.socket_stream;
                socket_stream.read(read_buffer)
            },
            || Ok(0),
        )
    }
}

/// The reading half of a stream, with a deadline and an idle timeout it may be
/// given later.
pub trait DeadlinedRead: Read + Deadlined {}
impl<T: Read + Deadlined> DeadlinedRead for T {}

/// The writing half of a stream, with a deadline and an idle timeout it may be
/// given later.
pub trait DeadlinedWrite: Write + Deadlined {}
impl<T: Write + Deadlined> DeadlinedWrite for T {}

/// Wrap a byte-stream pair as the two halves of a framed connection; a
/// stream that is not a local socket then speaks the same frame shape a
/// [`Connection`] does.
///
/// The reader starts open: no [`ReadCloser`] reaches these halves.
///
/// Each half keeps whatever deadline and idle timeout it already carries.
/// [`FrameReader::set_deadline`], [`FrameWriter::set_deadline`],
/// [`FrameReader::set_idle_timeout`] and [`FrameWriter::set_idle_timeout`]
/// reach it through the box.
#[must_use]
pub fn build_frame_halves(
    reader_half: Box<dyn DeadlinedRead>,
    writer_half: Box<dyn DeadlinedWrite>,
) -> (FrameReader, FrameWriter) {
    (
        FrameReader {
            reader_half,
            is_closed: Arc::new(AtomicBool::new(false)),
            is_keepalive_skipped: false,
            work_progress: None,
        },
        FrameWriter::from_writer_half(writer_half),
    )
}

/// A reading half that counts the reads that gave bytes.
struct CountedReader {
    /// The half that reads.
    reader_half: Box<dyn DeadlinedRead>,
    /// How many reads gave bytes.
    received_read_count: Arc<AtomicU64>,
}

impl Read for CountedReader {
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        let read_byte_count = self.reader_half.read(read_buffer)?;
        if read_byte_count > 0 {
            self.received_read_count.fetch_add(1, Ordering::SeqCst);
        }
        Ok(read_byte_count)
    }
}

impl Deadlined for CountedReader {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.reader_half.set_deadline(deadline);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.reader_half.set_idle_timeout(idle_timeout);
    }
}

/// The reading half of a split [`Connection`]. Sends nothing.
pub struct FrameReader {
    reader_half: Box<dyn DeadlinedRead>,
    /// Set by [`ReadCloser::close`]. Every read after it reports
    /// [`IpcError::Disconnected`] without touching the socket.
    is_closed: Arc<AtomicBool>,
    /// Set by [`FrameReader::skip_keepalive_frames`]. Every read after it
    /// reads past each keepalive frame.
    is_keepalive_skipped: bool,
    /// Set by [`FrameReader::skip_keepalive_frames`]. Each read marks it
    /// waiting for a frame until the read returns.
    work_progress: Option<WorkProgress>,
}

impl FrameReader {
    /// Give this half a deadline, or `None` to take its deadline away.
    ///
    /// Example — an attached client holds a deadline through the frames that
    /// join it to a session, and none afterwards.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.reader_half.set_deadline(deadline);
    }

    /// Give each socket read of this half at most `idle_timeout` to get a
    /// byte, or `None` to take the idle timeout away. A peer that sends
    /// nothing for `idle_timeout` ends the read with a timeout error, however
    /// long the whole frame takes to arrive. The deadline still applies: each
    /// socket read ends by the earlier of the deadline and the time it starts
    /// plus `idle_timeout`. An `idle_timeout` too large to add to the current
    /// time limits nothing.
    ///
    /// Example: with a 30-second idle timeout, a frame whose bytes arrive 10
    /// seconds apart is read whole, and a peer that sends nothing for 30
    /// seconds ends the read.
    pub fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.reader_half.set_idle_timeout(idle_timeout);
    }

    /// Add 1 to `received_read_count` for each read of this half that gives
    /// bytes, from here on. A frame that arrives in parts counts once or more
    /// for each part.
    #[must_use]
    pub fn count_received_reads(self, received_read_count: Arc<AtomicU64>) -> Self {
        FrameReader {
            reader_half: Box::new(CountedReader {
                reader_half: self.reader_half,
                received_read_count,
            }),
            ..self
        }
    }

    /// Read past every keepalive frame from here on: a binary frame with an
    /// empty payload, `80 00 00 00`, which [`FrameWriter::start_keepalive`]
    /// writes. Each read then gives the first other frame. Each keepalive
    /// frame's bytes count as bytes for the idle timeout.
    ///
    /// From here on, `work_progress` reports this reader waiting for a frame
    /// from the start of each read until the read returns
    /// ([`WorkProgress::is_reader_waiting`]).
    ///
    /// Example: the peer writes a keepalive frame, then `"hi"`.
    /// [`recv`](Self::recv) gives `"hi"`. Without this call it gives
    /// [`IpcError::UnexpectedBinaryFrame`].
    pub fn skip_keepalive_frames(&mut self, work_progress: &WorkProgress) {
        self.is_keepalive_skipped = true;
        self.work_progress = Some(work_progress.clone());
    }

    /// Stop marking reads in the [`WorkProgress`] that
    /// [`skip_keepalive_frames`](Self::skip_keepalive_frames) named. Reads
    /// still read past every keepalive frame.
    ///
    /// Example: a sender whose reads run on a thread of their own clears this,
    /// and marks its own waits with [`WorkProgress::set_reader_waiting`].
    pub fn clear_wait_report(&mut self) {
        self.work_progress = None;
    }

    /// Mark the reader waiting for a frame, or done waiting, in its
    /// [`WorkProgress`] when it has one.
    fn set_reader_waiting(&self, is_reader_waiting: bool) {
        if let Some(work_progress) = &self.work_progress {
            work_progress.set_reader_waiting(is_reader_waiting);
        }
    }
}

/// What one side of a framed connection reports to the keepalive thread of
/// its writer ([`FrameWriter::start_keepalive`]): how many steps of its work
/// finished, and whether its reader waits for a frame. Clones share one
/// report.
///
/// A step is one unit of work that ends: one block of a file read or hashed,
/// one file created, synced or moved, or one folder entry listed.
///
/// Example: a side hashes 3 MiB of a file in 1 MiB blocks and records 3
/// steps. Its keepalive thread sees the count move from 0 to 3.
#[derive(Debug, Clone, Default)]
pub struct WorkProgress {
    /// The report every clone shares.
    shared_progress: Arc<SharedWorkProgress>,
}

/// The report the clones of one [`WorkProgress`] share.
#[derive(Debug, Default)]
struct SharedWorkProgress {
    /// The steps finished so far.
    finished_step_count: AtomicU64,
    /// Whether the side's reader is inside a read.
    is_reader_waiting: AtomicBool,
}

impl WorkProgress {
    /// Add 1 to the steps finished.
    pub fn record_step(&self) {
        self.shared_progress
            .finished_step_count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// The steps finished so far.
    #[must_use]
    pub fn get_finished_step_count(&self) -> u64 {
        self.shared_progress
            .finished_step_count
            .load(Ordering::Relaxed)
    }

    /// Mark the side waiting for the other side's next frame, or done
    /// waiting. [`FrameReader::recv`] marks each read this way once
    /// [`FrameReader::skip_keepalive_frames`] named this report.
    pub fn set_reader_waiting(&self, is_reader_waiting: bool) {
        self.shared_progress
            .is_reader_waiting
            .store(is_reader_waiting, Ordering::SeqCst);
    }

    /// Whether the side's reader is inside a read
    /// ([`FrameReader::skip_keepalive_frames`]).
    #[must_use]
    pub fn is_reader_waiting(&self) -> bool {
        self.shared_progress
            .is_reader_waiting
            .load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for FrameReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameReader")
            .field("is_closed", &self.is_closed.load(Ordering::SeqCst))
            .finish()
    }
}

impl FrameReader {
    /// Read one frame and parse its message as `Message`. Blocks until a
    /// whole frame arrives. The peer closing its writing end, and a read direction
    /// this side closed, are both [`IpcError::Disconnected`].
    pub fn recv<Message: DeserializeOwned>(&mut self) -> Result<Message, IpcError> {
        if self.is_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        self.set_reader_waiting(true);
        let read_result = read_message(&mut self.reader_half, self.is_keepalive_skipped);
        self.set_reader_waiting(false);
        read_result
    }

    /// Read one frame and parse it as an [`Answer`] carrying `Response`, as
    /// [`parse_answer`] does. Blocks until a whole frame arrives. The peer
    /// closing its writing end, and a read direction this side closed, are both
    /// [`IpcError::Disconnected`].
    pub fn recv_answer<Response: DeserializeOwned>(
        &mut self,
    ) -> Result<Answer<Response>, IpcError> {
        if self.is_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        self.set_reader_waiting(true);
        let read_result = read_answer(&mut self.reader_half, self.is_keepalive_skipped);
        self.set_reader_waiting(false);
        read_result
    }

    /// Read one frame: a JSON frame parsed as `Message`, or a binary frame's
    /// payload. Blocks until a whole frame arrives. The peer closing its
    /// writing end, and a read direction this side closed, are both
    /// [`IpcError::Disconnected`].
    pub fn recv_message_or_binary<Message: DeserializeOwned>(
        &mut self,
    ) -> Result<ReceivedFrame<Message>, IpcError> {
        if self.is_closed.load(Ordering::SeqCst) {
            return Err(IpcError::Disconnected);
        }
        self.set_reader_waiting(true);
        let read_result = read_message_or_binary(&mut self.reader_half, self.is_keepalive_skipped);
        self.set_reader_waiting(false);
        read_result
    }
}

/// The handle on one connection's read direction, held by a thread other than
/// the one reading that connection. Taken with
/// [`Connection::create_read_closer`].
///
/// The handle keeps working after the connection is split: it closes the read
/// direction of a [`Connection`], and of the [`FrameReader`] or the
/// [`RawReader`] it splits into. A clone closes the same read direction.
///
/// On Unix the handle and its clones hold one duplicated descriptor of the
/// socket: the socket stays open until the connection and the last of them
/// are dropped.
#[derive(Debug, Clone)]
pub struct ReadCloser {
    /// Shared with the connection this handle came from.
    is_closed: Arc<AtomicBool>,
    /// The connection's socket, duplicated, shared with every clone. Both
    /// descriptors name one socket; shutting this one's read direction shuts
    /// the connection's.
    #[cfg(unix)]
    duplicated_socket: Arc<UnixStream>,
    /// The pipe's read direction, shared with the connection and the reading
    /// half it splits into.
    #[cfg(windows)]
    pipe_read_watch: Arc<PipeDirectionWatch>,
}

impl ReadCloser {
    /// Close the connection's read direction: every [`Connection::recv`] and
    /// [`FrameReader::recv`] from here reports [`IpcError::Disconnected`], and
    /// every [`RawReader`] read gives `Ok(0)`. A read the reader is already
    /// blocked in ends the same way.
    ///
    /// On Unix the socket's read direction is shut. On Windows the read
    /// waiting on the pipe is cancelled, as
    /// `PipeDirectionWatch::close_direction` states. On both, the close
    /// returns at once, and does not wait for that read to end. A write
    /// waiting on the pipe keeps waiting.
    ///
    /// The writing direction stays open: a write that starts after the close
    /// returns goes out.
    ///
    /// Closing an already-closed read direction changes nothing.
    pub fn close(&self) {
        self.is_closed.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        let _ = self.duplicated_socket.shutdown(Shutdown::Read);
        #[cfg(windows)]
        self.pipe_read_watch.close_direction();
    }
}

/// The handle on both directions of one connection, held by a thread other
/// than the ones reading and writing that connection. Taken with
/// [`Connection::create_connection_closer`].
///
/// The handle keeps working after the connection is split, as a
/// [`ReadCloser`] does. A clone closes the same connection, and keeps the
/// socket open as a [`ReadCloser`] clone does.
#[derive(Debug, Clone)]
pub struct ConnectionCloser {
    /// The handle on the connection's read direction.
    read_closer: ReadCloser,
    /// The pipe's write direction, shared with the connection's writing end.
    #[cfg(windows)]
    pipe_write_watch: Arc<PipeDirectionWatch>,
}

impl ConnectionCloser {
    /// Close the connection's read direction, as [`ReadCloser::close`] states,
    /// then its write direction: every write from here fails, and a
    /// [`FrameWriter`] send reports [`IpcError::Disconnected`]. A write that
    /// waits on the connection ends the same way.
    ///
    /// On Unix the socket's write direction is shut, and a write fails with
    /// `EPIPE`. On Windows the write waiting on the pipe is cancelled, and a
    /// write fails with `BrokenPipe` and the text `the write direction is
    /// closed`. On both, the close returns at once, and does not wait for the
    /// waiting read or write to end.
    ///
    /// Example: an upload's chunk write waits on a session that reads
    /// nothing, and the user stops the upload. The write fails at once.
    ///
    /// Closing an already-closed connection changes nothing.
    pub fn close(&self) {
        self.read_closer.close();
        #[cfg(unix)]
        let _ = self.read_closer.duplicated_socket.shutdown(Shutdown::Write);
        #[cfg(windows)]
        self.pipe_write_watch.close_direction();
    }

    /// The handle on the connection's read direction alone.
    #[must_use]
    pub fn get_read_closer(&self) -> &ReadCloser {
        &self.read_closer
    }
}

/// Duplicate the socket a connection reads and writes. Unix only: a Windows
/// named pipe carries no read direction to shut on its own.
#[cfg(unix)]
fn duplicate_unix_socket(socket_stream: &socket::Stream) -> Result<UnixStream, IpcError> {
    get_unix_stream(socket_stream)
        .try_clone()
        .map_err(convert_io_error)
}

/// The Unix stream `socket_stream` holds. Unix only.
#[cfg(unix)]
fn get_unix_stream(socket_stream: &socket::Stream) -> &UnixStream {
    let socket::Stream::UdSocket(unix_socket) = socket_stream;
    unix_socket.inner()
}

/// The writing half of a split [`Connection`]. Reads nothing.
pub struct FrameWriter {
    /// The half the frames go to, alone or shared with a keepalive thread.
    frame_sink_hold: FrameSinkHold,
}

/// The socket half a [`FrameWriter`] writes frames to, and what it counts.
struct FrameSink {
    /// The socket half.
    writer_half: Box<dyn DeadlinedWrite>,
    /// When the last frame written to the half went out whole, or when the
    /// half was built while none has.
    last_frame_written_at: Instant,
    /// The bytes of every frame written to the half whole, each frame's
    /// 4-byte length prefix included.
    written_byte_count: u64,
    /// The failure of the first frame write whose bytes did not all go out,
    /// or `None` while no such write happened. Each later frame write
    /// returns it and writes nothing, and the half takes no keepalive frame.
    stream_write_failure: Option<StreamWriteFailure>,
}

/// A frame write to a [`FrameSink`] whose bytes did not all go out.
#[derive(Debug)]
enum StreamWriteFailure {
    /// The peer hung up: [`IpcError::Disconnected`].
    PeerGone,
    /// Any other socket failure, such as a write that ran out of time:
    /// [`IpcError::Transport`] carrying `error_detail`.
    Transport {
        /// The words of the socket failure.
        error_detail: String,
    },
}

impl StreamWriteFailure {
    /// The failure `write_error` names, or `None` for an error of a frame of
    /// which nothing was written: a message that does not encode, or a frame
    /// past [`MAX_FRAME_BYTE_COUNT`].
    fn from_write_error(write_error: &IpcError) -> Option<StreamWriteFailure> {
        match write_error {
            IpcError::Disconnected => Some(StreamWriteFailure::PeerGone),
            IpcError::Transport { error_detail } => Some(StreamWriteFailure::Transport {
                error_detail: error_detail.clone(),
            }),
            _ => None,
        }
    }

    /// The error each frame write after this failure returns.
    fn build_ipc_error(&self) -> IpcError {
        match self {
            StreamWriteFailure::PeerGone => IpcError::Disconnected,
            StreamWriteFailure::Transport { error_detail } => IpcError::Transport {
                error_detail: error_detail.clone(),
            },
        }
    }
}

/// How a [`FrameWriter`] holds its [`FrameSink`].
enum FrameSinkHold {
    /// The writer alone holds the sink.
    Owned(FrameSink),
    /// The writer shares the sink with the thread
    /// [`FrameWriter::start_keepalive`] started. Each frame locks it.
    KeptAlive {
        /// The thread, held for its drop. It drops first: its drop ends the
        /// thread and waits for it.
        _keepalive_thread: KeepaliveThread,
        /// The sink.
        shared_frame_sink: Arc<Mutex<FrameSink>>,
    },
}

/// The thread that writes a writer's keepalive frames
/// ([`write_keepalive_frames`]).
struct KeepaliveThread {
    /// A send on it ends the thread's wait.
    stop_sender: mpsc::Sender<()>,
    /// The thread's handle. `None` once the drop joined it.
    join_handle: Option<JoinHandle<()>>,
}

impl Drop for KeepaliveThread {
    /// Stop the thread and wait for it to return. A frame or keepalive write
    /// whose bytes did not all go out ends the thread at its next check, and
    /// it writes nothing more.
    fn drop(&mut self) {
        let _ = self.stop_sender.send(());
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

impl FrameSink {
    /// Write `message` as one JSON frame, as [`FrameWriter::send`] states.
    fn send<Message: Serialize>(&mut self, message: &Message) -> Result<(), IpcError> {
        if let Some(stream_write_failure) = &self.stream_write_failure {
            return Err(stream_write_failure.build_ipc_error());
        }
        let write_result = write_message(&mut self.writer_half, message);
        self.record_frame_write(write_result)
    }

    /// Write one binary frame, as [`FrameWriter::send_binary_with_head`]
    /// states.
    fn send_binary_with_head(
        &mut self,
        frame_head: &[u8],
        frame_body: &[u8],
    ) -> Result<(), IpcError> {
        if let Some(stream_write_failure) = &self.stream_write_failure {
            return Err(stream_write_failure.build_ipc_error());
        }
        let write_result = write_binary_frame(&mut self.writer_half, frame_head, frame_body);
        self.record_frame_write(write_result)
    }

    /// Count the frame `write_result` wrote whole: set
    /// `last_frame_written_at` to now and add its byte count to
    /// `written_byte_count`. Keep the [`StreamWriteFailure`] of a write whose
    /// bytes did not all go out. Hands back `write_result` without the byte
    /// count.
    fn record_frame_write(
        &mut self,
        write_result: Result<usize, IpcError>,
    ) -> Result<(), IpcError> {
        match write_result {
            Ok(frame_byte_count) => {
                self.last_frame_written_at = Instant::now();
                self.written_byte_count += frame_byte_count as u64;
                Ok(())
            }
            Err(write_error) => {
                self.stream_write_failure = StreamWriteFailure::from_write_error(&write_error);
                Err(write_error)
            }
        }
    }
}

/// Lock `shared_frame_sink`. A lock that a panicking thread held still gives
/// the sink.
fn lock_frame_sink(shared_frame_sink: &Mutex<FrameSink>) -> MutexGuard<'_, FrameSink> {
    shared_frame_sink
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Write a keepalive frame, `80 00 00 00`, to `shared_frame_sink` when no
/// frame went out for `keepalive_interval` and the side still works, until
/// `stop_receiver` gets a stop or loses its sender, or a frame write to the
/// half did not get all its bytes out ([`StreamWriteFailure`]). Such a frame
/// or keepalive write ends the thread at its next check, and it writes
/// nothing more.
///
/// The side works when its reader waits for a frame, or when
/// `work_progress` counts a step that the previous check did not see. A
/// check that finds neither writes nothing and checks again after half of
/// `keepalive_interval`.
///
/// Example: with a 10-second interval, a writer that sends a frame at 0 and
/// at 4 seconds, then nothing, while its side hashes a file, gets keepalive
/// frames at 14, 24 and 34 seconds. If the hashing stops finishing blocks
/// after 20 seconds, the check at 24 seconds still sees the steps of 14 to
/// 20 seconds, and each check from 34 seconds on, every 5 seconds, writes
/// nothing.
fn write_keepalive_frames(
    shared_frame_sink: &Mutex<FrameSink>,
    keepalive_interval: Duration,
    work_progress: &WorkProgress,
    stop_receiver: &mpsc::Receiver<()>,
) {
    let mut checked_step_count = work_progress.get_finished_step_count();
    let mut next_check_at = Instant::now();
    loop {
        let keepalive_due_at =
            lock_frame_sink(shared_frame_sink).last_frame_written_at + keepalive_interval;
        let check_at = keepalive_due_at.max(next_check_at);
        let wait_duration = check_at.saturating_duration_since(Instant::now());
        if stop_receiver.recv_timeout(wait_duration) != Err(mpsc::RecvTimeoutError::Timeout) {
            return;
        }
        let mut frame_sink = lock_frame_sink(shared_frame_sink);
        if frame_sink.stream_write_failure.is_some() {
            return;
        }
        if frame_sink.last_frame_written_at + keepalive_interval > Instant::now() {
            continue;
        }
        let finished_step_count = work_progress.get_finished_step_count();
        let is_side_working =
            finished_step_count != checked_step_count || work_progress.is_reader_waiting();
        checked_step_count = finished_step_count;
        if !is_side_working {
            next_check_at = Instant::now() + keepalive_interval / 2;
            continue;
        }
        if frame_sink.send_binary_with_head(&[], &[]).is_err() {
            return;
        }
    }
}

impl FrameWriter {
    /// A writer that holds `writer_half` alone, built now.
    fn from_writer_half(writer_half: Box<dyn DeadlinedWrite>) -> FrameWriter {
        FrameWriter {
            frame_sink_hold: FrameSinkHold::Owned(FrameSink {
                writer_half,
                last_frame_written_at: Instant::now(),
                written_byte_count: 0,
                stream_write_failure: None,
            }),
        }
    }

    /// Run `use_frame_sink` on this writer's sink, locked when a keepalive
    /// thread shares it.
    fn with_frame_sink<Outcome>(
        &mut self,
        use_frame_sink: impl FnOnce(&mut FrameSink) -> Outcome,
    ) -> Outcome {
        match &mut self.frame_sink_hold {
            FrameSinkHold::Owned(frame_sink) => use_frame_sink(frame_sink),
            FrameSinkHold::KeptAlive {
                shared_frame_sink, ..
            } => use_frame_sink(&mut lock_frame_sink(shared_frame_sink)),
        }
    }

    /// Run `read_frame_sink` on this writer's sink, locked when a keepalive
    /// thread shares it.
    fn read_frame_sink<Outcome>(
        &self,
        read_frame_sink: impl FnOnce(&FrameSink) -> Outcome,
    ) -> Outcome {
        match &self.frame_sink_hold {
            FrameSinkHold::Owned(frame_sink) => read_frame_sink(frame_sink),
            FrameSinkHold::KeptAlive {
                shared_frame_sink, ..
            } => read_frame_sink(&lock_frame_sink(shared_frame_sink)),
        }
    }

    /// Hand back this writer with a thread, named `koshi-keepalive`, that
    /// writes a keepalive frame, `80 00 00 00`, when the writer wrote no
    /// frame for `keepalive_interval` and `work_progress` reports the side
    /// still working: its reader waits for a frame, or a step finished since
    /// the previous check. A check that finds neither writes nothing and
    /// checks again after half of `keepalive_interval`. Each keepalive frame counts as a
    /// frame: it sets [`get_last_frame_written_at`](Self::get_last_frame_written_at)
    /// and adds 4 to [`get_written_byte_count`](Self::get_written_byte_count).
    /// A frame and a keepalive frame never interleave their bytes.
    ///
    /// Dropping the writer stops the thread and waits for it, then closes the
    /// half. A frame or keepalive write whose bytes do not all go out ends the
    /// thread at its next check, and it writes nothing more. A writer whose
    /// keepalive already
    /// runs comes back unchanged.
    ///
    /// Example: with an interval of 10 seconds, a writer silent for 25
    /// seconds while its reader waits for a frame writes two keepalive
    /// frames, at 10 and 20 seconds. A writer silent for 25 seconds whose
    /// side records no step and reads nothing writes none.
    ///
    /// # Errors
    /// [`IpcError::Transport`] when the thread cannot start. The writer is
    /// dropped, and its half closes.
    pub fn start_keepalive(
        self,
        keepalive_interval: Duration,
        work_progress: &WorkProgress,
    ) -> Result<FrameWriter, IpcError> {
        let frame_sink = match self.frame_sink_hold {
            FrameSinkHold::Owned(frame_sink) => frame_sink,
            kept_alive_hold @ FrameSinkHold::KeptAlive { .. } => {
                return Ok(FrameWriter {
                    frame_sink_hold: kept_alive_hold,
                })
            }
        };
        let shared_frame_sink = Arc::new(Mutex::new(frame_sink));
        let thread_frame_sink = Arc::clone(&shared_frame_sink);
        let thread_work_progress = work_progress.clone();
        let (stop_sender, stop_receiver) = mpsc::channel();
        let join_handle = std::thread::Builder::new()
            .name("koshi-keepalive".to_string())
            .spawn(move || {
                write_keepalive_frames(
                    &thread_frame_sink,
                    keepalive_interval,
                    &thread_work_progress,
                    &stop_receiver,
                );
            })
            .map_err(convert_io_error)?;
        Ok(FrameWriter {
            frame_sink_hold: FrameSinkHold::KeptAlive {
                _keepalive_thread: KeepaliveThread {
                    stop_sender,
                    join_handle: Some(join_handle),
                },
                shared_frame_sink,
            },
        })
    }

    /// A second handle on the TCP send queue of this half
    /// ([`Deadlined::watch_send_queue`]).
    #[must_use]
    pub fn watch_send_queue(&self) -> Option<SendQueueWatch> {
        self.read_frame_sink(|frame_sink| frame_sink.writer_half.watch_send_queue())
    }

    /// Give this half a deadline, or `None` to take its deadline away. The
    /// same rule [`FrameReader::set_deadline`] states.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.with_frame_sink(|frame_sink| frame_sink.writer_half.set_deadline(deadline));
    }

    /// Give each socket write of this half at most `idle_timeout` for the
    /// socket to take a byte, or `None` to take the idle timeout away. A peer
    /// that takes no byte for `idle_timeout` ends the send with a timeout
    /// error, however long the whole frame takes to go out. The deadline still
    /// applies: each socket write ends by the earlier of the deadline and the
    /// time it starts plus `idle_timeout`. An `idle_timeout` too large to add
    /// to the current time limits nothing.
    ///
    /// Example: with a 30-second idle timeout, a frame whose parts the peer
    /// takes 10 seconds apart goes out whole, and a peer that takes no byte for
    /// 30 seconds ends the send.
    pub fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.with_frame_sink(|frame_sink| frame_sink.writer_half.set_idle_timeout(idle_timeout));
    }
}

impl std::fmt::Debug for FrameWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FrameWriter").finish()
    }
}

impl FrameWriter {
    /// Send one message as one frame. Blocks until the bytes are handed to
    /// the OS, under this half's deadline and its idle timeout
    /// ([`set_idle_timeout`](Self::set_idle_timeout)). A frame that goes out
    /// whole sets [`get_last_frame_written_at`](Self::get_last_frame_written_at)
    /// to the time it finished; a failed send leaves it as it was.
    ///
    /// After a frame whose bytes did not all go out, every later send of this
    /// half returns that frame's error, [`IpcError::Disconnected`] or
    /// [`IpcError::Transport`], and writes nothing. A message that does not
    /// encode and a frame past [`MAX_FRAME_BYTE_COUNT`] write nothing and
    /// leave later sends as they were.
    ///
    /// Example: a send that runs out of time after 30 seconds returns
    /// `ipc transport error: this step ran out of time`, and the next send
    /// returns the same error at once.
    pub fn send<Message: Serialize>(&mut self, message: &Message) -> Result<(), IpcError> {
        self.with_frame_sink(|frame_sink| frame_sink.send(message))
    }

    /// Send `payload_bytes` as one binary frame, under the same deadline, idle
    /// timeout and [`get_last_frame_written_at`](Self::get_last_frame_written_at)
    /// rules as [`send`](Self::send). A payload past [`MAX_FRAME_BYTE_COUNT`]
    /// is [`IpcError::FrameTooLarge`] with nothing written.
    pub fn send_binary(&mut self, payload_bytes: &[u8]) -> Result<(), IpcError> {
        self.send_binary_with_head(payload_bytes, &[])
    }

    /// Send one binary frame whose payload is `frame_head` then `frame_body`,
    /// under the same rules as [`send_binary`](Self::send_binary). The length
    /// prefix and `frame_head` go out in one write and `frame_body` in a
    /// second, straight from the caller's buffer.
    ///
    /// Example: a head of 18 bytes and a body of 1048576 bytes write 22
    /// bytes, then 1048576 bytes.
    pub fn send_binary_with_head(
        &mut self,
        frame_head: &[u8],
        frame_body: &[u8],
    ) -> Result<(), IpcError> {
        self.with_frame_sink(|frame_sink| frame_sink.send_binary_with_head(frame_head, frame_body))
    }

    /// When the last frame [`send`](Self::send),
    /// [`send_binary`](Self::send_binary) or
    /// [`send_binary_with_head`](Self::send_binary_with_head) wrote went out
    /// whole, or when this half was built while none has.
    #[must_use]
    pub fn get_last_frame_written_at(&self) -> Instant {
        self.read_frame_sink(|frame_sink| frame_sink.last_frame_written_at)
    }

    /// The bytes of every frame [`send`](Self::send),
    /// [`send_binary`](Self::send_binary) and
    /// [`send_binary_with_head`](Self::send_binary_with_head) wrote whole,
    /// each frame's 4-byte length prefix included. A failed send adds
    /// nothing.
    ///
    /// Example: `send(&"hi")` then `send_binary(&[1, 2, 3])` gives
    /// `(4 + 4) + (4 + 3)`, 15.
    #[must_use]
    pub fn get_written_byte_count(&self) -> u64 {
        self.read_frame_sink(|frame_sink| frame_sink.written_byte_count)
    }
}

/// The reading half of a [`Connection::split_raw`]: the bytes as they arrive,
/// with no frame shape read off them.
#[derive(Debug)]
pub struct RawReader {
    /// The socket, shared with the connection's writing half.
    socket_stream: Arc<socket::Stream>,
    /// The pipe's read direction, shared with the connection's
    /// [`ReadCloser`]s.
    #[cfg(windows)]
    pipe_read_watch: Arc<PipeDirectionWatch>,
}

impl Read for RawReader {
    /// Read the bytes that arrived. A read direction a [`ReadCloser`] closed
    /// gives `Ok(0)`, the end of the stream. On Windows the read runs through
    /// the pipe's `PipeDirectionWatch`.
    fn read(&mut self, raw_buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            read_socket_bytes_before(get_unix_stream(&self.socket_stream), raw_buffer, None)
        }
        #[cfg(windows)]
        {
            self.pipe_read_watch.run_pipe_step(
                || {
                    let mut socket_stream = &*self.socket_stream;
                    socket_stream.read(raw_buffer)
                },
                || Ok(0),
            )
        }
    }
}

/// The writing half of a [`Connection::split_raw`]: the bytes go out as
/// given, with no frame shape written around them.
#[derive(Debug)]
pub struct RawWriter(WritableSocketEnd);

impl Write for RawWriter {
    fn write(&mut self, raw_bytes: &[u8]) -> io::Result<usize> {
        self.0.write(raw_bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Buffer for one outgoing frame: 4 placeholder length bytes, then the JSON
/// payload as encoding produces it. Refuses the write that crosses
/// [`MAX_FRAME_BYTE_COUNT`], stopping the encoder mid-message; the buffer never
/// grows past the cap.
struct FrameBuffer {
    /// The frame being built: 4 placeholder bytes, then the payload so far.
    frame_bytes: Vec<u8>,
    /// Set by the refused write: the payload size that write reached.
    overflow_byte_count: Option<u64>,
}

impl Write for FrameBuffer {
    fn write(&mut self, payload_chunk_bytes: &[u8]) -> io::Result<usize> {
        let frame_byte_count = self.frame_bytes.len() - 4 + payload_chunk_bytes.len();
        if frame_byte_count > MAX_FRAME_BYTE_COUNT as usize {
            self.overflow_byte_count = Some(frame_byte_count as u64);
            return Err(io::Error::other("frame over cap"));
        }
        self.frame_bytes.extend_from_slice(payload_chunk_bytes);
        Ok(payload_chunk_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Encode `message` and write it as one frame: 4-byte big-endian length, then
/// the JSON bytes. The whole frame goes out in one `write_all`. Returns the
/// frame's byte count, the length prefix included. A message past
/// [`MAX_FRAME_BYTE_COUNT`] is refused with nothing written, and its encoding
/// stops at the byte that crossed the cap.
pub(crate) fn write_message<Message: Serialize>(
    writer: &mut impl Write,
    message: &Message,
) -> Result<usize, IpcError> {
    let mut frame_buffer = FrameBuffer {
        frame_bytes: vec![0u8; 4],
        overflow_byte_count: None,
    };
    if let Err(serialization_error) = serde_json::to_writer(&mut frame_buffer, message) {
        return Err(match frame_buffer.overflow_byte_count {
            Some(frame_byte_count) => IpcError::FrameTooLarge {
                frame_byte_count,
                maximum_frame_byte_count: MAX_FRAME_BYTE_COUNT,
            },
            None => IpcError::MalformedFrame {
                error_detail: serialization_error.to_string(),
            },
        });
    }
    let frame_byte_count = (frame_buffer.frame_bytes.len() - 4) as u32;
    frame_buffer.frame_bytes[..4].copy_from_slice(&frame_byte_count.to_be_bytes());
    writer
        .write_all(&frame_buffer.frame_bytes)
        .map_err(convert_io_error)?;
    Ok(frame_buffer.frame_bytes.len())
}

/// Write one binary frame whose payload is `frame_head` then `frame_body`:
/// the 4-byte big-endian byte count with [`BINARY_FRAME_FLAG`] set and
/// `frame_head` go out in one `write_all`, then `frame_body` in a second
/// `write_all` when it holds a byte. Returns the frame's byte count, the
/// length prefix included. A payload past [`MAX_FRAME_BYTE_COUNT`] is refused
/// with nothing written.
pub(crate) fn write_binary_frame(
    writer: &mut impl Write,
    frame_head: &[u8],
    frame_body: &[u8],
) -> Result<usize, IpcError> {
    let payload_byte_count = frame_head.len() + frame_body.len();
    let prefixed_payload_byte_count = u32::try_from(payload_byte_count)
        .ok()
        .filter(|payload_byte_count| *payload_byte_count <= MAX_FRAME_BYTE_COUNT)
        .ok_or(IpcError::FrameTooLarge {
            frame_byte_count: payload_byte_count as u64,
            maximum_frame_byte_count: MAX_FRAME_BYTE_COUNT,
        })?;
    let mut leading_bytes = Vec::with_capacity(4 + frame_head.len());
    leading_bytes
        .extend_from_slice(&(prefixed_payload_byte_count | BINARY_FRAME_FLAG).to_be_bytes());
    leading_bytes.extend_from_slice(frame_head);
    writer.write_all(&leading_bytes).map_err(convert_io_error)?;
    if !frame_body.is_empty() {
        writer.write_all(frame_body).map_err(convert_io_error)?;
    }
    Ok(4 + payload_byte_count)
}

/// Read one JSON frame and parse its payload as `Message`. The length prefix is
/// checked against [`MAX_FRAME_BYTE_COUNT`] before the payload buffer is allocated.
/// `is_keepalive_skipped` reads past each keepalive frame first
/// ([`read_frame_header`]).
pub(crate) fn read_message<Message: DeserializeOwned>(
    reader: &mut impl Read,
    is_keepalive_skipped: bool,
) -> Result<Message, IpcError> {
    let payload_bytes = read_json_frame_payload(reader, is_keepalive_skipped)?;
    parse_message(&payload_bytes)
}

/// Read one frame: a JSON frame parsed as `Message`, or a binary frame's
/// payload. The length prefix is checked against [`MAX_FRAME_BYTE_COUNT`]
/// before the payload buffer is allocated. `is_keepalive_skipped` reads past
/// each keepalive frame first ([`read_frame_header`]).
pub(crate) fn read_message_or_binary<Message: DeserializeOwned>(
    reader: &mut impl Read,
    is_keepalive_skipped: bool,
) -> Result<ReceivedFrame<Message>, IpcError> {
    let frame_header = read_frame_header(reader, is_keepalive_skipped)?;
    let payload_bytes = read_frame_payload(reader, frame_header.payload_byte_count)?;
    if frame_header.is_binary_frame {
        return Ok(ReceivedFrame::Binary(payload_bytes));
    }
    parse_message(&payload_bytes).map(ReceivedFrame::Message)
}

/// Read one JSON frame and parse its payload as [`parse_answer`] does.
/// `is_keepalive_skipped` reads past each keepalive frame first
/// ([`read_frame_header`]).
pub(crate) fn read_answer<Response: DeserializeOwned>(
    reader: &mut impl Read,
    is_keepalive_skipped: bool,
) -> Result<Answer<Response>, IpcError> {
    let payload_bytes = read_json_frame_payload(reader, is_keepalive_skipped)?;
    parse_answer(&payload_bytes)
}

fn parse_message<Message: DeserializeOwned>(payload_bytes: &[u8]) -> Result<Message, IpcError> {
    serde_json::from_slice(payload_bytes).map_err(|parse_error| IpcError::MalformedFrame {
        error_detail: parse_error.to_string(),
    })
}

/// Parse `answer_bytes` as an [`Answer`] carrying `Response`.
///
/// # Errors
/// [`IpcError::PreviousReleaseAnswer`] for an object whose only fields are
/// `request_id` and `result`, the answer envelope of a server that koshi 0.1.0
/// to 0.4.0 started. [`IpcError::MalformedFrame`] for any other bytes that do
/// not parse.
///
/// Example — `{"request_id":null,"result":{"Error":{"code":"malformed_request",
/// "message":"…"}}}`, a koshi 0.4.0 session's answer to this build's Hello, is
/// [`IpcError::PreviousReleaseAnswer`].
pub fn parse_answer<Response: DeserializeOwned>(
    answer_bytes: &[u8],
) -> Result<Answer<Response>, IpcError> {
    serde_json::from_slice(answer_bytes).map_err(|parse_error| {
        if has_exactly_json_fields(answer_bytes, &["request_id", "result"]) {
            IpcError::PreviousReleaseAnswer
        } else {
            IpcError::MalformedFrame {
                error_detail: parse_error.to_string(),
            }
        }
    })
}

/// What one frame's length prefix says.
struct FrameHeader {
    /// Whether bit 31 marks the frame binary.
    is_binary_frame: bool,
    /// The payload's byte count, bits 0 to 30, at most [`MAX_FRAME_BYTE_COUNT`].
    payload_byte_count: u32,
}

/// Read one frame's 4-byte length prefix. A byte count past
/// [`MAX_FRAME_BYTE_COUNT`] is [`IpcError::FrameTooLarge`], with the payload
/// left unread. With `is_keepalive_skipped`, each keepalive frame,
/// `80 00 00 00`, is read and passed over, and the next length prefix is
/// read in its place.
fn read_frame_header(
    reader: &mut impl Read,
    is_keepalive_skipped: bool,
) -> Result<FrameHeader, IpcError> {
    loop {
        let mut length_prefix_bytes = [0u8; 4];
        reader
            .read_exact(&mut length_prefix_bytes)
            .map_err(convert_io_error)?;
        let length_prefix = u32::from_be_bytes(length_prefix_bytes);
        if is_keepalive_skipped && length_prefix == BINARY_FRAME_FLAG {
            continue;
        }
        let payload_byte_count = length_prefix & !BINARY_FRAME_FLAG;
        if payload_byte_count > MAX_FRAME_BYTE_COUNT {
            return Err(IpcError::FrameTooLarge {
                frame_byte_count: u64::from(payload_byte_count),
                maximum_frame_byte_count: MAX_FRAME_BYTE_COUNT,
            });
        }
        return Ok(FrameHeader {
            is_binary_frame: length_prefix & BINARY_FRAME_FLAG != 0,
            payload_byte_count,
        });
    }
}

/// Read the `payload_byte_count` bytes of one frame's payload.
fn read_frame_payload(
    reader: &mut impl Read,
    payload_byte_count: u32,
) -> Result<Vec<u8>, IpcError> {
    let mut payload_bytes = vec![0u8; payload_byte_count as usize];
    reader
        .read_exact(&mut payload_bytes)
        .map_err(convert_io_error)?;
    Ok(payload_bytes)
}

/// Read one JSON frame's payload. A binary frame is
/// [`IpcError::UnexpectedBinaryFrame`], with its payload left unread.
/// `is_keepalive_skipped` reads past each keepalive frame first
/// ([`read_frame_header`]).
fn read_json_frame_payload(
    reader: &mut impl Read,
    is_keepalive_skipped: bool,
) -> Result<Vec<u8>, IpcError> {
    let frame_header = read_frame_header(reader, is_keepalive_skipped)?;
    if frame_header.is_binary_frame {
        return Err(IpcError::UnexpectedBinaryFrame);
    }
    read_frame_payload(reader, frame_header.payload_byte_count)
}

/// Read one part of `process_handle`'s token: the bytes `GetTokenInformation`
/// writes for `token_information_class`. For `TokenUser` they start with a
/// [`TOKEN_USER`], and for `TokenOwner` with a [`TOKEN_OWNER`], whose SID
/// pointer points into the rest of the same buffer. The buffer is `u64`: both
/// structures need 8-byte alignment.
#[cfg(windows)]
fn read_token_information_buffer(
    process_handle: HANDLE,
    token_information_class: TOKEN_INFORMATION_CLASS,
) -> Result<Vec<u64>, IpcError> {
    let mut token_handle: HANDLE = std::ptr::null_mut();
    // SAFETY: `process_handle` is open, and `token_handle` is a writable
    // `HANDLE`.
    if unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token_handle) } == 0 {
        return Err(convert_io_error(io::Error::last_os_error()));
    }
    // SAFETY: `OpenProcessToken` succeeded, so `token_handle` is open and
    // nothing else owns it.
    let token_handle = unsafe { OwnedHandle::from_raw_handle(token_handle) };
    let mut required_buffer_byte_count: u32 = 0;
    // SAFETY: a NULL buffer of length `0` makes the call write only the byte
    // count it needs, to `required_buffer_byte_count`.
    unsafe {
        GetTokenInformation(
            token_handle.as_raw_handle(),
            token_information_class,
            std::ptr::null_mut(),
            0,
            &mut required_buffer_byte_count,
        );
    }
    let mut token_buffer = vec![0u64; (required_buffer_byte_count as usize).div_ceil(8).max(1)];
    // SAFETY: `token_buffer` is writable for the byte length passed.
    let is_token_information_filled = unsafe {
        GetTokenInformation(
            token_handle.as_raw_handle(),
            token_information_class,
            token_buffer.as_mut_ptr().cast(),
            (token_buffer.len() * 8) as u32,
            &mut required_buffer_byte_count,
        )
    };
    if is_token_information_filled == 0 {
        return Err(convert_io_error(io::Error::last_os_error()));
    }
    Ok(token_buffer)
}

/// The user SID inside a buffer [`read_token_information_buffer`] filled for
/// `TokenUser`. It stays valid only while that buffer lives.
///
/// # Safety
/// `token_buffer` is a buffer that [`read_token_information_buffer`] filled
/// for `TokenUser`.
#[cfg(windows)]
unsafe fn get_user_sid_from_token_buffer(token_buffer: &[u64]) -> PSID {
    // SAFETY: the caller passes a buffer that starts with a `TOKEN_USER`,
    // aligned to 8 bytes.
    unsafe { (*token_buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
}

/// The owner SID inside a buffer [`read_token_information_buffer`] filled for
/// `TokenOwner`: the owner the token gives the objects it creates. It stays
/// valid only while that buffer lives.
///
/// # Safety
/// `token_buffer` is a buffer that [`read_token_information_buffer`] filled
/// for `TokenOwner`.
#[cfg(windows)]
unsafe fn get_owner_sid_from_token_buffer(token_buffer: &[u64]) -> PSID {
    // SAFETY: the caller passes a buffer that starts with a `TOKEN_OWNER`,
    // aligned to 8 bytes.
    unsafe { (*token_buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner }
}

/// Wrap `pipe_handle`, a connected pipe instance handle duplicated into
/// this process, as a byte-mode local socket stream.
///
/// # Errors
/// The failure of impersonating the anonymous logon token, or of wrapping
/// the handle.
#[cfg(windows)]
pub(crate) fn wrap_carried_pipe_handle(
    pipe_handle: OwnedHandle,
) -> io::Result<interprocess::local_socket::Stream> {
    wrap_pipe_handle(pipe_handle)
}

/// Create the named event `event_name`, signalled by
/// [`signal_named_event`], with a security descriptor that admits this
/// account alone.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] when `event_name` holds a NUL character.
/// Otherwise the failure of building this account's access descriptor, or
/// of creating the event.
#[cfg(windows)]
pub fn create_named_event_for_current_user(event_name: &str) -> io::Result<OwnedHandle> {
    let event_name_wide = U16CString::from_str(event_name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the event name holds a NUL character",
        )
    })?;
    let access =
        build_pipe_access().map_err(|ipc_error| io::Error::other(ipc_error.to_string()))?;
    let security_attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("SECURITY_ATTRIBUTES is a few bytes long"),
        lpSecurityDescriptor: access.as_sd().cast_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: `security_attributes` and the descriptor it names live for the
    // call, and `event_name_wide` is NUL-terminated. Manual reset, first
    // state nonsignalled.
    let event_handle =
        unsafe { CreateEventW(&security_attributes, 1, 0, event_name_wide.as_ptr()) };
    if event_handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateEventW` succeeded, so the handle is open and owned by
    // nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(event_handle) })
}

/// Signal the named event `event_name`.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] when `event_name` holds a NUL character.
/// Otherwise the failure of opening or signalling the event, such as the
/// event not existing.
#[cfg(windows)]
pub fn signal_named_event(event_name: &str) -> io::Result<()> {
    let event_name_wide = U16CString::from_str(event_name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the event name holds a NUL character",
        )
    })?;
    // SAFETY: `event_name_wide` is NUL-terminated; no inheritance is asked.
    let event_handle = unsafe {
        OpenEventW(
            EVENT_MODIFY_STATE | SYNCHRONIZE,
            0,
            event_name_wide.as_ptr(),
        )
    };
    if event_handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `OpenEventW` succeeded, so the handle is open and owned by
    // nothing else; it closes when the guard drops.
    let event_handle = unsafe { OwnedHandle::from_raw_handle(event_handle) };
    // SAFETY: the event handle is open.
    if unsafe { SetEvent(event_handle.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Open the process `process_id` with the right to wait for its exit. The
/// open handle keeps `process_id` from naming another process until it
/// closes.
///
/// # Errors
/// The failure of `OpenProcess`, such as `ERROR_INVALID_PARAMETER` when
/// no process has the id.
#[cfg(windows)]
pub fn open_process_for_exit_wait(process_id: u32) -> io::Result<OwnedHandle> {
    // SAFETY: `OpenProcess` takes its arguments by value and reads no
    // memory.
    let process_handle = unsafe { OpenProcess(SYNCHRONIZE, 0, process_id) };
    if process_handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `OpenProcess` succeeded, so the handle is open and owned by
    // nothing else; it closes when the guard drops.
    Ok(unsafe { OwnedHandle::from_raw_handle(process_handle) })
}

/// Wait until the process `process_handle` names exits, with no time
/// limit. A process that exited already returns at once.
///
/// # Errors
/// The failure of the wait.
#[cfg(windows)]
pub fn wait_for_process_exit(process_handle: &OwnedHandle) -> io::Result<()> {
    // SAFETY: `process_handle` is open for the call.
    let wait_outcome = unsafe { WaitForSingleObject(process_handle.as_raw_handle(), u32::MAX) };
    if wait_outcome == WAIT_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait until the event `event_handle` is signalled or the process
/// `process_id` exits, with no time limit. Either wake returns.
///
/// # Errors
/// The failure of opening the process, or of the wait.
#[cfg(windows)]
pub fn wait_for_event_or_process_exit(
    event_handle: &OwnedHandle,
    process_id: u32,
) -> io::Result<()> {
    let process_handle = open_process_for_exit_wait(process_id)?;
    let wait_handles = [event_handle.as_raw_handle(), process_handle.as_raw_handle()];
    // SAFETY: `wait_handles` holds two open handles that live for the call.
    let wait_outcome = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, u32::MAX) };
    if wait_outcome == WAIT_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bind one named pipe listener that admits the current user's
/// account alone, for a forward listen end.
///
/// # Errors
/// The failure of reading this process's user, or of creating the
/// pipe instance, such as another process already holding the pipe.
#[cfg(windows)]
pub(crate) fn bind_forward_pipe_listener(pipe_name: &str) -> io::Result<NamedPipeListener> {
    let access =
        build_pipe_access().map_err(|ipc_error| io::Error::other(ipc_error.to_string()))?;
    NamedPipeListener::bind(pipe_name, access)
}

/// Build the security descriptor of a pipe this process creates, from
/// Windows' [security descriptor string format][sddl]: this process's user
/// owns the pipe (`O:`) and has every right on it (`FA`), and no one else has
/// any access.
///
/// Example: for the user `S-1-5-21-1-2-3-1001` the text is
/// `O:S-1-5-21-1-2-3-1001D:(A;;FA;;;S-1-5-21-1-2-3-1001)`.
///
/// # Errors
/// The failure of reading this process's user, or of parsing the text.
///
/// [sddl]:
/// https://learn.microsoft.com/en-us/windows/win32/secauthz/security-descriptor-string-format
#[cfg(windows)]
fn build_pipe_access() -> Result<SecurityDescriptor, IpcError> {
    // SAFETY: `GetCurrentProcess` takes no arguments and gives a pseudo
    // handle that needs no closing.
    let own_user_sid = format_process_user_sid(unsafe { GetCurrentProcess() })?;
    let access_text = U16CString::from_str(format!("O:{own_user_sid}D:(A;;FA;;;{own_user_sid})"))
        .expect("a SID holds no NUL character");
    SecurityDescriptor::deserialize(&access_text).map_err(convert_io_error)
}

/// The user SID of the process `process_handle` names, as text, such as
/// `S-1-5-21-1-2-3-1001`. The handle needs `PROCESS_QUERY_LIMITED_INFORMATION`.
///
/// # Errors
/// The failure of reading the process's token, or of converting its user SID.
#[cfg(windows)]
fn format_process_user_sid(process_handle: HANDLE) -> Result<String, IpcError> {
    let process_token_buffer = read_token_information_buffer(process_handle, TokenUser)?;
    let mut sid_text_pointer: *mut u16 = std::ptr::null_mut();
    // SAFETY: `process_token_buffer` was filled for `TokenUser`, and
    // `sid_text_pointer` is a writable pointer.
    let is_converted = unsafe {
        ConvertSidToStringSidW(
            get_user_sid_from_token_buffer(&process_token_buffer),
            &mut sid_text_pointer,
        )
    };
    if is_converted == 0 {
        return Err(convert_io_error(io::Error::last_os_error()));
    }
    let _sid_text_allocation = LocalAllocation(sid_text_pointer.cast());
    // SAFETY: `ConvertSidToStringSidW` succeeded, so `sid_text_pointer` is a
    // NUL-terminated string that `_sid_text_allocation` keeps alive.
    Ok(unsafe { U16CStr::from_ptr_str(sid_text_pointer) }.to_string_lossy())
}

/// Report whether the pipe that `pipe_handle` is an end of is owned by this
/// process's user, or by the owner this process's token gives the objects it
/// creates ([`is_own_owner_sid`]). The handle needs `READ_CONTROL`, which
/// [`PIPE_CALLER_ACCESS`] holds.
///
/// # Errors
/// The failure `GetSecurityInfo` reports for the pipe's owner, or the failure
/// of reading this process's token.
#[cfg(windows)]
fn is_pipe_owned_by_own_user(pipe_handle: &OwnedHandle) -> Result<bool, IpcError> {
    let mut owner_sid: PSID = std::ptr::null_mut();
    let mut pipe_security_descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `pipe_handle` is open, and each out pointer is a writable local
    // or NULL.
    let lookup_status = unsafe {
        GetSecurityInfo(
            pipe_handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut pipe_security_descriptor,
        )
    };
    if lookup_status != ERROR_SUCCESS {
        return Err(convert_io_error(io::Error::from_raw_os_error(
            lookup_status as i32,
        )));
    }
    let _pipe_security_descriptor_allocation = LocalAllocation(pipe_security_descriptor);
    // SAFETY: `owner_sid` points into the descriptor that
    // `_pipe_security_descriptor_allocation` keeps alive.
    unsafe { is_own_owner_sid(owner_sid) }
}

/// Report whether `owner_sid` is this process's user, or the owner this
/// process's token gives the objects it creates: the Administrators group for
/// an elevated administrator.
///
/// # Safety
/// `owner_sid` points to a valid SID for the length of the call.
///
/// # Errors
/// The failure of reading this process's token.
#[cfg(windows)]
unsafe fn is_own_owner_sid(owner_sid: PSID) -> Result<bool, IpcError> {
    // SAFETY: `GetCurrentProcess` takes no arguments and gives a pseudo handle
    // that needs no closing.
    let own_process_handle = unsafe { GetCurrentProcess() };
    let user_token_buffer = read_token_information_buffer(own_process_handle, TokenUser)?;
    // SAFETY: the caller keeps `owner_sid` valid, and `user_token_buffer` was
    // filled for `TokenUser`.
    if unsafe {
        EqualSid(
            owner_sid,
            get_user_sid_from_token_buffer(&user_token_buffer),
        )
    } != 0
    {
        return Ok(true);
    }
    let owner_token_buffer = read_token_information_buffer(own_process_handle, TokenOwner)?;
    // SAFETY: the caller keeps `owner_sid` valid, and `owner_token_buffer` was
    // filled for `TokenOwner`.
    let is_default_owner = unsafe {
        EqualSid(
            owner_sid,
            get_owner_sid_from_token_buffer(&owner_token_buffer),
        )
    };
    Ok(is_default_owner != 0)
}

/// Report whether this process's user owns the file or folder at
/// `entry_path`. A symbolic link at `entry_path` is read itself on Unix, and
/// the caller passes no link on Windows.
///
/// - Unix: the entry's owner uid equals the effective uid.
/// - Windows: the entry's owner SID is this process's user, or the owner this
///   process's token gives the objects it creates, as `is_own_owner_sid` checks.
///
/// # Errors
/// The entry cannot be read, or this process's token cannot be read.
pub fn is_entry_owned_by_own_user(entry_path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let entry_metadata = std::fs::symlink_metadata(entry_path)?;
        // SAFETY: `geteuid` takes no arguments and always succeeds.
        let effective_user_id = unsafe { libc::geteuid() };
        Ok(entry_metadata.uid() == effective_user_id)
    }
    #[cfg(windows)]
    {
        let wide_entry_path = U16CString::from_os_str(entry_path.as_os_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL"))?;
        let mut owner_sid: PSID = std::ptr::null_mut();
        let mut entry_security_descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide_entry_path` ends in NUL and lives across the call, and
        // each out pointer is a writable local or NULL.
        let lookup_status = unsafe {
            GetNamedSecurityInfoW(
                wide_entry_path.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut entry_security_descriptor,
            )
        };
        if lookup_status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(lookup_status as i32));
        }
        let _entry_security_descriptor_allocation = LocalAllocation(entry_security_descriptor);
        // SAFETY: `owner_sid` points into the descriptor that
        // `_entry_security_descriptor_allocation` keeps alive.
        unsafe { is_own_owner_sid(owner_sid) }
            .map_err(|token_error| io::Error::other(token_error.to_string()))
    }
}

/// Memory a Windows function allocated for its caller. Dropping it frees the
/// memory with `LocalFree`.
#[cfg(windows)]
struct LocalAllocation(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: `self.0` is memory a Windows function allocated for this
        // caller to free with `LocalFree`, and this drop frees it once.
        unsafe { LocalFree(self.0) };
    }
}

/// Accept connections on `listener` until `is_shutting_down` is set, handing
/// each accepted connection to `serve_connection`. A failed accept goes to
/// `report_accept_error`, then sleeps `retry_delay`, and the loop continues.
/// The flag is read between the accept and the dispatch: the connection
/// accepted after the flag is set is dropped, not served.
pub fn accept_until_shutdown(
    listener: &Listener,
    is_shutting_down: &AtomicBool,
    retry_delay: std::time::Duration,
    mut report_accept_error: impl FnMut(&IpcError),
    mut serve_connection: impl FnMut(Connection),
) {
    loop {
        let connection = listener.accept();
        if is_shutting_down.load(Ordering::SeqCst) {
            break;
        }
        match connection {
            Ok(connection) => serve_connection(connection),
            Err(accept_error) => {
                report_accept_error(&accept_error);
                std::thread::sleep(retry_delay);
            }
        }
    }
}

/// Whether `io_error` is a socket read or write timeout. Unix reports one as
/// [`WouldBlock`](io::ErrorKind::WouldBlock), Windows as
/// [`TimedOut`](io::ErrorKind::TimedOut).
#[must_use]
pub fn is_io_timeout(io_error: &io::Error) -> bool {
    matches!(
        io_error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Classify a connect failure at `socket_address`: the failures
/// [`is_no_listener_error`] names become [`IpcError::NoListener`], and every
/// other one goes through [`convert_io_error`].
fn convert_connect_error(socket_address: &str, connect_error: io::Error) -> IpcError {
    if is_no_listener_error(&connect_error) {
        return IpcError::NoListener {
            socket_address: socket_address.to_string(),
        };
    }
    convert_io_error(connect_error)
}

/// True for the connect failures that mean "nothing answers at this
/// address": the connection was refused (a socket file with no listener
/// behind it), nothing exists at the address, or (Unix) the file at the
/// address is not a socket. Linux refuses a non-socket file with
/// `ECONNREFUSED`, macOS with `ENOTSOCK`; both are checked.
fn is_no_listener_error(io_error: &io::Error) -> bool {
    if matches!(
        io_error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    ) {
        return true;
    }
    #[cfg(unix)]
    if io_error.raw_os_error() == Some(libc::ENOTSOCK) {
        return true;
    }
    false
}

/// Whether `io_error` means the peer is gone: its kind is
/// [`UnexpectedEof`](io::ErrorKind::UnexpectedEof),
/// [`BrokenPipe`](io::ErrorKind::BrokenPipe),
/// [`ConnectionReset`](io::ErrorKind::ConnectionReset),
/// [`ConnectionAborted`](io::ErrorKind::ConnectionAborted) or
/// [`NotConnected`](io::ErrorKind::NotConnected) (`ENOTCONN`, `Socket is not
/// connected`).
pub fn is_peer_gone_error(io_error: &io::Error) -> bool {
    matches!(
        io_error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// Classify an IO failure: the kinds [`is_peer_gone_error`] names become
/// [`IpcError::Disconnected`]; everything else keeps its text as
/// [`IpcError::Transport`].
fn convert_io_error(io_error: io::Error) -> IpcError {
    if is_peer_gone_error(&io_error) {
        return IpcError::Disconnected;
    }
    IpcError::Transport {
        error_detail: io_error.to_string(),
    }
}

#[cfg(test)]
mod tests;
