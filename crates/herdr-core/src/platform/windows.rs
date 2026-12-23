//! Windows: named pipes, ConPTY, job objects, the console API.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::core::BOOL;

pub(super) use super::windows_pty::resolve;
use super::windows_pty::{env_block, quote};

pub(super) fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(Some(0)).collect()
}

pub(super) fn check(ok: BOOL) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn event() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(unsafe { OwnedHandle::from_raw_handle(handle) }) }
}

// --- Connections: named pipes in overlapped mode ---------------------------
//
// Synchronous I/O on one pipe is serialized by Windows: a read waiting in one
// thread would hold up every write from another. Overlapped handles let both
// run at once; each call still blocks its own thread until done.

struct Pipe {
    handle: OwnedHandle,
    read_stopped: OwnedHandle,
}

impl Pipe {
    fn new(handle: HANDLE) -> io::Result<Self> {
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(Self { handle, read_stopped: event()? })
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle() as HANDLE
    }

    /// One overlapped operation, waited for.
    fn io(&self, reading: bool, op: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL) -> io::Result<usize> {
        unsafe {
            let stopped = self.read_stopped.as_raw_handle();
            if reading && WaitForSingleObject(stopped, 0) == WAIT_OBJECT_0 {
                return Ok(0);
            }
            let event = event()?;
            let mut ov: OVERLAPPED = zeroed();
            ov.hEvent = event.as_raw_handle() as HANDLE;
            if op(self.raw(), &mut ov) == 0 {
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return match err {
                        ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED => Ok(0),
                        _ => Err(io::Error::from_raw_os_error(err as i32)),
                    };
                }
                if reading {
                    // Shutdown can happen before ReadFile even starts. Check its persistent
                    // signal while the read is pending and drain before dropping its buffer.
                    let wait = WaitForMultipleObjects(2, [stopped, ov.hEvent].as_ptr(), 0, INFINITE);
                    if wait != WAIT_OBJECT_0 + 1 {
                        let result = if wait == WAIT_OBJECT_0 { Ok(0) } else { Err(io::Error::last_os_error()) };
                        CancelIoEx(self.raw(), &ov);
                        GetOverlappedResult(self.raw(), &ov, &mut 0, 1);
                        return result;
                    }
                }
            }
            let mut n = 0u32;
            if GetOverlappedResult(self.raw(), &ov, &mut n, 1) == 0 {
                return match GetLastError() {
                    ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED => Ok(0),
                    err => Err(io::Error::from_raw_os_error(err as i32)),
                };
            }
            Ok(n as usize)
        }
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.io(true, |h, ov| unsafe {
            ReadFile(h, buf.as_mut_ptr(), buf.len().min(u32::MAX as usize) as u32, null_mut(), ov)
        })
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let n = self.io(false, |h, ov| unsafe {
            WriteFile(h, buf.as_ptr(), buf.len().min(u32::MAX as usize) as u32, null_mut(), ov)
        })?;
        if n == 0 && !buf.is_empty() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        Ok(n)
    }
}

/// A connection to a core or a holder (blocking, safe to read and write from
/// different threads at once).
#[derive(Clone)]
pub struct Stream(Arc<Pipe>);

impl Stream {
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(self.clone())
    }

    /// Pipes can't close one direction: either way ends the connection, and
    /// wakes any read waiting on it.
    pub fn shutdown(&self, _: std::net::Shutdown) -> io::Result<()> {
        unsafe {
            check(SetEvent(self.0.read_stopped.as_raw_handle()))?;
            CancelIoEx(self.0.raw(), null());
            DisconnectNamedPipe(self.0.raw());
        }
        Ok(())
    }

    pub fn set_read_timeout(&self, _: Option<std::time::Duration>) -> io::Result<()> {
        Ok(())
    }

    pub fn supports_half_close(&self) -> bool {
        false
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn connect(path: &Path) -> io::Result<Stream> {
    let name = wide(path.as_os_str());
    for _ in 0..50 {
        let h = unsafe {
            // Identification only: whoever serves this name can't act as us
            // (a fake core can't borrow an elevated hc's rights).
            let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
            CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, flags, null_mut())
        };
        if h != INVALID_HANDLE_VALUE {
            return Ok(Stream(Arc::new(Pipe::new(h)?)));
        }
        // Every instance busy: one frees up as soon as the server accepts.
        if unsafe { GetLastError() } != ERROR_PIPE_BUSY {
            return Err(io::Error::last_os_error());
        }
        unsafe { WaitNamedPipeW(name.as_ptr(), 100) };
    }
    Err(io::Error::from(io::ErrorKind::TimedOut))
}

fn owner_sid_and_level() -> io::Result<(String, &'static str)> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::*;
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token as RawHandle);
        let mut n = 0u32;
        GetTokenInformation(token.as_raw_handle() as HANDLE, TokenUser, null_mut(), 0, &mut n);
        let mut user = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(token.as_raw_handle() as HANDLE, TokenUser, user.as_mut_ptr().cast(), n, &mut n))?;
        let mut sid = null_mut();
        check(ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid))?;
        let sid_text =
            String::from_utf16_lossy(std::slice::from_raw_parts(sid, (0..).take_while(|&i| *sid.add(i) != 0).count()));
        LocalFree(sid.cast());
        let mut elevation: TOKEN_ELEVATION = zeroed();
        check(GetTokenInformation(
            token.as_raw_handle() as HANDLE,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        ))?;
        let level = if elevation.TokenIsElevated != 0 { "HI" } else { "ME" };
        Ok((sid_text, level))
    }
}

fn security_attributes_from_sddl(
    cache: &std::sync::OnceLock<usize>,
    build: impl FnOnce() -> io::Result<String>,
) -> io::Result<*const SECURITY_ATTRIBUTES> {
    use windows_sys::Win32::Security::Authorization::*;
    if let Some(sa) = cache.get() {
        return Ok(*sa as *const SECURITY_ATTRIBUTES);
    }
    let sddl = wide(build()?.as_ref());
    unsafe {
        let mut sd = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ))?;
        // Made once, kept for the life of the process.
        let sa = Box::leak(Box::new(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        }));
        Ok(*cache.get_or_init(|| sa as *const _ as usize) as *const SECURITY_ATTRIBUTES)
    }
}

/// Who may open our pipes: this account and SYSTEM (the default also lets
/// everyone read, and names Administrators as owner when elevated). The
/// integrity label keeps lower processes out: an unelevated program can't
/// drive an elevated hc.
fn pipe_security() -> io::Result<*const SECURITY_ATTRIBUTES> {
    static MADE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    security_attributes_from_sddl(&MADE, || {
        let (sid_text, level) = owner_sid_and_level()?;
        Ok(format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid_text})S:(ML;;NRNW;;;{level})"))
    })
}

/// Protected owner-only DACL for state directories (no inherited ACLs; files created
/// inside inherit SYSTEM + current user full control).
fn dir_security() -> io::Result<*const SECURITY_ATTRIBUTES> {
    static MADE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    security_attributes_from_sddl(&MADE, || {
        let (sid_text, _) = owner_sid_and_level()?;
        Ok(format!("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;{sid_text})"))
    })
}

fn new_instance(name: &[u16], first: bool) -> io::Result<Pipe> {
    let flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let h = unsafe {
        CreateNamedPipeW(name.as_ptr(), flags, mode, PIPE_UNLIMITED_INSTANCES, 65536, 65536, 0, pipe_security()?)
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Pipe::new(h)
}

/// A pipe name others connect to (blocking accepts: the holder).
pub struct Listener {
    name: Vec<u16>,
    next: std::sync::Mutex<Option<Pipe>>,
}

/// Discover only the legacy holder and the generations belonging to this session.
pub(crate) fn holder_endpoints(legacy: &Path, prefix: &str) -> io::Result<Vec<PathBuf>> {
    let dir = legacy.parent().expect("holder socket has a parent");
    let pattern = format!("{prefix}*.sock");
    let legacy_name = legacy.as_os_str();
    let mut sockets = Vec::new();
    for query in [legacy_name, OsStr::new(&pattern)] {
        let names = find_names(query).map_err(|error| {
            io::Error::new(error.kind(), format!("cannot discover holders for {}: {error}", legacy.display()))
        })?;
        for name in names {
            let path = dir.join(name);
            let text = path.to_string_lossy();
            let generation = text.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(".sock"));
            if path == legacy
                || generation.is_some_and(|id| {
                    matches!(id.len(), crate::paths::HOLDER_ID | 32) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            {
                sockets.push(path);
            }
        }
    }
    sockets.sort();
    sockets.dedup();
    Ok(sockets)
}

/// Holders are found by name, and a search cannot look below `\\.\pipe\`:
/// refuse a pipe name with another `\` in it rather than lose its holders.
pub fn check_socket(socket: &Path) -> Result<(), crate::rpc::RpcError> {
    let name = socket.to_string_lossy().replace('/', r"\").to_ascii_lowercase();
    let rest = name.strip_prefix(r"\\.\pipe\").or_else(|| name.strip_prefix(r"\\?\pipe\"));
    if !rest.is_some_and(|rest| rest.contains('\\')) {
        return Ok(());
    }
    Err(crate::rpc::RpcError::new(
        "usage",
        format!("the pipe name {} has a folder in it, so core could not find its holders", socket.display()),
        r"use a pipe name with no other \ after \\.\pipe\ (HC_SOCKET or socket in the config)",
    ))
}

/// The names a `FindFirstFileW` pattern matches: pipes under `\\.\pipe\`, files elsewhere.
fn find_names(pattern: &OsStr) -> io::Result<Vec<OsString>> {
    let pattern = wide(pattern);
    let mut data: WIN32_FIND_DATAW = unsafe { zeroed() };
    let handle = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_FILE_NOT_FOUND | ERROR_NO_MORE_FILES) => Ok(Vec::new()),
            _ => Err(error),
        };
    }

    let mut names = Vec::new();
    let error = loop {
        let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        names.push(OsString::from_wide(&data.cFileName[..len]));
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break io::Error::last_os_error();
        }
    };
    unsafe { FindClose(handle) };
    if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(names) } else { Err(error) }
}

pub fn may_autostart(explicit: bool) -> Result<(), crate::rpc::RpcError> {
    if explicit { Ok(()) } else { super::windows_session::check_autostart() }
}

pub fn status_may_start_core() -> bool {
    false
}

pub fn connect_error(error: &io::Error, existing_only: bool) -> Option<crate::rpc::RpcError> {
    if error.kind() == io::ErrorKind::PermissionDenied {
        Some(crate::rpc::RpcError::new(
            "unavailable",
            format!("the Windows core exists but this process cannot access its pipe: {error}"),
            "if it was started elevated or over SSH, stop it with 'hc server stop' in an elevated terminal on that Windows machine, then open Herdr or run 'hc server start' in a normal desktop terminal",
        ))
    } else if existing_only {
        Some(crate::rpc::RpcError::new(
            "unavailable",
            format!("the Windows core is not reachable: {error}"),
            "open Herdr on that Windows machine, or run 'hc server start' there",
        ))
    } else {
        None
    }
}

pub fn merge_env(env: &mut BTreeMap<String, String>, extra: BTreeMap<String, String>) {
    env.retain(|key, _| !extra.keys().any(|other| key.eq_ignore_ascii_case(other)));
    env.extend(extra);
}

pub fn listen(path: &Path) -> io::Result<Listener> {
    let name = wide(path.as_os_str());
    let first = new_instance(&name, true)?;
    Ok(Listener { name, next: std::sync::Mutex::new(Some(first)) })
}

impl Listener {
    pub fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
        std::iter::from_fn(move || Some(self.accept()))
    }

    fn accept(&self) -> io::Result<Stream> {
        let pipe = match self.next.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(pipe) => pipe,
            None => new_instance(&self.name, false)?,
        };
        let connected = pipe.io(false, |h, ov| unsafe { ConnectNamedPipe(h, ov) });
        match connected {
            Ok(_) => {}
            // A client that came before we waited is connected already.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => {}
            Err(e) => return Err(e),
        }
        *self.next.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_instance(&self.name, false)?);
        Ok(Stream(Arc::new(pipe)))
    }
}

pub type AsyncRead = tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeServer>;
pub type AsyncWrite = tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeServer>;

// Duplex named pipes cannot half-close: read EOF means the client disconnected.
pub async fn reply_closed(_read: &AsyncRead) {}

/// The core's pipe for clients.
pub struct AsyncListener {
    name: PathBuf,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl AsyncListener {
    /// Pipes are made inside the runtime; this only names it.
    pub fn bind(path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    pub fn serve(name: PathBuf) -> io::Result<AsyncListener> {
        let next = Self::create(&name, true)?;
        Ok(AsyncListener { name, next })
    }

    fn create(name: &Path, first: bool) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
        options.first_pipe_instance(first).reject_remote_clients(true);
        unsafe { options.create_with_security_attributes_raw(name, pipe_security()? as *mut c_void) }
    }

    pub async fn accept(&mut self) -> io::Result<(AsyncRead, AsyncWrite)> {
        self.next.connect().await?;
        let connected = std::mem::replace(&mut self.next, Self::create(&self.name, false)?);
        Ok(tokio::io::split(connected))
    }
}

/// Pipe names vanish with their last handle.
pub fn remove_endpoint(_: &Path) {}

// --- Files -----------------------------------------------------------------

/// Default homes for state and config (XDG_STATE_HOME / XDG_CONFIG_HOME win).
pub fn data_dirs() -> (PathBuf, PathBuf) {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| r"C:\".into());
    let local = std::env::var_os("LOCALAPPDATA").map_or_else(|| profile.join(r"AppData\Local"), PathBuf::from);
    let roaming = std::env::var_os("APPDATA").map_or_else(|| profile.join(r"AppData\Roaming"), PathBuf::from);
    (local, roaming)
}

/// Pipes live in their own namespace; names carry the user so two users'
/// cores never meet.
/// Pipe names: up to 256 characters.
pub const MAX_SOCKET_PATH: usize = 256;

pub fn endpoints(_state: &Path) -> (PathBuf, String) {
    let user: String =
        std::env::var("USERNAME").unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    (PathBuf::from(r"\\.\pipe\"), format!("herdr-core-{user}-"))
}

pub(crate) fn open_secret_temp(path: &Path) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let name = wide(path.as_os_str());
    let handle = unsafe {
        CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, pipe_security()?, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, null_mut())
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    if path.as_os_str().to_string_lossy().starts_with(r"\\.\pipe") {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let sa = dir_security()?;
    let name = wide(path.as_os_str());
    unsafe {
        if CreateDirectoryW(name.as_ptr(), sa) == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(err);
            }
        }
    }
    Ok(())
}

pub fn tighten_private_dir(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    };
    if path.as_os_str().to_string_lossy().starts_with(r"\\.\pipe") {
        return Ok(());
    }
    private_dir(path)?;
    let sa = dir_security()?;
    let name = wide(path.as_os_str());
    unsafe {
        let mut present: BOOL = 0;
        let mut defaulted: BOOL = 0;
        let mut dacl: *mut ACL = null_mut();
        check(GetSecurityDescriptorDacl((*sa).lpSecurityDescriptor, &mut present, &mut dacl, &mut defaulted))?;
        let status = SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        );
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    Ok(())
}

/// A new file with the user state directory's inherited permissions.
pub fn private_file(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

pub(crate) fn open_state_temp(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)
}

pub fn is_link(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    fn full_name(path: &Path) -> io::Result<Vec<u16>> {
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        Ok(wide(std::fs::canonicalize(parent)?.join(name).as_os_str()))
    }
    let (from, to) = (full_name(from)?, full_name(to)?);
    check(unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) })
}

pub fn try_lock(file: &File) -> bool {
    unsafe {
        let mut ov: OVERLAPPED = zeroed();
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        ) != 0
    }
}

pub fn can_replace(_: &Path) -> bool {
    true
}

pub fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

/// The files of a release, as they sit beside herdr-core.exe. conpty.dll is
/// built for hc's CPU but starts the OpenConsole of Windows' own CPU, so
/// every release carries both; an x64 hc on an Arm PC needs the arm64 one.
const RELEASE: [&str; 4] =
    ["herdr-core.exe", r"conpty\conpty.dll", r"conpty\x64\OpenConsole.exe", r"conpty\arm64\OpenConsole.exe"];

/// The executable path of a running process, when the OS can report it.
pub fn process_exe(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return None;
        }
        let _handle = OwnedHandle::from_raw_handle(raw);
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        if QueryFullProcessImageNameW(raw as HANDLE, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len) == 0 {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsString::from_wide(&path[..len as usize])))
    }
}

/// Default user-level install locations (never PATH).
pub fn default_install_candidates() -> Vec<PathBuf> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return Vec::new() };
    let dir = PathBuf::from(local).join(r"Programs\herdr-core");
    vec![dir.join("herdr-core.exe"), dir.join("hc.exe")]
}

/// Puts the release whose herdr-core.exe is `from` where `dest`'s folder
/// is. Windows won't overwrite a running file but will rename one: every
/// file is staged and checked first, then each old one is moved aside and
/// the new one moved in; any failure moves everything back. Moved-aside
/// files go on the next update. `hc.exe`, if it is a link to herdr-core.exe,
/// is linked to the new one.
pub fn swap_in(from: &Path, dest: &Path, works: impl Fn(&Path) -> bool) -> io::Result<()> {
    let dir = dest.parent().ok_or_else(|| io::Error::other("no folder"))?;
    let src = from.parent().ok_or_else(|| io::Error::other("no folder"))?;
    let _lock = retry(|| {
        std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().create(true).truncate(false).write(true),
            0,
        )
        .open(dir.join(".update.lock"))
    })?;
    for leftover in [dir.to_path_buf(), dir.join("conpty"), dir.join(r"conpty\x64"), dir.join(r"conpty\arm64")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
    {
        // Only what an update named: <release file>.<old|new|failed>-<pid>-<32 hex>.
        let name = leftover.file_name().to_string_lossy().to_ascii_lowercase();
        let tagged = |rest: &str| {
            rest.split_once('-').is_some_and(|(pid, hex)| {
                !pid.is_empty()
                    && pid.bytes().all(|b| b.is_ascii_digit())
                    && hex.len() == 32
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
            })
        };
        let ours = ["herdr-core.exe", "conpty.dll", "openconsole.exe", "hc.exe"]
            .iter()
            .flat_map(|f| ["old", "new", "failed"].map(|w| format!("{f}.{w}-")))
            .any(|prefix| name.strip_prefix(&prefix).is_some_and(tagged));
        if ours {
            let _ = std::fs::remove_file(leftover.path()); // still in use: next time
        }
    }
    let tag = format!("{}-{}", std::process::id(), crate::platform::random_hex());
    let aside = |p: &Path, what: &str| PathBuf::from(format!("{}.{what}-{tag}", p.display()));
    let exe = dir.join(RELEASE[0]);
    let hc = dir.join("hc.exe");
    let linked = |a: &Path, b: &Path| matches!((std::fs::metadata(a), std::fs::metadata(b)), (Ok(a), Ok(b)) if file_identity(&a) == file_identity(&b));
    let hc_ours = linked(&hc, &exe);

    // (staged, final) pairs, all staged before anything moves.
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let stage = || -> io::Result<Vec<(PathBuf, PathBuf)>> {
        let mut done = Vec::new();
        for rel in RELEASE {
            let (from, to) = (src.join(rel), dir.join(rel));
            if !from.is_file() {
                continue; // a bare exe (an app's own build): its ConPTY stays
            }
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::copy(&from, aside(&to, "new"))?;
            done.push((aside(&to, "new"), to));
        }
        Ok(done)
    };
    let result = (|| {
        staged = stage()?;
        if !staged.first().is_some_and(|(s, _)| works(s)) {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        if hc_ours {
            std::fs::hard_link(&staged[0].0, aside(&hc, "new"))?;
            staged.push((aside(&hc, "new"), hc.clone()));
        }
        Ok(())
    })();
    let cleanup = |staged: &[(PathBuf, PathBuf)]| staged.iter().for_each(|(s, _)| drop(std::fs::remove_file(s)));
    if let Err(e) = result {
        cleanup(&staged);
        return Err(e);
    }

    // (final, moved-aside old) for each file swapped so far.
    let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for (new, to) in &staged {
        let old = to.exists().then(|| aside(to, "old"));
        let step = old.as_ref().map_or(Ok(()), |old| retry(|| std::fs::rename(to, old))).and_then(|_| {
            retry(|| std::fs::rename(new, to)).inspect_err(|_| {
                if let Some(old) = &old {
                    let _ = retry(|| std::fs::rename(old, to));
                }
            })
        });
        if let Err(e) = step {
            // Back as it was, with the same patience as going forward (a
            // scanner may be reading the file we just moved in). What can't
            // go back is said, and its old copy kept out of cleanup's reach.
            let mut stuck = Vec::new();
            for (to, old) in swapped.iter().rev() {
                let moved = retry(|| std::fs::rename(to, aside(to, "failed")));
                if let Some(old) = old
                    && (moved.is_err() || retry(|| std::fs::rename(old, to)).is_err())
                {
                    let keep = aside(to, "keep");
                    let _ = std::fs::rename(old, &keep);
                    stuck.push(format!("{} (the previous one is {})", to.display(), keep.display()));
                }
            }
            cleanup(&staged);
            if !stuck.is_empty() {
                return Err(io::Error::other(format!("{e}; and could not put back {}", stuck.join(", "))));
            }
            return Err(e);
        }
        swapped.push((to.clone(), old));
    }
    Ok(())
}

/// A file someone briefly holds (a scanner, an indexer): tried for 5 s.
fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = std::time::Instant::now();
    loop {
        match op() {
            // Access denied, sharing violation.
            Err(e)
                if matches!(e.raw_os_error(), Some(5 | 32)) && start.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

pub fn file_identity(m: &std::fs::Metadata) -> String {
    use std::os::windows::fs::MetadataExt;
    format!("{}:{}:{}", m.creation_time(), m.last_write_time(), m.file_size())
}

// --- Processes -------------------------------------------------------------

/// Starts `cmd` with no console (no new process group: that would turn off
/// Ctrl+C for every program the holder starts), out of the job of
/// the terminal it was started from (ending that terminal won't end it),
/// stdin/stdout to NUL and stderr to `log`. It inherits only those two
/// handles: std's spawn hands down every inheritable one, and a pipe of an
/// ssh session living on in the daemon keeps that session from ending.
pub fn spawn_detached(cmd: Command, log: File, clean: bool) -> io::Result<()> {
    let mut env: BTreeMap<String, String> = if clean { BTreeMap::new() } else { std::env::vars().collect() };
    for (k, v) in cmd.get_envs() {
        let k = k.to_string_lossy().into_owned();
        match v {
            Some(v) => env.insert(k, v.to_string_lossy().into_owned()),
            None => env.remove(&k),
        };
    }
    let parts: Vec<String> =
        std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| quote(&a.to_string_lossy())).collect();
    let mut line = wide(parts.join(" ").as_ref());
    let mut block = env_block(&env);
    let nul = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
    unsafe {
        let handles = [nul.as_raw_handle() as HANDLE, log.as_raw_handle() as HANDLE];
        for h in handles {
            check(SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT))?;
        }
        let mut n = 0usize;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut n);
        let mut attrs = vec![0u8; n];
        let list = attrs.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut n))?;
        let set = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        );
        let mut si: STARTUPINFOEXW = zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = list;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = handles[0];
        si.StartupInfo.hStdOutput = handles[0];
        si.StartupInfo.hStdError = handles[1];
        let mut pi: PROCESS_INFORMATION = zeroed();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS;
        let mut start = |flags| {
            CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                flags,
                block.as_mut_ptr().cast(),
                null(),
                &si.StartupInfo,
                &mut pi,
            ) != 0
        };
        let mut started = set != 0 && start(flags | CREATE_BREAKAWAY_FROM_JOB);
        // A job that won't let us leave. Under ssh, one that kills on close
        // ends every terminal at logout: refuse. Elsewhere
        // (cargo, some launchers) stay in it and live as long as it does.
        if !started && set != 0 && GetLastError() == ERROR_ACCESS_DENIED {
            if std::env::var_os("SSH_CONNECTION").is_some() && job_kills_on_close() {
                DeleteProcThreadAttributeList(list);
                return Err(io::Error::other(
                    "this ssh session ends everything it started when you log out, and won't let hc leave: start hc once outside ssh (hc server start in a local terminal), then ssh in",
                ));
            }
            started = start(flags);
        }
        let err = io::Error::last_os_error();
        DeleteProcThreadAttributeList(list);
        if !started {
            return Err(err);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

/// Whether the job we run in (if any) ends its processes when it closes.
fn job_kills_on_close() -> bool {
    unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        let ok = QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        );
        ok != 0 && limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0
    }
}

pub fn parent_pid() -> u32 {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    unsafe {
        let me = GetCurrentProcessId();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return 0;
        }
        let snap = OwnedHandle::from_raw_handle(snap as RawHandle);
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.as_raw_handle() as HANDLE, &mut entry);
        while ok != 0 {
            if entry.th32ProcessID == me {
                return entry.th32ParentProcessID;
            }
            ok = Process32NextW(snap.as_raw_handle() as HANDLE, &mut entry);
        }
        0
    }
}

pub fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}

pub fn random_bytes(bytes: &mut [u8]) {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let status =
        unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert_eq!(status, 0, "BCryptGenRandom failed");
}

/// SHA-256 as lowercase hex, by Windows (no sha256sum there).
pub fn sha256(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut out = [0u8; 32];
    let status = unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, bytes.as_ptr(), bytes.len() as u32, out.as_mut_ptr(), 32)
    };
    (status == 0).then(|| out.iter().map(|b| format!("{b:02x}")).collect())
}

/// No SIGTERM: planned restarts come through the API.
pub async fn termination() {
    std::future::pending::<()>().await
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".into()).to_lowercase()
}

/// This system's own id (MachineGuid, new on a sysprepped clone). None when unreadable.
pub fn machine_id() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = text.lines().find(|l| l.contains("MachineGuid"))?;
    line.split_whitespace().last().map(String::from)
}

/// Windows has no SIGTERM handoff; a requested restart is bounded by its expiry.
pub fn boot_id() -> io::Result<Option<String>> {
    Ok(None)
}

pub(crate) fn unsupported_family(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(10047)
}

/// Windows' own CPU, not this process's: `aarch64` for an x64 hc emulated on
/// an Arm PC. IsWow64Process2 is looked up, not linked: it is newer than
/// some Windows hc still starts on.
pub fn native_arch() -> &'static str {
    use windows_sys::Win32::System::LibraryLoader::*;
    type Wow64Process2 = unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> BOOL;
    const AMD64: u16 = 0x8664;
    const ARM64: u16 = 0xAA64;
    // SAFETY: NUL-terminated names; kernel32 stays loaded; the signature is
    // IsWow64Process2's.
    let native = unsafe {
        let kernel32 = GetModuleHandleW(wide("kernel32.dll".as_ref()).as_ptr());
        GetProcAddress(kernel32, c"IsWow64Process2".as_ptr().cast()).and_then(|f| {
            let f = std::mem::transmute::<unsafe extern "system" fn() -> isize, Wow64Process2>(f);
            let (mut process, mut native) = (0u16, 0u16);
            (f(GetCurrentProcess(), &mut process, &mut native) != 0).then_some(native)
        })
    };
    match native {
        Some(ARM64) => "aarch64",
        Some(AMD64) => "x86_64",
        _ => std::env::consts::ARCH,
    }
}

impl Stream {
    pub(crate) fn into_async(
        self,
    ) -> io::Result<(impl tokio::io::AsyncRead + Unpin, impl tokio::io::AsyncWrite + Unpin)> {
        use std::os::windows::io::IntoRawHandle;
        let pipe = Arc::try_unwrap(self.0).map_err(|_| io::Error::other("shared stream"))?;
        // The connected handle is overlapped and ownership passes to Tokio.
        let client = unsafe {
            tokio::net::windows::named_pipe::NamedPipeClient::from_raw_handle(pipe.handle.into_raw_handle())?
        };
        Ok(tokio::io::split(client))
    }
}

#[tokio::test]
async fn stream_eof_keeps_the_named_pipe_open_for_replies() {
    use crate::{stream, wire};
    use tokio::io::AsyncWriteExt;
    let path = PathBuf::from(format!(r"\\.\pipe\herdr-stream-{}", crate::platform::random_hex()));
    let mut listener = AsyncListener::serve(path.clone()).unwrap();
    let (mut rx, mut tx) = connect(&path).unwrap().into_async().unwrap();
    let (mut read, mut write) = listener.accept().await.unwrap();
    tx.write_all(&wire::encode(1, wire::CLOSE, &[])).await.unwrap();
    assert_eq!(stream::frame(&mut read, false).await.unwrap(), stream::Frame::Eof);
    write.write_all(&wire::encode(1, wire::DATA, &[0, 255])).await.unwrap();
    assert_eq!(stream::frame(&mut rx, false).await.unwrap(), stream::Frame::Data(1, vec![0, 255]));
}

#[cfg(test)]
mod holder_discovery_tests {
    use super::*;

    #[test]
    fn discovers_only_the_named_sessions_legacy_and_current_holders() -> io::Result<()> {
        let stem = format!(r"\\.\pipe\herdr-test-{}", crate::platform::random_hex());
        let legacy = PathBuf::from(format!("{stem}.holder.sock"));
        let prefix = format!("{stem}.holder.");
        let current = PathBuf::from(format!("{prefix}01234567.sock"));
        let older = PathBuf::from(format!("{prefix}0123456789abcdef0123456789abcdef.sock"));
        let other_session = PathBuf::from(format!("{stem}-other.holder.01234567.sock"));
        let overlapping_session = PathBuf::from(format!("{prefix}dev.holder.01234567.sock"));
        let non_hex_generation = PathBuf::from(format!("{prefix}not-hex0.sock"));
        let wrong_suffix = PathBuf::from(format!("{prefix}01234567.other"));

        assert!(holder_endpoints(&legacy, &prefix)?.is_empty());
        let _listeners = [
            listen(&legacy)?,
            listen(&current)?,
            listen(&older)?,
            listen(&other_session)?,
            listen(&overlapping_session)?,
            listen(&non_hex_generation)?,
            listen(&wrong_suffix)?,
        ];
        let found = holder_endpoints(&legacy, &prefix)?;
        let mut expected = vec![legacy, current, older];
        expected.sort();
        assert_eq!(found, expected);
        Ok(())
    }

    #[test]
    fn a_pipe_name_with_a_folder_is_refused() {
        for good in [r"\\.\pipe\herdr-core-me-default.sock", r"C:\Users\me\run\core.sock"] {
            assert!(check_socket(Path::new(good)).is_ok(), "{good}");
        }
        for bad in [r"\\.\pipe\team\core.sock", r"\\.\PIPE\a\b", "//./pipe/a/b", r"\\?\pipe\a\b"] {
            assert!(check_socket(Path::new(bad)).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod tests {
    /// Windows' own CPU, even when hc runs emulated: what the machine's
    /// settings say, not this process.
    #[test]
    fn native_arch_is_the_machines_cpu() {
        let key = r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
        let out =
            std::process::Command::new("reg").args(["query", key, "/v", "PROCESSOR_ARCHITECTURE"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let machine = text.split_whitespace().last().unwrap();
        let want = match machine {
            "ARM64" => "aarch64",
            "AMD64" => "x86_64",
            other => panic!("unexpected CPU {other}"),
        };
        assert_eq!(super::native_arch(), want);
    }
}
