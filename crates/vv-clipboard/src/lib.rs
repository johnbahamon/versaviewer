//! Shared clipboard (plain text).
//!
//! * [`Clipboard`] — the OS clipboard behind a trait; [`system`] opens the
//!   real one.
//! * [`ClipboardSync`] — one side of a session's clipboard sharing. It decides
//!   which local text is new for the other side and applies what the other
//!   side sends, without ever sending a text back to where it came from.
//!
//! Text travels with `\n` line endings and is converted to the local
//! convention when applied (`\r\n` on Windows), so a multi-line paste looks
//! right in both directions.

use anyhow::{Result, anyhow};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Largest text that is shared, measured as it travels: JSON-escaped inside a
/// control message. The control DataChannel carries messages of up to 64 KiB;
/// this leaves room for the envelope.
pub const MAX_ENCODED_TEXT_BYTES: usize = 60_000;

/// The OS clipboard, as far as sharing text needs it.
pub trait Clipboard {
    /// The current text. `None` when the clipboard is empty or holds
    /// something that is not text (an image, files...).
    fn get_text(&mut self) -> Result<Option<String>>;

    fn set_text(&mut self, text: &str) -> Result<()>;

    /// A number that changes with every clipboard change, where the OS has
    /// one that is cheap to read. `None`: compare contents instead.
    fn change_count(&mut self) -> Option<u64> {
        None
    }
}

struct SystemClipboard(arboard::Clipboard);

impl Clipboard for SystemClipboard {
    fn get_text(&mut self) -> Result<Option<String>> {
        match self.0.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(anyhow!("reading the clipboard: {e}")),
        }
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        self.0.set_text(text).map_err(|e| anyhow!("writing the clipboard: {e}"))
    }

    /// Windows counts clipboard changes. Reading the counter does not open
    /// the clipboard, so watching it cannot get in the way of the application
    /// that is copying (opening it at the wrong moment makes that copy fail).
    #[cfg(windows)]
    fn change_count(&mut self) -> Option<u64> {
        // SAFETY: takes no arguments and has no preconditions.
        let n = unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        // 0 means "no access to the window station's clipboard": unknown.
        (n != 0).then_some(u64::from(n))
    }
}

/// Opens the OS clipboard. Use it on the thread that created it.
pub fn system() -> Result<Box<dyn Clipboard>> {
    let clipboard = arboard::Clipboard::new().map_err(|e| anyhow!("opening the clipboard: {e}"))?;
    Ok(Box::new(SystemClipboard(clipboard)))
}

/// What [`ClipboardSync::poll_local`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Local {
    /// Nothing the other side does not already have.
    Unchanged,
    /// New text to send to the other side (`\n` line endings).
    Text(String),
    /// New text, but too large to share; reported once per copy.
    TooLarge { encoded_bytes: usize },
}

/// Identifies a text without keeping it (a copy can be megabytes).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    hash: u64,
    len: usize,
}

impl Fingerprint {
    fn of(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self { hash: hasher.finish(), len: text.len() }
    }
}

/// One side of a session's clipboard sharing.
pub struct ClipboardSync {
    clipboard: Box<dyn Clipboard>,
    /// The text this side last dealt with: sent, received or decided not to
    /// send. The same text is never handled twice, which is also what keeps
    /// a received text from being sent back.
    seen: Option<Fingerprint>,
    count: Option<u64>,
    crlf: bool,
}

impl ClipboardSync {
    pub fn new(clipboard: Box<dyn Clipboard>) -> Self {
        Self { clipboard, seen: None, count: None, crlf: cfg!(windows) }
    }

    /// Sets the local line-ending convention (defaults to the platform's).
    pub fn with_crlf(mut self, crlf: bool) -> Self {
        self.crlf = crlf;
        self
    }

    /// Treats what is on the clipboard right now as already dealt with, so
    /// only what is copied from here on is shared. For the controlled side:
    /// whatever its user copied before the session stays on that machine.
    pub fn skip_current(&mut self) {
        self.count = self.clipboard.change_count();
        self.seen = match self.clipboard.get_text() {
            Ok(Some(text)) => Some(Fingerprint::of(&to_wire(&text))),
            _ => None,
        };
    }

    /// Checks the local clipboard for text the other side does not have yet.
    pub fn poll_local(&mut self) -> Local {
        let count = self.clipboard.change_count();
        if count.is_some() && count == self.count {
            return Local::Unchanged;
        }
        let text = match self.clipboard.get_text() {
            Ok(Some(text)) if !text.is_empty() => to_wire(&text),
            // Emptied, or not text: nothing to share, and no reason to wipe
            // the other side's clipboard either.
            Ok(_) => {
                self.count = count;
                return Local::Unchanged;
            }
            // Typically another application has the clipboard open right
            // now. `count` is left as it was, so the next poll tries again.
            Err(e) => {
                tracing::debug!("clipboard not readable now: {e:#}");
                return Local::Unchanged;
            }
        };
        self.count = count;
        let fingerprint = Fingerprint::of(&text);
        if self.seen == Some(fingerprint) {
            return Local::Unchanged;
        }
        self.seen = Some(fingerprint);
        let encoded_bytes = json_string_len(&text);
        if encoded_bytes > MAX_ENCODED_TEXT_BYTES {
            return Local::TooLarge { encoded_bytes };
        }
        Local::Text(text)
    }

    /// Puts text received from the other side on the local clipboard.
    pub fn apply_remote(&mut self, text: &str) -> Result<()> {
        let text = to_wire(text);
        let encoded_bytes = json_string_len(&text);
        anyhow::ensure!(
            encoded_bytes <= MAX_ENCODED_TEXT_BYTES,
            "clipboard text too large ({encoded_bytes} bytes)"
        );
        self.clipboard.set_text(&to_local(&text, self.crlf))?;
        self.seen = Some(Fingerprint::of(&text));
        // Our own write moved the counter: not a change to look into.
        self.count = self.clipboard.change_count();
        Ok(())
    }
}

/// Line endings as they travel: `\n`.
fn to_wire(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn to_local(wire: &str, crlf: bool) -> String {
    if crlf { wire.replace('\n', "\r\n") } else { wire.to_owned() }
}

/// Length of `text` as a JSON string (quotes included), as `serde_json`
/// writes it, without building it.
fn json_string_len(text: &str) -> usize {
    2 + text
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            c if (c as u32) < 0x20 => 6, // \u00XX
            c => c.len_utf8(),
        })
        .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// What a test can see and change behind a [`Fake`] clipboard.
    #[derive(Default)]
    struct State {
        text: Option<String>,
        /// Bumped on every change when `counted` (like Windows).
        count: u64,
        counted: bool,
        reads: u32,
        unreadable: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<State>>);

    impl Fake {
        fn counted() -> Self {
            let fake = Self::default();
            fake.0.borrow_mut().counted = true;
            fake
        }

        /// The local user copies `text`.
        fn copy(&self, text: &str) {
            let mut s = self.0.borrow_mut();
            s.text = Some(text.to_owned());
            s.count += 1;
        }

        fn text(&self) -> Option<String> {
            self.0.borrow().text.clone()
        }

        fn sync(&self) -> ClipboardSync {
            ClipboardSync::new(Box::new(self.clone())).with_crlf(false)
        }
    }

    impl Clipboard for Fake {
        fn get_text(&mut self) -> Result<Option<String>> {
            let mut s = self.0.borrow_mut();
            s.reads += 1;
            if s.unreadable {
                anyhow::bail!("clipboard busy");
            }
            Ok(s.text.clone())
        }

        fn set_text(&mut self, text: &str) -> Result<()> {
            self.copy(text);
            Ok(())
        }

        fn change_count(&mut self) -> Option<u64> {
            let s = self.0.borrow();
            s.counted.then_some(s.count)
        }
    }

    fn text(s: &str) -> Local {
        Local::Text(s.to_owned())
    }

    #[test]
    fn a_copy_is_shared_once() {
        for fake in [Fake::default(), Fake::counted()] {
            let mut sync = fake.sync();
            assert_eq!(sync.poll_local(), Local::Unchanged, "nothing copied yet");
            fake.copy("hola");
            assert_eq!(sync.poll_local(), text("hola"));
            assert_eq!(sync.poll_local(), Local::Unchanged);
            fake.copy("adiós");
            assert_eq!(sync.poll_local(), text("adiós"));
        }
    }

    #[test]
    fn what_was_copied_before_the_session_is_not_shared() {
        for fake in [Fake::default(), Fake::counted()] {
            fake.copy("contraseña de antes");
            let mut sync = fake.sync();
            sync.skip_current();
            assert_eq!(sync.poll_local(), Local::Unchanged);
            fake.copy("copiado durante la sesión");
            assert_eq!(sync.poll_local(), text("copiado durante la sesión"));
        }
    }

    #[test]
    fn received_text_is_applied_and_not_sent_back() {
        for fake in [Fake::default(), Fake::counted()] {
            let mut sync = fake.sync();
            sync.apply_remote("del otro lado").unwrap();
            assert_eq!(fake.text().as_deref(), Some("del otro lado"));
            assert_eq!(sync.poll_local(), Local::Unchanged);
            // Copying the very same text again is still nothing new for the peer.
            fake.copy("del otro lado");
            assert_eq!(sync.poll_local(), Local::Unchanged);
        }
    }

    #[test]
    fn line_endings_follow_each_platform() {
        let windows = Fake::default();
        let mut sync = windows.sync().with_crlf(true);
        sync.apply_remote("uno\ndos").unwrap();
        assert_eq!(windows.text().as_deref(), Some("uno\r\ndos"));
        assert_eq!(sync.poll_local(), Local::Unchanged, "its own CRLF form is not a new copy");

        windows.copy("tres\r\ncuatro");
        assert_eq!(sync.poll_local(), text("tres\ncuatro"));

        let mac = Fake::default();
        let mut sync = mac.sync();
        sync.apply_remote("tres\ncuatro").unwrap();
        assert_eq!(mac.text().as_deref(), Some("tres\ncuatro"));
    }

    #[test]
    fn oversized_text_is_reported_once_and_never_applied() {
        let big = "x".repeat(MAX_ENCODED_TEXT_BYTES); // + 2 quotes: just over
        let fake = Fake::default();
        let mut sync = fake.sync();
        fake.copy(&big);
        assert_eq!(
            sync.poll_local(),
            Local::TooLarge { encoded_bytes: MAX_ENCODED_TEXT_BYTES + 2 }
        );
        assert_eq!(sync.poll_local(), Local::Unchanged);

        fake.copy("pequeño");
        assert!(sync.apply_remote(&big).is_err());
        assert_eq!(fake.text().as_deref(), Some("pequeño"), "the clipboard is left alone");

        let fits = "x".repeat(MAX_ENCODED_TEXT_BYTES - 2);
        fake.copy(&fits);
        assert_eq!(sync.poll_local(), Local::Text(fits));
    }

    #[test]
    fn images_and_an_emptied_clipboard_share_nothing() {
        let fake = Fake::counted();
        let mut sync = fake.sync();
        fake.copy("texto");
        assert_eq!(sync.poll_local(), text("texto"));
        // The user copies an image: no text any more.
        {
            let mut s = fake.0.borrow_mut();
            s.text = None;
            s.count += 1;
        }
        assert_eq!(sync.poll_local(), Local::Unchanged);
        fake.copy("");
        assert_eq!(sync.poll_local(), Local::Unchanged);
    }

    #[test]
    fn the_change_counter_spares_reading_the_clipboard() {
        let fake = Fake::counted();
        let mut sync = fake.sync();
        fake.copy("hola");
        assert_eq!(sync.poll_local(), text("hola"));
        let reads = fake.0.borrow().reads;
        for _ in 0..10 {
            assert_eq!(sync.poll_local(), Local::Unchanged);
        }
        assert_eq!(fake.0.borrow().reads, reads, "unchanged counter: clipboard not opened");
    }

    #[test]
    fn a_busy_clipboard_is_retried() {
        let fake = Fake::counted();
        let mut sync = fake.sync();
        fake.copy("hola");
        fake.0.borrow_mut().unreadable = true;
        assert_eq!(sync.poll_local(), Local::Unchanged);
        fake.0.borrow_mut().unreadable = false;
        assert_eq!(sync.poll_local(), text("hola"), "the copy is not lost");
    }

    #[test]
    fn encoded_length_matches_serde_json() {
        for s in ["", "plain", "comillas \" y \\ barras", "líneas\nnuevas\r\n\ttab", "\u{1}\u{1f}\u{7f}", "emoji 😀 ñ €", "\u{08}\u{0c}"] {
            assert_eq!(json_string_len(s), serde_json::to_string(s).unwrap().len(), "{s:?}");
        }
    }
}
