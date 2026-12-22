//! The desktop served over pipes, with a scripted desktop behind the host.

use std::io::Write;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use vv_codec::EncodedFrame;
use vv_engine::ControlMessage;
use vv_engine::desktop::{Command, Event, Session, Source};
use vv_engine::split::{Host, HostEnder, Remote, connect};

const STEP: Duration = Duration::from_secs(5);

/// What the host's desktop was asked, and the way to make things happen on it.
struct Opened {
    commands: Receiver<Command>,
    events: mpsc::Sender<Event>,
}

struct Rig {
    remote: Remote,
    opened: Receiver<Opened>,
    /// `Some` at the start of a session, `None` at its end.
    shown: Receiver<Option<HostEnder>>,
    host: std::thread::JoinHandle<anyhow::Result<()>>,
}

fn rig() -> Rig {
    let (host_in, remote_out) = std::io::pipe().unwrap();
    let (remote_in, host_out) = std::io::pipe().unwrap();
    let (opened_tx, opened) = channel();
    let opened_tx = Mutex::new(opened_tx);
    let source: Source = Arc::new(move || {
        let (commands, asked) = channel::<Command>();
        let (seen_tx, seen) = channel();
        let (events_tx, events) = mpsc::channel(2);
        let _ = opened_tx.lock().unwrap().send(Opened { commands: seen, events: events_tx });
        let worker = std::thread::spawn(move || asked.into_iter().for_each(|c| drop(seen_tx.send(c))));
        Ok(Session { commands, events, worker })
    });
    let (shown_tx, shown) = channel();
    let host = std::thread::spawn(move || {
        let args = ["--id".to_owned(), "1".to_owned()];
        Host::new(host_out, &args)?.serve(host_in, source, move |s| drop(shown_tx.send(s)))
    });
    Rig { remote: connect(remote_in, remote_out).unwrap(), opened, shown, host }
}

fn next(session: &mut Session) -> Event {
    // A plain test thread: no async runtime around.
    let started = std::time::Instant::now();
    loop {
        match session.events.try_recv() {
            Ok(event) => return event,
            Err(e) if started.elapsed() > STEP => panic!("no event: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[test]
fn commands_and_events_cross_unchanged() {
    let rig = rig();
    assert_eq!(rig.remote.args, ["--id", "1"]);
    let mut session = (rig.remote.desktop)().unwrap();
    let opened = rig.opened.recv_timeout(STEP).unwrap();
    assert!(rig.shown.recv_timeout(STEP).unwrap().is_some());

    let commands = [
        Command::Connected,
        Command::Keyframe,
        Command::Input(ControlMessage::Key { code: "KeyA".into(), down: true }),
        Command::ShareClipboard,
        Command::Clipboard("dos\nlíneas".into()),
    ];
    for command in &commands {
        session.commands.send(command.clone()).unwrap();
    }
    for command in commands {
        assert_eq!(opened.commands.recv_timeout(STEP).unwrap(), command);
    }

    opened.events.blocking_send(Event::Screen(Ok((1920, 1080)))).unwrap();
    assert!(matches!(next(&mut session), Event::Screen(Ok((1920, 1080)))));
    let picture = EncodedFrame { data: vec![7; 300_000], keyframe: true };
    opened.events.blocking_send(Event::Frame(picture, Duration::from_millis(33))).unwrap();
    let Event::Frame(frame, duration) = next(&mut session) else { panic!("expected the frame") };
    assert!(frame.keyframe && frame.data == vec![7; 300_000]);
    assert_eq!(duration, Duration::from_millis(33));
    opened.events.blocking_send(Event::Blocked(true)).unwrap();
    assert!(matches!(next(&mut session), Event::Blocked(true)));
    opened.events.blocking_send(Event::Copied("ñ".into())).unwrap();
    assert!(matches!(next(&mut session), Event::Copied(t) if t == "ñ"));
}

#[test]
fn closing_a_session_releases_the_desktop_and_the_next_one_is_clean() {
    let rig = rig();
    let first = (rig.remote.desktop)().unwrap();
    let opened = rig.opened.recv_timeout(STEP).unwrap();
    assert!(rig.shown.recv_timeout(STEP).unwrap().is_some());
    drop(first);
    // The desktop is told by its commands ending.
    assert!(opened.commands.recv_timeout(STEP).is_err());
    let late = opened.events;
    late.blocking_send(Event::Copied("de la anterior".into())).unwrap();
    drop(late);
    assert!(rig.shown.recv_timeout(STEP).unwrap().is_none());

    let mut second = (rig.remote.desktop)().unwrap();
    let opened = rig.opened.recv_timeout(STEP).unwrap();
    opened.events.blocking_send(Event::Blocked(false)).unwrap();
    assert!(matches!(next(&mut second), Event::Blocked(false)), "events of the first one must not show up");
}

/// The person at the machine is obeyed whatever the network side does.
#[test]
fn ending_from_the_host_cuts_the_desktop_off_at_once() {
    let rig = rig();
    let mut session = (rig.remote.desktop)().unwrap();
    let opened = rig.opened.recv_timeout(STEP).unwrap();
    rig.shown.recv_timeout(STEP).unwrap().unwrap().end();
    assert!(matches!(next(&mut session), Event::EndRequested));
    // Still held open by the remote side, which goes on sending: in vain.
    session.commands.send(Command::Keyframe).unwrap();
    assert!(opened.commands.recv_timeout(STEP).is_err());
}

#[test]
fn a_host_that_is_gone_ends_the_session() {
    let Rig { mut remote, opened, host, .. } = rig();
    let session = (remote.desktop)().unwrap();
    drop(opened.recv_timeout(STEP).unwrap());
    // Dropping every way to reach the host makes it stop serving...
    drop(session);
    drop(remote.desktop);
    host.join().unwrap().unwrap();
    // ...and its end of the pipe closing is what the remote side notices.
    let started = std::time::Instant::now();
    while remote.shutdown.try_recv() == Err(tokio::sync::oneshot::error::TryRecvError::Empty) {
        assert!(started.elapsed() < STEP, "the remote side did not notice");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The other process is the one an attacker would hold: nothing it sends
/// may make the host allocate at will or carry on with nonsense.
#[test]
fn the_host_stops_at_malformed_commands() {
    let huge = [&[7u8][..], &u32::MAX.to_le_bytes(), &1u32.to_le_bytes()].concat();
    let unknown = [&[99u8][..], &0u32.to_le_bytes(), &1u32.to_le_bytes()].concat();
    let not_input = [&[5u8][..], &2u32.to_le_bytes(), &1u32.to_le_bytes(), b"{}"].concat();
    for bytes in [huge, unknown, not_input] {
        let (host_in, mut attacker) = std::io::pipe().unwrap();
        let source: Source = Arc::new(|| anyhow::bail!("must not be opened"));
        attacker.write_all(&bytes).unwrap();
        let host = Host::new(std::io::sink(), &[]).unwrap();
        assert!(host.serve(host_in, source, |_| {}).is_err());
    }
}
