//! Sharpening a picture that has stopped changing.
//!
//! Capture is change-driven: nothing is encoded while the screen is still,
//! so whatever quality the last frame came out with is what stays on the
//! viewer's screen. Usually that is fine, because a run of frames converges
//! on the encoder's steady quality. A keyframe does not: it is coded from
//! scratch with one frame's share of the bitrate, noticeably coarser, and it
//! is exactly what opens every session (and follows every reconnection and
//! every loss of packets) — often on a screen where nothing then moves.
//!
//! Encoding the same picture again fixes that: each pass spends more bits on
//! what the previous ones left, until the encoder has nothing to add. It
//! says so itself, with a frame of a few bytes (all "skip"), which is when
//! [`Refiner`] stops. Measured with the software encoder at the default
//! 6 Mbit/s: the first frame of a session goes from 36.5 to 39.9 dB in two
//! passes costing 9.5 kB; after ordinary motion the first passes come back
//! empty and it stops at once.

/// A pass that comes back this small added nothing: the picture is as good
/// as this encoder will make it at this bitrate.
const EMPTY_PASS_BYTES: usize = 64;
/// This many empty passes in a row and refining stops.
const EMPTY_PASSES_TO_STOP: u32 = 2;
/// Upper bound on passes for one picture (1.5 s at 30 fps), whatever the
/// encoder keeps producing. Low bitrates need about twenty.
const MAX_PASSES: u32 = 45;

/// Decides whether the picture on screen, unchanged, is worth encoding again.
#[derive(Debug, Default)]
pub(crate) struct Refiner {
    /// Passes left for the current picture; 0 when there is nothing to do.
    passes_left: u32,
    empty_in_a_row: u32,
    /// Passes done and bytes spent on the current picture, for the log.
    done: u32,
    bytes: usize,
}

impl Refiner {
    /// A picture was encoded for the first time (new content, or a keyframe
    /// of the old one): it may have come out coarse.
    pub fn on_new_picture(&mut self) {
        *self = Self { passes_left: MAX_PASSES, ..Self::default() };
    }

    /// Whether to encode the unchanged picture again now.
    pub fn wants_pass(&self) -> bool {
        self.passes_left > 0
    }

    /// Records a pass: `Some(bytes)` it produced, or `None` if the rate
    /// control skipped it (no bits to spend right now: try again).
    pub fn on_pass(&mut self, produced: Option<usize>) {
        self.passes_left = self.passes_left.saturating_sub(1);
        match produced {
            Some(bytes) if bytes <= EMPTY_PASS_BYTES => {
                self.empty_in_a_row += 1;
                if self.empty_in_a_row >= EMPTY_PASSES_TO_STOP {
                    self.passes_left = 0;
                }
            }
            Some(bytes) => {
                self.empty_in_a_row = 0;
                self.done += 1;
                self.bytes += bytes;
            }
            None => {}
        }
        if self.passes_left == 0 && self.done > 0 {
            tracing::debug!(passes = self.done, bytes = self.bytes, "still picture refined");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs passes that produce `sizes` in turn; returns how many were asked for.
    fn passes(refiner: &mut Refiner, sizes: &[Option<usize>]) -> usize {
        let mut asked = 0;
        for size in sizes {
            if !refiner.wants_pass() {
                break;
            }
            refiner.on_pass(*size);
            asked += 1;
        }
        asked
    }

    #[test]
    fn nothing_to_refine_until_a_picture_was_encoded() {
        assert!(!Refiner::default().wants_pass());
    }

    #[test]
    fn stops_as_soon_as_the_encoder_has_nothing_to_add() {
        // After ordinary motion: the encoder is already at its steady quality.
        let mut refiner = Refiner::default();
        refiner.on_new_picture();
        let empty = [Some(13); 10];
        assert_eq!(passes(&mut refiner, &empty), 2);
        assert!(!refiner.wants_pass());
    }

    #[test]
    fn keeps_going_while_passes_add_detail() {
        // After a keyframe: real passes first, then the empty ones.
        let mut refiner = Refiner::default();
        refiner.on_new_picture();
        let sizes = [Some(9291), Some(234), Some(36), Some(13), Some(13), Some(13)];
        assert_eq!(passes(&mut refiner, &sizes), 4, "two useful passes, then two empty ones");
        assert!(!refiner.wants_pass());
    }

    #[test]
    fn a_skipped_pass_or_a_lone_empty_one_does_not_end_it() {
        // Low bitrate: the rate control skips every other pass, and an empty
        // one can sit between passes that still add detail.
        let mut refiner = Refiner::default();
        refiner.on_new_picture();
        let sizes = [None, Some(13), None, Some(3968), None, Some(13), Some(3992)];
        assert_eq!(passes(&mut refiner, &sizes), sizes.len());
        assert!(refiner.wants_pass());
    }

    #[test]
    fn is_bounded_even_if_every_pass_produces_something() {
        let mut refiner = Refiner::default();
        refiner.on_new_picture();
        let endless = [Some(5000); 1000];
        assert_eq!(passes(&mut refiner, &endless), MAX_PASSES as usize);
    }

    #[test]
    fn a_new_picture_starts_over() {
        let mut refiner = Refiner::default();
        refiner.on_new_picture();
        passes(&mut refiner, &[Some(13), Some(13)]);
        assert!(!refiner.wants_pass());
        refiner.on_new_picture();
        assert!(refiner.wants_pass());
    }
}
