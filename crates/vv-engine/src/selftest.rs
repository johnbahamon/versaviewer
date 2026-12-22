//! Self-test: one complete session inside this process.
//!
//! The agent and viewer engines both run here, joined by an in-process
//! signaling relay: real screen capture, real encoding (the GPU or the CPU
//! pipeline, as asked), real WebRTC over the local network stack and real
//! decoding. Nothing leaves the machine and nothing else has to be running,
//! so it answers "does the video pipeline work on this hardware, and how
//! fast" with a single command. Per-stage timings come out in the usual
//! `stream stats` / `receive stats` log lines.
//!
//! Not covered: input injection (the viewer sends none), consent, the
//! clipboard, and anything that depends on a real network between two
//! machines.

use crate::agent::{
    AgentConfig, AgentEvent, ConsentPolicy, ConsentPrompt, ConsentRequest, VideoOptions, run_agent,
};
use crate::credentials;
use crate::viewer::{ViewerConfig, ViewerEvent, start_viewer};
use anyhow::{Context, Result, bail};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use vv_codec::EncoderSettings;
use vv_transport::{LoopbackRelay, TransportConfig};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The next run needs the display again: give the agent time to let go of it.
const SESSION_END_TIMEOUT: Duration = Duration::from_secs(10);

/// What one self-test session should exercise.
#[derive(Debug, Clone, Copy)]
pub struct SelfTest {
    pub video: VideoOptions,
    pub encoder: EncoderSettings,
    pub display: Option<usize>,
    /// How long to stream once connected.
    pub duration: Duration,
}

/// What the viewer end of the session saw.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// From asking for the session to the peer connection being up.
    pub connected_in: Option<Duration>,
    /// Frames decoded while streaming.
    pub frames: u32,
    /// Size of the decoded video.
    pub size: Option<(u32, u32)>,
    pub fps: f32,
    /// Why the session failed or ended early, if it did.
    pub problem: Option<String>,
}

impl Outcome {
    /// Video arrived and nothing went wrong.
    pub fn passed(&self) -> bool {
        self.problem.is_none() && self.frames > 0
    }
}

/// Unattended sessions never ask.
struct NoPrompt;

impl ConsentPrompt for NoPrompt {
    fn ask(&self, _request: &ConsentRequest) -> bool {
        false
    }
}

/// Stops the agent engine when the test is over, however it ends.
struct AbortOnDrop(tokio::task::JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Seen {
    connected_at: Option<Instant>,
    frames: u32,
    size: Option<(u32, u32)>,
    ended: Option<String>,
}

/// Runs one session and reports what came out of it. Never fails: a problem
/// is part of the outcome.
pub async fn run(test: SelfTest) -> Outcome {
    match session(test).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome { problem: Some(format!("{e:#}")), ..Outcome::default() },
    }
}

async fn session(test: SelfTest) -> Result<Outcome> {
    let relay = LoopbackRelay::start().await?;
    let device_id = credentials::generate_device_id()?;
    let password = credentials::generate_password()?;
    // Same machine on both ends: host candidates are all it takes.
    let local = TransportConfig { ice_servers: vec![], ..Default::default() };

    let (agent_events_tx, mut agent_events) = mpsc::unbounded_channel();
    let agent_config = AgentConfig {
        signaling_url: relay.url.clone(),
        device_id: Some(device_id.clone()),
        transport: local.clone(),
        consent: ConsentPolicy::Unattended { password: password.clone() },
        desktop: crate::desktop::local(crate::desktop::Options {
            display: test.display,
            encoder: test.encoder,
            video: test.video,
            clipboard: None,
        }),
        shares_clipboard: false,
    };
    let _agent = AbortOnDrop(tokio::spawn(run_agent(agent_config, Arc::new(NoPrompt), move |e| {
        let _ = agent_events_tx.send(e);
    })));
    let registered = async {
        while let Some(event) = agent_events.recv().await {
            if matches!(event, AgentEvent::Ready { .. }) {
                return true;
            }
        }
        false
    };
    if !tokio::time::timeout(READY_TIMEOUT, registered).await.unwrap_or(false) {
        bail!("the agent did not register with the in-process relay");
    }

    let seen = Arc::new(Mutex::new(Seen::default()));
    let asked = Instant::now();
    let handle = start_viewer(
        &tokio::runtime::Handle::current(),
        ViewerConfig {
            signaling_url: relay.url.clone(),
            device_id,
            password,
            transport: local,
            clipboard: None,
            reconnect_window: None,
        },
        {
            let seen = seen.clone();
            move |event| {
                let mut seen = seen.lock().expect("self-test state poisoned");
                match event {
                    ViewerEvent::Connected => {
                        seen.connected_at.get_or_insert_with(Instant::now);
                    }
                    ViewerEvent::Frame(frame) => {
                        seen.frames += 1;
                        seen.size = Some((frame.width, frame.height));
                    }
                    ViewerEvent::Ended(reason) => seen.ended = Some(reason),
                    _ => {}
                }
            }
        },
    );

    // Connect, then stream for the requested time (or until it breaks).
    let mut outcome = Outcome::default();
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let seen = seen.lock().expect("self-test state poisoned");
        if let Some(reason) = &seen.ended {
            outcome.problem = Some(format!("the session ended early: {reason}"));
        } else if let Some(connected_at) = seen.connected_at {
            if connected_at.elapsed() < test.duration {
                continue;
            }
        } else if asked.elapsed() < CONNECT_TIMEOUT {
            continue;
        } else {
            outcome.problem = Some("the session did not connect".into());
        }
        outcome.connected_in = seen.connected_at.map(|at| at.duration_since(asked));
        outcome.frames = seen.frames;
        outcome.size = seen.size;
        if let Some(connected_at) = seen.connected_at {
            outcome.fps = seen.frames as f32 / connected_at.elapsed().as_secs_f32().max(0.001);
        }
        break;
    }

    handle.disconnect();
    // The agent's own account of the end is the useful one when it failed
    // (e.g. no permission to capture the screen), and waiting for it is what
    // guarantees the display is free again for the next run.
    let ended = async {
        while let Some(event) = agent_events.recv().await {
            if let AgentEvent::SessionEnded { reason, .. } = event {
                return Some(reason);
            }
        }
        None
    };
    let agent_reason = tokio::time::timeout(SESSION_END_TIMEOUT, ended)
        .await
        .context("the agent did not end the session")?;
    if let (Some(problem), Some(reason)) = (&mut outcome.problem, agent_reason) {
        problem.push_str(&format!(" (agent: {reason})"));
    }
    Ok(outcome)
}

/// Whether the GPU pipeline can be opened on this machine. When it cannot,
/// every session uses the CPU pipeline whatever is asked.
pub fn gpu_pipeline_available(display: Option<usize>, encoder: EncoderSettings) -> bool {
    vv_gpu::GpuPipeline::open(display, encoder, vv_gpu::EncoderChoice::Auto).is_ok()
}
