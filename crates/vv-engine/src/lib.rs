//! Remote Engine: UI-independent session logic shared by every app.
//!
//! * [`agent`] — the controlled side: registration, one-time password,
//!   explicit consent, screen streaming and input injection.
//! * [`viewer`] — the controlling side: connection, decoding and input
//!   forwarding. A UI plugs in through a callback + an input channel.
//! * [`auth`] — the password proof between the two, which the signaling
//!   server relays but cannot read.
//! * [`clipboard`] — text clipboard sharing between the two.
//! * [`desktop`] — what a session needs of the machine; [`split`] serves it
//!   from another process.
//! * [`selftest`] — both sides in one process, to check a machine's video
//!   pipeline without a second device.
//!
//! Apps (CLI today, Flutter later via FFI) must contain no session logic.

pub mod agent;
pub mod auth;
mod backoff;
pub mod clipboard;
pub mod credentials;
pub mod desktop;
mod refine;
pub mod selftest;
pub mod split;
pub mod viewer;

pub use clipboard::{ClipboardSource, system_clipboard};
pub use vv_clipboard::Clipboard;
pub use vv_codec::{DecodedFrame, EncoderSettings};
pub use vv_gpu::EncoderChoice;
pub use vv_protocol::control::{ControlMessage, MouseButton};
pub use vv_transport::TransportConfig;
