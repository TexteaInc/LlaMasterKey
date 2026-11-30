//! Rolling-window limits on requests and tokens, kept in memory.
//!
//! Each limit gets its own counter made of time buckets, each 1/60 of the
//! window (at least one second). A counter's total is the sum of the buckets
//! still inside the window, so usage leaves the window gradually instead of
//! resetting all at once. Restarting the server resets every counter.

use std::{
  collections::{HashMap, HashSet},
  fmt,
  sync::Mutex,
  time::{SystemTime, UNIX_EPOCH},
};

use crate::users::{User, Users};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Unit {
  Requests,
  Tokens,
}

impl Unit {
  pub fn as_str(&self) -> &'static str {
    match self {
      Self::Requests => "requests",
      Self::Tokens => "tokens",
    }
  }
}

const UNITS: [(&str, u64); 6] = [
  ("mo", 30 * 86_400),
  ("w", 7 * 86_400),
  ("d", 86_400),
  ("h", 3_600),
  ("m", 60),
  ("s", 1),
];

/// Longest window allowed: a year.
const MAX_WINDOW_SECS: u64 = 366 * 86_400;

/// A rolling window length such as `1m`, `5h` or `1mo` (a month is 30 days).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Window {
  pub secs: u64,
}

impl Window {
  pub fn parse(text: &str) -> Result<Self, String> {
    let text = text.trim();
    let digits = text.chars().take_while(|c| c.is_ascii_digit()).count();
    let (number, unit) = text.split_at(digits);
    let bad = || {
      format!("invalid window `{text}`: use a number and a unit (s, m, h, d, w, mo), e.g. `5m`, `5h`, `1mo`")
    };
    let number: u64 = number.parse().map_err(|_| bad())?;
    let (_, unit_secs) = UNITS.iter().find(|(u, _)| *u == unit).ok_or_else(bad)?;
    let secs = number
      .checked_mul(*unit_secs)
      .filter(|s| *s > 0 && *s <= MAX_WINDOW_SECS)
      .ok_or_else(|| format!("invalid window `{text}`: must be between 1s and 366d"))?;
    Ok(Self { secs })
  }
}

impl fmt::Display for Window {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let (unit, unit_secs) = UNITS
      .iter()
      .find(|(_, s)| self.secs.is_multiple_of(*s))
      .expect("every window is a whole number of seconds");
    write!(f, "{}{unit}", self.secs / unit_secs)
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limit {
  pub unit: Unit,
  pub amount: u64,
  pub window: Window,
}

impl fmt::Display for Limit {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{} {} per {}", self.amount, self.unit.as_str(), self.window)
  }
}

#[derive(Debug)]
struct RollingCounter {
  bucket_secs: u64,
  /// Ring of (bucket id, count). A bucket id is `unix_secs / bucket_secs`.
  buckets: Vec<(u64, u64)>,
}

impl RollingCounter {
  fn new(window: Window) -> Self {
    let bucket_secs = (window.secs / 60).max(1);
    let len = window.secs.div_ceil(bucket_secs) as usize;
    Self {
      bucket_secs,
      buckets: vec![(0, 0); len],
    }
  }

  fn live(&self, now: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
    let current = now / self.bucket_secs;
    let len = self.buckets.len() as u64;
    self
      .buckets
      .iter()
      .copied()
      .filter(move |(id, count)| *count > 0 && *id <= current && id + len > current)
  }

  fn total(&self, now: u64) -> u64 {
    self.live(now).map(|(_, c)| c).fold(0, u64::saturating_add)
  }

  fn add(&mut self, now: u64, amount: u64) {
    let current = now / self.bucket_secs;
    let index = (current % self.buckets.len() as u64) as usize;
    let slot = &mut self.buckets[index];
    if slot.0 != current {
      *slot = (current, 0);
    }
    slot.1 = slot.1.saturating_add(amount);
  }

  /// Seconds until the total falls below `amount`.
  fn retry_after(&self, now: u64, amount: u64) -> u64 {
    let mut live: Vec<_> = self.live(now).collect();
    live.sort_unstable();
    let len = self.buckets.len() as u64;
    let mut remaining = self.total(now);
    for (id, count) in live {
      remaining -= count;
      if remaining < amount {
        return ((id + len) * self.bucket_secs).saturating_sub(now).max(1);
      }
    }
    1
  }
}

pub struct Rejection {
  pub limit: Limit,
  pub retry_after_secs: u64,
}

type UserCounters = HashMap<(Unit, Window), RollingCounter>;

/// Counters for every user, keyed by user name and then by (unit, window).
/// Keying by (unit, window) rather than by amount means raising a limit in
/// the users file keeps the usage already counted.
#[derive(Default)]
pub struct Limiter {
  counters: Mutex<HashMap<String, UserCounters>>,
}

fn now_secs() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or_default()
}

impl Limiter {
  /// Check every limit for a new request. If none is used up, count the
  /// request against the request limits and return `Ok`.
  pub fn admit(&self, user: &User) -> Result<(), Rejection> {
    self.admit_at(user, now_secs())
  }

  fn admit_at(&self, user: &User, now: u64) -> Result<(), Rejection> {
    if user.limits.is_empty() {
      return Ok(());
    }
    let mut all = self.counters.lock().unwrap();
    let counters = all.entry(user.name.clone()).or_default();
    for limit in &user.limits {
      let counter = counters
        .entry((limit.unit, limit.window))
        .or_insert_with(|| RollingCounter::new(limit.window));
      let used = counter.total(now);
      let over = match limit.unit {
        Unit::Requests => used.saturating_add(1) > limit.amount,
        Unit::Tokens => used >= limit.amount,
      };
      if over {
        return Err(Rejection {
          limit: limit.clone(),
          retry_after_secs: counter.retry_after(now, limit.amount),
        });
      }
    }
    for limit in user.limits.iter().filter(|l| l.unit == Unit::Requests) {
      if let Some(counter) = counters.get_mut(&(limit.unit, limit.window)) {
        counter.add(now, 1);
      }
    }
    Ok(())
  }

  /// Count tokens a finished request used against the user's token limits.
  pub fn record_tokens(&self, user: &User, tokens: u64) {
    self.record_tokens_at(user, tokens, now_secs())
  }

  fn record_tokens_at(&self, user: &User, tokens: u64, now: u64) {
    if tokens == 0 || !user.limits.iter().any(|l| l.unit == Unit::Tokens) {
      return;
    }
    let mut all = self.counters.lock().unwrap();
    let counters = all.entry(user.name.clone()).or_default();
    for limit in user.limits.iter().filter(|l| l.unit == Unit::Tokens) {
      counters
        .entry((limit.unit, limit.window))
        .or_insert_with(|| RollingCounter::new(limit.window))
        .add(now, tokens);
    }
  }

  /// Drop counters for users and limits no longer in the users file.
  pub fn prune(&self, users: &Users) {
    let mut all = self.counters.lock().unwrap();
    all.retain(|name, counters| {
      let Some(user) = users.by_name(name) else {
        return false;
      };
      let keep: HashSet<_> = user.limits.iter().map(|l| (l.unit, l.window)).collect();
      counters.retain(|key, _| keep.contains(key));
      true
    });
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn user(limits: Vec<Limit>) -> User {
    User {
      name: "alice".into(),
      limits,
    }
  }

  fn limit(unit: Unit, amount: u64, window: &str) -> Limit {
    Limit {
      unit,
      amount,
      window: Window::parse(window).unwrap(),
    }
  }

  #[test]
  fn parses_windows() {
    assert_eq!(Window::parse("1m").unwrap().secs, 60);
    assert_eq!(Window::parse("5m").unwrap().secs, 300);
    assert_eq!(Window::parse("5h").unwrap().secs, 18_000);
    assert_eq!(Window::parse(" 2w ").unwrap().secs, 1_209_600);
    assert_eq!(Window::parse("1mo").unwrap().secs, 2_592_000);
    assert_eq!(Window::parse("30s").unwrap().secs, 30);
    for bad in ["", "m", "5", "0m", "5x", "-5m", "1.5h", "400d", "5 m"] {
      assert!(Window::parse(bad).is_err(), "{bad} should fail");
    }
  }

  #[test]
  fn displays_windows() {
    assert_eq!(Window::parse("5h").unwrap().to_string(), "5h");
    assert_eq!(Window::parse("90m").unwrap().to_string(), "90m");
    assert_eq!(Window::parse("60m").unwrap().to_string(), "1h");
    assert_eq!(Window::parse("30d").unwrap().to_string(), "1mo");
  }

  #[test]
  fn request_limit_rolls() {
    let limiter = Limiter::default();
    let u = user(vec![limit(Unit::Requests, 3, "1m")]);
    let t0 = 1_000_000;
    for i in 0..3 {
      assert!(limiter.admit_at(&u, t0 + i).is_ok());
    }
    let rej = limiter.admit_at(&u, t0 + 3).expect_err("4th request is over");
    // The first request leaves the window 60s after it was made.
    assert_eq!(rej.retry_after_secs, 57);
    assert!(limiter.admit_at(&u, t0 + 59).is_err());
    assert!(limiter.admit_at(&u, t0 + 60).is_ok());
  }

  #[test]
  fn rejected_requests_are_not_counted() {
    let limiter = Limiter::default();
    let u = user(vec![limit(Unit::Requests, 1, "1m")]);
    assert!(limiter.admit_at(&u, 100).is_ok());
    for t in 101..150 {
      assert!(limiter.admit_at(&u, t).is_err());
    }
    assert!(limiter.admit_at(&u, 160).is_ok());
  }

  #[test]
  fn token_limit_blocks_once_used_up() {
    let limiter = Limiter::default();
    let u = user(vec![limit(Unit::Tokens, 1_000, "5h")]);
    let t0 = 2_000_000;
    assert!(limiter.admit_at(&u, t0).is_ok());
    limiter.record_tokens_at(&u, 999, t0);
    // Under the limit: one more request may run, and may overshoot.
    assert!(limiter.admit_at(&u, t0 + 1).is_ok());
    limiter.record_tokens_at(&u, 500, t0 + 1);
    let rej = limiter.admit_at(&u, t0 + 2).expect_err("over the token limit");
    assert_eq!(rej.limit.unit, Unit::Tokens);
    // Buckets are 5 minutes wide for a 5h window.
    assert!(limiter.admit_at(&u, t0 + 18_000 + 300).is_ok());
  }

  #[test]
  fn any_limit_can_block() {
    let limiter = Limiter::default();
    let u = user(vec![
      limit(Unit::Requests, 100, "1m"),
      limit(Unit::Requests, 2, "1d"),
    ]);
    assert!(limiter.admit_at(&u, 0).is_ok());
    assert!(limiter.admit_at(&u, 120).is_ok());
    let rej = limiter.admit_at(&u, 240).err().unwrap();
    assert_eq!(rej.limit.window.secs, 86_400);
  }

  #[test]
  fn raising_a_limit_keeps_usage() {
    let limiter = Limiter::default();
    let small = user(vec![limit(Unit::Requests, 1, "1h")]);
    let big = user(vec![limit(Unit::Requests, 2, "1h")]);
    assert!(limiter.admit_at(&small, 0).is_ok());
    assert!(limiter.admit_at(&small, 1).is_err());
    assert!(limiter.admit_at(&big, 2).is_ok());
    assert!(limiter.admit_at(&big, 3).is_err());
  }

  #[test]
  fn no_limits_means_unlimited() {
    let limiter = Limiter::default();
    let u = user(vec![]);
    for t in 0..1000 {
      assert!(limiter.admit_at(&u, t).is_ok());
    }
  }
}
