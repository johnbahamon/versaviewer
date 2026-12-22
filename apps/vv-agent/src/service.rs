//! The agent as a Windows service (prototype, ADR-0013 part 2).
//!
//! Elevation prompts and the sign-in screen are only within reach of the
//! system account. Services run as it, but in session 0, which has no
//! screen. So the service itself only supervises. It keeps a pair of
//! processes running (this same executable), and starts both again whenever
//! one ends or the console moves to another session:
//!
//! * the **host**, as the system, in the session that is on the console:
//!   captures, encodes, injects input and shows that a session is on. It
//!   never touches the network;
//! * the **network** process, which talks to the signaling server and the
//!   viewer, and is the one to assume an attacker may take over. It runs as
//!   LocalService stripped of its privileges, at low integrity and unable to
//!   start other processes. All it has is two pipes to the host
//!   ([`vv_engine::split`]).
//!
//! What runs as the system must not be replaceable by anybody else, nor its
//! password readable: installing copies the executable to Program Files,
//! which only administrators can write, and keeps the agent's arguments in a
//! file there that only administrators and the system can read.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vv_engine::desktop::Source;
use vv_engine::split::Host;
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetSidSubAuthority,
    GetSidSubAuthorityCount, GetTokenInformation, LOGON32_LOGON_SERVICE,
    LOGON32_PROVIDER_DEFAULT, LogonUserW, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenIntegrityLevel, TokenPrimary, TokenPrivileges, TokenSessionId,
    WinLowLabelSid,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessAsUserW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, INFINITE, InitializeProcThreadAttributeList, OpenEventW,
    OpenProcess, OpenProcessToken, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_DUP_HANDLE, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, TerminateProcess, UpdateProcThreadAttribute, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_System, SHGetKnownFolderPath};
use windows_sys::core::GUID;

const NAME: &str = "VersaViewerAgent";
const NO_SESSION: u32 = u32::MAX;
/// How often the supervisor looks at the worker and the console session.
const CHECK: Duration = Duration::from_secs(1);
/// Least time between two starts of the worker.
const RESTART: Duration = Duration::from_secs(3);
/// How long the worker may take to say goodbye before it is ended.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// The log starts over beyond this size when the worker starts.
const MAX_LOG: u64 = 5 * 1024 * 1024;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn check(ok: i32, what: &'static str) -> Result<()> {
    if ok == 0 { Err(std::io::Error::last_os_error()).context(what) } else { Ok(()) }
}

struct Handle(HANDLE);

// SAFETY: a kernel handle can be used and closed from any thread.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: wraps only handles we own.
        unsafe { CloseHandle(self.0) };
    }
}

fn owned(handle: HANDLE, what: &'static str) -> Result<Handle> {
    if handle.is_null() { Err(std::io::Error::last_os_error()).context(what) } else { Ok(Handle(handle)) }
}

/// Asked of the system rather than read from the environment, which the
/// user who launches the installer controls.
fn known_folder(id: &GUID) -> Result<PathBuf> {
    let mut path = std::ptr::null_mut();
    // SAFETY: valid out-pointer; the string is NUL-terminated, and freed once
    // copied (freeing null is allowed).
    unsafe {
        let result = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut path);
        let found = if result >= 0 {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            Some(PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, len))))
        } else {
            None
        };
        CoTaskMemFree(path.cast());
        found.ok_or_else(|| anyhow!("SHGetKnownFolderPath: 0x{result:08x}"))
    }
}

fn install_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join("VersaViewer"))
}

fn config_file() -> Result<PathBuf> {
    Ok(install_dir()?.join("service.args"))
}

// ------------------------------------------------------------ installing

/// Installs and starts the service. `args`: what the agent is to run with.
pub fn install(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a.contains(['\n', '\r'])) {
        bail!("los argumentos no pueden contener saltos de línea");
    }
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
            .context("hace falta una consola abierta como administrador")?;
    remove(&manager)?;

    let dir = install_dir()?;
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join("vv-agent.exe");
    let source = std::env::current_exe()?;
    if source != exe {
        // A service counts as stopped a moment before its process is gone,
        // and Windows does not let a running executable be replaced.
        let started = Instant::now();
        while let Err(e) = std::fs::copy(&source, &exe) {
            if started.elapsed() > STOP_TIMEOUT * 2 {
                return Err(e).with_context(|| format!("copiando el agente a {}", dir.display()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    write_private(&config_file()?, &args.join("\n"))?;

    let service = manager.create_service(
        &ServiceInfo {
            name: NAME.into(),
            display_name: "VersaViewer Agent".into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: exe,
            launch_arguments: vec!["--service-run".into()],
            dependencies: vec![],
            account_name: None, // LocalSystem
            account_password: None,
        },
        ServiceAccess::START,
    )?;
    service.start::<&OsStr>(&[])?;
    println!("  Servicio instalado en {} y en marcha. Arrancará con el equipo.", dir.display());
    println!("  Para quitarlo: vv-agent.exe --uninstall-service (como administrador).");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let existed = remove(&manager).context("hace falta una consola abierta como administrador")?;
    // The password goes with it; the executable may be the one running.
    let config = config_file()?;
    if config.exists() {
        std::fs::remove_file(&config).context("borrando la configuración del servicio")?;
    }
    println!("  {}", if existed { "Servicio detenido y eliminado." } else { "El servicio no estaba instalado." });
    Ok(())
}

/// Stops and deletes the service. `false` if there was none.
fn remove(manager: &ServiceManager) -> Result<bool> {
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let service = match manager.open_service(NAME, access) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let asked = Instant::now();
        while service.query_status()?.current_state != ServiceState::Stopped {
            if asked.elapsed() > STOP_TIMEOUT * 3 {
                bail!("el servicio no se detiene");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    service.delete()?;
    Ok(true)
}

/// Writes a file only administrators and the system can read. Restricted
/// while still empty, so the contents are never exposed.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    std::fs::File::create(path)?;
    let icacls = known_folder(&FOLDERID_System)?.join("icacls.exe");
    let output = std::process::Command::new(icacls)
        .arg(path)
        // By SID, whose names are translated: system, administrators.
        .args(["/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F"])
        .output()
        .context("icacls")?;
    if !output.status.success() {
        let _ = std::fs::remove_file(path);
        bail!("no se pudieron restringir los permisos de {}", path.display());
    }
    std::fs::write(path, contents)?;
    Ok(())
}

// ------------------------------------------------------------ supervising

define_windows_service!(ffi_service_main, service_main);

/// Entry point when the system starts the service.
pub fn run() -> Result<()> {
    service_dispatcher::start(NAME, ffi_service_main).context("solo Windows puede arrancar el servicio")
}

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = supervise() {
        note(&format!("service failed: {e:#}"));
    }
}

/// A line in the service's own log.
pub fn note(line: &str) {
    let Ok(dir) = install_dir() else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("service.log")) {
        let secs = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
        let _ = writeln!(file, "{secs} {line}");
    }
}

fn supervise() -> Result<()> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let status = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let report = |state, accepted, wait_hint| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint,
            process_id: None,
        })
    };
    report(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, Duration::ZERO)?;
    note("service started");
    let worker = keep_worker(&stop_rx);
    report(ServiceState::StopPending, ServiceControlAccept::empty(), STOP_TIMEOUT * 2)?;
    if let Some(worker) = worker {
        worker.stop();
    }
    note("service stopped");
    report(ServiceState::Stopped, ServiceControlAccept::empty(), Duration::ZERO)?;
    Ok(())
}

/// Keeps a worker in the console session until told to stop; returns the
/// one running then.
fn keep_worker(stop: &Receiver<()>) -> Option<Worker> {
    let mut worker: Option<Worker> = None;
    let mut last_start: Option<Instant> = None;
    loop {
        // SAFETY: no preconditions.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(current) = worker.take() {
            if !current.running() {
                note("the agent ended");
                current.end(Duration::ZERO);
            } else if current.session != session {
                note(&format!("the console moved from session {} to {session}", current.session));
                current.stop();
            } else {
                worker = Some(current);
            }
        }
        if worker.is_none() && session != NO_SESSION && last_start.is_none_or(|t| t.elapsed() >= RESTART) {
            last_start = Some(Instant::now());
            match Worker::start(session) {
                Ok(started) => {
                    note(&format!("agent started in session {session}"));
                    worker = Some(started);
                }
                Err(e) => note(&format!("cannot start the agent in session {session}: {e:#}")),
            }
        }
        match stop.recv_timeout(CHECK) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return worker,
        }
    }
}

/// The pair of processes that make up a running agent.
struct Worker {
    host: Handle,
    network: Handle,
    stop: Handle,
    /// The host's ends of the pipes, which it takes from here.
    _pipes: [Handle; 2],
    session: u32,
}

impl Worker {
    fn start(session: u32) -> Result<Self> {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let pid = std::process::id();
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let event = format!("Global\\VersaViewerStop-{pid}-{count}");
        // SAFETY: NUL-terminated name that outlives the call.
        let stop = owned(
            unsafe { CreateEventW(std::ptr::null(), 1, 0, wide(&event).as_ptr()) },
            "CreateEvent",
        )?;
        let (network_in, host_out) = pipe()?;
        let (host_in, network_out) = pipe()?;

        // Handles cannot be inherited across sessions: the host is told
        // where to find its own in this process.
        let args = format!(
            "--service-host {event} --service-parent {pid} --service-pipes {},{}",
            host_in.0 as usize, host_out.0 as usize
        );
        let host = spawn_host(session, &args)?;
        let network = match spawn_network(network_in, network_out) {
            Ok(network) => network,
            Err(e) => {
                // SAFETY: a live handle of our own.
                unsafe { TerminateProcess(host.0, 1) };
                return Err(e.context("network process"));
            }
        };
        Ok(Self { host, network, stop, _pipes: [host_in, host_out], session })
    }

    fn running(&self) -> bool {
        // One without the other is of no use.
        // SAFETY: live process handles.
        [&self.host, &self.network].iter().all(|p| unsafe { WaitForSingleObject(p.0, 0) } != WAIT_OBJECT_0)
    }

    /// Lets the agent say goodbye to its viewer; ends it if it does not.
    fn stop(self) {
        // SAFETY: live handle of our own.
        unsafe { SetEvent(self.stop.0) };
        self.end(STOP_TIMEOUT);
    }

    fn end(&self, patience: Duration) {
        let deadline = Instant::now() + patience;
        for (process, name) in [(&self.network, "network"), (&self.host, "host")] {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            // SAFETY: live handles of our own.
            unsafe {
                if WaitForSingleObject(process.0, left) != WAIT_OBJECT_0 {
                    note(&format!("ending the {name} process"));
                    TerminateProcess(process.0, 1);
                    WaitForSingleObject(process.0, 1000);
                }
            }
        }
    }
}

/// An anonymous pipe: what is read from the first comes from the second.
fn pipe() -> Result<(Handle, Handle)> {
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: valid out-pointers.
    check(unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 256 * 1024) }, "CreatePipe")?;
    Ok((Handle(read), Handle(write)))
}

/// Starts the process that works on the desktop: this one's identity (the
/// system), in the session that has the screen.
fn spawn_host(session: u32, args: &str) -> Result<Handle> {
    let exe = std::env::current_exe()?;
    let mut command = wide(format!("\"{}\" {args}", exe.display()));
    let (exe, mut desktop) = (wide(exe), wide("winsta0\\default"));
    // SAFETY: valid out-pointers and NUL-terminated strings that outlive the
    // calls; every handle obtained is wrapped as soon as it exists.
    unsafe {
        let mut own = std::ptr::null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own), "OpenProcessToken")?;
        let own = Handle(own);
        let mut token = std::ptr::null_mut();
        check(
            DuplicateTokenEx(own.0, TOKEN_ALL_ACCESS, std::ptr::null(), SecurityImpersonation, TokenPrimary, &mut token),
            "DuplicateTokenEx",
        )?;
        let token = Handle(token);
        check(
            SetTokenInformation(token.0, TokenSessionId, (&raw const session).cast(), size_of::<u32>() as u32),
            "SetTokenInformation(session)",
        )?;
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_mut_ptr(),
            ..std::mem::zeroed()
        };
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        check(
            CreateProcessAsUserW(
                token.0,
                exe.as_ptr(),
                command.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut info,
            ),
            "CreateProcessAsUser(host)",
        )?;
        drop(Handle(info.hThread));
        Ok(Handle(info.hProcess))
    }
}

/// An identity with as little power as Windows lets a networked process
/// have: LocalService without its privileges (one of them, impersonation, is
/// a well-known way to the system account), at low integrity, which keeps it
/// from tampering with what runs at any higher one.
fn network_token() -> Result<Handle> {
    let (user, domain) = (wide("LocalService"), wide("NT AUTHORITY"));
    // SAFETY: valid out-pointers and NUL-terminated strings that outlive the
    // calls; `sid` has the size the system says it can need, and outlives
    // the label that points to it.
    unsafe {
        let mut full = std::ptr::null_mut();
        check(
            LogonUserW(
                user.as_ptr(),
                domain.as_ptr(),
                std::ptr::null(),
                LOGON32_LOGON_SERVICE,
                LOGON32_PROVIDER_DEFAULT,
                &mut full,
            ),
            "LogonUser(LocalService)",
        )?;
        let full = Handle(full);
        let mut token = std::ptr::null_mut();
        check(
            CreateRestrictedToken(
                full.0,
                DISABLE_MAX_PRIVILEGE,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut token,
            ),
            "CreateRestrictedToken",
        )?;
        let token = Handle(token);
        let mut sid = [0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut len = size_of_val(&sid) as u32;
        check(
            CreateWellKnownSid(WinLowLabelSid, std::ptr::null_mut(), sid.as_mut_ptr().cast(), &mut len),
            "CreateWellKnownSid",
        )?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: sid.as_mut_ptr().cast(), Attributes: SE_GROUP_INTEGRITY as u32 },
        };
        check(
            SetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                (&raw const label).cast(),
                size_of::<TOKEN_MANDATORY_LABEL>() as u32 + len,
            ),
            "SetTokenInformation(integrity)",
        )?;
        Ok(token)
    }
}

/// Starts the process that talks to the network. The pipes to the host are
/// its standard input and output, and its log the standard error: it can
/// write there without having any right over the file system.
fn spawn_network(input: Handle, output: Handle) -> Result<Handle> {
    let log = open_log("network.log")?;
    let token = network_token()?;
    let exe = std::env::current_exe()?;
    let mut command = wide(format!("\"{}\" --service-network", exe.display()));
    // An empty desktop name: one of its own instead of this service's,
    // which it has no access to.
    let (exe, mut desktop) = (wide(exe), wide(""));
    let inherited: [HANDLE; 3] = [input.0, output.0, log.as_raw_handle().cast()];
    let no_children: u32 = 1; // PROCESS_CREATION_CHILD_PROCESS_RESTRICTED
    // SAFETY: valid out-pointers and strings; the attribute list has the
    // size asked for, and the values in it outlive the process creation.
    unsafe {
        for handle in inherited {
            check(SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT), "SetHandleInformation")?;
        }
        let mut size = 0;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut size);
        let mut storage = vec![0u64; size.div_ceil(8)];
        let attributes = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(attributes, 2, 0, &mut size), "InitializeProcThreadAttributeList")?;
        let set = |attribute: u32, value: *const std::ffi::c_void, size: usize| {
            check(
                UpdateProcThreadAttribute(
                    attributes,
                    0,
                    attribute as usize,
                    value,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                ),
                "UpdateProcThreadAttribute",
            )
        };
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        let created = set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited.as_ptr().cast(), size_of_val(&inherited))
            .and_then(|()| {
                set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, (&raw const no_children).cast(), size_of::<u32>())
            })
            .and_then(|()| {
                let startup = STARTUPINFOEXW {
                    StartupInfo: STARTUPINFOW {
                        cb: size_of::<STARTUPINFOEXW>() as u32,
                        lpDesktop: desktop.as_mut_ptr(),
                        dwFlags: STARTF_USESTDHANDLES,
                        hStdInput: inherited[0],
                        hStdOutput: inherited[1],
                        hStdError: inherited[2],
                        ..std::mem::zeroed()
                    },
                    lpAttributeList: attributes,
                };
                check(
                    CreateProcessAsUserW(
                        token.0,
                        exe.as_ptr(),
                        command.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                        std::ptr::null(),
                        std::ptr::null(),
                        &startup.StartupInfo,
                        &mut info,
                    ),
                    "CreateProcessAsUser(network)",
                )
            });
        DeleteProcThreadAttributeList(attributes);
        created?;
        drop(Handle(info.hThread));
        Ok(Handle(info.hProcess))
    }
}

// ----------------------------------------------- the processes it starts

/// Serves the desktop to the network process until the service says stop or
/// either of them is gone. `source`: the desktop, given the arguments the
/// service was installed with.
pub fn host(
    stop_event: &str,
    service: u32,
    pipes: (usize, usize),
    source: impl FnOnce(&[String]) -> Result<Source>,
) -> Result<()> {
    let path = config_file()?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let args: Vec<String> = text.lines().map(str::to_owned).collect();
    let source = source(&args)?;

    // SAFETY: handles are checked before use; the duplicates are this
    // process's own, so the files may own them.
    let (stop, parent, input, output) = unsafe {
        let stop = owned(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(stop_event).as_ptr()), "OpenEvent")?;
        let parent = owned(OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_DUP_HANDLE, 0, service), "OpenProcess(service)")?;
        let take = |handle: usize| -> Result<std::fs::File> {
            let mut mine = std::ptr::null_mut();
            check(
                DuplicateHandle(
                    parent.0,
                    handle as HANDLE,
                    GetCurrentProcess(),
                    &mut mine,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                ),
                "DuplicateHandle",
            )?;
            Ok(std::fs::File::from_raw_handle(mine as RawHandle))
        };
        let (input, output) = (take(pipes.0)?, take(pipes.1)?);
        (stop, parent, input, output)
    };
    let host = Arc::new(Host::new(output, &args)?);
    let watched = host.clone();
    std::thread::spawn(move || {
        // The wrappers, not just the handles in them.
        let (stop, parent) = (stop, parent);
        let handles = [stop.0, parent.0];
        // SAFETY: two live handles.
        unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        watched.shutdown();
        // The network process ends after its goodbye, and with it `serve`.
        std::thread::sleep(STOP_TIMEOUT);
        std::process::exit(0);
    });
    let banner = Mutex::new(None);
    host.serve(input, source, move |session| {
        // Shown from here, where the network process cannot prevent it.
        let shown = session.map(|ender| crate::indicator::Banner::show(move || ender.end()));
        *banner.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = shown;
    })
}

/// The network process's end of the pipes, taken out of the way of anything
/// that prints.
pub fn network_pipes() -> Result<(std::fs::File, std::fs::File)> {
    let take = |which| -> Result<std::fs::File> {
        // SAFETY: the service gave this process the handles, nothing else
        // uses them once they are no longer the standard ones.
        unsafe {
            let handle = GetStdHandle(which);
            check(SetStdHandle(which, std::ptr::null_mut()), "SetStdHandle")?;
            if handle.is_null() {
                bail!("not started by the service");
            }
            Ok(std::fs::File::from_raw_handle(handle as RawHandle))
        }
    };
    Ok((take(STD_INPUT_HANDLE)?, take(STD_OUTPUT_HANDLE)?))
}

/// Refuses to go on if this process, the one exposed to the network, has any
/// of the power it was meant to be started without. Says what it has.
pub fn check_powerless() -> Result<String> {
    const LOW_INTEGRITY: u32 = 0x1000;
    // SAFETY: the buffer is aligned for, and as long as, what is asked for;
    // the structures in it are only read once the calls have succeeded.
    let (privileges, integrity) = unsafe {
        let mut token = std::ptr::null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token), "OpenProcessToken")?;
        let token = Handle(token);
        let mut buffer = [0u64; 512];
        let mut used = 0;
        let mut query = |what| {
            let size = size_of_val(&buffer) as u32;
            let data = buffer.as_mut_ptr().cast();
            check(GetTokenInformation(token.0, what, data, size, &mut used), "GetTokenInformation")?;
            Ok::<_, anyhow::Error>(data)
        };
        let privileges = (*query(TokenPrivileges)?.cast::<TOKEN_PRIVILEGES>()).PrivilegeCount;
        let sid = (*query(TokenIntegrityLevel)?.cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = *GetSidSubAuthorityCount(sid) as u32 - 1;
        (privileges, *GetSidSubAuthority(sid, last))
    };
    // One is always left: walking through folders to a file one may read.
    if privileges > 1 || integrity > LOW_INTEGRITY {
        bail!("this process has too much power: {privileges} privileges, integrity 0x{integrity:x}");
    }
    if std::fs::read(config_file()?).is_ok() {
        bail!("this process can read the service's configuration");
    }
    let cmd = known_folder(&FOLDERID_System)?.join("cmd.exe");
    if let Ok(mut child) = std::process::Command::new(cmd).args(["/c", "exit"]).spawn() {
        let _ = child.wait();
        bail!("this process can start other processes");
    }
    Ok(format!("{privileges} privilege, integrity 0x{integrity:x}, no access to the configuration, no child processes"))
}

/// A log next to the executable, started over when it has grown too big.
pub fn open_log(name: &str) -> Result<std::fs::File> {
    let path = install_dir()?.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        std::fs::remove_file(&path)?;
    }
    Ok(std::fs::OpenOptions::new().create(true).append(true).open(path)?)
}
