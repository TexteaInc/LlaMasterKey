use std::{collections::HashMap, str::FromStr, sync::Arc, time::Instant};

use anyhow::Context;
use axum::{
  body::Body,
  extract::{Path, Query, State},
  http::{
    header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, RETRY_AFTER},
    uri::Scheme,
    HeaderMap, HeaderValue, Method,
  },
  response::{IntoResponse, Response},
  routing, Json, Router,
};
use config::{ModelEndpoint, Upstream};
use hyper::{body::Incoming, Request, StatusCode, Uri};
use metering::{MeteredStream, Report, ScanMode, Scanner};
use serde_json::json;
use state::{HyperClient, Server, ServerState};
use tokio::net::TcpListener;
use tower_http::{
  compression::{
    predicate::{DefaultPredicate, NotForContentType, Predicate},
    CompressionLayer,
  },
  limit::RequestBodyLimitLayer,
};
use usage_log::{Outcome, Record};
use users::User;

mod config;
mod limits;
mod metering;
mod state;
mod usage_log;
mod users;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  // ignore errors when loading dotenv
  let _ = dotenvy::dotenv();

  if std::env::var("LMK_LOG").is_err() {
    std::env::set_var("LMK_LOG", "info");
  }
  pretty_env_logger::init_custom_env("LMK_LOG");

  log::info!("llamakey v{}", VERSION);

  let state = Arc::new(Server::new().context("Failed to init server state")?);
  state.users.clone().watch(state.limiter.clone());

  tokio::spawn({
    let state = state.clone();
    async move {
      shutdown_signal().await;
      log::info!("Shutting down; flushing the usage log");
      state.usage_log.shutdown();
      std::process::exit(0);
    }
  });

  // Compressing a stream makes gzip hold bytes back, so streamed tokens
  // would arrive in one lump at the end. Only compress whole bodies.
  let compress_when = DefaultPredicate::new()
    .and(NotForContentType::const_new("text/event-stream"))
    .and(NotForContentType::const_new("application/x-ndjson"))
    .and(NotForContentType::const_new("application/stream+json"));

  let service = Router::new()
    .route("/lmk/env", routing::get(lmk_env))
    .route("/:llm/*path", routing::any(proxy))
    .layer(CompressionLayer::new().compress_when(compress_when))
    .layer(RequestBodyLimitLayer::new(512 * 1024 * 1024))
    .with_state(state.clone())
    .into_make_service();

  log::info!("Serve server at: {}", state.config.address);
  axum::serve(
    TcpListener::bind(&state.config.address)
      .await
      .with_context(|| format!("Failed to serve server at {}", state.config.address))?,
    service,
  )
  .await
  .context("Failed to start server")?;

  Ok(())
}

async fn shutdown_signal() {
  let ctrl_c = async {
    let _ = tokio::signal::ctrl_c().await;
  };
  #[cfg(unix)]
  let terminate = async {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
      Ok(mut signal) => {
        signal.recv().await;
      },
      Err(_) => std::future::pending::<()>().await,
    }
  };
  #[cfg(not(unix))]
  let terminate = std::future::pending::<()>();
  tokio::select! {
    _ = ctrl_c => {},
    _ = terminate => {},
  }
}

#[derive(Default)]
pub enum EnvFormat {
  Json,
  #[default]
  Dotenv,
}

impl EnvFormat {
  pub fn parse(value: &str) -> EnvFormat {
    match value {
      "json" => Self::Json,
      "dotenv" => Self::Dotenv,
      _ => Self::Json,
    }
  }
}

pub async fn lmk_env(
  State(state): ServerState,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let format = query
    .get("format")
    .map(|v| EnvFormat::parse(v))
    .unwrap_or_default();
  match format {
    EnvFormat::Json => {
      let envs: HashMap<_, _> = state.config.user_env().into_iter().collect();
      (StatusCode::OK, Json(envs)).into_response()
    },
    EnvFormat::Dotenv => (StatusCode::OK, state.config.user_env_file()).into_response(),
  }
}

/// An error in the shape the OpenAI SDK expects.
fn error_response(status: StatusCode, code: &str, message: String) -> Response {
  (
    status,
    Json(json!({ "error": { "message": message, "type": code, "code": code } })),
  )
    .into_response()
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
  let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
  let (scheme, token) = value.split_once(' ')?;
  let token = token.trim();
  (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// What to put in a usage record about the request.
#[derive(Clone)]
struct RequestInfo {
  user: Arc<User>,
  endpoint: ModelEndpoint,
  method: String,
  path: String,
  started: Instant,
}

impl RequestInfo {
  fn record(&self, status: u16, outcome: Outcome) -> Record {
    Record::new(
      self.user.name.clone(),
      self.endpoint.route(),
      self.method.clone(),
      self.path.clone(),
      status,
      outcome,
      self.started,
    )
  }
}

pub async fn proxy(
  State(state): ServerState,
  Path((route, _path)): Path<(String, String)>,
  request: Request<Body>,
) -> Response {
  let started = Instant::now();
  let Some(endpoint) = ModelEndpoint::from_route(&route) else {
    return error_response(
      StatusCode::NOT_FOUND,
      "not_found",
      format!("LlaMaKey does not relay to `{route}`"),
    );
  };
  let Some(upstream) = state.config.upstream(endpoint).cloned() else {
    return error_response(
      StatusCode::SERVICE_UNAVAILABLE,
      "service_unavailable",
      format!("The LlaMaKey server has no API key configured for {endpoint}"),
    );
  };
  let Some(user) =
    bearer_token(request.headers()).and_then(|key| state.users.current().find_by_key(key))
  else {
    return error_response(
      StatusCode::UNAUTHORIZED,
      "invalid_api_key",
      "Missing or unknown LlaMaKey key. Set your API key env var to the key your admin gave you."
        .into(),
    );
  };

  let prefix = format!("/{route}");
  let path = request.uri().path();
  let info = RequestInfo {
    user,
    endpoint,
    method: request.method().to_string(),
    path: path.strip_prefix(&prefix).unwrap_or(path).to_string(),
    started,
  };

  if let Err(rejection) = state.limiter.admit(&info.user) {
    state
      .usage_log
      .write(info.record(StatusCode::TOO_MANY_REQUESTS.as_u16(), Outcome::RateLimited));
    let mut response = error_response(
      StatusCode::TOO_MANY_REQUESTS,
      "rate_limit_exceeded",
      format!(
        "LlaMaKey limit reached for user `{}`: {}. Try again in {}s.",
        info.user.name, rejection.limit, rejection.retry_after_secs
      ),
    );
    response
      .headers_mut()
      .insert(RETRY_AFTER, HeaderValue::from(rejection.retry_after_secs));
    return response;
  }

  // OpenAI reports usage for a streamed chat completion only when asked.
  let mut request = request;
  let mut added_stream_usage = false;
  if endpoint.injects_stream_usage()
    && request.method() == Method::POST
    && info.path.ends_with("/chat/completions")
  {
    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
      Ok(bytes) => bytes,
      Err(err) => {
        return error_response(
          StatusCode::BAD_REQUEST,
          "invalid_request_error",
          format!("Failed to read the request body: {err}"),
        )
      },
    };
    let (bytes, added) = metering::add_stream_usage(bytes);
    added_stream_usage = added;
    request = Request::from_parts(parts, Body::from(bytes));
  }

  let response = match forward(&state.hyper_client, request, &upstream, &prefix).await {
    Ok(response) => response,
    Err(err) => {
      log::error!("Request to {endpoint} failed: {err}");
      state
        .usage_log
        .write(info.record(StatusCode::BAD_GATEWAY.as_u16(), Outcome::UpstreamError));
      return error_response(
        StatusCode::BAD_GATEWAY,
        "bad_gateway",
        format!("LlaMaKey could not reach {endpoint}: {err}"),
      );
    },
  };

  let (mut parts, incoming) = response.into_parts();
  let content_type = parts.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
  let mode = ScanMode::for_response(content_type, added_stream_usage);
  if mode == ScanMode::SseDropUsage {
    // The body will be shorter than upstream said.
    parts.headers.remove(CONTENT_LENGTH);
  }
  let status = parts.status.as_u16();

  let on_done = Box::new(move |report: Report| {
    let outcome = if report.completed {
      Outcome::Ok
    } else {
      Outcome::Aborted
    };
    let mut record = info.record(status, outcome);
    if let Some(tokens) = report.tokens {
      if let Some(total) = tokens.total {
        state.limiter.record_tokens(&info.user, total);
      }
      record.input_tokens = tokens.input;
      record.output_tokens = tokens.output;
      record.total_tokens = tokens.total;
    }
    record.model = report.model;
    state.usage_log.write(record);
  });
  let stream = MeteredStream::new(
    Body::new(incoming).into_data_stream(),
    Scanner::new(mode),
    on_done,
  );
  Response::from_parts(parts, Body::from_stream(stream))
}

/// Send the request to the upstream API with the real key, keeping its body.
async fn forward(
  client: &HyperClient,
  mut request: Request<Body>,
  upstream: &Upstream,
  prefix: &str,
) -> Result<hyper::Response<Incoming>, String> {
  let base = Uri::from_str(&upstream.base_url)
    .map_err(|err| format!("invalid base URL `{}`: {err}", upstream.base_url))?;
  let authority = base
    .authority()
    .cloned()
    .ok_or_else(|| format!("base URL `{}` has no host", upstream.base_url))?;
  let path_and_query = request
    .uri()
    .path_and_query()
    .map(|p| p.as_str())
    .unwrap_or("/");
  let rest = path_and_query.strip_prefix(prefix).unwrap_or(path_and_query);
  let uri = Uri::builder()
    .scheme(base.scheme().cloned().unwrap_or(Scheme::HTTPS))
    .authority(authority.clone())
    .path_and_query(format!("{}{rest}", base.path().trim_end_matches('/')))
    .build()
    .map_err(|err| format!("failed to build upstream URL: {err}"))?;
  *request.uri_mut() = uri;

  let headers = request.headers_mut();
  headers.insert(
    HOST,
    HeaderValue::from_str(authority.as_str()).map_err(|err| err.to_string())?,
  );
  headers.insert(
    AUTHORIZATION,
    HeaderValue::from_str(&format!("Bearer {}", upstream.api_key))
      .map_err(|_| "the configured API key is not a valid header value".to_string())?,
  );
  headers.remove(CONTENT_LENGTH);
  // Get the response uncompressed so its usage can be read. LlaMaKey
  // compresses what it sends to the client.
  headers.remove(ACCEPT_ENCODING);

  client.request(request).await.map_err(|err| format!("{err:?}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_bearer_tokens() {
    let mut headers = HeaderMap::new();
    assert_eq!(bearer_token(&headers), None);
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
    assert_eq!(bearer_token(&headers), Some("abc"));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer  abc "));
    assert_eq!(bearer_token(&headers), Some("abc"));
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Basic abc"));
    assert_eq!(bearer_token(&headers), None);
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer "));
    assert_eq!(bearer_token(&headers), None);
  }
}
