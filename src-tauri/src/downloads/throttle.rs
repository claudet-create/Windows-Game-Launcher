use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Lets through at most one event per `window`.
pub struct Throttle {
    window: Duration,
    last: Option<Instant>,
}

impl Throttle {
    pub fn new(window: Duration) -> Self {
        Throttle { window, last: None }
    }

    pub fn should_emit(&mut self, now: Instant) -> bool {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < self.window => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

/// Shared download speed limit (KB/s, 1 KB = 1024 bytes). `None` means unlimited.
pub struct RateLimiter {
    limit_kbps: Mutex<Option<u32>>,
    next_free: tokio::sync::Mutex<tokio::time::Instant>,
}

impl RateLimiter {
    pub fn new(limit_kbps: Option<u32>) -> Self {
        RateLimiter {
            limit_kbps: Mutex::new(limit_kbps.filter(|&l| l > 0)),
            next_free: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }

    pub fn set_limit(&self, limit_kbps: Option<u32>) {
        *self.limit_kbps.lock().unwrap() = limit_kbps.filter(|&l| l > 0);
    }

    /// Waits as long as needed for `bytes` to fit under the limit.
    pub async fn take(&self, bytes: usize) {
        let Some(kbps) = *self.limit_kbps.lock().unwrap() else { return };
        let cost = Duration::from_secs_f64(bytes as f64 / (kbps as f64 * 1024.0));
        let until = {
            let mut next = self.next_free.lock().await;
            let now = tokio::time::Instant::now();
            let start = if *next > now { *next } else { now };
            *next = start + cost;
            *next
        };
        tokio::time::sleep_until(until).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn throttle_emits_once_per_window() {
        let mut t = Throttle::new(Duration::from_millis(250));
        let start = std::time::Instant::now();
        let emitted = (0..10).filter(|i| t.should_emit(start + Duration::from_millis(i * 20))).count();
        assert_eq!(emitted, 1);
        assert!(t.should_emit(start + Duration::from_millis(260)));
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_paces_to_the_limit() {
        let rl = RateLimiter::new(Some(1000));
        let start = tokio::time::Instant::now();
        for _ in 0..4 {
            rl.take(500 * 1024).await;
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(1990) && elapsed <= Duration::from_millis(2100), "{elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_without_a_limit_never_waits() {
        let rl = RateLimiter::new(None);
        let start = tokio::time::Instant::now();
        rl.take(100 * 1024 * 1024).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_limit_can_be_lifted() {
        let rl = RateLimiter::new(Some(1));
        rl.set_limit(None);
        let start = tokio::time::Instant::now();
        rl.take(10 * 1024 * 1024).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}
