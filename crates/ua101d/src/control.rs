//! Control channel: the daemon's equivalent of the Windows driver's IOCTL
//! interface. Clients (the panel, scripts) connect to a Unix socket and
//! exchange one text line per message:
//!
//! ```text
//! client → daemon   dt1 AA AA AA AA DD [DD…]   write device parameters
//!                   rq1 AA AA AA AA SIZE        read device memory (SIZE in
//!                                               decimal); replies arrive as dt1
//!                   hello                       request info + full state
//!                   patch on|off|clear          software patch bay
//!                   route OUT IN                cable INPUT IN to OUTPUT OUT
//!                                               (1-based; IN 0 removes it)
//! daemon → client   info rate=R inputs=I outputs=O connected=0|1
//!                   patch on|off R,R,…          patch bay state: per output,
//!                                               the cabled input (0 = none)
//!                   dt1 AA AA AA AA DD [DD…]   parameter value (state dump,
//!                                               echo of writes, or a change
//!                                               reported by the unit)
//!                   levels in v,v,… out v,v,…   peak levels, ~20 per second
//!                   err MESSAGE
//! ```
//!
//! Like the Windows driver, the daemon keeps a mirror of every parameter
//! (the unit cannot be read back) and persists the mixer part so it is
//! restored when the unit is reconnected.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
};

#[cfg(unix)]
use std::io::{BufRead, BufReader};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[cfg(unix)]
type Conn = UnixStream;
#[cfg(windows)]
type Conn = fs::File;

/// A request from a client.
pub enum Request {
    Write([u8; 4], Vec<u8>),
    /// Roland RQ1 data request; the unit answers with DT1 messages, which
    /// are broadcast like any other parameter.
    Read([u8; 4], u32),
    Hello(u64),
    Patch(PatchCommand),
}

/// Software patch bay commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchCommand {
    Enable(bool),
    Clear,
    /// 0-based output, 0-based input (`None` removes the cable).
    Route(usize, Option<usize>),
}

pub fn parse_patch(line: &str) -> Option<PatchCommand> {
    let mut it = line.split_whitespace();
    let cmd = match (it.next()?, it.next()?) {
        ("patch", "on") => PatchCommand::Enable(true),
        ("patch", "off") => PatchCommand::Enable(false),
        ("patch", "clear") => PatchCommand::Clear,
        ("route", out) => {
            let out: usize = out.parse().ok()?;
            let input: usize = it.next()?.parse().ok()?;
            PatchCommand::Route(out.checked_sub(1)?, input.checked_sub(1))
        }
        _ => return None,
    };
    it.next().is_none().then_some(cmd)
}

/// `patch on|off R,R,…` for `outputs` outputs.
pub fn patch_line(p: &ua101_usb::Patchbay, outputs: usize) -> String {
    let routes: Vec<String> = (0..outputs)
        .map(|o| p.route(o).map_or(0, |i| i + 1).to_string())
        .collect();
    format!(
        "patch {} {}",
        if p.is_enabled() { "on" } else { "off" },
        routes.join(",")
    )
}

/// Applies a `patch on|off R,R,…` line (as saved by [`save_patch`]).
pub fn apply_patch_line(p: &ua101_usb::Patchbay, line: &str) -> bool {
    let mut it = line.split_whitespace();
    let (Some("patch"), Some(state), Some(routes)) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    let on = match state {
        "on" => true,
        "off" => false,
        _ => return false,
    };
    let parsed: Option<Vec<usize>> = routes.split(',').map(|r| r.parse().ok()).collect();
    let Some(parsed) = parsed else { return false };
    p.clear();
    for (o, r) in parsed.into_iter().enumerate() {
        p.set_route(o, r.checked_sub(1));
    }
    p.set_enabled(on);
    true
}

/// Parameter mirror keyed by address.
pub type State = BTreeMap<[u8; 4], Vec<u8>>;

pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses `AA AA AA AA DD…` (7-bit hex bytes).
pub fn parse_dt1_args(s: &str) -> Option<([u8; 4], Vec<u8>)> {
    let bytes: Option<Vec<u8>> = s
        .split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).ok().filter(|v| *v < 0x80))
        .collect();
    let bytes = bytes?;
    if bytes.len() < 5 {
        return None;
    }
    Some((
        [bytes[0], bytes[1], bytes[2], bytes[3]],
        bytes[4..].to_vec(),
    ))
}

/// Connected clients.
#[derive(Default, Clone)]
pub struct Clients {
    inner: Arc<Mutex<Vec<(u64, Conn)>>>,
}

impl Clients {
    pub fn broadcast(&self, line: &str) {
        let Ok(mut v) = self.inner.lock() else { return };
        v.retain_mut(|(_, s)| writeln!(s, "{line}").is_ok());
    }

    pub fn send_to(&self, id: u64, line: &str) {
        let Ok(mut v) = self.inner.lock() else { return };
        v.retain_mut(|(cid, s)| *cid != id || writeln!(s, "{line}").is_ok());
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().map(|v| v.is_empty()).unwrap_or(true)
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Turns one request line from client `id` into a [`Request`].
fn process_line(line: &str, id: u64, clients: &Clients, requests: &Sender<Request>) {
    if line == "hello" {
        let _ = requests.send(Request::Hello(id));
    } else if line.starts_with("patch") || line.starts_with("route") {
        match parse_patch(line) {
            Some(c) => {
                let _ = requests.send(Request::Patch(c));
            }
            None => clients.send_to(id, "err usage: patch on|off|clear, route OUT IN"),
        }
    } else if let Some(rest) = line.strip_prefix("rq1 ") {
        let mut it = rest.split_whitespace();
        let addr: Option<Vec<u8>> = it
            .by_ref()
            .take(4)
            .map(|b| u8::from_str_radix(b, 16).ok().filter(|v| *v < 0x80))
            .collect();
        match (addr, it.next().and_then(|s| s.parse::<u32>().ok())) {
            (Some(a), Some(size)) if a.len() == 4 => {
                let _ = requests.send(Request::Read([a[0], a[1], a[2], a[3]], size));
            }
            _ => clients.send_to(id, "err usage: rq1 AA AA AA AA SIZE"),
        }
    } else if let Some(rest) = line.strip_prefix("dt1 ") {
        match parse_dt1_args(rest) {
            Some((a, d)) => {
                let _ = requests.send(Request::Write(a, d));
            }
            None => clients.send_to(id, "err bad dt1 arguments"),
        }
    } else if !line.is_empty() {
        clients.send_to(id, "err unknown command");
    }
}

/// Reads request lines from one Unix socket client until it disconnects.
#[cfg(unix)]
fn serve_client<R: BufRead>(reader: R, id: u64, clients: Clients, requests: Sender<Request>) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        process_line(line.trim(), id, &clients, &requests);
    }
}

/// Reads request lines from one Windows pipe client until it disconnects.
///
/// A blocking `ReadFile` on the server end of a synchronous named pipe blocks
/// writes on the other handle of the same pipe, so this polls with
/// `PeekNamedPipe` and only reads when bytes are waiting.
#[cfg(windows)]
fn serve_client_pipe(mut reader: fs::File, id: u64, clients: Clients, requests: Sender<Request>) {
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let handle = reader.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let mut available = 0u32;
        // SAFETY: `handle` is a live pipe handle; a null buffer only queries.
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            break; // client closed the pipe
        }
        if available == 0 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&buf[..n]);
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw[..raw.len() - 1]);
            process_line(line.trim(), id, &clients, &requests);
        }
    }
}

/// Starts accepting clients on `path`. Each line a client sends becomes a
/// [`Request`].
#[cfg(unix)]
pub fn listen(path: &Path, clients: Clients, requests: Sender<Request>) -> std::io::Result<()> {
    if path.exists() {
        // A stale socket from a previous run; refuse if a daemon answers.
        if UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("another ua101d is already listening on {}", path.display()),
            ));
        }
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    thread::Builder::new()
        .name("ua101d-accept".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                if let Ok(mut v) = clients.inner.lock() {
                    v.push((id, stream));
                }
                let requests = requests.clone();
                let clients = clients.clone();
                let _ = thread::Builder::new()
                    .name(format!("ua101d-client-{id}"))
                    .spawn(move || serve_client(BufReader::new(reader), id, clients, requests));
            }
        })?;
    Ok(())
}

/// Windows: one named-pipe instance per client, named after `path`
/// (`\\.\pipe\ua101d`).
#[cfg(windows)]
pub fn listen(path: &Path, clients: Clients, requests: Sender<Request>) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    fn create_pipe(name: &[u16], first: bool) -> std::io::Result<HANDLE> {
        let open_mode = PIPE_ACCESS_DUPLEX
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        // SAFETY: `name` is NUL-terminated and all other arguments are valid.
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65_536,
                65_536,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(handle)
        }
    }

    let name: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let first = match create_pipe(&name, true) {
        Ok(h) => h,
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("another ua101d is already listening on {}", path.display()),
            ));
        }
        Err(e) => return Err(e),
    };
    // Raw handles are plain pointers, which are not `Send`; the pipe handle
    // crosses into the accept thread as an integer.
    let first = first as usize;
    thread::Builder::new()
        .name("ua101d-accept".into())
        .spawn(move || {
            let mut instance = first;
            loop {
                // SAFETY: `instance` is a valid pipe handle from CreateNamedPipeW.
                let connected =
                    unsafe { ConnectNamedPipe(instance as HANDLE, std::ptr::null_mut()) };
                if connected == 0 {
                    // SAFETY: GetLastError takes no arguments.
                    let err = unsafe { GetLastError() };
                    if err != ERROR_PIPE_CONNECTED {
                        // SAFETY: closes the unused instance once.
                        unsafe { CloseHandle(instance as HANDLE) };
                        match create_pipe(&name, false) {
                            Ok(h) => {
                                instance = h as usize;
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
                let next = create_pipe(&name, false).ok().map(|h| h as usize);
                // SAFETY: ownership of the connected handle moves into `stream`.
                let stream = unsafe {
                    fs::File::from_raw_handle(instance as std::os::windows::io::RawHandle)
                };
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let reader = match stream.try_clone() {
                    Ok(reader) => reader,
                    Err(_) => match next {
                        Some(h) => {
                            instance = h;
                            continue;
                        }
                        None => break,
                    },
                };
                if let Ok(mut v) = clients.inner.lock() {
                    v.push((id, stream));
                }
                let (req, cli) = (requests.clone(), clients.clone());
                let _ = thread::Builder::new()
                    .name(format!("ua101d-client-{id}"))
                    .spawn(move || serve_client_pipe(reader, id, cli, req));
                match next {
                    Some(h) => instance = h,
                    None => break,
                }
            }
        })?;
    Ok(())
}

/// Where the mixer mirror is saved.
#[cfg(not(windows))]
pub fn state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("ua101d").join("mixer.txt")
}

/// Where the mixer mirror is saved.
#[cfg(windows)]
pub fn state_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("ua101d").join("mixer.txt")
}

/// Where the software patch bay is saved. It only routes audio inside the
/// daemon, so it is always restored.
pub fn patch_path() -> PathBuf {
    state_path().with_file_name("patchbay.txt")
}

pub fn save_patch(path: &Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, format!("{line}\n"));
}

/// Loads saved parameters (`AA AA AA AA = DD …` per line).
pub fn load_state(path: &Path) -> State {
    let mut state = State::new();
    if let Ok(text) = fs::read_to_string(path) {
        for line in text.lines() {
            if let Some((a, d)) = line.split_once('=') {
                if let Some((addr, data)) = parse_dt1_args(&format!("{a} {d}")) {
                    state.insert(addr, data);
                }
            }
        }
    }
    state
}

/// Saves the mixer part of the mirror (everything outside the unit's
/// front-panel status block `00 01 xx xx`).
pub fn save_state(path: &Path, state: &State) {
    let mut out = String::new();
    for (a, d) in state {
        if is_persistent(a) {
            out.push_str(&format!("{} = {}\n", hex(a), hex(d)));
        }
    }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, out);
}

/// Mixer blocks (`00 03`…`00 05`) are restored at startup. Device memory
/// operations, the patch bay and the front-panel status are not.
pub fn is_persistent(address: &[u8; 4]) -> bool {
    address[0] == 0x00 && (0x03..=0x05).contains(&address[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dt1_arguments() {
        assert_eq!(
            parse_dt1_args("00 04 00 03 04 00 00 00"),
            Some(([0, 4, 0, 3], vec![4, 0, 0, 0]))
        );
        assert_eq!(parse_dt1_args("00 04 00"), None);
        assert_eq!(parse_dt1_args("00 04 00 03 80"), None);
    }

    #[test]
    fn parses_patch_commands() {
        assert_eq!(parse_patch("patch on"), Some(PatchCommand::Enable(true)));
        assert_eq!(parse_patch("patch clear"), Some(PatchCommand::Clear));
        assert_eq!(
            parse_patch("route 3 1"),
            Some(PatchCommand::Route(2, Some(0)))
        );
        assert_eq!(parse_patch("route 3 0"), Some(PatchCommand::Route(2, None)));
        assert_eq!(parse_patch("route 0 1"), None);
        assert_eq!(parse_patch("route 3"), None);
        assert_eq!(parse_patch("patch maybe"), None);
    }

    #[test]
    fn patch_line_roundtrip() {
        let p = ua101_usb::Patchbay::default();
        p.set_route(1, Some(4));
        p.set_enabled(true);
        let line = patch_line(&p, 4);
        assert_eq!(line, "patch on 0,5,0,0");
        let q = ua101_usb::Patchbay::default();
        assert!(apply_patch_line(&q, &line));
        assert!(q.is_enabled());
        assert_eq!(q.route(1), Some(4));
        assert_eq!(q.route(0), None);
    }

    #[test]
    fn state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ua101d-test-{}", std::process::id()));
        let path = dir.join("mixer.txt");
        let mut s = State::new();
        s.insert([0, 4, 1, 2], vec![1]);
        s.insert([0, 1, 0, 4], vec![1]); // front panel: not persisted
        save_state(&path, &s);
        let back = load_state(&path);
        assert_eq!(back.len(), 1);
        assert_eq!(back.get(&[0, 4, 1, 2]), Some(&vec![1]));
        let _ = fs::remove_dir_all(dir);
    }
}
