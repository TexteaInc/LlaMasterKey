//! Token counting from upstream responses, without changing what the client
//! receives (with one exception, below).
//!
//! Providers put usage in a few places, and one search finds them all:
//! - OpenAI-style Chat Completions: `usage.prompt_tokens` / `completion_tokens`
//! - OpenAI Responses: `usage.input_tokens` / `output_tokens`, nested under
//!   `response` in the `response.completed` stream event
//! - Cohere: `meta.billed_units` (v1) or `usage.billed_units` (v2)
//!
//! OpenAI only reports usage for a streaming Chat Completions request when the
//! request sets `stream_options.include_usage`. When the client didn't ask for
//! it, LlaMaKey adds it to the request and then removes the extra usage-only
//! chunk from the stream, so the client sees what it would have seen without
//! LlaMaKey.

use std::{
  pin::Pin,
  task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
  pub input: Option<u64>,
  pub output: Option<u64>,
  pub total: Option<u64>,
}

fn first_u64(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
  keys.iter().find_map(|k| obj.get(*k).and_then(Value::as_u64))
}

fn tokens_from_usage(value: &Value) -> Option<Tokens> {
  let obj = value.as_object()?;
  // Cohere reports both `billed_units` and raw `tokens`; billed is what costs.
  if let Some(billed) = obj.get("billed_units").and_then(tokens_from_usage) {
    return Some(billed);
  }
  let input = first_u64(obj, &["input_tokens", "prompt_tokens"]);
  let output = first_u64(obj, &["output_tokens", "completion_tokens"]);
  let total = first_u64(obj, &["total_tokens"]);
  if input.is_none() && output.is_none() && total.is_none() {
    return None;
  }
  let total = total.or_else(|| Some(input.unwrap_or(0) + output.unwrap_or(0)));
  Some(Tokens {
    input,
    output,
    total,
  })
}

/// Find token usage in a response body or one streamed event. Searches
/// nested objects a few levels deep, skipping arrays (which can be huge,
/// e.g. embeddings).
pub fn find_usage(value: &Value) -> Option<Tokens> {
  fn search(value: &Value, depth: usize) -> Option<Tokens> {
    let obj = value.as_object()?;
    for key in ["usage", "meta"] {
      if let Some(tokens) = obj.get(key).and_then(tokens_from_usage) {
        return Some(tokens);
      }
    }
    if depth == 0 {
      return None;
    }
    obj
      .iter()
      .filter(|(k, v)| v.is_object() && *k != "usage" && *k != "meta")
      .find_map(|(_, v)| search(v, depth - 1))
  }
  search(value, 3)
}

/// The model name a response reports, at the top level or under `response`.
pub fn find_model(value: &Value) -> Option<String> {
  let obj = value.as_object()?;
  obj
    .get("model")
    .or_else(|| obj.get("response").and_then(|r| r.get("model")))
    .and_then(Value::as_str)
    .filter(|m| !m.is_empty())
    .map(str::to_string)
}

/// Ask for usage in a streaming Chat Completions request by setting
/// `stream_options.include_usage`. Returns the body to send and whether
/// LlaMaKey changed it. Non-streaming requests, requests that already ask for
/// usage, and anything that isn't a JSON object are returned unchanged.
pub fn add_stream_usage(body: Bytes) -> (Bytes, bool) {
  let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(&body) else {
    return (body, false);
  };
  if obj.get("stream") != Some(&Value::Bool(true)) {
    return (body, false);
  }
  match obj.get("stream_options") {
    // Common case: insert the field right after the opening brace and leave
    // every other byte of the request as the client sent it.
    None => {
      let Some(brace) = body.iter().position(|b| !b.is_ascii_whitespace()) else {
        return (body, false);
      };
      if body[brace] != b'{' {
        return (body, false);
      }
      let mut out = BytesMut::with_capacity(body.len() + 40);
      out.extend_from_slice(&body[..=brace]);
      out.extend_from_slice(br#""stream_options":{"include_usage":true},"#);
      out.extend_from_slice(&body[brace + 1..]);
      (out.freeze(), true)
    },
    // The client asked for usage itself; pass the stream through as is.
    Some(Value::Object(options)) if options.get("include_usage") == Some(&Value::Bool(true)) => {
      (body, false)
    },
    // `stream_options` is there without usage, or is null: set it and
    // re-serialize, keeping the key order.
    Some(Value::Object(_)) | Some(Value::Null) => {
      let options = obj
        .entry("stream_options")
        .or_insert_with(|| Value::Object(Map::new()));
      if options.is_null() {
        *options = Value::Object(Map::new());
      }
      if let Some(options) = options.as_object_mut() {
        options.insert("include_usage".into(), Value::Bool(true));
      }
      match serde_json::to_vec(&obj) {
        Ok(new_body) => (new_body.into(), true),
        Err(_) => (body, false),
      }
    },
    // Something unexpected: leave it for the upstream API to reject.
    Some(_) => (body, false),
  }
}

/// Bodies larger than this are passed through without counting tokens.
const MAX_JSON_BODY: usize = 32 * 1024 * 1024;
/// Stream lines or events larger than this are passed through uncounted.
const MAX_STREAM_PIECE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
  /// Not something we can read usage from (audio, images, ...).
  None,
  /// A whole JSON body.
  Json,
  /// A stream of lines: SSE (`data: {...}`) or newline-delimited JSON.
  Lines,
  /// SSE where LlaMaKey added `include_usage`: drop the usage-only event.
  SseDropUsage,
}

impl ScanMode {
  pub fn for_response(content_type: Option<&str>, added_stream_usage: bool) -> Self {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.starts_with("text/event-stream") {
      if added_stream_usage {
        Self::SseDropUsage
      } else {
        Self::Lines
      }
    } else if ct.contains("ndjson") || ct.contains("stream+json") || ct.contains("jsonl") {
      Self::Lines
    } else if ct.starts_with("application/json") || ct.contains("+json") {
      Self::Json
    } else {
      Self::None
    }
  }
}

pub struct Scanner {
  mode: ScanMode,
  pending: BytesMut,
  /// A line or event grew past the size cap; skip until the next boundary.
  skipping: bool,
  pub tokens: Option<Tokens>,
  pub model: Option<String>,
}

fn sse_data(event: &[u8]) -> Vec<u8> {
  let mut data = Vec::new();
  for line in event.split(|b| *b == b'\n') {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if let Some(rest) = line.strip_prefix(b"data:") {
      if !data.is_empty() {
        data.push(b'\n');
      }
      data.extend_from_slice(rest.strip_prefix(b" ").unwrap_or(rest));
    }
  }
  data
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
  haystack.windows(needle.len()).any(|w| w == needle)
}

/// End of the first SSE event in `buf` (after its blank line), if complete.
fn sse_event_end(buf: &[u8]) -> Option<usize> {
  let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
  let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
  match (lf, crlf) {
    (Some(a), Some(b)) => Some(a.min(b)),
    (a, b) => a.or(b),
  }
}

impl Scanner {
  pub fn new(mode: ScanMode) -> Self {
    Self {
      mode,
      pending: BytesMut::new(),
      skipping: false,
      tokens: None,
      model: None,
    }
  }

  fn note_json(&mut self, json: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(json).ok()?;
    if let Some(tokens) = find_usage(&value) {
      // Some APIs repeat a running total in every chunk; the last one wins.
      self.tokens = Some(tokens);
    }
    if self.model.is_none() {
      self.model = find_model(&value);
    }
    Some(value)
  }

  fn note_line(&mut self, line: &[u8]) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_prefix(b"data:").unwrap_or(line);
    // Parse only lines that can matter, not every streamed token.
    let wanted = contains(line, b"\"usage\"")
      || contains(line, b"\"billed_units\"")
      || (self.model.is_none() && contains(line, b"\"model\""));
    if wanted {
      self.note_json(line);
    }
  }

  /// Whether the event should be removed: it carries usage and no choices.
  fn note_event(&mut self, event: &[u8]) -> bool {
    let data = sse_data(event);
    if !contains(&data, b"\"usage\"") && (self.model.is_some() || !contains(&data, b"\"model\"")) {
      return false;
    }
    let Some(value) = self.note_json(&data) else {
      return false;
    };
    let usage_only = value
      .get("choices")
      .and_then(Value::as_array)
      .is_some_and(|c| c.is_empty())
      && value.get("usage").is_some_and(Value::is_object);
    usage_only
  }

  /// Take in a chunk from upstream; return what to send to the client now.
  pub fn feed(&mut self, chunk: Bytes) -> Bytes {
    match self.mode {
      ScanMode::None => chunk,
      ScanMode::Json => {
        if !self.skipping {
          if self.pending.len() + chunk.len() > MAX_JSON_BODY {
            self.skipping = true;
            self.pending = BytesMut::new();
          } else {
            self.pending.extend_from_slice(&chunk);
          }
        }
        chunk
      },
      ScanMode::Lines => {
        let mut rest = &chunk[..];
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
          if self.skipping {
            self.skipping = false;
          } else {
            self.pending.extend_from_slice(&rest[..nl]);
            let line = self.pending.split();
            self.note_line(&line);
          }
          rest = &rest[nl + 1..];
        }
        if !self.skipping {
          if self.pending.len() + rest.len() > MAX_STREAM_PIECE {
            self.skipping = true;
            self.pending = BytesMut::new();
          } else {
            self.pending.extend_from_slice(rest);
          }
        }
        chunk
      },
      ScanMode::SseDropUsage => {
        self.pending.extend_from_slice(&chunk);
        let mut out = BytesMut::new();
        while let Some(end) = sse_event_end(&self.pending) {
          let event = self.pending.split_to(end);
          if !self.note_event(&event) {
            out.extend_from_slice(&event);
          }
        }
        if self.pending.len() > MAX_STREAM_PIECE {
          // No event boundary in sight: stop filtering, just pass bytes on.
          out.extend_from_slice(&self.pending.split());
          self.mode = ScanMode::Lines;
          self.skipping = true;
        }
        out.freeze()
      },
    }
  }

  /// The upstream body ended; return any bytes still held back.
  pub fn finish(&mut self) -> Bytes {
    let pending = self.pending.split();
    match self.mode {
      ScanMode::None => Bytes::new(),
      ScanMode::Json => {
        if !self.skipping {
          self.note_json(&pending);
        }
        Bytes::new()
      },
      ScanMode::Lines => {
        if !self.skipping && !pending.is_empty() {
          self.note_line(&pending);
        }
        Bytes::new()
      },
      ScanMode::SseDropUsage => {
        if pending.is_empty() || self.note_event(&pending) {
          Bytes::new()
        } else {
          pending.freeze()
        }
      },
    }
  }
}

/// What a metered response body reports when it's dropped.
pub struct Report {
  pub tokens: Option<Tokens>,
  pub model: Option<String>,
  /// The upstream body was read to the end (not cut off by the client
  /// disconnecting or an upstream error).
  pub completed: bool,
}

/// Wraps a response body stream, counting tokens as bytes pass through. The
/// report callback runs exactly once, when the body is dropped.
pub struct MeteredStream<S> {
  inner: S,
  scanner: Scanner,
  ended: bool,
  on_done: Option<Box<dyn FnOnce(Report) + Send>>,
}

impl<S> MeteredStream<S> {
  pub fn new(inner: S, scanner: Scanner, on_done: Box<dyn FnOnce(Report) + Send>) -> Self {
    Self {
      inner,
      scanner,
      ended: false,
      on_done: Some(on_done),
    }
  }
}

impl<S, E> Stream for MeteredStream<S>
where
  S: Stream<Item = Result<Bytes, E>> + Unpin,
{
  type Item = Result<Bytes, E>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    let this = &mut *self;
    if this.ended {
      return Poll::Ready(None);
    }
    loop {
      match Pin::new(&mut this.inner).poll_next(cx) {
        Poll::Ready(Some(Ok(chunk))) => {
          let out = this.scanner.feed(chunk);
          if !out.is_empty() {
            return Poll::Ready(Some(Ok(out)));
          }
        },
        Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
        Poll::Ready(None) => {
          this.ended = true;
          let out = this.scanner.finish();
          return Poll::Ready(if out.is_empty() { None } else { Some(Ok(out)) });
        },
        Poll::Pending => return Poll::Pending,
      }
    }
  }
}

impl<S> Drop for MeteredStream<S> {
  fn drop(&mut self) {
    if let Some(on_done) = self.on_done.take() {
      if !self.ended {
        // Cut off early: count whatever usage already went by.
        let _ = self.scanner.finish();
      }
      on_done(Report {
        tokens: self.scanner.tokens,
        model: self.scanner.model.take(),
        completed: self.ended,
      });
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn scan(mode: ScanMode, chunks: &[&str]) -> (String, Scanner) {
    let mut s = Scanner::new(mode);
    let mut out = Vec::new();
    for c in chunks {
      out.extend_from_slice(&s.feed(Bytes::copy_from_slice(c.as_bytes())));
    }
    out.extend_from_slice(&s.finish());
    (String::from_utf8(out).unwrap(), s)
  }

  fn tokens(input: u64, output: u64, total: u64) -> Option<Tokens> {
    Some(Tokens {
      input: Some(input),
      output: Some(output),
      total: Some(total),
    })
  }

  #[test]
  fn finds_usage_in_known_shapes() {
    let chat = json!({"model":"gpt-4o","usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}});
    assert_eq!(find_usage(&chat), tokens(10, 5, 15));
    assert_eq!(find_model(&chat).as_deref(), Some("gpt-4o"));

    let responses = json!({"type":"response.completed","response":{"model":"gpt-5","usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}});
    assert_eq!(find_usage(&responses), tokens(7, 3, 10));
    assert_eq!(find_model(&responses).as_deref(), Some("gpt-5"));

    let cohere_v1 = json!({"text":"hi","meta":{"billed_units":{"input_tokens":4,"output_tokens":6},"tokens":{"input_tokens":70,"output_tokens":6}}});
    assert_eq!(find_usage(&cohere_v1), tokens(4, 6, 10));

    let cohere_v1_stream_end = json!({"event_type":"stream-end","response":{"meta":{"billed_units":{"input_tokens":2,"output_tokens":3}}}});
    assert_eq!(find_usage(&cohere_v1_stream_end), tokens(2, 3, 5));

    let cohere_v2_end = json!({"type":"message-end","delta":{"usage":{"billed_units":{"input_tokens":8,"output_tokens":1},"tokens":{"input_tokens":90,"output_tokens":1}}}});
    assert_eq!(find_usage(&cohere_v2_end), tokens(8, 1, 9));

    let embed = json!({"data":[{"embedding":[0.1,0.2]}],"usage":{"prompt_tokens":3,"total_tokens":3}});
    assert_eq!(
      find_usage(&embed),
      Some(Tokens { input: Some(3), output: None, total: Some(3) })
    );

    let cohere_embed = json!({"meta":{"billed_units":{"input_tokens":12}}});
    assert_eq!(
      find_usage(&cohere_embed),
      Some(Tokens { input: Some(12), output: None, total: Some(12) })
    );

    assert_eq!(find_usage(&json!({"usage":null,"choices":[]})), None);
    assert_eq!(find_usage(&json!({"generated_text":"x"})), None);
    assert_eq!(find_usage(&json!([1, 2])), None);
  }

  #[test]
  fn adds_stream_usage_without_touching_other_bytes() {
    let body = "  {\"model\": \"gpt-4o\",  \"stream\": true, \"temperature\": 0.70, \"messages\": []}";
    let (out, added) = add_stream_usage(Bytes::from(body));
    assert!(added);
    assert_eq!(
      std::str::from_utf8(&out).unwrap(),
      "  {\"stream_options\":{\"include_usage\":true},\"model\": \"gpt-4o\",  \"stream\": true, \"temperature\": 0.70, \"messages\": []}"
    );
    let parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["stream_options"]["include_usage"], json!(true));
  }

  #[test]
  fn leaves_other_requests_alone() {
    for body in [
      r#"{"model":"gpt-4o","messages":[]}"#,
      r#"{"model":"gpt-4o","stream":false}"#,
      r#"{"stream":true,"stream_options":{"include_usage":true}}"#,
      r#"{"stream":true,"stream_options":"weird"}"#,
      "not json",
      "[1,2]",
    ] {
      let (out, added) = add_stream_usage(Bytes::from(body));
      assert!(!added, "{body}");
      assert_eq!(out, body.as_bytes(), "{body}");
    }
  }

  #[test]
  fn overrides_include_usage_false() {
    let (out, added) =
      add_stream_usage(Bytes::from(r#"{"model":"m","stream":true,"stream_options":{"include_usage":false}}"#));
    assert!(added);
    assert_eq!(
      std::str::from_utf8(&out).unwrap(),
      r#"{"model":"m","stream":true,"stream_options":{"include_usage":true}}"#
    );
  }

  const CHAT_STREAM: &[&str] = &[
    "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}],\"usage\":null}\n\n",
    "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{}, \"finish_reason\":\"stop\"}],\"usage\":null}\n\n",
    "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":2,\"total_tokens\":11}}\n\n",
    "data: [DONE]\n\n",
  ];

  #[test]
  fn drops_added_usage_chunk() {
    let (out, s) = scan(ScanMode::SseDropUsage, CHAT_STREAM);
    let expected = [CHAT_STREAM[0], CHAT_STREAM[1], CHAT_STREAM[3]].concat();
    assert_eq!(out, expected);
    assert_eq!(s.tokens, tokens(9, 2, 11));
    assert_eq!(s.model.as_deref(), Some("gpt-4o"));
  }

  #[test]
  fn drops_usage_chunk_split_across_reads() {
    let all = CHAT_STREAM.concat();
    let pieces: Vec<String> = all
      .as_bytes()
      .chunks(7)
      .map(|c| String::from_utf8(c.to_vec()).unwrap())
      .collect();
    let refs: Vec<&str> = pieces.iter().map(String::as_str).collect();
    let (out, s) = scan(ScanMode::SseDropUsage, &refs);
    assert_eq!(out, [CHAT_STREAM[0], CHAT_STREAM[1], CHAT_STREAM[3]].concat());
    assert_eq!(s.tokens, tokens(9, 2, 11));
  }

  #[test]
  fn keeps_usage_chunk_when_client_asked() {
    let (out, s) = scan(ScanMode::Lines, CHAT_STREAM);
    assert_eq!(out, CHAT_STREAM.concat());
    assert_eq!(s.tokens, tokens(9, 2, 11));
  }

  #[test]
  fn reads_responses_api_stream() {
    let stream = [
      "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5\",\"usage\":null}}\n\n",
      "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
      "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1,\"total_tokens\":6}}}\n\n",
    ];
    let (out, s) = scan(ScanMode::Lines, &stream);
    assert_eq!(out, stream.concat());
    assert_eq!(s.tokens, tokens(5, 1, 6));
    assert_eq!(s.model.as_deref(), Some("gpt-5"));
  }

  #[test]
  fn reads_cohere_ndjson_stream_without_trailing_newline() {
    let stream = [
      "{\"event_type\":\"text-generation\",\"text\":\"Hi\"}\n",
      "{\"event_type\":\"stream-end\",\"response\":{\"meta\":{\"billed_units\":{\"input_tokens\":3,\"output_tokens\":1}}}}",
    ];
    let (out, s) = scan(ScanMode::Lines, &stream);
    assert_eq!(out, stream.concat());
    assert_eq!(s.tokens, tokens(3, 1, 4));
  }

  #[test]
  fn reads_pretty_json_body() {
    let body = "{\n  \"model\": \"gpt-4o\",\n  \"usage\": {\n    \"prompt_tokens\": 1,\n    \"completion_tokens\": 2,\n    \"total_tokens\": 3\n  }\n}";
    let (out, s) = scan(ScanMode::Json, &[&body[..10], &body[10..]]);
    assert_eq!(out, body);
    assert_eq!(s.tokens, tokens(1, 2, 3));
  }

  #[test]
  fn picks_scan_mode_from_content_type() {
    assert_eq!(ScanMode::for_response(Some("application/json; charset=utf-8"), false), ScanMode::Json);
    assert_eq!(ScanMode::for_response(Some("text/event-stream"), false), ScanMode::Lines);
    assert_eq!(ScanMode::for_response(Some("text/event-stream; charset=utf-8"), true), ScanMode::SseDropUsage);
    assert_eq!(ScanMode::for_response(Some("application/stream+json"), false), ScanMode::Lines);
    assert_eq!(ScanMode::for_response(Some("audio/mpeg"), false), ScanMode::None);
    assert_eq!(ScanMode::for_response(None, false), ScanMode::None);
  }
}
