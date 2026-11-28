#![deny(clippy::allow_attributes)]
#![expect(clippy::result_large_err)]
#![deny(clippy::unwrap_used)]

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, atomic::AtomicBool},
};

use admin::admin_commands;
use anyhow::Result;
use axum::{
    body::Body,
    extract::State,
    http::{
        HeaderValue, Method, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use data::DataManager;
use error::{BotError, error_handler};
use memes::gay;
use metrics::Metrics;
use owner::owner_commands;
use poise::{
    FrameworkError,
    serenity_prelude::{self as serenity},
};
use prometheus_client::{encoding::text::encode, registry::Registry};
use reqwest::Client as HttpClient;
use service::{AyayaDiscordBot, Discord, MetricsBasicAuth};
use snafu::ResultExt;
use stats::stats_commands;
use time::{UtcOffset, format_description};
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{debug, error, info, level_filters::LevelFilter, subscriber::set_global_default};
use tracing_error::ErrorLayer;
use tracing_subscriber::{EnvFilter, fmt::time::OffsetTime, layer::SubscriberExt};
use tracker::tracker;
use utils::GuildInfo;
use voice::voice_commands;

use crate::{error::*, voice::commands::music};

pub(crate) mod admin;
pub(crate) mod api;
pub(crate) mod auth_http;
pub(crate) mod constants;
pub mod event_handler;
pub use ayaya_db::data;
pub mod error;
pub(crate) mod memes;
pub(crate) mod metrics;
pub(crate) mod owner;
pub(crate) mod stats;
pub(crate) mod tracker;
pub(crate) mod utils;
pub(crate) mod voice;

pub mod service;

pub type Context<'a> = poise::Context<'a, Data, BotError>;
pub type Commands = Vec<poise::Command<Data, BotError>>;
pub type CommandResult = Result<(), BotError>;

// User data, which is stored and accessible in all command invocations
pub struct Data {
    http: HttpClient,
    songbird: Arc<songbird::Songbird>,
    user_id: RwLock<serenity::UserId>,
    data_manager: DataManager,
    commands: Vec<poise::Command<Data, BotError>>,
    command_names: Vec<String>,
    command_categories: Vec<String>,
    command_categories_map: HashMap<String, Option<String>>,
    ytdlp_config_path: PathBuf,
    data_dir: PathBuf,
    secret_key: String,
    linger_map: Arc<TokioMutex<HashMap<serenity::GuildId, Arc<AtomicBool>>>>,
    pub mp3_manager: Arc<voice::mp3::Mp3Manager>,
    #[expect(dead_code)]
    metrics_registry: Arc<TokioMutex<Registry>>,
    metrics: Metrics,
}

pub async fn ayayabot(
    token: String,
    loki: Option<LokiOpts>,
    ytdlp_config_path: PathBuf,
    secret_key: String,
    data_dir: PathBuf,
) -> Result<AyayaDiscordBot, BotError> {
    // color_eyre::install()?;

    setup_logging(loki).await?;

    let metrics_registry = Arc::new(TokioMutex::new(Registry::default()));
    let metrics = Metrics::new();
    metrics.register_metrics(metrics_registry.clone()).await;

    // merged everything into one database
    let db_path = data_dir.join("stats.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let data_manager = DataManager::new(&db_url, Arc::new(metrics.clone()))
        .await
        .context(DataManagerSnafu)?;

    #[cfg(debug_assertions)]
    let prefix = "~";

    #[cfg(not(debug_assertions))]
    let prefix = "aya";

    let manager = songbird::Songbird::serenity();

    // we do this for
    let commands = gen_commands();

    let manager_clone = manager.clone();
    let metrics_registry_poise = metrics_registry.clone();
    let data_manager_axum = data_manager.clone();
    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands,
            prefix_options: poise::PrefixFrameworkOptions {
                prefix: Some(prefix.into()),
                mention_as_prefix: true,
                case_insensitive_commands: true,
                execute_untracked_edits: true,
                edit_tracker: Some(Arc::new(poise::EditTracker::for_timespan(
                    std::time::Duration::from_secs(20),
                ))),
                ..Default::default()
            },
            pre_command: |ctx: Context<'_>| Box::pin(pre_command(ctx)),
            command_check: Some(|ctx: Context<'_>| Box::pin(global_checks(ctx))),
            on_error: |error: FrameworkError<'_, Data, BotError>| Box::pin(error_handler(error)),
            ..Default::default()
        })
        .build();

    let intents = serenity::GatewayIntents::non_privileged()
        | serenity::GatewayIntents::MESSAGE_CONTENT
        | serenity::GatewayIntents::GUILD_VOICE_STATES
        | serenity::GatewayIntents::GUILD_PRESENCES
        | serenity::GatewayIntents::GUILD_MEMBERS;

    let command_names = framework
        .options()
        .commands
        .iter()
        .map(|e| e.name.to_string())
        .collect::<Vec<_>>();
    let mut command_categories = framework
        .options()
        .commands
        .iter()
        .filter_map(|e| e.category.clone())
        .map(|e| e.to_string())
        .collect::<Vec<_>>();
    command_categories.sort(); // sort to search for dupes
    command_categories.dedup(); // remove duplicates
    let command_categories_map = framework
        .options()
        .commands
        .iter()
        .map(|e| {
            (
                e.name.to_string(),
                e.category.clone().map(|e| e.to_string()),
            )
        })
        .collect::<HashMap<_, _>>();

    let data = Arc::new(Data {
        http: HttpClient::new(),
        songbird: manager_clone,
        user_id: Default::default(),
        data_manager,
        commands: gen_commands(),
        command_names,
        command_categories,
        command_categories_map,
        ytdlp_config_path,
        data_dir: data_dir.clone(),
        linger_map: Default::default(),
        secret_key,
        metrics_registry: metrics_registry_poise,
        metrics,
        mp3_manager: Arc::new(voice::mp3::Mp3Manager::new(&data_dir)),
    });

    {
        let mp3_manager = Arc::clone(&data.mp3_manager);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                interval.tick().await;
                let evicted = mp3_manager.cleanup_expired().await;
                if evicted > 0 {
                    info!("mp3 cache cleanup evicted {evicted} entries");
                }
            }
        });
    }

    let discord = Discord {
        data,
        framework,
        token,
        intents,
        voice_manager_arc: manager,
    };

    let axum_state = Arc::new(TokioMutex::new(AxumState {
        metrics_registry,
        data_manager: data_manager_axum,
    }));

    let api_routes = axum::Router::new()
        .route("/auth/me", axum::routing::get(api::auth_me_handler))
        .layer(axum::middleware::from_fn_with_state(
            axum_state.clone(),
            auth_http::middleware::AuthMiddleware::require_auth,
        ));

    let cors_layer = build_cors_layer();

    let router = axum::Router::new()
        .nest("/api", api_routes)
        .route("/metrics", axum::routing::get(metrics_handler))
        .layer(cors_layer)
        .with_state(axum_state);

    Ok(AyayaDiscordBot { discord, router })
}

fn build_cors_layer() -> CorsLayer {
    let allow_origin = match std::env::var("CORS_ALLOWED_ORIGINS") {
        Ok(value) if value.trim() == "*" => AllowOrigin::any(),
        Ok(value) => {
            let origins = value
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .filter_map(|origin| origin.parse::<HeaderValue>().ok())
                .collect::<Vec<_>>();
            if origins.is_empty() {
                AllowOrigin::any()
            } else {
                AllowOrigin::list(origins)
            }
        }
        Err(_) => AllowOrigin::any(),
    };

    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([AUTHORIZATION, CONTENT_TYPE])
        .allow_credentials(false)
}

/// Update command generation here
fn gen_commands() -> Vec<poise::Command<Data, BotError>> {
    let mut commands = vec![about(), help(), ping(), music(), gay(), tracker()];
    commands.append(&mut voice_commands());
    commands.append(&mut owner_commands());
    commands.append(&mut stats_commands());
    commands.append(&mut admin_commands());
    commands
}

/// Global checks applied to all commands, unless command is excluded
async fn global_checks(ctx: poise::Context<'_, Data, BotError>) -> Result<bool, BotError> {
    // check if a command is allowed to be called
    utils::check_command_allowed(ctx).await
}

async fn pre_command(ctx: poise::Context<'_, Data, BotError>) {
    // metric increase
    ctx.data()
        .metrics
        .increase_command_call_counter(ctx.command().name.to_string())
        .await;

    // logging span
    let span = tracing::span!(tracing::Level::TRACE, "pre_command");
    let _guard = span.enter();

    let command_name = ctx.command().name.to_string();
    let author = ctx.author().clone();
    let channel_id = ctx.channel_id();
    let guild_id = GuildInfo::guild_id_or_0(ctx);
    info!(
        "Command \"{command_name}\" called from channel {channel_id} in guild {guild_id:?} by {} ({})",
        author.name, author
    );

    // log to database asynchronously, we don't need to wait for this to finish at all.
    let mut data_manager = ctx.data().data_manager.clone();
    tokio::spawn(async move {
        match data_manager
            .log_command_call(guild_id, &author.id, command_name)
            .await
        {
            Ok(_) => {}
            Err(error) => {
                // log the error
                error!("error logging command call to database: {error}");
            }
        };
    });
}

async fn setup_logging(loki: Option<LokiOpts>) -> Result<(), BotError> {
    // Init tracing with malaysian offset cause thats where i live and read timestamps
    let offset = UtcOffset::current_local_offset()
        .unwrap_or(UtcOffset::from_hms(8, 0, 0).unwrap_or(UtcOffset::UTC));

    // TODO: revamp. this is way too confusing
    match loki {
        Some(loki) => {
            let url =
                url::Url::parse("https://logs-prod-020.grafana.net").context(UrlParseSnafu)?;

            let builder = tracing_loki::builder()
                .label("application", loki.application_log_label.clone())
                .context(LokiBuilderSnafu)?
                .extra_field("pid", format!("{}", std::process::id()))
                .context(LokiBuilderSnafu)?
                .http_header("Authorization", format!("Basic {}", loki.get_basic_auth()))
                .context(LokiBuilderSnafu)?;

            let (layer, task) = builder.build_url(url).context(LokiBuilderSnafu)?;
            let registry = tracing_subscriber::registry()
                .with(
                    EnvFilter::builder()
                        .with_default_directive(LevelFilter::INFO.into())
                        .from_env_lossy()
                        .add_directive(
                            "ayaya_discord_bot=debug"
                                .parse()
                                .context(TracingFilterParseSnafu)?,
                        ),
                )
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_timer(OffsetTime::new(
                            offset,
                            time::format_description::well_known::Rfc3339,
                        ))
                        .with_thread_ids(true),
                )
                .with(ErrorLayer::default())
                .with(layer);
            set_global_default(registry).context(SetGlobalDefaultSnafu)?;
            tokio::spawn(task);
        }
        None => {
            println!("Not sending logs to Grafana Loki");
            let registry = tracing_subscriber::registry()
                .with(
                    EnvFilter::builder()
                        .with_default_directive(LevelFilter::INFO.into())
                        .from_env_lossy()
                        .add_directive(
                            "ayaya_discord_bot=debug"
                                .parse()
                                .context(TracingFilterParseSnafu)?,
                        ),
                )
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_timer(OffsetTime::new(
                            offset,
                            time::format_description::well_known::Rfc3339,
                        ))
                        .with_thread_ids(true),
                )
                .with(ErrorLayer::default());
            set_global_default(registry).context(SetGlobalDefaultSnafu)?;
        }
    };

    info!("log initialized with time offset {offset}");
    debug!("debug logging is enabled for ayaya_discord_bot");
    Ok(())
}

async fn setup_cookies(
    data_manager: &DataManager,
    ytdlp_config_path: &Path,
    secret_key: &str,
) -> Result<(), BotError> {
    // only setup cookies in a shuttle env or a container env
    if std::env::var("SHUTTLE")
        .unwrap_or_default()
        .contains("true")
        || !std::env::var("container").unwrap_or_default().is_empty()
    {
        info!("shuttle detected!");
        let path = ytdlp_config_path.join("cookies.txt");
        let key =
            age::x25519::Identity::from_str(secret_key).map_err(|m| BotError::AgeKeyFromStr {
                message: m.to_string(),
            })?;
        let cookies = data_manager
            .get_latest_cookies()
            .await
            .context(DataManagerSnafu)?;
        if let Some(cookies) = cookies {
            let file = cookies.cookies;
            let decryptor = age::Decryptor::new(file.as_slice()).context(AgeDecryptSnafu)?;
            let mut decrypted = vec![];

            let mut reader = decryptor
                .decrypt(std::iter::once(&key as &dyn age::Identity))
                .context(AgeDecryptSnafu)?;
            reader.read_to_end(&mut decrypted).context(IoSnafu)?;
            std::fs::write(path, decrypted).context(IoSnafu)?;
            info!("wrote cookies to path");
        } else {
            error!("no cookies found");
        }
    }

    Ok(())
}

/// Pong!
#[poise::command(prefix_command, slash_command)]
async fn ping(ctx: Context<'_>) -> Result<(), BotError> {
    let ping = ctx.ping().await.unwrap_or_default();
    ctx.reply(format!("Pong! {}ms", ping.as_millis()))
        .await
        .context(GeneralSerenitySnafu)?;

    Ok(())
}

/// Ayaya likes to talk about herself...
#[poise::command(slash_command, prefix_command)]
async fn about(ctx: Context<'_>) -> Result<(), BotError> {
    let mut infos = vec![];

    if let Some(git_describe) = option_env!("VERGEN_GIT_DESCRIBE") {
        infos.push(("Bot Version", git_describe.to_string(), true));
    }

    if let Some(git_commit_timestamp) = option_env!("VERGEN_BUILD_TIMESTAMP") {
        let datetime = time::OffsetDateTime::parse(
            git_commit_timestamp,
            &time::format_description::well_known::Rfc3339,
        );
        // TODO: decide if errors will be handled here
        if let Ok(datetime) = datetime {
            let format = format_description::parse(
                "[year]-[month]-[day] [hour repr:24 padding:zero]:[minute padding:zero]:[second padding:zero]",
            )
            .expect("unable to format date");
            let formatted = datetime.format(&format).unwrap_or("Unknown".to_string());
            infos.push(("Build Time", formatted.to_string(), true));
        }
    }

    if let Some(git_sha) = option_env!("VERGEN_GIT_SHA") {
        infos.push(("Commit Hash", git_sha.to_string(), false));
    }

    let embed = serenity::CreateEmbed::new()
        .title("About Ayaya")
        .description(
            r"
_*Ayaya*_, a random bot with many features
Author: solemnattic (SolemnAttic#9269)
Github: https://github.com/luqmanishere/ayaya-discord-bot

Consider leaving a star on the Github page!
    ",
        )
        .fields(infos)
        .color(serenity::Color::FABLED_PINK);

    let about = poise::CreateReply::default().embed(embed).reply(true);

    ctx.send(about).await.context(GeneralSerenitySnafu)?;
    Ok(())
}

/// Ayaya is ready to help whenever...
#[poise::command(slash_command, prefix_command)]
pub async fn help(
    ctx: Context<'_>,
    #[description = "Specific command to show help about"] _command: Option<String>,
) -> Result<(), BotError> {
    // TODO: fix help command
    // let configuration = poise::builtins::PrettyHelpConfiguration {
    //     // [configure aspects about the help message here]
    //     color: serenity::Color::DARK_GREEN.tuple(),
    //     ephemeral: true,
    //     ..Default::default()
    // };
    // poise::builtins::pretty_help(ctx, command.as_deref(), configuration)
    //     .await
    //     .context(GeneralSerenitySnafu)?;
    ctx.reply("Help under construction, check back later!")
        .await
        .context(GeneralSerenitySnafu)?;
    Ok(())
}

pub struct LokiOpts {
    pub grafana_user: String,
    pub grafana_api_key: String,
    pub application_log_label: String,
}
impl LokiOpts {
    pub fn get_basic_auth(&self) -> String {
        let basic_auth = format!("{}:{}", self.grafana_user, self.grafana_api_key);
        base64::engine::general_purpose::STANDARD.encode(basic_auth.as_bytes())
    }
}

pub struct AxumState {
    pub(crate) metrics_registry: Arc<TokioMutex<Registry>>,
    pub(crate) data_manager: DataManager,
}

async fn metrics_handler(
    MetricsBasicAuth((id, password)): MetricsBasicAuth,
    State(state): State<Arc<TokioMutex<AxumState>>>,
) -> impl IntoResponse {
    if id != "admin" || password != Some("password".to_string()) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::from("Unauthorized".to_string()))
            .expect("unable to build response");
    };

    let state = state.lock().await;
    let mut buffer = String::new();
    {
        let metrics_registry = state.metrics_registry.lock().await;
        encode(&mut buffer, &metrics_registry).expect("unable to encode metrics");
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )
        .body(Body::from(buffer))
        .expect("unable to build response")
}
