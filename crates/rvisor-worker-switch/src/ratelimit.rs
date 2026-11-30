//! Per-sandbox token-bucket rate limiter (bytes/sec and packets/sec).

/// Rate-limit configuration for a sandbox (0 in a rate field disables that limit).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RateLimits {
    /// Maximum sustained bytes per second (`0` = unlimited).
    pub bytes_per_sec: u64,
    /// Maximum burst bytes (`0` defaults to `bytes_per_sec`).
    pub burst_bytes: u64,
    /// Maximum sustained packets per second (`0` = unlimited).
    pub packets_per_sec: u64,
    /// Maximum burst packets (`0` defaults to `packets_per_sec`).
    pub burst_packets: u64,
}

impl RateLimits {
    /// Unlimited throughput and packet rate.
    pub const UNLIMITED: Self = Self {
        bytes_per_sec: 0,
        burst_bytes: 0,
        packets_per_sec: 0,
        burst_packets: 0,
    };
}

/// Fixed-point integer token bucket with millisecond monotonic timestamps.
#[derive(Clone, Debug)]
struct Bucket {
    rate_per_sec: u64,
    burst: u64,
    /// Tokens scaled by 1000 (`1000` units = 1 token) for exact millisecond refills.
    tokens_milli: u128,
    last_refill_ms: u64,
}

impl Bucket {
    fn new(rate_per_sec: u64, burst: u64, now_ms: u64) -> Self {
        let effective_burst = if burst == 0 { rate_per_sec } else { burst };
        Self {
            rate_per_sec,
            burst: effective_burst,
            tokens_milli: (effective_burst as u128) * 1000,
            last_refill_ms: now_ms,
        }
    }

    #[inline]
    fn refill(&mut self, now_ms: u64) {
        if self.rate_per_sec == 0 || now_ms <= self.last_refill_ms {
            return;
        }
        let elapsed_ms = (now_ms - self.last_refill_ms) as u128;
        self.last_refill_ms = now_ms;
        // elapsed_ms * rate_per_sec = tokens * 1000 (exact millitokens!)
        let added = elapsed_ms.saturating_mul(self.rate_per_sec as u128);
        let cap = (self.burst as u128) * 1000;
        self.tokens_milli = self.tokens_milli.saturating_add(added).min(cap);
    }

    #[inline]
    fn can_consume(&mut self, cost: u64, now_ms: u64) -> bool {
        if self.rate_per_sec == 0 {
            return true;
        }
        self.refill(now_ms);
        self.tokens_milli >= (cost as u128) * 1000
    }

    #[inline]
    fn consume(&mut self, cost: u64) {
        if self.rate_per_sec == 0 {
            return;
        }
        self.tokens_milli = self.tokens_milli.saturating_sub((cost as u128) * 1000);
    }

    #[inline]
    fn refund(&mut self, cost: u64) {
        let cap = (self.burst as u128) * 1000;
        self.tokens_milli = (self.tokens_milli + (cost as u128) * 1000).min(cap);
    }
}

/// Combined bytes/sec and packets/sec token-bucket limiter for one sandbox direction.
#[derive(Clone, Debug)]
pub struct SandboxRateLimiter {
    bytes: Bucket,
    packets: Bucket,
}

impl SandboxRateLimiter {
    /// Construct a new rate limiter initialized with full bursts at `now_ms`.
    pub fn new(limits: RateLimits, now_ms: u64) -> Self {
        Self {
            bytes: Bucket::new(limits.bytes_per_sec, limits.burst_bytes, now_ms),
            packets: Bucket::new(limits.packets_per_sec, limits.burst_packets, now_ms),
        }
    }

    /// Return the effective [`RateLimits`] configured for this limiter.
    pub const fn limits(&self) -> RateLimits {
        RateLimits {
            bytes_per_sec: self.bytes.rate_per_sec,
            burst_bytes: self.bytes.burst,
            packets_per_sec: self.packets.rate_per_sec,
            burst_packets: self.packets.burst,
        }
    }

    /// Atomically check and consume `byte_count` bytes and `packet_count` packets.
    ///
    /// Returns `true` if allowed (consuming from both buckets) or `false` if either
    /// bucket lacked sufficient tokens (consuming from neither).
    #[inline]
    pub fn allow(&mut self, byte_count: u64, packet_count: u64, now_ms: u64) -> bool {
        if !self.bytes.can_consume(byte_count, now_ms)
            || !self.packets.can_consume(packet_count, now_ms)
        {
            return false;
        }
        self.bytes.consume(byte_count);
        self.packets.consume(packet_count);
        true
    }

    /// Give back what [`Self::allow`] took for a frame that was not delivered after all.
    #[inline]
    pub fn refund(&mut self, byte_count: u64, packet_count: u64) {
        self.bytes.refund(byte_count);
        self.packets.refund(packet_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_bucket_enforces_bytes_and_packets_and_refills() {
        let mut limiter = SandboxRateLimiter::new(
            RateLimits {
                bytes_per_sec: 1000,
                burst_bytes: 1000,
                packets_per_sec: 2,
                burst_packets: 2,
            },
            0,
        );
        assert!(limiter.allow(400, 1, 0));
        assert!(limiter.allow(400, 1, 0));
        // Packet burst exhausted even though 200 bytes remain
        assert!(!limiter.allow(100, 1, 0));
        // After 500 ms: +1 packet, +500 bytes -> allowed
        assert!(limiter.allow(500, 1, 500));
        // Now 200 bytes left, 0 packets -> rejected
        assert!(!limiter.allow(100, 1, 500));
    }
}
