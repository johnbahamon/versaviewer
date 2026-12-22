//! VersaViewer agent (Phase 0 CLI): makes this machine reachable for remote
//! assistance. Run it on the Windows PC you want to control.

mod consent;
#[cfg(windows)]
mod indicator;
mod selftest;
#[cfg(windows)]
mod service;

use anyhow::Result;
use clap::Parser;
use consent::LocalConsent;
use std::sync::Arc;
use vv_engine::agent::{AgentConfig, AgentEvent, ConsentPolicy};
use vv_engine::credentials::format_device_id;
use vv_engine::{EncoderSettings, TransportConfig, desktop, split};

/// Default log filter. ICE probes every local interface, so virtual adapters
/// (VirtualBox, WSL/Hyper-V, VMware...) produce "network unreachable" send
/// errors and DTLS/ICE emit setup chatter: all expected and harmless, so they
/// are hidden. Set `RUST_LOG=debug` to see everything.
const DEFAULT_LOG_FILTER: &str =
    "info,rtc=warn,rtc_ice=error,rtc_dtls=error,webrtc=warn,webrtc::peer_connection::driver=off";

#[derive(Parser)]
#[command(name = "vv-agent", version, about = "VersaViewer agent: share this screen for remote assistance")]
struct Cli {
    /// Signaling server URL, e.g. ws://192.168.1.20:8080
    #[arg(short, long, env = "VV_SERVER", required_unless_present_any = ["probe", "list_displays", "self_test", "uninstall_service", "service_run", "service_host", "service_network"])]
    server: Option<String>,
    /// Fixed 9-digit device ID (random if omitted).
    #[arg(long, env = "VV_DEVICE_ID")]
    id: Option<String>,
    /// Unattended access: accept sessions presenting this password without
    /// asking. At least 8 characters. Prefer the env var over the flag.
    #[arg(long, env = "VV_UNATTENDED_PASSWORD", hide_env_values = true)]
    unattended_password: Option<String>,
    /// Display index to share (primary if omitted). Use --list-displays.
    #[arg(long)]
    display: Option<usize>,
    #[arg(long)]
    list_displays: bool,
    /// Print what video capture/encoding this machine supports, then exit.
    #[arg(long)]
    probe: bool,
    /// Check this machine's video pipeline: runs complete sessions against
    /// itself (no server, no second device) and writes vv-report.txt.
    #[arg(long)]
    self_test: bool,
    /// Seconds of video per self-test session.
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u64).range(2..=300))]
    self_test_seconds: u64,
    #[arg(long, default_value_t = 30.0)]
    fps: f32,
    /// Video bitrate in kbit/s.
    #[arg(long, default_value_t = 6000)]
    bitrate: u32,
    /// Larger screens are downscaled to fit this size before encoding.
    #[arg(long, default_value_t = 1920)]
    max_width: u32,
    #[arg(long, default_value_t = 1200)]
    max_height: u32,
    #[arg(long, env = "VV_STUN")]
    stun: Option<String>,
    /// TURN server, e.g. turn:192.168.1.20:3478
    #[arg(long, env = "VV_TURN")]
    turn: Option<String>,
    #[arg(long, env = "VV_TURN_USER")]
    turn_user: Option<String>,
    #[arg(long, env = "VV_TURN_PASS", hide_env_values = true)]
    turn_pass: Option<String>,
    /// Force media through TURN (tests the relay fallback).
    #[arg(long)]
    relay_only: bool,
    /// H.264 encoder: auto (hardware if available), hardware, software.
    #[arg(long, default_value = "auto")]
    encoder: vv_engine::EncoderChoice,
    /// Disable the GPU pipeline (capture + scale + encode on the CPU, as in Phase 0).
    #[arg(long)]
    no_gpu: bool,
    /// Do not share the clipboard (text copied during a session) with the viewer.
    #[arg(long)]
    no_clipboard: bool,
    /// Testing: keep the desktop and the network apart as the service does,
    /// within this process.
    #[arg(long, hide = true)]
    split: bool,
    /// Windows, as administrator: install the agent as a service that runs
    /// with these same options from startup on, sign-in screen and elevation
    /// prompts included. Needs --id and an unattended password.
    #[arg(long, requires_all = ["id", "unattended_password"])]
    install_service: bool,
    /// Windows, as administrator: stop and remove the service.
    #[arg(long)]
    uninstall_service: bool,
    /// How Windows starts the service.
    #[arg(long, hide = true)]
    service_run: bool,
    /// How the service starts the process that works on the desktop: the
    /// event that tells it to stop...
    #[arg(long, hide = true, requires_all = ["service_parent", "service_pipes"])]
    service_host: Option<String>,
    /// ...the process ID of the service...
    #[arg(long, hide = true)]
    service_parent: Option<u32>,
    /// ...and the two handles there to talk to the network process.
    #[arg(long, hide = true, value_delimiter = ',')]
    service_pipes: Vec<usize>,
    /// How the service starts the process that talks to the network.
    #[arg(long, hide = true)]
    service_network: bool,
}

/// The options to install the service with: the ones on the command line,
/// plus those that came from environment variables it will not have.
#[cfg(windows)]
fn service_args() -> Vec<String> {
    use clap::{CommandFactory, parser::ValueSource};
    let command = Cli::command();
    let matches = command.clone().get_matches();
    let mut args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--install-service").collect();
    for arg in command.get_arguments() {
        let id = arg.get_id().as_str();
        if matches.value_source(id) == Some(ValueSource::EnvVariable)
            && let (Some(long), Ok(Some(value))) = (arg.get_long(), matches.try_get_one::<String>(id))
        {
            args.push(format!("--{long}={value}"));
        }
    }
    args
}

/// Log writer for the self-test: every line also lands in the report file.
struct ReportLog(Arc<selftest::Report>);

impl std::io::Write for ReportLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut selftest::Tee(&self.0), buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut selftest::Tee(&self.0))
    }
}

/// Visible session indicator. Phase 0: console title + banner.
/// Phase 1: tray icon + always-on-top border overlay.
fn set_indicator(active: bool) {
    let title = if active {
        "VersaViewer — SESIÓN REMOTA ACTIVA"
    } else {
        "VersaViewer Agent"
    };
    #[cfg(windows)]
    {
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated UTF-16 buffer valid for the duration of the call.
        unsafe { windows_sys::Win32::System::Console::SetConsoleTitleW(wide.as_ptr()) };
    }
    #[cfg(not(windows))]
    {
        print!("\x1b]0;{title}\x07");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
}

fn print_event(event: AgentEvent, unattended: bool) {
    match event {
        AgentEvent::Ready { device_id, password } => {
            println!();
            println!("  ┌───────────────────────────────────────┐");
            println!("  │  VersaViewer listo para recibir ayuda │");
            println!("  │                                       │");
            println!("  │  ID:          {:<23} │", format_device_id(&device_id));
            if unattended {
                println!("  │  Contraseña:  {:<23} │", "(desatendida, fija)");
            } else {
                println!("  │  Contraseña:  {:<23} │", password);
            }
            println!("  └───────────────────────────────────────┘");
            println!("  Comparta el ID y la contraseña solo con quien le dará soporte.\n");
            set_indicator(false);
        }
        AgentEvent::Offline { reason, retry_in } => {
            println!(
                "  Sin conexión con el servidor ({reason}). Reintentando en {} s...",
                retry_in.as_secs().max(1)
            );
        }
        AgentEvent::SessionStarted { session_id, .. } => {
            set_indicator(true);
            println!("\n  ██ SESIÓN REMOTA ACTIVA ██  ({session_id})");
            println!("  Un técnico está viendo y controlando este equipo.");
            println!("  Para terminarla, cierre esta ventana o pulse Ctrl+C: el técnico");
            println!("  quedará desconectado y no podrá volver a entrar por su cuenta.\n");
        }
        AgentEvent::SessionEnded { reason, .. } => {
            set_indicator(false);
            println!("\n  Sesión remota finalizada: {reason}\n");
        }
        AgentEvent::PasswordChanged { password } => {
            println!("  Nueva contraseña de un solo uso: {password}\n");
        }
        AgentEvent::Rejected { reason } => {
            println!("  Intento de conexión rechazado: {reason}");
        }
    }
}

/// This machine's desktop, shared as the options say.
fn local_desktop(cli: &Cli) -> desktop::Source {
    desktop::local(desktop::Options {
        display: cli.display,
        encoder: EncoderSettings {
            bitrate_bps: cli.bitrate * 1000,
            max_fps: cli.fps,
            max_width: cli.max_width,
            max_height: cli.max_height,
            ..Default::default()
        },
        video: vv_engine::agent::VideoOptions { gpu: !cli.no_gpu, encoder: cli.encoder },
        clipboard: (!cli.no_clipboard).then(vv_engine::system_clipboard),
    })
}

fn main() -> Result<()> {
    // What the service starts has no console to show a wrong option on.
    #[cfg(windows)]
    if std::env::args().any(|a| a.starts_with("--service-"))
        && let Err(e) = Cli::try_parse()
    {
        service::note(&format!("cannot start: {e}"));
    }
    vv_engine::agent::platform_init();
    let cli = Cli::parse();
    if cli.install_service || cli.uninstall_service || cli.service_run {
        #[cfg(windows)]
        return if cli.service_run {
            service::run()
        } else if cli.uninstall_service {
            service::uninstall()
        } else {
            service::install(&service_args())
        };
        #[cfg(not(windows))]
        anyhow::bail!("el servicio solo existe en Windows");
    }
    #[cfg(windows)]
    if let (Some(stop), Some(parent), &[input, output]) =
        (&cli.service_host, cli.service_parent, cli.service_pipes.as_slice())
    {
        tracing_subscriber::fmt()
            .with_env_filter(log_filter())
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(service::open_log("agent.log")?))
            .init();
        let result = service::host(stop, parent, (input, output), |args| Ok(local_desktop(&parse_args(args)?)));
        if let Err(e) = &result {
            service::note(&format!("desktop process: {e:#}"));
        }
        // Threads of the last session may still be winding down.
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    }
    run(cli)
}

fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| DEFAULT_LOG_FILTER.into())
}

/// The options the service was installed with.
#[cfg(windows)]
fn parse_args(args: &[String]) -> Result<Cli> {
    Ok(Cli::try_parse_from(std::iter::once("vv-agent").chain(args.iter().map(String::as_str)))?)
}

#[tokio::main]
async fn run(cli: Cli) -> Result<()> {
    // Started by the service without rights over the desktop: the process
    // that has them serves it, and also says what this one is to do.
    #[cfg(windows)]
    let (cli, remote) = if cli.service_network {
        let (input, output) = service::network_pipes()?;
        let remote = split::connect(input, output)?;
        (parse_args(&remote.args)?, Some(remote))
    } else {
        (cli, None)
    };
    #[cfg(not(windows))]
    let remote: Option<split::Remote> = None;

    if cli.self_test {
        let report = selftest::Report::create()?;
        // The log is part of the report: plain text, to the console and the file.
        tracing_subscriber::fmt()
            .with_env_filter(log_filter())
            .with_ansi(false)
            .with_writer({
                let report = report.clone();
                move || -> Box<dyn std::io::Write> {
                    // One line at a time: buffered so a log line is not split.
                    Box::new(std::io::LineWriter::new(ReportLog(report.clone())))
                }
            })
            .init();
        let encoder = EncoderSettings {
            bitrate_bps: cli.bitrate * 1000,
            max_fps: cli.fps,
            max_width: cli.max_width,
            max_height: cli.max_height,
            ..Default::default()
        };
        let passed = selftest::run(&report, encoder, cli.display, cli.self_test_seconds).await?;
        // Engine threads of the last session may still be winding down.
        std::process::exit(if passed { 0 } else { 1 });
    }

    if remote.is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(log_filter())
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .init();
        #[cfg(windows)]
        match service::check_powerless() {
            Ok(limits) => eprintln!("network process: {limits}"),
            Err(e) => {
                eprintln!("network process: {e:#}");
                return Err(e);
            }
        }
    } else {
        tracing_subscriber::fmt().with_env_filter(log_filter()).init();
    }

    if cli.probe {
        println!("VersaViewer agent {} — video probe", env!("CARGO_PKG_VERSION"));
        for line in vv_engine::agent::probe(cli.display) {
            println!("  {line}");
        }
        return Ok(());
    }

    if cli.list_displays {
        for d in vv_engine::agent::list_displays()? {
            println!(
                "#{} {} {}x{} at ({},{}){}",
                d.index,
                d.name,
                d.width,
                d.height,
                d.x,
                d.y,
                if d.primary { " [primary]" } else { "" }
            );
        }
        return Ok(());
    }

    let unattended = cli.unattended_password.is_some();
    let shares_clipboard = !cli.no_clipboard;
    let mut desktop = local_desktop(&cli);
    let mut dismissed = None;
    if let Some(remote) = remote {
        desktop = remote.desktop;
        dismissed = Some(remote.shutdown);
    } else if cli.split {
        let (host_in, remote_out) = std::io::pipe()?;
        let (remote_in, host_out) = std::io::pipe()?;
        let host = Arc::new(split::Host::new(host_out, &[])?);
        let closing = host.clone();
        tokio::spawn(async move {
            exit_requested().await;
            closing.shutdown();
        });
        std::thread::spawn(move || host.serve(host_in, desktop, |_| {}));
        let remote = split::connect(remote_in, remote_out)?;
        desktop = remote.desktop;
        dismissed = Some(remote.shutdown);
    }
    let config = AgentConfig {
        signaling_url: cli.server.expect("--server is required"),
        device_id: cli.id,
        transport: TransportConfig::from_options(
            cli.stun,
            cli.turn,
            cli.turn_user,
            cli.turn_pass,
            cli.relay_only,
        ),
        desktop,
        shares_clipboard,
        consent: match cli.unattended_password {
            Some(password) => ConsentPolicy::Unattended { password },
            None => ConsentPolicy::Prompt,
        },
    };
    if unattended {
        println!("  ⚠  Modo DESATENDIDO: las sesiones con la contraseña fija se aceptan sin preguntar.");
    } else {
        LocalConsent::prepare();
    }

    let closing = async {
        match dismissed {
            // An error means that the process it depends on is gone.
            Some(dismissed) => drop(dismissed.await),
            None => exit_requested().await,
        }
        println!("\n  Cerrando el agente...");
    };
    vv_engine::agent::run_agent_until(
        config,
        Arc::new(LocalConsent),
        move |e| print_event(e, unattended),
        closing,
    )
    .await?;
    set_indicator(false);
    // Not a plain return: a consent prompt nobody answered would keep the
    // process alive waiting for its answer.
    std::process::exit(0);
}

/// Completes when the user closes the agent: Ctrl+C, the console window
/// being closed, or the session ending (logoff, shutdown). Windows gives a
/// process about five seconds after that, enough to say goodbye to a viewer.
#[cfg(windows)]
async fn exit_requested() {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
    let handlers = (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_logoff(), ctrl_shutdown());
    let (Ok(mut c), Ok(mut brk), Ok(mut close), Ok(mut logoff), Ok(mut shutdown)) = handlers else {
        eprintln!("  Aviso: no se pudo vigilar el cierre de la consola.");
        return std::future::pending().await;
    };
    tokio::select! {
        _ = c.recv() => {}
        _ = brk.recv() => {}
        _ = close.recv() => {}
        _ = logoff.recv() => {}
        _ = shutdown.recv() => {}
    }
}

/// Completes when the user closes the agent: Ctrl+C, the terminal being
/// closed (SIGHUP) or a polite kill (SIGTERM).
#[cfg(not(windows))]
async fn exit_requested() {
    use tokio::signal::unix::{SignalKind, signal};
    let handlers = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    );
    let (Ok(mut interrupt), Ok(mut terminate), Ok(mut hangup)) = handlers else {
        eprintln!("  Aviso: no se pudieron vigilar las señales de cierre.");
        return std::future::pending().await;
    };
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
        _ = hangup.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command line `service::Worker` builds.
    #[test]
    fn the_desktop_process_understands_what_the_service_tells_it() {
        let line = "vv-agent --service-host Global\\Stop-1-0 --service-parent 12 --service-pipes 340,356";
        let cli = Cli::try_parse_from(line.split(' ')).unwrap();
        assert_eq!(cli.service_host.as_deref(), Some("Global\\Stop-1-0"));
        assert_eq!((cli.service_parent, cli.service_pipes), (Some(12), vec![340, 356]));
        assert!(Cli::try_parse_from(["vv-agent", "--service-network"]).unwrap().service_network);
    }
}
