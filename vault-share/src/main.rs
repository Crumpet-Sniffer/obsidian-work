mod auth;
mod coach;
mod config;
mod db;
mod errors;
mod graph;
mod handlers;
mod markdown;
mod security;
mod practice;
mod prompts;
mod spend;
mod stats;
mod templates;
mod search;
mod vault;
mod worker;

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, RwLock},
    time::Duration,
};

use axum::{
    extract::DefaultBodyLimit,
    http::{header, StatusCode},
    middleware,
    response::IntoResponse,
    routing::{get, post, put},
    Router,
};
use tower_http::{catch_panic::CatchPanicLayer, timeout::TimeoutLayer, trace::TraceLayer};
use tracing_subscriber::EnvFilter;

use handlers::{admin, auth as auth_h, edit, graph as graph_h, homework, ingest, practice as practice_h, vaults};

pub struct AppInner {
    pub cfg: config::Config,
    pub db: db::Db,
    pub limiter: auth::LoginLimiter,
    pub indexes: RwLock<HashMap<String, Arc<vault::VaultIndex>>>,
    pub upload_lock: tokio::sync::Mutex<()>,
    /// Outbound HTTPS client (only used to call the Anthropic API when filing a source).
    pub http: reqwest::Client,
    /// When each account last called Claude, for the hourly cap.
    pub ingest_calls: std::sync::Mutex<HashMap<i64, Vec<std::time::Instant>>>,
    /// The same for calls that read one picture, which have their own (higher) cap.
    pub image_calls: std::sync::Mutex<HashMap<i64, Vec<std::time::Instant>>>,
    /// Process id of the running ingest worker (0 when none), for the resource tracker.
    pub worker_pid: std::sync::atomic::AtomicU32,
    pub stats: stats::Stats,
    /// Paper guides being built (vault id, a separator, the qualification), and the last error of any that failed.
    pub profile_jobs: std::sync::Mutex<std::collections::HashSet<String>>,
    pub profile_errors: std::sync::Mutex<HashMap<String, String>>,
    /// Proves a request comes from the ingest worker this process started (new on every start).
    pub worker_token: String,
    /// When the worker last called in (Unix seconds; 0 = never).
    pub worker_seen: std::sync::atomic::AtomicI64,
}

pub type AppState = Arc<AppInner>;

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(healthcheck());
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

/// `vault-share healthcheck` – used by Docker's HEALTHCHECK (the runtime image has no curl).
fn healthcheck() -> i32 {
    let port = std::env::var("BIND_ADDR")
        .ok()
        .and_then(|a| a.parse::<SocketAddr>().ok())
        .map(|a| a.port())
        .unwrap_or(8080);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let attempt = || -> std::io::Result<bool> {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut buf = [0u8; 32];
        let n = s.read(&mut buf)?;
        Ok(buf[..n].windows(3).any(|w| w == b"200"))
    };
    match attempt() {
        Ok(true) => 0,
        _ => 1,
    }
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let cfg = config::Config::from_env()?;
    std::fs::create_dir_all(cfg.vaults_dir())?;
    std::fs::create_dir_all(cfg.tmp_dir())?;
    vault::cleanup_dirs(&cfg.vaults_dir(), &cfg.tmp_dir());
    templates::set_site_name(cfg.site_name.clone());

    let db = db::Db::open(&cfg.db_path())?;
    auth::bootstrap_admin(&db, &cfg).await?;
    let _ = auth::dummy_hash();

    if !cfg.cookie_secure {
        tracing::warn!("COOKIE_SECURE=false: only use this for local testing over plain HTTP.");
    }

    let state: AppState = Arc::new(AppInner {
        cfg: cfg.clone(),
        db,
        limiter: auth::LoginLimiter::default(),
        indexes: RwLock::new(HashMap::new()),
        upload_lock: tokio::sync::Mutex::new(()),
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .user_agent(concat!("vault-share/", env!("CARGO_PKG_VERSION")))
            .build()?,
        ingest_calls: std::sync::Mutex::new(HashMap::new()),
        image_calls: std::sync::Mutex::new(HashMap::new()),
        worker_pid: std::sync::atomic::AtomicU32::new(0),
        stats: Default::default(),
        profile_jobs: Default::default(),
        profile_errors: Default::default(),
        worker_token: auth::random_token(32),
        worker_seen: std::sync::atomic::AtomicI64::new(0),
    });

    state.db.fail_unfinished_homework().await?;
    // Sources added in the background: resume what was running, then start the worker.
    handlers::batches::recover(&state).await;
    tokio::spawn(worker::supervise(state.clone()));
    // The rolling two minutes of CPU and memory use shown on the admin page.
    tokio::spawn(stats::keep_history(state.clone()));
    // Fill-in answers marked before Claude Haiku reviewed blanks marked wrong: reviewed once, in the background.
    tokio::spawn(practice::review_old_fill_answers(state.clone()));

    // Housekeeping: expire sessions, prune audit log (180 days) and throttle state.
    let bg = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15 * 60));
        loop {
            tick.tick().await;
            if let Err(e) = bg.db.delete_expired_sessions(bg.cfg.session_idle_secs, bg.cfg.session_max_secs).await {
                tracing::error!("session cleanup failed: {e:#}");
            }
            let _ = bg.db.prune_audit(180 * 86_400).await;
            handlers::batches::prune(&bg).await;
            bg.limiter.prune();
        }
    });

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    tracing::info!("listening on http://{}", cfg.bind);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

fn router(state: AppState) -> Router {
    let upload_limit = state.cfg.max_upload_bytes as usize + 1024 * 1024;

    // Large multipart uploads: big body limit, no short timeout.
    let uploads = Router::new()
        .route("/v/{id}/api/attach", post(edit::attach))
        .route("/admin/uploads", post(admin::upload_start))
        .route("/admin/uploads/{id}", put(admin::upload_chunk))
        .route("/vaults", post(admin::create_vault))
        .route("/admin/vaults/{id}/upload", post(admin::replace_vault))
        .route("/v/{id}/api/ingest/file", put(ingest::put_file))
        .route("/v/{id}/api/ingest/batches/{bid}/files", post(handlers::batches::upload))
        .layer(DefaultBodyLimit::max(upload_limit));

    // The call to Claude can take minutes at high effort, so it has no short timeout.
    let claude = Router::new()
        .route("/v/{id}/api/ingest/claude", post(ingest::claude))
        // The exam coach waits for Claude's reply.
        .route("/v/{id}/api/practice/coach", get(practice_h::coach).post(practice_h::coach_send))
        // Grading every topic waits for the coach's grades.
        .route("/v/{id}/api/practice/coach/grades", post(practice_h::coach_grade))
        // Checking one written answer waits for Claude to mark it.
        .route("/v/{id}/api/practice/sessions/{sid}/check", post(practice_h::check))
        .route("/v/{id}/api/practice/sessions/{sid}/draft", axum::routing::put(practice_h::save_draft))
        // So does marking a challenged answer again.
        .route("/v/{id}/api/practice/sessions/{sid}/remark", post(practice_h::remark))
        // Pictures shown to the filing model travel in the request (Anthropic takes at most 32 MB).
        .layer(DefaultBodyLimit::max(34 * 1024 * 1024));

    // The ingest worker (loopback, its own token). Progress reports list every file of a batch.
    let worker = Router::new()
        .route("/internal/ingest/claim", post(handlers::batches::claim))
        .route("/internal/ingest/{bid}", post(handlers::batches::report))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024));

    // Reads every note in a vault; can be slow on a big one.
    let corpus = Router::new()
        .route("/v/{id}/api/ingest/corpus", get(ingest::corpus))
        .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_secs(300)));

    // JSON API used by the editor and the file tree (save, create, rename, delete).
    let api = Router::new()
        .route("/v/{id}/api/note", get(edit::note_get).put(edit::note_put))
        .route("/v/{id}/api/files", get(edit::files_list))
        .route("/v/{id}/api/search", get(edit::search_json))
        .route("/v/{id}/api/tags", get(edit::tags_json))
        .route("/v/{id}/api/create", post(edit::create))
        .route("/v/{id}/api/rename", post(edit::rename))
        .route("/v/{id}/api/delete", post(edit::delete))
        .route("/v/{id}/api/ingest/config", get(ingest::config))
        .route("/v/{id}/api/ingest/batches", get(handlers::batches::list).post(handlers::batches::create))
        .route("/v/{id}/api/ingest/batches/{bid}/start", post(handlers::batches::start))
        .route("/v/{id}/api/ingest/batches/{bid}/cancel", post(handlers::batches::cancel))
        .route("/v/{id}/api/graph/settings", get(graph_h::get).put(graph_h::put))
        .route("/v/{id}/api/graph/presets", post(graph_h::save_preset))
        .route("/v/{id}/api/graph/presets/{pid}", axum::routing::delete(graph_h::delete_preset))
        .route("/api/stats", get(stats::stats))
        .route("/api/stats/history", get(stats::history))
        .route("/v/{id}/api/homework", get(homework::list).post(homework::create))
        .route("/v/{id}/api/homework/{hid}", get(homework::preview).delete(homework::remove))
        .route("/v/{id}/api/homework/{hid}/due", put(homework::set_due))
        .route("/v/{id}/api/practice/meta", get(practice_h::meta))
        .route("/v/{id}/api/practice/hub", get(practice_h::hub))
        .route("/v/{id}/api/practice/papers", post(practice_h::add_paper))
        .route("/v/{id}/api/practice/papers/{pid}", axum::routing::delete(practice_h::delete_paper))
        .route("/v/{id}/api/practice/generate", post(practice_h::generate))
        .route("/v/{id}/api/practice/sessions", get(practice_h::sessions).post(practice_h::from_hub))
        .route("/v/{id}/api/practice/sessions/{sid}", get(practice_h::session))
        .route("/v/{id}/api/practice/sessions/{sid}/submit", post(practice_h::submit))
        .route("/v/{id}/api/practice/sessions/{sid}/followup", post(practice_h::follow_up))
        .route("/v/{id}/api/practice/decks/{did}/cards", axum::routing::put(practice_h::deck_cards))
        .route("/v/{id}/api/practice/reports", get(practice_h::reports).post(practice_h::make_report))
        .route("/v/{id}/api/practice/reports/{rid}", get(practice_h::report).delete(practice_h::delete_report))
        .route("/v/{id}/api/practice/decks", get(practice_h::decks).post(practice_h::make_deck))
        .route("/v/{id}/api/practice/decks/{did}", get(practice_h::deck).delete(practice_h::delete_deck))
        .route("/v/{id}/api/practice/decks/{did}/progress", axum::routing::put(practice_h::deck_progress))
        .route("/v/{id}/api/practice/coach/threads/{tid}", axum::routing::delete(practice_h::coach_delete_thread))
        .route("/v/{id}/api/practice/coach/tasks/{tid}", axum::routing::delete(practice_h::coach_delete_task))
        .route("/v/{id}/api/practice/tasks", get(practice_h::tasks))
        .route("/v/{id}/api/practice/coach/tasks/{tid}/done", post(practice_h::task_done))
        .route("/v/{id}/api/practice/coach/tasks/{tid}/start", post(practice_h::start_task))
        .route("/v/{id}/api/practice/resources", get(practice_h::resources))
        .route("/v/{id}/api/practice/retrieval", post(practice_h::retrieval))
        .route("/v/{id}/api/practice/sessions/{sid}/recall", post(practice_h::recall))
        .route("/v/{id}/api/practice/history/clear", post(practice_h::clear_history))
        .route("/v/{id}/api/practice/docs", post(practice_h::add_doc))
        .route("/v/{id}/api/practice/docs/{did}", axum::routing::delete(practice_h::delete_doc))
        .route("/v/{id}/api/practice/profiles/rebuild", post(practice_h::rebuild_profiles))
        .route("/v/{id}/api/practice/wipe", post(practice_h::wipe))
        .layer(DefaultBodyLimit::max(6 * 1024 * 1024))
        .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_secs(60)));

    let pages = Router::new()
        .route("/", get(vaults::home))
        .route("/login", get(auth_h::login_page).post(auth_h::login_submit))
        .route("/logout", post(auth_h::logout))
        .route("/account/password", get(auth_h::password_form).post(auth_h::password_submit))
        .route("/v/{id}", get(vaults::vault_home))
        .route("/v/{id}/search", get(vaults::search))
        .route("/v/{id}/new-tab", get(vaults::new_tab))
        .route("/v/{id}/sources", get(ingest::sources_page))
        .route("/v/{id}/practice", get(practice_h::page))
        .route("/homework", get(homework::my_page))
        .route("/homework/{hid}/start", post(homework::start))
        .route("/v/{id}/homework/set", get(homework::set_page))
        .route("/admin/vaults/{id}/papers", get(practice_h::papers_page))
        .route("/vaults/new", get(admin::new_vault_form))
        .route("/admin/microsidian", post(ingest::save_settings))
        .route("/v/{id}/graph", get(vaults::graph_page))
        .route("/v/{id}/graph.json", get(vaults::graph_json))
        .route("/v/{id}/n/{*path}", get(vaults::note))
        .route("/v/{id}/f/{*path}", get(vaults::file))
        .route("/v/{id}/o/{*path}", get(vaults::original))
        .route("/admin", get(admin::dashboard))
        .route("/admin/users", post(admin::create_user))
        .route("/admin/users/{id}", get(admin::manage_user).post(admin::user_action))
        .route("/admin/users/{id}/access", post(admin::save_user))
        .route("/admin/vaults/{id}", get(admin::manage_vault))
        .route("/admin/vaults/{id}/backups/{name}", get(admin::download_backup))
        .route("/admin/vaults/{id}/settings", post(admin::vault_settings))
        .route("/admin/vaults/{id}/delete", post(admin::delete_vault))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_secs(60)));

    Router::new()
        .merge(pages)
        .merge(uploads)
        .merge(api)
        .merge(claude)
        .merge(worker)
        .merge(corpus)
        .route("/healthz", get(|| async { "ok" }))
        .route("/static/app.css", get(static_css))
        .route("/static/obsidian.css", get(static_obsidian_css))
        .route("/static/office.js", get(static_office_js))
        .route("/static/files.js", get(static_files_js))
        .route("/static/panels.js", get(static_panels_js))
        .route("/static/render.js", get(static_render_js))
        .route("/static/mermaid.js", get(static_mermaid_js))
        .route("/static/editor.js", get(static_editor_js))
        .route("/static/app.js", get(static_js))
        .route("/static/graph.js", get(static_graph_js))
        .route("/static/ingest.js", get(static_ingest_js))
        .route("/static/practice.js", get(static_practice_js))
        .route("/static/papers.js", get(static_papers_js))
        .route("/static/homework.js", get(static_homework_js))
        .route("/favicon.svg", get(favicon))
        .route("/robots.txt", get(|| async { "User-agent: *\nDisallow: /\n" }))
        .fallback(|| async { errors::AppError::NotFound })
        .layer(middleware::from_fn_with_state(state.clone(), security::origin_check))
        .layer(middleware::from_fn_with_state(state.clone(), security::security_headers))
        .layer(TraceLayer::new_for_http())
        .layer(CatchPanicLayer::new())
        .with_state(state)
}

async fn static_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/app.css"),
    )
}

async fn static_obsidian_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/obsidian.css"),
    )
}

async fn static_office_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/office.js"),
    )
}

async fn static_render_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/render.js"),
    )
}

/// Large and only loaded when a note contains a Mermaid diagram, so it may be cached for a long time
/// (the URL carries the version fingerprint).
async fn static_mermaid_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=86400")],
        include_str!("../static/mermaid.js"),
    )
}

async fn static_panels_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/panels.js"),
    )
}

async fn static_files_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/files.js"),
    )
}

async fn static_editor_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/editor.js"),
    )
}

async fn static_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/app.js"),
    )
}

async fn static_ingest_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/ingest.js"),
    )
}

async fn static_practice_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/practice.js"),
    )
}

async fn static_papers_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/papers.js"),
    )
}

async fn static_homework_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/homework.js"),
    )
}

async fn static_graph_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/graph.js"),
    )
}

async fn favicon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "public, max-age=86400")],
        include_str!("../static/favicon.svg"),
    )
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}
