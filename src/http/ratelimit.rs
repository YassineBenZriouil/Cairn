//! In-memory token-bucket rate limiting.
//!
//! Without an external store there is no globally shared counter, so these limits
//! are enforced **per function instance**: a burst spread over several instances can
//! exceed them. They still stop a single client hammering a warm instance, slow
//! down key guessing, and keep one application from exhausting the GitHub write
//! quota through one instance. For a hard global limit, add a Vercel Firewall
//! rate-limit rule in front (see docs/DEPLOY.md).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Bucket {
    tokens: f64,
    last: Instant,
}

#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, Bucket>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub allowed: bool,
    pub limit: u32,
    pub remaining: u32,
    /// When `!allowed`: how long until one token is available.
    pub retry_after: Duration,
}

const MAX_KEYS: usize = 50_000;

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one token from `key`'s bucket, which holds `per_minute` tokens and refills
    /// continuously. A `per_minute` of 0 disables the limit.
    pub fn check(&self, key: &str, per_minute: u32) -> Decision {
        self.check_at(key, per_minute, Instant::now())
    }

    fn check_at(&self, key: &str, per_minute: u32, now: Instant) -> Decision {
        if per_minute == 0 {
            return Decision {
                allowed: true,
                limit: 0,
                remaining: 0,
                retry_after: Duration::ZERO,
            };
        }
        let capacity = per_minute as f64;
        let rate = capacity / 60.0; // tokens per second
        let mut buckets = self.buckets.lock().unwrap();
        if buckets.len() >= MAX_KEYS {
            // Drop buckets that have fully refilled: they carry no information.
            buckets.retain(|_, b| {
                b.tokens + now.duration_since(b.last).as_secs_f64() * rate < capacity
            });
            if buckets.len() >= MAX_KEYS {
                buckets.clear();
            }
        }
        let b = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: capacity,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * rate).min(capacity);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Decision {
                allowed: true,
                limit: per_minute,
                remaining: b.tokens.floor() as u32,
                retry_after: Duration::ZERO,
            }
        } else {
            let wait = (1.0 - b.tokens) / rate;
            Decision {
                allowed: false,
                limit: per_minute,
                remaining: 0,
                retry_after: Duration::from_secs_f64(wait),
            }
        }
    }

    /// Look at a bucket without taking a token.
    pub fn peek_exhausted(&self, key: &str, per_minute: u32) -> Option<Duration> {
        if per_minute == 0 {
            return None;
        }
        let rate = per_minute as f64 / 60.0;
        let buckets = self.buckets.lock().unwrap();
        let b = buckets.get(key)?;
        let tokens = (b.tokens
            + Instant::now()
                .saturating_duration_since(b.last)
                .as_secs_f64()
                * rate)
            .min(per_minute as f64);
        (tokens < 1.0).then(|| Duration::from_secs_f64((1.0 - tokens) / rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_burst_then_limits_then_refills() {
        let rl = RateLimiter::new();
        let t0 = Instant::now();
        for i in 0..60 {
            assert!(rl.check_at("k", 60, t0).allowed, "request {i}");
        }
        let d = rl.check_at("k", 60, t0);
        assert!(!d.allowed);
        assert!(
            d.retry_after > Duration::from_millis(900) && d.retry_after <= Duration::from_secs(1)
        );
        assert!(rl.check_at("k", 60, t0 + Duration::from_secs(1)).allowed);
        assert!(
            rl.check_at("other", 60, t0).allowed,
            "buckets are independent"
        );
    }

    #[test]
    fn zero_disables() {
        let rl = RateLimiter::new();
        for _ in 0..1000 {
            assert!(rl.check("k", 0).allowed);
        }
    }
}
