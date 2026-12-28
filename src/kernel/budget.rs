//! Context token budget (the MEMORY USED ring).

use serde::Serialize;

use crate::{Error, Result};

/// Rough, provider-agnostic estimate: ~4 characters per token, rounded up.
pub fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct TokenBudget {
    pub limit: u64,
    pub used: u64,
}

impl TokenBudget {
    pub fn new(limit: u64) -> Self {
        Self { limit, used: 0 }
    }

    pub fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.used)
    }

    pub fn percent(&self) -> f64 {
        if self.limit == 0 {
            return 100.0;
        }
        (self.used as f64 / self.limit as f64 * 100.0).min(100.0)
    }

    /// Would `n` more tokens fit?
    pub fn fits(&self, n: u64) -> bool {
        n <= self.remaining()
    }

    /// Charge `n` tokens, refusing if it would overflow the window.
    pub fn charge(&mut self, n: u64) -> Result<()> {
        if !self.fits(n) {
            return Err(Error::Budget { need: n, remaining: self.remaining() });
        }
        self.used += n;
        Ok(())
    }

    /// Release tokens (e.g. a playbook unloaded or context compacted).
    pub fn release(&mut self, n: u64) {
        self.used = self.used.saturating_sub(n);
    }

    pub fn reset(&mut self) {
        self.used = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn charge_release_and_overflow() {
        let mut b = TokenBudget::new(200_000);
        b.charge(36_800).unwrap();
        assert_eq!(b.remaining(), 163_200);
        assert!((b.percent() - 18.4).abs() < 1e-9);
        let err = b.charge(170_000).unwrap_err();
        assert!(matches!(err, Error::Budget { need: 170_000, remaining: 163_200 }));
        assert_eq!(b.used, 36_800, "failed charge leaves budget untouched");
        b.release(50_000);
        assert_eq!(b.used, 0);
        b.charge(200_000).unwrap();
        assert_eq!(b.percent(), 100.0);
        assert!(!b.fits(1));
    }
}
