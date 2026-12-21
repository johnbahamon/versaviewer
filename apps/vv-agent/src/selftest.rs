//! `vv-agent --self-test`: checks this machine's video pipeline in one go
//! and leaves a report to send back.
//!
//! It runs complete sessions against itself (see `vv_engine::selftest`),
//! once per video pipeline this machine has, and writes everything it prints
//! (capabilities, the engine's log, a summary) to `vv-report.txt`.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vv_engine::agent::VideoOptions;
use vv_engine::selftest::{self, Outcome, SelfTest};
use vv_engine::{EncoderChoice, EncoderSettings};

const REPORT_NAME: &str = "vv-report.txt";

/// Everything written here goes to the console and to the report file.
pub struct Report {
    file: Mutex<File>,
    pub path: PathBuf,
}

impl Report {
    /// In the current directory, or the temp directory if that is read-only.
    pub fn create() -> Result<Arc<Self>> {
        let candidates = [std::env::current_dir().ok(), Some(std::env::temp_dir())];
        for dir in candidates.into_iter().flatten() {
            let path = dir.join(REPORT_NAME);
            if let Ok(file) = File::create(&path) {
                return Ok(Arc::new(Self { file: Mutex::new(file), path }));
            }
        }
        anyhow::bail!("no se pudo crear {REPORT_NAME}")
    }

    pub fn line(&self, text: impl AsRef<str>) {
        let _ = Tee(self).write(format!("{}\n", text.as_ref()).as_bytes());
    }
}

/// `io::Write` over a [`Report`], for the log. Each `write` lands whole in
/// both places, so lines written from different threads (the engine logs
/// from several) cannot end up inside one another: write a line at a time.
pub struct Tee<'a>(pub &'a Report);

impl Write for Tee<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut file = self.0.file.lock().expect("report poisoned");
        let _ = std::io::stdout().write_all(buf);
        file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut file = self.0.file.lock().expect("report poisoned");
        let _ = std::io::stdout().flush();
        file.flush()
    }
}

/// Something moving on screen while a session runs.
///
/// Capture is change-driven: on a still desktop there is nothing to encode
/// and the test would measure nothing. Text scrolling in this console is a
/// change the capturer sees, with no window to create and no input to fake.
/// It is written straight to the console, not to the report.
struct Motion {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Motion {
    /// `None` when there is no console to scroll (output redirected).
    fn start() -> Option<Self> {
        if !std::io::stdout().is_terminal() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let mut seed = 0x2545_F491_4F6C_DD1Du64;
                let mut line = String::with_capacity(100);
                while !stop.load(Ordering::Relaxed) {
                    line.clear();
                    for _ in 0..96 {
                        // xorshift: any changing pattern will do.
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        line.push(char::from(b'!' + (seed % 90) as u8));
                    }
                    println!("{line}");
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
        });
        Some(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Motion {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One line describing the OS, as specific as each platform makes easy.
fn system_line() -> String {
    let base = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    let detail = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", "ver"]).output()
    } else {
        std::process::Command::new("uname").arg("-sr").output()
    };
    match detail {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            format!("{base} — {}", text.trim())
        }
        Err(_) => base,
    }
}

fn cpu_line() -> String {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    let name = if cfg!(target_os = "macos") {
        std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        // Set by Windows for every process.
        std::env::var("PROCESSOR_IDENTIFIER").ok()
    };
    format!("{} ({threads} hilos)", name.unwrap_or_else(|| "?".into()))
}

fn describe(outcome: &Outcome) -> String {
    let mut parts = Vec::new();
    if let Some(connected_in) = outcome.connected_in {
        parts.push(format!("conectado en {:.2} s", connected_in.as_secs_f32()));
    }
    if let Some((w, h)) = outcome.size {
        parts.push(format!("{} frames de {w}x{h}", outcome.frames));
        parts.push(format!("{:.1} fps", outcome.fps));
    } else {
        parts.push("sin vídeo".into());
    }
    if let Some(problem) = &outcome.problem {
        parts.push(format!("PROBLEMA: {problem}"));
    }
    parts.join("; ")
}

/// Runs the self-test. `Ok(true)` when every session delivered video.
pub async fn run(
    report: &Report,
    encoder: EncoderSettings,
    display: Option<usize>,
    seconds: u64,
) -> Result<bool> {
    report.line(format!("VersaViewer agent {} — autotest", env!("CARGO_PKG_VERSION")));
    report.line(format!("Sistema: {}", system_line()));
    report.line(format!("CPU: {}", cpu_line()));
    report.line(format!(
        "Ajustes: {} kbit/s, {} fps máx., hasta {}x{}",
        encoder.bitrate_bps / 1000,
        encoder.max_fps,
        encoder.max_width,
        encoder.max_height
    ));
    report.line("");
    report.line("--- Capacidades de vídeo");
    for line in vv_engine::agent::probe(display) {
        report.line(format!("  {line}"));
    }

    // Without a GPU pipeline every session falls back to the CPU one, so
    // running the three variants would measure the same thing three times.
    let cpu = ("CPU", VideoOptions { gpu: false, encoder: EncoderChoice::Auto });
    let tests = if selftest::gpu_pipeline_available(display, encoder) {
        vec![
            ("GPU, codificador automático", VideoOptions { gpu: true, encoder: EncoderChoice::Auto }),
            ("GPU, codificador por software", VideoOptions { gpu: true, encoder: EncoderChoice::Software }),
            cpu,
        ]
    } else {
        vec![cpu]
    };

    let moving = std::io::stdout().is_terminal();
    report.line("");
    report.line(if moving {
        "Durante cada prueba se desplaza texto por esta consola para que haya movimiento en \
         pantalla. No minimice ni tape esta ventana."
    } else {
        "Sin consola visible: no se genera movimiento, así que los fps dependen de lo que cambie \
         en pantalla."
    });

    let mut results = Vec::new();
    for (index, (label, video)) in tests.iter().enumerate() {
        report.line("");
        report.line(format!("--- Prueba {}/{}: {label} ({seconds} s)", index + 1, tests.len()));
        let outcome = {
            let _motion = Motion::start();
            selftest::run(SelfTest { video: *video, encoder, display, duration: Duration::from_secs(seconds) })
                .await
        };
        report.line(format!("  Resultado: {}", describe(&outcome)));
        results.push((*label, outcome));
    }

    report.line("");
    report.line("--- Resumen");
    for (label, outcome) in &results {
        report.line(format!("  {label:<32} {}", describe(outcome)));
    }
    let passed = results.iter().all(|(_, outcome)| outcome.passed());
    report.line(if passed { "  Todas las pruebas recibieron vídeo." } else { "  Alguna prueba FALLÓ." });
    report.line("");
    {
        let mut file = report.file.lock().expect("report poisoned");
        file.flush().context("escribiendo el informe")?;
    }
    println!("Informe guardado en: {}", report.path.display());
    println!("Envíe ese archivo completo (o pegue su contenido).");
    Ok(passed)
}
