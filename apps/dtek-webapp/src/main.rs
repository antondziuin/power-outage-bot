use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::{error, info};

use dtek_core::config::load_webapp_config;
use dtek_render::ScheduleImageRenderer;
use dtek_storage::{
    PostSettingsStore, ResolvedAddressScheduleReadStore, TelegramWebAppSubscriptionOwnerStore,
    TemplateAssistantSessionStore,
};
use dtek_webapp::adapters::{
    AiTemplateAssistantBackend, CoreAuthTokenVerifier, NetAddressCatalogBackend,
    RenderScheduleImageBackend, RenderTemplateCatalogBackend,
};
use dtek_webapp::backend::{AddressCatalogBackend, ScheduleImageBackend};
use dtek_webapp::clock::{Clock, SystemClock};
use dtek_webapp::draft_store::TemplateEditorDraftStore;
use dtek_webapp::rate_limit::WebAppRateLimiter;
use dtek_webapp::region_groups::RegionGroupCatalog;
use dtek_webapp::routes::build_router;
use dtek_webapp::server::{
    init_tracing, resolve_bind_addr, resolve_content_root, shutdown_signal, CliArgs,
};
use dtek_webapp::state::{WebAppRuntimeConfig, WebAppState};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = CliArgs::parse(std::env::args());
    if cli.help_requested {
        println!("{}", CliArgs::usage());
        return ExitCode::SUCCESS;
    }
    if !cli.unknown_args.is_empty() {
        eprintln!(
            "Unknown CLI argument(s): {}\n{}",
            cli.unknown_args.join(" "),
            CliArgs::usage()
        );
        return ExitCode::from(2);
    }

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("dtek-webapp startup failed: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: CliArgs) -> Result<(), String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    if let Some(env_override) = &cli.environment {
        env.insert("ASPNETCORE_ENVIRONMENT".to_string(), env_override.clone());
    }

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        let var_name = dtek_render::BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV;
        match dtek_render::BrowserCacheManager::resolve_explicit_executable(
            env.get(var_name).map(String::as_str),
            var_name,
        ) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(format!(
                    "{var_name} must be configured to an absolute executable path on Linux ARM64."
                ));
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    let content_root = resolve_content_root(&cli);
    let loaded = load_webapp_config(&content_root, &env).map_err(|e| e.to_string())?;
    let _log_guard = init_tracing(&loaded);

    let wwwroot_dir = content_root.join("wwwroot");
    let runtime_config =
        WebAppRuntimeConfig::from_loaded(&loaded, wwwroot_dir).map_err(|e| e.to_string())?;
    let bind_addr = resolve_bind_addr(&cli, &env)?;

    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let token_verifier = Arc::new(CoreAuthTokenVerifier::from_options(&loaded.auth));
    let catalog_backend: Arc<dyn AddressCatalogBackend> = Arc::new(
        NetAddressCatalogBackend::from_options(loaded.webapp.clone())?,
    );

    let render_engine = Arc::new(ScheduleImageRenderer::new(None).map_err(|e| e.to_string())?);
    let image_backend = Arc::new(RenderScheduleImageBackend::new(
        render_engine,
        &loaded.webapp,
        Some(content_root.clone()),
    ));
    let image_backend_trait: Arc<dyn ScheduleImageBackend> = Arc::clone(&image_backend) as _;

    let template_backend = Arc::new(RenderTemplateCatalogBackend::from_options(
        &loaded.webapp,
        Some(content_root),
    ));
    let assistant_backend = Arc::new(AiTemplateAssistantBackend::from_options(
        &loaded.template_assistant,
        runtime_config.data_directory.clone(),
    )?);

    let region_sources_for_groups = runtime_config.region_sources.clone();
    let catalog_for_groups = Arc::clone(&catalog_backend);
    let region_groups = Arc::new(RegionGroupCatalog::new(
        Arc::new(move |region_id: String| {
            let sources = region_sources_for_groups.clone();
            let backend = Arc::clone(&catalog_for_groups);
            Box::pin(async move {
                let source_url = sources
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&region_id))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                backend
                    .fetch_group_candidates(&region_id, &source_url)
                    .await
                    .map_err(|e| format!("{e:?}"))
            })
        }),
        Arc::clone(&clock),
    ));

    let rate_limiter = Arc::new(WebAppRateLimiter::new(
        runtime_config.normalized_api_prefix(),
        runtime_config.rate_limit.clone(),
    ));
    let assistant_sessions = TemplateAssistantSessionStore::new(&runtime_config.data_directory);
    let draft_store = Arc::new(TemplateEditorDraftStore::new(Arc::clone(&clock)));

    let api_prefix = runtime_config.normalized_api_prefix();
    let environment = runtime_config.environment_name.clone();
    let auth_enabled = runtime_config.auth_enabled;

    let state = Arc::new(WebAppState {
        config: runtime_config,
        clock,
        token_verifier,
        owner_store: TelegramWebAppSubscriptionOwnerStore::new(),
        post_settings_store: PostSettingsStore::new(),
        resolved_schedule_store: ResolvedAddressScheduleReadStore::new(),
        assistant_sessions,
        draft_store,
        region_groups,
        catalog_backend,
        image_backend: image_backend_trait,
        template_backend,
        assistant_backend,
        rate_limiter,
    });

    let router = build_router(state);
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("Failed to bind {bind_addr}: {e}"))?;

    info!(
        listen = %bind_addr,
        environment = %environment,
        api_prefix = %api_prefix,
        auth_enabled,
        "dtek-webapp listening"
    );

    let serve_res = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;

    image_backend.shutdown().await;

    if let Err(err) = serve_res {
        error!(error = %err, "HTTP server terminated with error");
        return Err(err.to_string());
    }

    Ok(())
}
