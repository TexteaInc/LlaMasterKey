use std::{fs::File, io::Write, process::exit, sync::Arc};

use crate::{
  config::{Config, ModelEndpoint, CLIENT_KEY_PLACEHOLDER},
  limits::Limiter,
  usage_log::UsageLog,
  users::{warn_if_exposed, UserStore, EXAMPLE_USERS_FILE},
};
use anyhow::{Context, Ok};
use axum::extract::State;
use comfy_table::{presets::UTF8_NO_BORDERS, Cell, ContentArrangement, Row, Table};
use hyper_rustls::HttpsConnector;
use hyper_util::{
  client::legacy::{connect::HttpConnector, Client},
  rt::TokioExecutor,
};
use indoc::formatdoc;
use strum::IntoEnumIterator;

pub type HyperClient = Client<HttpsConnector<HttpConnector>, axum::body::Body>;

pub type ServerState = State<Arc<Server>>;

pub struct Server {
  pub config: Arc<Config>,
  pub hyper_client: HyperClient,
  pub users: Arc<UserStore>,
  pub limiter: Arc<Limiter>,
  pub usage_log: UsageLog,
}

impl Server {
  pub fn new() -> anyhow::Result<Self> {
    let config = Config::from_env();

    if config.upstreams.is_empty() {
      log::error!(
        "No API keys for supported APIs are detected in your environment variables. Please check."
      );
      exit(1);
    }

    if !config.users_file.exists() {
      log::error!(
        "{}",
        formatdoc! {r#"
          Users file {path} not found. Create it with one entry per user, for example:

          {EXAMPLE_USERS_FILE}
          Or point LMK_USERS_FILE to another file."#,
          path = config.users_file.display(),
        }
      );
      exit(1);
    }
    let users = Arc::new(UserStore::load(&config.users_file)?);
    let current = users.current();
    warn_if_exposed(&config.users_file, &current);
    if current.len() == 0 {
      log::warn!(
        "{} has no users, so every request will be refused until you add one.",
        config.users_file.display()
      );
    }

    let usage_log = UsageLog::start(config.usage_dir.clone())?;

    let user_env_file = config.user_env_file();
    let local_config_path = "./llamakey_client.env";
    File::create(local_config_path)
      .with_context(|| format!("Failed to create {local_config_path}"))?
      .write_all(user_env_file.as_bytes())
      .with_context(|| format!("Failed to write envs to {local_config_path}"))?;

    let mut available_msg =
      "\n LlaMaKey server started. API endpoints availability below:\n".to_string();
    let mut table = Table::new();
    table
      .load_preset(UTF8_NO_BORDERS)
      .set_content_arrangement(ContentArrangement::Dynamic)
      .set_width(100)
      .set_header(vec![
        Cell::new("Name"),
        Cell::new("Base URL"),
        Cell::new("Credential"),
      ]);
    for endpoint in ModelEndpoint::iter() {
      if let Some(upstream) = config.upstream(endpoint) {
        table.add_row(Row::from([
          format!("✓ {endpoint}"),
          upstream
            .base_url
            .replace("http://", "")
            .replace("https://", ""),
          config.masked_credentials(endpoint),
        ]));
      } else {
        table.add_row(Row::from([
          format!("✗ {endpoint}"),
          "-".to_string(),
          "-".to_string(),
        ]));
      }
    }
    available_msg.push_str(&table.to_string());
    log::info!("{available_msg}");

    let mut users_msg = format!(
      "{} user(s) loaded from {} (reloaded automatically when it changes):",
      current.len(),
      config.users_file.display()
    );
    for user in current.iter() {
      let limits = if user.limits.is_empty() {
        "no limits".to_string()
      } else {
        user
          .limits
          .iter()
          .map(ToString::to_string)
          .collect::<Vec<_>>()
          .join(", ")
      };
      users_msg.push_str(&format!("\n  {}: {limits}", user.name));
    }
    log::info!("{users_msg}");
    log::info!("Usage is logged to {}", config.usage_dir.display());

    let message = formatdoc! { r#"

      On your client end, please run the following commands to set environment variables,
      replacing {CLIENT_KEY_PLACEHOLDER} with that user's key from the users file:

      {user_env_file}
      For your convenience, the commands above are dumped to `{local_config_path}`. You may copy it to your client and `source` it. For example:
      source {local_config_path} && python3 -c "import openai; openai.Completion.create(...)"

      Thank you for choosing LlaMaKey! 🦙🔑
      If you like it, please tell your friends and give us a star at http://llamakey.ai/. Otherwise, let us know how we can improve at hello@llamakey.ai
      "#
    };
    log::warn!("{message}");

    let rustls_client = hyper_rustls::HttpsConnectorBuilder::new()
      .with_native_roots()
      .context("Failed to build HTTP client with native roots")?
      .https_or_http()
      .enable_http1()
      .build();

    let hyper_client: HyperClient = Client::builder(TokioExecutor::new()).build(rustls_client);

    Ok(Server {
      config: Arc::new(config),
      hyper_client,
      users,
      limiter: Arc::new(Limiter::default()),
      usage_log,
    })
  }
}
