//! The agent as a Windows service (prototype, ADR-0013 part 2).
//!
//! Elevation prompts and the sign-in screen are only within reach of the
//! system account. Services run as it, but in session 0, which has no
//! screen. So the service itself only supervises: it starts the actual agent
//! (the *worker*, this same executable) as the system inside the session
//! that is on the console, and again whenever it ends or the console moves
//! to another session.
//!
//! What runs as the system must not be replaceable by anybody else, nor its
//! password readable: installing copies the executable to Program Files,
//! which only administrators can write, and keeps the agent's arguments in a
//! file there that only administrators and the system can read.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessAsUserW, GetCurrentProcess, INFINITE, OpenEventW, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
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
fn note(line: &str) {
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
                note("the worker ended");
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
                    note(&format!("worker started in session {session}"));
                    worker = Some(started);
                }
                Err(e) => note(&format!("cannot start a worker in session {session}: {e:#}")),
            }
        }
        match stop.recv_timeout(CHECK) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return worker,
        }
    }
}

struct Worker {
    process: Handle,
    stop: Handle,
    session: u32,
}

impl Worker {
    fn start(session: u32) -> Result<Self> {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let pid = std::process::id();
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let event = format!("Global\\VersaViewerStop-{pid}-{count}");
        let exe = std::env::current_exe()?;
        let mut command =
            wide(format!("\"{}\" --service-worker {event} --service-parent {pid}", exe.display()));
        let (event, exe, mut desktop) = (wide(event), wide(exe), wide("winsta0\\default"));

        // SAFETY: valid out-pointers and NUL-terminated strings that outlive
        // the calls; every handle obtained is wrapped as soon as it exists.
        unsafe {
            let stop = owned(CreateEventW(std::ptr::null(), 1, 0, event.as_ptr()), "CreateEvent")?;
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
                "CreateProcessAsUser",
            )?;
            drop(Handle(info.hThread));
            Ok(Self { process: Handle(info.hProcess), stop, session })
        }
    }

    fn running(&self) -> bool {
        // SAFETY: a live process handle.
        unsafe { WaitForSingleObject(self.process.0, 0) != WAIT_OBJECT_0 }
    }

    /// Lets the worker say goodbye to its viewer; ends it if it does not.
    fn stop(self) {
        // SAFETY: live handles of our own.
        unsafe {
            SetEvent(self.stop.0);
            if WaitForSingleObject(self.process.0, STOP_TIMEOUT.as_millis() as u32) != WAIT_OBJECT_0 {
                note("the worker did not stop in time; ending it");
                TerminateProcess(self.process.0, 1);
            }
        }
    }
}

// ------------------------------------------------------------ the worker

/// The arguments the service was installed with.
pub fn worker_args() -> Result<Vec<String>> {
    let path = config_file()?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text.lines().map(str::to_owned).collect())
}

pub fn worker_log() -> Result<std::fs::File> {
    let path = install_dir()?.join("agent.log");
    let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG);
    if fresh {
        std::fs::remove_file(&path)?;
    }
    Ok(std::fs::OpenOptions::new().create(true).append(true).open(path)?)
}

/// Completes when the service asks the worker to stop, or is gone itself.
pub async fn worker_stop(event: String, parent: u32) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // SAFETY: NUL-terminated name; handles are checked before the wait.
        unsafe {
            let stop = Handle(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(event).as_ptr()));
            let service = Handle(OpenProcess(PROCESS_SYNCHRONIZE, 0, parent));
            if !stop.0.is_null() && !service.0.is_null() {
                let handles = [stop.0, service.0];
                WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE);
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.await;
}
