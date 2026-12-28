//! Slowing down guesses at passwords.
//!
//! Failed logins are counted per address that tried: against one account,
//! and against all of them. Past a number of them within a window, further
//! attempts from that address are refused until the window has passed,
//! whether or not the password is right. The count is never per account
//! alone: then anybody could lock the owner out by guessing wrong on
//! purpose.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Failures allowed within [`WINDOW`] from one address: against one
/// account, and in all.
const PER_ACCOUNT: u32 = 10;
const PER_ADDRESS: u32 = 30;
const WINDOW: Duration = Duration::from_secs(15 * 60);
/// Above this many tracked keys, the old ones are cleared out.
const SWEEP_ABOVE: usize = 10_000;

#[derive(Default)]
pub struct Throttle {
    failures: Mutex<HashMap<String, Vec<Instant>>>,
}

fn account_key(username: &str, address: &str) -> String {
    format!("user:{}\n{address}", username.trim().to_lowercase())
}

fn address_key(address: &str) -> String {
    format!("addr:{address}")
}

impl Throttle {
    /// How long the caller has to wait before trying again, if at all.
    pub fn blocked(&self, username: &str, address: &str) -> Option<Duration> {
        let now = Instant::now();
        let failures = self.failures.lock().unwrap();
        [
            (account_key(username, address), PER_ACCOUNT),
            (address_key(address), PER_ADDRESS),
        ]
        .into_iter()
        .filter_map(|(key, limit)| {
            let recent: Vec<&Instant> = failures
                .get(&key)?
                .iter()
                .filter(|at| now.duration_since(**at) < WINDOW)
                .collect();
            // Free again when the oldest of the last `limit` has aged out.
            (recent.len() >= limit as usize).then(|| {
                let oldest = recent[recent.len() - limit as usize];
                WINDOW.saturating_sub(now.duration_since(*oldest))
            })
        })
        .max()
    }

    pub fn failed(&self, username: &str, address: &str) {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap();
        if failures.len() > SWEEP_ABOVE {
            failures.retain(|_, times| times.iter().any(|at| now.duration_since(*at) < WINDOW));
        }
        for key in [account_key(username, address), address_key(address)] {
            let times = failures.entry(key).or_default();
            times.retain(|at| now.duration_since(*at) < WINDOW);
            times.push(now);
        }
    }

    /// A login that worked clears the account's count, not the address's:
    /// knowing one password must not buy unlimited guesses at the others.
    pub fn succeeded(&self, username: &str, address: &str) {
        self.failures
            .lock()
            .unwrap()
            .remove(&account_key(username, address));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_is_closed_after_too_many_wrong_passwords() {
        let throttle = Throttle::default();
        for _ in 0..PER_ACCOUNT {
            assert!(throttle.blocked("Ada", "10.0.0.1").is_none());
            throttle.failed("ada", "10.0.0.1");
        }
        // Whatever the spelling.
        let wait = throttle.blocked(" ADA ", "10.0.0.1").unwrap();
        assert!(wait > Duration::from_secs(14 * 60) && wait <= WINDOW);
        // The owner, somewhere else, is not locked out by it; nor are others.
        assert!(throttle.blocked("ada", "10.0.0.2").is_none());
        assert!(throttle.blocked("bob", "10.0.0.1").is_none());
    }

    #[test]
    fn a_login_that_works_clears_the_account() {
        let throttle = Throttle::default();
        for _ in 0..PER_ACCOUNT - 1 {
            throttle.failed("ada", "10.0.0.1");
        }
        throttle.succeeded("ada", "10.0.0.1");
        throttle.failed("ada", "10.0.0.1");
        assert!(throttle.blocked("ada", "10.0.0.1").is_none());
    }

    #[test]
    fn one_address_cannot_try_account_after_account() {
        let throttle = Throttle::default();
        for n in 0..PER_ADDRESS {
            throttle.failed(&format!("user{n}"), "10.0.0.1");
        }
        assert!(throttle.blocked("someone-new", "10.0.0.1").is_some());
        assert!(throttle.blocked("someone-new", "10.0.0.2").is_none());
    }
}
