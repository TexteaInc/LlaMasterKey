//! Append-only usage log: one JSON line per request, one file per UTC day
//! (`<dir>/YYYY-MM-DD.jsonl`).
//!
//! A single writer thread owns the file, writes each record with one
//! `write` call so lines never interleave or get split by a buffer, and
//! flushes to disk about once a second. If the machine loses power, the
//! newest file can end in an unfinished line; it is cut off at the next
//! start, losing that one record.

use std::{
  fs::{File, OpenOptions},
  io::{Read, Seek, SeekFrom, Write},
  path::{Path, PathBuf},
  sync::{
    mpsc::{self, RecvTimeoutError, Sender},
    Mutex,
  },
  thread::JoinHandle,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
  /// The response was relayed to the end.
  Ok,
  /// The client disconnected or the upstream stream broke partway.
  Aborted,
  /// Refused by a LlaMaKey limit; not sent upstream.
  RateLimited,
  /// Could not reach the upstream API.
  UpstreamError,
}

#[derive(Debug, Serialize)]
pub struct Record {
  pub ts: String,
  pub user: String,
  pub provider: &'static str,
  pub method: String,
  pub path: String,
  pub status: u16,
  pub outcome: Outcome,
  pub model: Option<String>,
  pub input_tokens: Option<u64>,
  pub output_tokens: Option<u64>,
  pub total_tokens: Option<u64>,
  pub ms: u64,
  #[serde(skip)]
  unix_ms: u64,
}

impl Record {
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    user: String,
    provider: &'static str,
    method: String,
    path: String,
    status: u16,
    outcome: Outcome,
    started: Instant,
  ) -> Self {
    let unix_ms = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|d| d.as_millis() as u64)
      .unwrap_or_default();
    Self {
      ts: format_timestamp(unix_ms),
      user,
      provider,
      method,
      path,
      status,
      outcome,
      model: None,
      input_tokens: None,
      output_tokens: None,
      total_tokens: None,
      ms: started.elapsed().as_millis() as u64,
      unix_ms,
    }
  }
}

/// (year, month, day) for days since 1970-01-01. Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
  let z = days + 719_468;
  let era = z.div_euclid(146_097);
  let doe = z.rem_euclid(146_097);
  let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
  let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
  let year = yoe + era * 400 + i64::from(month <= 2);
  (year, month, day)
}

fn format_date(unix_ms: u64) -> String {
  let (y, m, d) = civil_from_days((unix_ms / 86_400_000) as i64);
  format!("{y:04}-{m:02}-{d:02}")
}

fn format_timestamp(unix_ms: u64) -> String {
  let ms_of_day = unix_ms % 86_400_000;
  let (h, min, s, ms) = (
    ms_of_day / 3_600_000,
    ms_of_day / 60_000 % 60,
    ms_of_day / 1_000 % 60,
    ms_of_day % 1_000,
  );
  format!("{}T{h:02}:{min:02}:{s:02}.{ms:03}Z", format_date(unix_ms))
}

fn is_log_file_name(name: &str) -> bool {
  let b = name.as_bytes();
  name.len() == "YYYY-MM-DD.jsonl".len()
    && name.ends_with(".jsonl")
    && b[4] == b'-'
    && b[7] == b'-'
    && b[..10].iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

/// If the newest log file ends partway through a line, cut that line off.
/// Returns how many bytes were removed.
pub fn trim_unfinished_line(dir: &Path) -> anyhow::Result<u64> {
  let newest = std::fs::read_dir(dir)?
    .filter_map(|e| e.ok())
    .filter_map(|e| e.file_name().into_string().ok())
    .filter(|name| is_log_file_name(name))
    .max();
  let Some(name) = newest else {
    return Ok(0);
  };
  let path = dir.join(name);
  let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
  let len = file.metadata()?.len();
  // Walk back from the end looking for the last newline.
  let mut end = len;
  let mut buf = vec![0u8; 64 * 1024];
  let keep = loop {
    if end == 0 {
      break 0;
    }
    let start = end.saturating_sub(buf.len() as u64);
    let chunk = &mut buf[..(end - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(chunk)?;
    if let Some(i) = chunk.iter().rposition(|b| *b == b'\n') {
      break start + i as u64 + 1;
    }
    end = start;
  };
  if keep < len {
    file.set_len(keep)?;
    file.sync_all()?;
    log::warn!(
      "Usage log {} ended in an unfinished line (likely an abrupt shutdown); removed its last {} byte(s)",
      path.display(),
      len - keep
    );
  }
  Ok(len - keep)
}

enum Message {
  Record(Box<Record>),
  Shutdown,
}

pub struct UsageLog {
  tx: Sender<Message>,
  writer: Mutex<Option<JoinHandle<()>>>,
}

fn open_log_file(path: &Path) -> std::io::Result<File> {
  let mut options = OpenOptions::new();
  options.create(true).append(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
  }
  options.open(path)
}

fn create_dir(dir: &Path) -> std::io::Result<()> {
  let mut builder = std::fs::DirBuilder::new();
  builder.recursive(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
  }
  builder.create(dir)
}

impl UsageLog {
  pub fn start(dir: PathBuf) -> anyhow::Result<Self> {
    create_dir(&dir).with_context(|| format!("Failed to create usage log directory {}", dir.display()))?;
    trim_unfinished_line(&dir)
      .with_context(|| format!("Failed to check the newest usage log in {}", dir.display()))?;
    let (tx, rx) = mpsc::channel::<Message>();
    let writer = std::thread::Builder::new()
      .name("usage-log".into())
      .spawn(move || {
        let mut current: Option<(String, File)> = None;
        let mut dirty = false;
        let mut last_sync = Instant::now();
        loop {
          let message = rx.recv_timeout(Duration::from_secs(1));
          let stop = matches!(message, Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected));
          if let Ok(Message::Record(record)) = message {
            let date = format_date(record.unix_ms);
            if current.as_ref().is_none_or(|(d, _)| *d != date) {
              if let Some((_, old)) = current.take() {
                let _ = old.sync_data();
              }
              let path = dir.join(format!("{date}.jsonl"));
              match open_log_file(&path) {
                Ok(file) => current = Some((date, file)),
                Err(err) => log::error!("Failed to open usage log {}: {err}", path.display()),
              }
            }
            if let Some((_, file)) = current.as_mut() {
              let mut line = serde_json::to_vec(&record).expect("records always serialize");
              line.push(b'\n');
              match file.write_all(&line) {
                Ok(()) => dirty = true,
                Err(err) => log::error!("Failed to write usage log: {err}"),
              }
            }
          }
          if dirty && (stop || last_sync.elapsed() >= Duration::from_secs(1)) {
            if let Some((_, file)) = current.as_ref() {
              let _ = file.sync_data();
            }
            dirty = false;
            last_sync = Instant::now();
          }
          if stop {
            break;
          }
        }
      })
      .context("Failed to start usage log writer")?;
    Ok(Self {
      tx,
      writer: Mutex::new(Some(writer)),
    })
  }

  pub fn write(&self, record: Record) {
    let _ = self.tx.send(Message::Record(Box::new(record)));
  }

  /// Write out queued records, flush to disk and stop the writer.
  pub fn shutdown(&self) {
    let _ = self.tx.send(Message::Shutdown);
    if let Some(writer) = self.writer.lock().unwrap().take() {
      let _ = writer.join();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn formats_dates() {
    assert_eq!(format_timestamp(0), "1970-01-01T00:00:00.000Z");
    // 2026-11-29T14:03:11.123Z
    assert_eq!(format_timestamp(1_795_960_991_123), "2026-11-29T14:03:11.123Z");
    // Leap day and year ends.
    assert_eq!(format_date(951_782_400_000), "2000-02-29");
    assert_eq!(format_date(1_798_761_599_999), "2026-12-31");
    assert_eq!(format_date(1_798_761_600_000), "2027-01-01");
  }

  #[test]
  fn recognizes_log_file_names() {
    assert!(is_log_file_name("2026-11-29.jsonl"));
    assert!(!is_log_file_name("2026-11-29.jsonl.bak"));
    assert!(!is_log_file_name("notes.jsonl"));
    assert!(!is_log_file_name("2026_11_29.jsonl"));
  }

  fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lmk-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
  }

  #[test]
  fn trims_only_the_unfinished_line_of_the_newest_file() {
    let dir = temp_dir("trim");
    std::fs::write(dir.join("2026-11-27.jsonl"), "{\"a\":1}\n{\"b\":").unwrap();
    std::fs::write(dir.join("2026-11-28.jsonl"), "{\"a\":1}\n{\"b\":2}\n{\"c\":\0\0\0").unwrap();
    assert_eq!(trim_unfinished_line(&dir).unwrap(), 8);
    assert_eq!(
      std::fs::read_to_string(dir.join("2026-11-28.jsonl")).unwrap(),
      "{\"a\":1}\n{\"b\":2}\n"
    );
    // Older files are left alone, and a clean file is not touched.
    assert_eq!(std::fs::read_to_string(dir.join("2026-11-27.jsonl")).unwrap(), "{\"a\":1}\n{\"b\":");
    assert_eq!(trim_unfinished_line(&dir).unwrap(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn trims_a_file_with_no_complete_line() {
    let dir = temp_dir("trim-all");
    std::fs::write(dir.join("2026-11-28.jsonl"), "{\"partial\":").unwrap();
    assert_eq!(trim_unfinished_line(&dir).unwrap(), 11);
    assert_eq!(std::fs::read(dir.join("2026-11-28.jsonl")).unwrap().len(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn trims_across_read_chunks() {
    let dir = temp_dir("trim-long");
    let tail = "x".repeat(200_000);
    std::fs::write(dir.join("2026-11-28.jsonl"), format!("{{}}\n{tail}")).unwrap();
    assert_eq!(trim_unfinished_line(&dir).unwrap(), 200_000);
    assert_eq!(std::fs::read_to_string(dir.join("2026-11-28.jsonl")).unwrap(), "{}\n");
    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn writes_one_line_per_record() {
    let dir = temp_dir("write");
    let log = UsageLog::start(dir.clone()).unwrap();
    for i in 0..3 {
      let mut r = Record::new(
        format!("user{i}"),
        "openai",
        "POST".into(),
        "/v1/chat/completions".into(),
        200,
        Outcome::Ok,
        Instant::now(),
      );
      r.total_tokens = Some(i);
      log.write(r);
    }
    log.shutdown();
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).collect();
    assert_eq!(files.len(), 1);
    let text = std::fs::read_to_string(files[0].path()).unwrap();
    let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2]["user"], "user2");
    assert_eq!(lines[2]["outcome"], "ok");
    assert_eq!(lines[2]["total_tokens"], 2);
    assert!(lines[0]["model"].is_null());
    std::fs::remove_dir_all(&dir).unwrap();
  }
}
