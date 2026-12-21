//! Delays between reconnection attempts.

use std::time::Duration;

/// Doubles from `min` up to `max`, each delay varied by ±20 % so that many
/// clients do not all come back at the same instant after an outage.
pub(crate) struct Backoff {
    min: Duration,
    max: Duration,
    attempt: u32,
}

impl Backoff {
    pub fn new(min: Duration, max: Duration) -> Self {
        Self { min, max, attempt: 0 }
    }

    pub fn next_delay(&mut self) -> Duration {
        let base = self.min.saturating_mul(1 << self.attempt.min(16)).min(self.max);
        self.attempt = self.attempt.saturating_add(1);
        let mut byte = [0u8; 1];
        // Jitter is not security relevant: fall back to none if the RNG fails.
        let jitter = match getrandom::fill(&mut byte) {
            Ok(()) => f32::from(byte[0]) / 255.0,
            Err(_) => 0.5,
        };
        base.mul_f32(0.8 + 0.4 * jitter)
    }

    /// Back to the shortest delay, after a success.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_to_the_cap_and_starts_over_after_a_reset() {
        let (min, max) = (Duration::from_secs(1), Duration::from_secs(10));
        let mut backoff = Backoff::new(min, max);
        let within = |d: Duration, base: Duration| d >= base.mul_f32(0.79) && d <= base.mul_f32(1.21);
        for base in [1, 2, 4, 8, 10, 10, 10] {
            let delay = backoff.next_delay();
            assert!(within(delay, Duration::from_secs(base)), "{delay:?} for base {base}s");
        }
        for _ in 0..100 {
            assert!(backoff.next_delay() <= max.mul_f32(1.21), "never overflows past the cap");
        }
        backoff.reset();
        assert!(within(backoff.next_delay(), min));
    }
}
