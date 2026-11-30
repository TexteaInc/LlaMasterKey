//! The users file: who may use the server, with which key, under which limits.
//!
//! ```toml
//! [[user]]
//! name = "alice"
//! key_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
//! limits = [
//!   { requests = 60, per = "1m" },
//!   { tokens = 1_000_000, per = "5h" },
//! ]
//!
//! [[user]]
//! name = "bob"
//! key = "a-plain-text-key"
//! ```
//!
//! The running server rereads the file when it changes. A file that fails to
//! load is ignored, and the server keeps using the last good one.

use std::{
  collections::{HashMap, HashSet},
  path::{Path, PathBuf},
  sync::{Arc, RwLock},
  time::{Duration, SystemTime},
};

use anyhow::{bail, Context};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::limits::{Limit, Limiter, Unit, Window};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UsersFile {
  #[serde(default)]
  user: Vec<UserEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserEntry {
  name: String,
  key: Option<String>,
  key_sha256: Option<String>,
  #[serde(default)]
  limits: Vec<LimitEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitEntry {
  requests: Option<u64>,
  tokens: Option<u64>,
  per: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct User {
  pub name: String,
  pub limits: Vec<Limit>,
}

#[derive(Default)]
pub struct Users {
  by_hash: HashMap<[u8; 32], Arc<User>>,
  by_name: HashMap<String, Arc<User>>,
  /// Whether any user has a plain-text `key`.
  pub has_plain_keys: bool,
}

fn sha256(data: &[u8]) -> [u8; 32] {
  Sha256::digest(data).into()
}

fn parse_hex_sha256(text: &str) -> Option<[u8; 32]> {
  let text = text.trim();
  if text.len() != 64 {
    return None;
  }
  let mut out = [0u8; 32];
  for (i, byte) in out.iter_mut().enumerate() {
    *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
  }
  Some(out)
}

impl Users {
  pub fn parse(text: &str) -> anyhow::Result<Self> {
    let file: UsersFile = toml::from_str(text)?;
    let mut users = Users::default();
    for entry in file.user {
      let name = entry.name.trim().to_string();
      if name.is_empty() {
        bail!("a user has an empty `name`");
      }
      if users.by_name.contains_key(&name) {
        bail!("user `{name}` appears more than once");
      }
      let hash = match (&entry.key, &entry.key_sha256) {
        (Some(_), Some(_)) => bail!("user `{name}` has both `key` and `key_sha256`; use one"),
        (None, None) => bail!("user `{name}` needs a `key` or a `key_sha256`"),
        (Some(key), None) => {
          if key.trim().is_empty() {
            bail!("user `{name}` has an empty `key`");
          }
          users.has_plain_keys = true;
          sha256(key.as_bytes())
        },
        (None, Some(hex)) => parse_hex_sha256(hex).with_context(|| {
          format!("user `{name}`: `key_sha256` must be 64 hex characters")
        })?,
      };
      if let Some(other) = users.by_hash.get(&hash) {
        bail!("users `{}` and `{name}` have the same key", other.name);
      }

      let mut limits = Vec::new();
      let mut seen = HashSet::new();
      for limit in entry.limits {
        let (unit, amount) = match (limit.requests, limit.tokens) {
          (Some(n), None) => (Unit::Requests, n),
          (None, Some(n)) => (Unit::Tokens, n),
          _ => bail!("user `{name}`: each limit needs exactly one of `requests` or `tokens`"),
        };
        let window = Window::parse(&limit.per).map_err(|e| anyhow::anyhow!("user `{name}`: {e}"))?;
        if !seen.insert((unit, window)) {
          bail!(
            "user `{name}` has two {} limits per {window}; keep one",
            unit.as_str()
          );
        }
        limits.push(Limit {
          unit,
          amount,
          window,
        });
      }

      let user = Arc::new(User {
        name: name.clone(),
        limits,
      });
      users.by_hash.insert(hash, user.clone());
      users.by_name.insert(name, user);
    }
    Ok(users)
  }

  pub fn find_by_key(&self, key: &str) -> Option<Arc<User>> {
    self.by_hash.get(&sha256(key.as_bytes())).cloned()
  }

  pub fn by_name(&self, name: &str) -> Option<&Arc<User>> {
    self.by_name.get(name)
  }

  pub fn len(&self) -> usize {
    self.by_name.len()
  }

  pub fn iter(&self) -> impl Iterator<Item = &Arc<User>> {
    let mut users: Vec<_> = self.by_name.values().collect();
    users.sort_by(|a, b| a.name.cmp(&b.name));
    users.into_iter()
  }
}

pub const EXAMPLE_USERS_FILE: &str = r#"[[user]]
name = "alice"
# sha256 of the key: printf %s "$KEY" | sha256sum
key_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
limits = [
  { requests = 60, per = "1m" },
  { tokens = 1_000_000, per = "5h" },
]

[[user]]
name = "bob"
key = "a-plain-text-key"   # plain text also works
"#;

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
  let meta = std::fs::metadata(path).ok()?;
  Some((meta.modified().ok()?, meta.len()))
}

/// The current users, reloaded when the file changes.
pub struct UserStore {
  path: PathBuf,
  current: RwLock<Arc<Users>>,
}

impl UserStore {
  pub fn load(path: &Path) -> anyhow::Result<Self> {
    let users = read_users(path)?;
    Ok(Self {
      path: path.to_path_buf(),
      current: RwLock::new(Arc::new(users)),
    })
  }

  pub fn current(&self) -> Arc<Users> {
    self.current.read().unwrap().clone()
  }

  /// Check the file every two seconds and reload it when it changes.
  pub fn watch(self: Arc<Self>, limiter: Arc<Limiter>) {
    tokio::spawn(async move {
      let mut stamp = file_stamp(&self.path);
      let mut interval = tokio::time::interval(Duration::from_secs(2));
      loop {
        interval.tick().await;
        let new_stamp = file_stamp(&self.path);
        if new_stamp == stamp {
          continue;
        }
        stamp = new_stamp;
        if stamp.is_none() {
          log::error!(
            "Users file {} is missing; keeping the users already loaded",
            self.path.display()
          );
          continue;
        }
        match read_users(&self.path) {
          Ok(users) => {
            warn_if_exposed(&self.path, &users);
            limiter.prune(&users);
            log::info!("Reloaded {} user(s) from {}", users.len(), self.path.display());
            *self.current.write().unwrap() = Arc::new(users);
          },
          Err(err) => log::error!(
            "Not reloading {}: {err:#}. Keeping the users already loaded.",
            self.path.display()
          ),
        }
      }
    });
  }
}

fn read_users(path: &Path) -> anyhow::Result<Users> {
  let text = std::fs::read_to_string(path)
    .with_context(|| format!("Failed to read users file {}", path.display()))?;
  Users::parse(&text).with_context(|| format!("Invalid users file {}", path.display()))
}

/// Warn when plain-text keys sit in a file other local users can read.
pub fn warn_if_exposed(path: &Path, users: &Users) {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if !users.has_plain_keys {
      return;
    }
    if let Ok(meta) = std::fs::metadata(path) {
      if meta.permissions().mode() & 0o077 != 0 {
        log::warn!(
          "{} holds plain-text keys and other local users can read it. Consider `chmod 600 {}`.",
          path.display(),
          path.display()
        );
      }
    }
  }
  #[cfg(not(unix))]
  let _ = (path, users);
}

#[cfg(test)]
mod tests {
  use super::*;

  const TEST_HASH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"; // sha256("test")

  #[test]
  fn parses_example_file() {
    let users = Users::parse(EXAMPLE_USERS_FILE).unwrap();
    assert_eq!(users.len(), 2);
    let alice = users.find_by_key("test").expect("sha256 key matches");
    assert_eq!(alice.name, "alice");
    assert_eq!(alice.limits.len(), 2);
    assert_eq!(alice.limits[1].unit, Unit::Tokens);
    assert_eq!(alice.limits[1].amount, 1_000_000);
    assert_eq!(alice.limits[1].window.secs, 5 * 3600);
    let bob = users.find_by_key("a-plain-text-key").expect("plain key matches");
    assert_eq!(bob.name, "bob");
    assert!(bob.limits.is_empty());
    assert!(users.has_plain_keys);
    assert!(users.find_by_key("wrong").is_none());
    assert!(users.find_by_key(TEST_HASH).is_none(), "the hash itself is not a key");
  }

  #[test]
  fn accepts_uppercase_hash() {
    let text = format!("[[user]]\nname = \"a\"\nkey_sha256 = \"{}\"\n", TEST_HASH.to_uppercase());
    assert!(Users::parse(&text).unwrap().find_by_key("test").is_some());
  }

  #[test]
  fn empty_file_has_no_users() {
    assert_eq!(Users::parse("").unwrap().len(), 0);
  }

  #[test]
  fn rejects_bad_files() {
    let cases = [
      ("[[user]]\nname = \"a\"\n", "needs a `key`"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nkey_sha256 = \"x\"\n", "both"),
      ("[[user]]\nname = \"a\"\nkey_sha256 = \"abc\"\n", "64 hex"),
      ("[[user]]\nname = \"a\"\nkey = \"k1\"\n[[user]]\nname = \"a\"\nkey = \"k2\"\n", "more than once"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\n[[user]]\nname = \"b\"\nkey = \"k\"\n", "same key"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nlimits = [{ per = \"1m\" }]\n", "exactly one"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nlimits = [{ requests = 1, tokens = 1, per = \"1m\" }]\n", "exactly one"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nlimits = [{ requests = 1, per = \"1x\" }]\n", "invalid window"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nlimits = [{ requests = 1, per = \"1h\" }, { requests = 2, per = \"60m\" }]\n", "keep one"),
      ("[[user]]\nname = \"a\"\nkey = \"k\"\nlimit = []\n", "unknown field"),
      ("[[user]]\nname = \" \"\nkey = \"k\"\n", "empty `name`"),
    ];
    for (text, expected) in cases {
      let err = format!("{:#}", Users::parse(text).err().unwrap_or_else(|| panic!("should fail: {text}")));
      assert!(err.contains(expected), "`{err}` should mention `{expected}`");
    }
  }
}
