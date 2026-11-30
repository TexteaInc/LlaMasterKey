use std::path::PathBuf;

use strum::{Display, EnumIter, IntoEnumIterator};

fn get_env(key: &str) -> Option<String> {
  match std::env::var(key) {
    Ok(env) => Some(env),
    Err(err) => match err {
      std::env::VarError::NotPresent => None,
      std::env::VarError::NotUnicode(err) => {
        panic!("Os env `{key}`={err:?} is not a valid unicode")
      },
    },
  }
}

/// The cloud APIs LlaMaKey can relay to.
#[derive(PartialEq, Eq, PartialOrd, Ord, EnumIter, Display, Clone, Copy, Debug)]
pub enum ModelEndpoint {
  OpenAI,
  Cohere,
  Anyscale,
  HuggingFace,
  Perplexity,
}

fn masked_string(input: &str) -> String {
  let len = input.chars().count();
  if len == 0 {
    return String::new();
  }
  if len <= 9 {
    let half = ((len as f64) / 2.0).ceil() as usize;
    format!(
      "{}{}",
      input.chars().take(half).collect::<String>(),
      "*".repeat(len - half)
    )
  } else {
    let start: String = input.chars().take(4).collect();
    let end: String = input.chars().skip(len - 4).collect();
    format!("{start}*****{end}")
  }
}

impl ModelEndpoint {
  /// The first path segment that routes to this API, e.g. `/openai/...`.
  pub fn route(&self) -> &'static str {
    match self {
      Self::OpenAI => "openai",
      Self::Cohere => "cohere",
      Self::Anyscale => "anyscale",
      Self::HuggingFace => "huggingface",
      Self::Perplexity => "perplexity",
    }
  }

  pub fn from_route(route: &str) -> Option<Self> {
    Self::iter().find(|e| e.route() == route)
  }

  pub fn default_base_url(&self) -> &'static str {
    match self {
      Self::OpenAI => "https://api.openai.com/v1",
      Self::Cohere => "https://api.cohere.ai",
      Self::Anyscale => "https://api.endpoints.anyscale.com/v1",
      Self::HuggingFace => "https://api-inference.huggingface.co",
      Self::Perplexity => "https://api.perplexity.ai",
    }
  }

  /// Env var holding the actual API key on the server.
  fn key_env(&self) -> &'static str {
    match self {
      Self::OpenAI => "OPENAI_API_KEY",
      Self::Cohere => "CO_API_KEY",
      Self::Anyscale => "ANYSCALE_API_KEY",
      Self::HuggingFace => "HF_TOKEN",
      Self::Perplexity => "PERPLEXITY_API_KEY",
    }
  }

  /// Optional env var that overrides the upstream base URL (for testing or
  /// for routing through another gateway).
  fn base_url_env(&self) -> &'static str {
    match self {
      Self::OpenAI => "LMK_OPENAI_BASE_URL",
      Self::Cohere => "LMK_COHERE_BASE_URL",
      Self::Anyscale => "LMK_ANYSCALE_BASE_URL",
      Self::HuggingFace => "LMK_HUGGINGFACE_BASE_URL",
      Self::Perplexity => "LMK_PERPLEXITY_BASE_URL",
    }
  }

  /// Env vars the client SDK reads: (base URL var, key var).
  fn client_env(&self) -> (&'static str, &'static str) {
    match self {
      Self::OpenAI => ("OPENAI_BASE_URL", "OPENAI_API_KEY"),
      Self::Cohere => ("CO_API_URL", "CO_API_KEY"),
      Self::Anyscale => ("ANYSCALE_BASE_URL", "ANYSCALE_API_KEY"),
      Self::HuggingFace => ("HF_INFERENCE_ENDPOINT", "HF_TOKEN"),
      Self::Perplexity => ("PERPLEXITY_BASE_URL", "PERPLEXITY_API_KEY"),
    }
  }

  /// Whether streaming Chat Completions requests to this API get
  /// `stream_options.include_usage` added so tokens can be counted. Only
  /// OpenAI is known to accept it; the others report usage on their own or
  /// not at all.
  pub fn injects_stream_usage(&self) -> bool {
    matches!(self, Self::OpenAI)
  }
}

/// An upstream API the server has a key for.
#[derive(Debug, Clone)]
pub struct Upstream {
  pub endpoint: ModelEndpoint,
  pub base_url: String,
  pub api_key: String,
}

#[derive(Debug)]
pub struct Config {
  pub address: String,
  pub base_url: String,
  pub users_file: PathBuf,
  pub usage_dir: PathBuf,
  pub upstreams: Vec<Upstream>,
}

pub const CLIENT_KEY_PLACEHOLDER: &str = "<your-llamakey-key>";

impl Config {
  pub fn from_env() -> Self {
    let address = get_env("LLAMA_PASS_ADDRESS").unwrap_or_else(|| "127.0.0.1:8000".to_string());
    let upstreams = ModelEndpoint::iter()
      .filter_map(|endpoint| {
        let api_key = get_env(endpoint.key_env())?;
        let base_url = get_env(endpoint.base_url_env())
          .unwrap_or_else(|| endpoint.default_base_url().to_string());
        Some(Upstream {
          endpoint,
          base_url,
          api_key,
        })
      })
      .collect();
    Self {
      base_url: get_env("BASE_URL").unwrap_or_else(|| format!("http://{address}")),
      address,
      users_file: get_env("LMK_USERS_FILE")
        .unwrap_or_else(|| "./llamakey_users.toml".to_string())
        .into(),
      usage_dir: get_env("LMK_USAGE_DIR")
        .unwrap_or_else(|| "./usage".to_string())
        .into(),
      upstreams,
    }
  }

  pub fn upstream(&self, endpoint: ModelEndpoint) -> Option<&Upstream> {
    self.upstreams.iter().find(|u| u.endpoint == endpoint)
  }

  pub fn masked_credentials(&self, endpoint: ModelEndpoint) -> String {
    self
      .upstream(endpoint)
      .map(|u| masked_string(&u.api_key))
      .unwrap_or_default()
  }

  /// Generate a bash compatible environment exports.
  pub fn user_env_file(&self) -> String {
    let mut str = String::new();
    for (key, value) in self.user_env() {
      str.push_str(&format!("export {key}=\"{value}\"\n"))
    }
    str
  }

  /// Get a list of env vars for user
  pub fn user_env(&self) -> Vec<(String, String)> {
    let mut user_env = Vec::new();
    for upstream in &self.upstreams {
      let (url_var, key_var) = upstream.endpoint.client_env();
      user_env.push((
        url_var.into(),
        format!("{}/{}", self.base_url, upstream.endpoint.route()),
      ));
      user_env.push((key_var.into(), CLIENT_KEY_PLACEHOLDER.into()));
    }
    user_env
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn masks_long_keys() {
    assert_eq!(masked_string("sk-1234567890abcd"), "sk-1*****abcd");
    assert_eq!(masked_string("abc"), "ab*");
  }

  #[test]
  fn routes_round_trip() {
    for e in ModelEndpoint::iter() {
      assert_eq!(ModelEndpoint::from_route(e.route()), Some(e));
    }
    assert_eq!(ModelEndpoint::from_route("vectara"), None);
  }
}
