use std::time::{Duration, Instant};

/// A token bucket that allows bursts of up to `capacity`
/// requests and refills at `rate` tokens per second, so a
/// client that stays under its rate is never throttled,
/// while one that sends a burst after an idle period gets
/// as many requests through as it saved up.
pub struct Limiter {
    capacity: f64,
    rate: f64,
    tokens: f64,
    refilled: Instant,
}

impl Limiter {
    pub fn new(capacity: u32, per_second: u32) -> Self {
        Self {
            capacity: f64::from(capacity),
            rate: f64::from(per_second),
            tokens: f64::from(capacity),
            refilled: Instant::now(),
        }
    }

    /// Takes a token if one is left at `now`, and says whether it did.
    pub fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.refilled);
        self.tokens = (self.tokens + elapsed.as_secs_f64() * self.rate).min(self.capacity);
        self.refilled = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// How long until a token is left.
    pub fn wait(&self) -> Duration {
        Duration::from_secs_f64(((1.0 - self.tokens) / self.rate).max(0.0))
    }
}
