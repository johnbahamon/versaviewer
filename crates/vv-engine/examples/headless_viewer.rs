//! Headless viewer for smoke tests / CI: connects, counts decoded frames for
//! a few seconds, sends a harmless mouse move, then disconnects.
//!
//! The mouse move does reach the agent's machine: where that is the desk
//! someone is working at, `VV_SMOKE_NO_INPUT=1` leaves it out. To check the
//! keyboard too, `VV_SMOKE_KEYS="KeyH KeyO KeyL KeyA"` types those keys first.
//! `VV_SMOKE_CLICK=0.5,0.5` left-clicks there (fractions of the screen) and
//! says whether that ended the session.
//!
//! `VV_SMOKE_SAVE_FRAME=<file.ppm>` writes the last decoded picture there, to
//! look at what actually arrived. With `VV_SMOKE_SAVE_EVERY=<seconds>` too,
//! the picture of that moment is also written every so often, as
//! `<file.ppm>.<seconds since the start>`.
//!
//! cargo run -p vv-engine --example headless_viewer -- ws://127.0.0.1:8080 <ID> <PASSWORD> [secs]
//!
//! Silent unless `RUST_LOG` is set (e.g. `RUST_LOG=info,rtc_ice=debug`).
//!
//! A session that drops is an error, unless `VV_SMOKE_RECONNECT=<seconds>`
//! allows that long to get it back (each drop is printed as `reconnecting`).
//!
//! With `VV_SMOKE_CLIPBOARD=<text>` it also exercises clipboard sharing, on an
//! in-memory clipboard of its own: `<text>` is shared with the agent once
//! connected, and whatever the agent shares is printed as
//! `clipboard from agent: ...`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vv_engine::viewer::{ViewerConfig, ViewerEvent, start_viewer};
use vv_engine::{Clipboard, ClipboardSource, ControlMessage, TransportConfig};

/// Stands in for the OS clipboard, which belongs to whoever is at the machine.
struct SmokeClipboard(Option<String>);

impl Clipboard for SmokeClipboard {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        Ok(self.0.clone())
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        println!("clipboard from agent: {text}");
        self.0 = Some(text.to_owned());
        Ok(())
    }
}

/// A picture as a binary PPM: a header and three bytes per pixel.
fn ppm((width, height): (u32, u32), xrgb: &[u32]) -> Vec<u8> {
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    out.extend(xrgb.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
    out
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .init();
    }
    let mut args = std::env::args().skip(1);
    let (Some(url), Some(id), Some(password)) = (args.next(), args.next(), args.next()) else {
        anyhow::bail!("usage: headless_viewer <ws-url> <device-id> <password> [secs]");
    };
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(5);
    let reconnect_window = std::env::var("VV_SMOKE_RECONNECT")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs);
    let clipboard = std::env::var("VV_SMOKE_CLIPBOARD").ok().map(|text| -> ClipboardSource {
        Arc::new(move || Ok(Box::new(SmokeClipboard(Some(text.clone())))))
    });

    #[derive(Default)]
    struct Stats {
        frames: u32,
        size: (u32, u32),
        last: Option<Vec<u32>>,
        connected_at: Option<Instant>,
        ended: Option<String>,
    }
    let stats = Arc::new(Mutex::new(Stats::default()));
    let s = stats.clone();
    let save_frame = std::env::var_os("VV_SMOKE_SAVE_FRAME");
    let keep_frames = save_frame.is_some();
    let started = Instant::now();
    let handle = start_viewer(
        &tokio::runtime::Handle::current(),
        ViewerConfig {
            signaling_url: url,
            device_id: id,
            password,
            transport: TransportConfig { ice_servers: vec![], ..Default::default() },
            clipboard,
            reconnect_window,
        },
        move |e| {
            let mut s = s.lock().unwrap();
            match e {
                ViewerEvent::Status(m) => println!("status: {m}"),
                ViewerEvent::Connected => {
                    s.connected_at.get_or_insert_with(Instant::now);
                    println!("connected after {:?} (frames so far: {})", started.elapsed(), s.frames);
                }
                ViewerEvent::Reconnecting { reason, retry_in } => {
                    println!("reconnecting in {retry_in:.1?} after {:?}: {reason}", started.elapsed());
                }
                ViewerEvent::Frame(f) => {
                    if s.frames == 0 {
                        println!("first frame {}x{} after {:?}", f.width, f.height, started.elapsed());
                    }
                    s.frames += 1;
                    s.size = (f.width, f.height);
                    if keep_frames {
                        s.last = Some(f.xrgb.clone());
                    }
                }
                ViewerEvent::ScreenInfo { width, height } => println!("screen info {width}x{height}"),
                ViewerEvent::ScreenBlocked(blocked) => {
                    println!("screen blocked: {blocked} after {:?}", started.elapsed());
                }
                ViewerEvent::Ended(r) => s.ended = Some(r),
            }
        },
    );

    // Kept by the engine until the control channel is open.
    handle.share_clipboard();

    let save_every = std::env::var("VV_SMOKE_SAVE_EVERY").ok().and_then(|s| s.parse().ok()).map(Duration::from_secs);
    let mut next_save = save_every.map(|every| Instant::now() + every);
    let deadline = Instant::now() + Duration::from_secs(secs + 30);
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let s = stats.lock().unwrap();
        if let (Some(path), Some(every), Some(pixels)) = (&save_frame, save_every, &s.last)
            && next_save.is_some_and(|at| Instant::now() >= at)
        {
            next_save = Some(Instant::now() + every);
            let mut name = path.clone();
            name.push(format!(".{}", started.elapsed().as_secs()));
            std::fs::write(name, ppm(s.size, pixels))?;
        }
        if let Some(r) = &s.ended {
            anyhow::bail!("session ended early: {r}");
        }
        if s.connected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(secs)) {
            break;
        }
        if s.connected_at.is_none() && Instant::now() > deadline {
            anyhow::bail!("timed out waiting for connection");
        }
    }
    if std::env::var_os("VV_SMOKE_NO_INPUT").is_none() {
        // Optional typing, by physical key ("KeyH KeyO KeyL KeyA"): it lands
        // in whatever has the focus on the agent's machine.
        if let Ok(keys) = std::env::var("VV_SMOKE_KEYS") {
            for code in keys.split_whitespace() {
                for down in [true, false] {
                    handle.send(ControlMessage::Key { code: code.into(), down });
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }
        }
        let click = std::env::var("VV_SMOKE_CLICK").ok().and_then(|at| {
            let (x, y) = at.split_once(',')?;
            Some((x.parse().ok()?, y.parse().ok()?))
        });
        let (x, y) = click.unwrap_or((0.5, 0.5));
        handle.send(ControlMessage::MouseMove { x, y });
        if click.is_some() {
            for down in [true, false] {
                tokio::time::sleep(Duration::from_millis(100)).await;
                handle.send(ControlMessage::MouseButton { button: vv_protocol::control::MouseButton::Left, down });
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            println!("after the click: ended = {:?}", stats.lock().unwrap().ended);
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.disconnect();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let s = stats.lock().unwrap();
    let fps = s.frames as f32 / secs as f32;
    println!("RESULT frames={} size={}x{} avg_fps={fps:.1}", s.frames, s.size.0, s.size.1);
    if let (Some(path), Some(pixels)) = (save_frame, &s.last) {
        std::fs::write(&path, ppm(s.size, pixels))?;
        println!("last frame saved to {}", path.to_string_lossy());
    }
    anyhow::ensure!(s.frames > 0, "no frames decoded");
    Ok(())
}
