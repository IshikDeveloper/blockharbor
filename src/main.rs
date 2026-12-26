use anyhow::{Context, Result, bail};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        ConnectInfo, Extension, FromRequestParts, Multipart, Path as AxumPath, Query, Request,
        State,
    },
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Local, Utc};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{HashMap, VecDeque},
    env,
    fs::{self, File},
    io::{Read, Write},
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, RwLock},
    time::sleep,
};
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};
use uuid::Uuid;

const MAX_LOG_LINES: usize = 700;
const MAX_TEXT_FILE_BYTES: u64 = 1_000_000;

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<AppConfig>>,
    runtime: Arc<Mutex<HashMap<String, Runtime>>>,
    data_dir: PathBuf,
    config_file: PathBuf,
    users: Arc<RwLock<Vec<UserAccount>>>,
    users_file: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    login_attempts: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    start_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    action_limits: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    provider_settings: Arc<RwLock<ProviderSettings>>,
    provider_file: PathBuf,
    cookie_secure: bool,
    import_roots: Vec<PathBuf>,
    system: Arc<Mutex<sysinfo::System>>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct AppConfig {
    version: u32,
    servers: Vec<ServerDefinition>,
}

#[derive(Clone, Serialize, Deserialize)]
struct UserAccount {
    username: String,
    password_hash: String,
    role: String,
    created_at: DateTime<Utc>,
}

#[derive(Clone)]
struct Session {
    username: String,
    csrf_token: String,
    expires_at: Instant,
}

// Axum 0.8's extractor middleware keeps authentication in FromRequestParts.
// This avoids carrying the full Request/Body through a custom async middleware future.
struct RequireAuth;
struct RequireAdmin;

#[derive(Clone, Serialize, Deserialize, Default)]
struct ProviderSettings {
    #[serde(default)]
    curseforge_api_key: Option<String>,
}

#[derive(Deserialize)]
struct AuthRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct CreateUserRequest {
    username: String,
    password: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
struct CurseForgeKeyRequest {
    api_key: String,
}

#[derive(Deserialize)]
struct PumpkinInstallRequest {
    public_id: String,
    #[serde(default)]
    replace_existing: bool,
    #[serde(default)]
    existing_filename: Option<String>,
}

#[derive(Deserialize)]
struct CatalogCreateRequest {
    name: String,
    software: String,
    game_version: String,
    java: Option<String>,
    memory_mib: Option<u64>,
    eula_accepted: bool,
    auto_allocate: Option<bool>,
}

#[derive(Deserialize)]
struct CurseForgeInstallRequest {
    mod_id: u64,
    file_id: u64,
    kind: String,
    #[serde(default)]
    loader: Option<String>,
    #[serde(default)]
    game_version: Option<String>,
    #[serde(default)]
    replace_existing: bool,
    #[serde(default)]
    existing_filename: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ServerDefinition {
    id: String,
    name: String,
    workdir: PathBuf,
    java: String,
    args: Vec<String>,
    created_at: DateTime<Utc>,
    #[serde(default)]
    software: String,
    #[serde(default)]
    executable: Option<String>,
    #[serde(default)]
    auto_allocate: bool,
    #[serde(default)]
    minecraft_version: String,
    #[serde(default)]
    software_version: String,
    #[serde(default)]
    recommended_java: Option<u64>,
}

struct Runtime {
    pid: Option<u32>,
    stdin: Option<Arc<Mutex<tokio::process::ChildStdin>>>,
    started: Option<Instant>,
    logs: VecDeque<LogLine>,
    current_rss_bytes: u64,
    peak_rss_bytes: u64,
    current_cpu_percent: f32,
    last_cpu_ticks: Option<u64>,
    last_cpu_sample: Option<Instant>,
    tps_1m: Option<f32>,
    mspt: Option<f32>,
    lag_warnings: u64,
}

#[derive(Clone, Serialize)]
struct LogLine {
    time: String,
    text: String,
}

#[derive(Serialize)]
struct ServerView {
    id: String,
    name: String,
    status: String,
    pid: Option<u32>,
    uptime_seconds: Option<u64>,
    software: String,
    auto_allocate: bool,
    is_native: bool,
    current_rss_bytes: u64,
    peak_rss_bytes: u64,
    configured_heap_mib: u64,
    current_cpu_percent: f32,
    tps_1m: Option<f32>,
    mspt: Option<f32>,
    minecraft_version: String,
    software_version: String,
    #[serde(default)]
    recommended_java: Option<u64>,
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
    fn internal(error: impl std::fmt::Display) -> Self {
        error!("API error: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".into(),
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(value: anyhow::Error) -> Self {
        Self::internal(value)
    }
}

type ApiResult = std::result::Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
struct ImportRequest {
    source: String,
    name: String,
    #[serde(default = "default_java")]
    java: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
struct CommandRequest {
    command: String,
}

#[derive(Deserialize)]
struct FileQuery {
    path: Option<String>,
}

#[derive(Deserialize)]
struct SaveFileRequest {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct RenameFileRequest {
    path: String,
    new_name: String,
}

#[derive(Deserialize)]
struct AllocateRequest {
    enabled: bool,
}

#[derive(Deserialize)]
struct OptimizeRequest {
    profile: String,
    view_distance: u8,
    simulation_distance: u8,
    add_gc_flags: bool,
}

#[derive(Deserialize)]
struct ModInstallRequest {
    version_id: String,
    project_id: String,
    kind: String,
    game_version: String,
    loader: String,
    #[serde(default)]
    replace_existing: bool,
    #[serde(default)]
    existing_filename: Option<String>,
}

fn default_java() -> String {
    "java".to_string()
}

fn default_data_dir() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("blockharbor");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("blockharbor");
    }
    env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".blockharbor-data")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(env::var("RUST_LOG").unwrap_or_else(|_| "info,tower_http=info".into()))
        .init();

    let configured_data_dir = env::var_os("PANEL_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    fs::create_dir_all(&configured_data_dir)?;
    let data_dir = fs::canonicalize(&configured_data_dir)
        .context("Could not resolve BlockHarbor data directory")?;
    fs::create_dir_all(data_dir.join("servers"))?;
    fs::create_dir_all(data_dir.join("backups"))?;
    let config_file = data_dir.join("panel.json");
    let mut config = if config_file.exists() {
        serde_json::from_slice::<AppConfig>(&fs::read(&config_file)?)
            .context("Could not parse panel.json")?
    } else {
        AppConfig {
            version: 3,
            servers: Vec::new(),
        }
    };
    config.version = 3;

    let users_file = data_dir.join("users.json");
    let users = if users_file.exists() {
        serde_json::from_slice::<Vec<UserAccount>>(&fs::read(&users_file)?)
            .context("Could not parse users.json")?
    } else {
        Vec::new()
    };
    let provider_file = data_dir.join("providers.json");
    let provider_settings = if provider_file.exists() {
        serde_json::from_slice::<ProviderSettings>(&fs::read(&provider_file)?).unwrap_or_default()
    } else {
        ProviderSettings::default()
    };

    let roots = env::var("PANEL_IMPORT_ROOTS")
        .unwrap_or_else(|_| env::var("HOME").unwrap_or_else(|_| ".".into()));
    let import_roots = roots
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();

    let mut system = sysinfo::System::new();
    system.refresh_memory();
    system.refresh_cpu_usage();
    let state = AppState {
        config: Arc::new(RwLock::new(config)),
        runtime: Arc::new(Mutex::new(HashMap::new())),
        data_dir,
        config_file,
        users: Arc::new(RwLock::new(users)),
        users_file,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        login_attempts: Arc::new(Mutex::new(HashMap::new())),
        start_locks: Arc::new(Mutex::new(HashMap::new())),
        action_limits: Arc::new(Mutex::new(HashMap::new())),
        provider_settings: Arc::new(RwLock::new(provider_settings)),
        provider_file,
        cookie_secure: env::var("PANEL_COOKIE_SECURE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false),
        import_roots,
        system: Arc::new(Mutex::new(system)),
    };
    persist_config(&state, state.config.read().await.clone()).await?;

    // Restore every registered server when BlockHarbor starts. A failed server
    // launch is logged without preventing the panel itself from becoming available.
    let startup_servers = state.config.read().await.servers.clone();
    for server in startup_servers {
        match launch_for_id(&state, &server.id).await {
            Ok(pid) => info!(server = %server.name, %pid, "Auto-started server"),
            Err(error) => {
                warn!(server = %server.name, reason = %error.1, "Could not auto-start server")
            }
        }
    }

    let auth = Router::new()
        .route("/status", get(auth_status))
        .route("/setup", post(auth_setup))
        .route("/login", post(auth_login))
        .route("/me", get(auth_me))
        .with_state(state.clone());

    let admin = Router::new()
        .route("/users", get(list_users).post(create_user))
        .route("/users/{username}", axum::routing::delete(delete_user))
        .route(
            "/providers/curseforge",
            get(get_curseforge_status).put(save_curseforge_key),
        )
        .route("/updates/blockharbor/stage", post(stage_blockharbor_update))
        .route("/audit", get(list_audit))
        .route_layer(middleware::from_extractor_with_state::<RequireAdmin, _>(
            state.clone(),
        ));

    let protected = Router::new()
        .route("/account/password", post(change_password))
        .route("/auth/logout", post(auth_logout))
        .route("/overview", get(overview))
        .route("/doctor/summary", get(doctor_summary))
        .route("/servers", get(list_servers))
        .route("/servers/import-crafty", post(import_crafty))
        .route(
            "/servers/create",
            post(create_server).layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/servers/create-download", post(create_server_download))
        .route("/servers/{id}/allocate", post(set_allocate))
        .route("/servers/{id}/optimize", post(optimize_server))
        .route("/servers/{id}/diagnostics", get(server_diagnostics))
        .route("/servers/{id}/performance", get(server_performance))
        .route("/servers/{id}/bored2join", post(bored2join_command))
        .route("/catalog/game-versions", get(list_game_versions))
        .route("/catalog/software-release", get(software_release_info))
        .route("/catalog/modrinth", get(search_modrinth))
        .route("/catalog/curseforge", get(search_curseforge))
        .route("/servers/{id}/pumpkin-market", get(search_pumpkin_market))
        .route(
            "/servers/{id}/pumpkin-market/install",
            post(install_pumpkin_market),
        )
        .route(
            "/servers/{id}/pumpkin-market/updates",
            get(check_pumpkin_market_updates),
        )
        .route(
            "/servers/{id}/pumpkin-market/update",
            post(update_pumpkin_market_plugin),
        )
        .route("/updates/check", get(check_updates))
        .route("/servers/{id}/update", post(update_server_software))
        .route("/catalog/curseforge/{mod_id}/files", get(curseforge_files))
        .route("/servers/{id}/mods/install", post(install_modrinth))
        .route(
            "/servers/{id}/mods/curseforge/install",
            post(install_curseforge),
        )
        .route(
            "/servers/{id}/mods/curseforge/updates",
            get(check_curseforge_updates),
        )
        .route("/servers/{id}/mods/updates", get(check_mod_updates))
        .route("/servers/{id}/start", post(start_server))
        .route("/servers/{id}/stop", post(stop_server))
        .route("/servers/{id}/restart", post(restart_server))
        .route("/servers/{id}/command", post(send_command))
        .route("/servers/{id}/logs", get(get_logs))
        .route("/servers/{id}/files", get(list_files))
        .route(
            "/servers/{id}/files/upload",
            post(upload_file).layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/servers/{id}/files/rename", post(rename_file))
        .route("/servers/{id}/file/download", get(download_file))
        .route("/servers/{id}/file", get(read_file).put(save_file))
        .route("/servers/{id}/backup", post(create_backup))
        .route("/servers/{id}/backups", get(list_backups))
        .route("/servers/{id}/backups/{filename}", get(download_backup))
        .route_layer(middleware::from_extractor_with_state::<RequireAuth, _>(
            state.clone(),
        ));

    let api = Router::new()
        .nest("/auth", auth)
        .merge(admin)
        .merge(protected)
        .with_state(state.clone());
    let app = Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../static/index.html")) }),
        )
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../static/app.css"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../static/app.js"),
                )
            }),
        )
        .nest("/api", api)
        .layer(middleware::from_fn(security_headers))
        .layer(TraceLayer::new_for_http());

    let bind = env::var("PANEL_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    info!("BlockHarbor listening on http://{bind}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);

fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            if key == name {
                Some(value.to_string())
            } else {
                None
            }
        })
}

fn random_token(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

async fn save_users(state: &AppState, users: &[UserAccount]) -> Result<()> {
    let tmp = state.users_file.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(users)?)?;
    #[cfg(unix)]
    {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(tmp, &state.users_file)?;
    Ok(())
}

fn password_hash(password: &str) -> Result<String> {
    let mut salt_bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt_bytes);
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .to_string())
}

fn password_matches(password: &str, encoded: &str) -> bool {
    PasswordHash::new(encoded).ok().is_some_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}

fn audit_event(state: &AppState, event: &str, actor: &str, detail: &str) {
    let path = state.data_dir.join("audit.jsonl");
    let record = json!({"time":Utc::now(),"event":event,"actor":actor,"detail":detail});
    let rotated = state.data_dir.join("audit.jsonl.1");
    if fs::metadata(&path)
        .map(|meta| meta.len() > 5 * 1024 * 1024)
        .unwrap_or(false)
    {
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{}", record);
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            if rotated.exists() {
                let _ = fs::set_permissions(&rotated, fs::Permissions::from_mode(0o600));
            }
        }
    }
}

async fn auth_status(State(state): State<AppState>) -> ApiResult {
    let count = state.users.read().await.len();
    Ok(Json(
        json!({"setup_required":count == 0,"user_count":count}),
    ))
}

async fn auth_setup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AuthRequest>,
) -> Response {
    if !same_origin_headers(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"Initial setup must be submitted from the BlockHarbor origin."})),
        )
            .into_response();
    }
    let username = body.username.trim();
    if !valid_username(username) || body.password.len() < 12 || body.password.len() > 256 {
        return ApiError::bad_request("Choose a username (3–32 letters, numbers, . _ -) and a password of at least 12 characters.").into_response();
    }
    let mut users = state.users.write().await;
    if !users.is_empty() {
        return ApiError::conflict("Initial setup has already been completed.").into_response();
    }
    let hashed = match password_hash(&body.password) {
        Ok(hash) => hash,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    let user = UserAccount {
        username: username.to_ascii_lowercase(),
        password_hash: hashed,
        role: "admin".into(),
        created_at: Utc::now(),
    };
    users.push(user);
    if let Err(error) = save_users(&state, &users).await {
        return ApiError::internal(error).into_response();
    }
    drop(users);
    audit_event(
        &state,
        "first_admin_created",
        username,
        "Initial account created",
    );
    match create_session_response(&state, username).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn valid_username(value: &str) -> bool {
    (3..=32).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

async fn create_session_response(state: &AppState, username: &str) -> Result<Response, ApiError> {
    let session_id = random_token(32);
    let csrf_token = random_token(24);
    let mut sessions = state.sessions.lock().await;
    sessions.retain(|_, session| session.expires_at > Instant::now());
    sessions.insert(
        session_id.clone(),
        Session {
            username: username.to_string(),
            csrf_token: csrf_token.clone(),
            expires_at: Instant::now() + SESSION_TTL,
        },
    );
    let secure = if state.cookie_secure { "; Secure" } else { "" };
    let cookie = format!(
        "bh_session={session_id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{secure}",
        SESSION_TTL.as_secs()
    );
    let mut response =
        Json(json!({"ok":true,"username":username,"csrf_token":csrf_token})).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn auth_login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<AuthRequest>,
) -> Response {
    if !same_origin_headers(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"Sign-in must be submitted from the BlockHarbor origin."})),
        )
            .into_response();
    }
    let key = peer.ip().to_string();
    {
        let mut attempts = state.login_attempts.lock().await;
        attempts.retain(|_, (_, started)| started.elapsed() < Duration::from_secs(300));
        if attempts.len() >= 4096
            && !attempts.contains_key(&key)
            && let Some(oldest_key) = attempts
                .iter()
                .min_by_key(|(_, (_, started))| *started)
                .map(|(ip, _)| ip.clone())
        {
            attempts.remove(&oldest_key);
        }
        if let Some((count, started)) = attempts.get(&key)
            && *count >= 10
            && started.elapsed() < Duration::from_secs(300)
        {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":"Too many login attempts. Wait five minutes and try again."})),
            )
                .into_response();
        }
    }
    let user = state
        .users
        .read()
        .await
        .iter()
        .find(|user| user.username.eq_ignore_ascii_case(body.username.trim()))
        .cloned();
    let valid = user
        .as_ref()
        .is_some_and(|user| password_matches(&body.password, &user.password_hash));
    if !valid {
        let mut attempts = state.login_attempts.lock().await;
        let entry = attempts.entry(key).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= Duration::from_secs(300) {
            *entry = (0, Instant::now());
        }
        entry.0 = entry.0.saturating_add(1);
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Username or password is incorrect."})),
        )
            .into_response();
    }
    state.login_attempts.lock().await.remove(&key);
    let username = user.unwrap().username;
    audit_event(&state, "login", &username, "Successful local login");
    match create_session_response(&state, &username).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn auth_logout(State(state): State<AppState>, request: Request) -> Response {
    if let Some(id) = cookie_value(request.headers(), "bh_session") {
        state.sessions.lock().await.remove(&id);
    }
    let mut response = Json(json!({"ok":true})).into_response();
    let secure = if state.cookie_secure { "; Secure" } else { "" };
    let cookie = format!("bh_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure}");
    if let Ok(value) = axum::http::HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

async fn current_session(state: &AppState, id: String) -> Option<(String, Session)> {
    let mut sessions = state.sessions.lock().await;
    let session = sessions.get(&id)?.clone();
    if session.expires_at <= Instant::now() {
        sessions.remove(&id);
        return None;
    }
    Some((id, session))
}

async fn auth_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = cookie_value(&headers, "bh_session") else {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "Authentication required".into(),
        ));
    };
    let session = {
        let mut sessions = state.sessions.lock().await;
        let Some(session) = sessions.get(&id).cloned() else {
            return Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "Authentication required".into(),
            ));
        };
        if session.expires_at <= Instant::now() {
            sessions.remove(&id);
            return Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "Authentication required".into(),
            ));
        }
        session
    };
    let role = state
        .users
        .read()
        .await
        .iter()
        .find(|user| user.username == session.username)
        .map(|user| user.role.clone())
        .unwrap_or_else(|| "member".into());
    Ok(Json(
        json!({"username":session.username,"role":role,"csrf_token":session.csrf_token}),
    ))
}

async fn allow_mutation(state: &AppState, username: &str) -> bool {
    let now = Instant::now();
    let mut limits = state.action_limits.lock().await;
    let entry = limits.entry(username.to_string()).or_insert((0, now));
    if entry.1.elapsed() >= Duration::from_secs(60) {
        *entry = (0, now);
    }
    if entry.0 >= 120 {
        return false;
    }
    entry.0 = entry.0.saturating_add(1);
    true
}

fn same_origin_headers(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let authority = url.authority();
    if authority.eq_ignore_ascii_case(host) {
        return true;
    }
    // Browsers may omit the default port from Origin but include it in Host.
    let Some(default_port) = url.port_or_known_default() else {
        return false;
    };
    let host_with_default = format!("{}:{default_port}", url.host_str().unwrap_or_default());
    host_with_default.eq_ignore_ascii_case(host)
}

impl FromRequestParts<AppState> for RequireAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let session_id = cookie_value(&parts.headers, "bh_session")
            .ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "Authentication required".into()))?;
        let Some((_, session)) = current_session(state, session_id).await else {
            return Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "Authentication required".into(),
            ));
        };
        let user_exists = state
            .users
            .read()
            .await
            .iter()
            .any(|user| user.username == session.username);
        if !user_exists {
            return Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "Account no longer exists".into(),
            ));
        }
        let method = parts.method.clone();
        if method != axum::http::Method::GET
            && method != axum::http::Method::HEAD
            && method != axum::http::Method::OPTIONS
        {
            if !allow_mutation(state, &session.username).await {
                return Err(ApiError(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Mutation rate limit reached. Wait one minute and try again.".into(),
                ));
            }
            if !same_origin_headers(&parts.headers) {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "Missing or mismatched Origin header; cross-origin request blocked".into(),
                ));
            }
            let csrf = parts
                .headers
                .get("x-csrf-token")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if csrf.is_empty() || csrf != session.csrf_token {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "CSRF validation failed. Refresh the panel and try again.".into(),
                ));
            }
        }
        parts.extensions.insert(session);
        Ok(Self)
    }
}

impl FromRequestParts<AppState> for RequireAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        RequireAuth::from_request_parts(parts, state).await?;
        let username = parts
            .extensions
            .get::<Session>()
            .map(|session| session.username.clone())
            .ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "Authentication required".into()))?;
        let is_admin = state
            .users
            .read()
            .await
            .iter()
            .any(|user| user.username == username && user.role == "admin");
        if !is_admin {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "Administrator permission required".into(),
            ));
        }
        Ok(Self)
    }
}

async fn security_headers(request: Request, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if is_api {
        headers.insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    headers.insert(
        "x-content-type-options",
        axum::http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "x-frame-options",
        axum::http::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        "permissions-policy",
        axum::http::HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static(
            "default-src 'self'; img-src 'self' https: data:; style-src 'self' https://cdn.jsdelivr.net; style-src-elem 'self' https://cdn.jsdelivr.net 'unsafe-inline'; style-src-attr 'unsafe-inline'; script-src 'self' https://cdn.jsdelivr.net; connect-src 'self' https://cdn.jsdelivr.net; font-src 'self' data: https://cdn.jsdelivr.net; worker-src 'self' blob: data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    );
    response
}

async fn list_audit(State(state): State<AppState>) -> ApiResult {
    let path = state.data_dir.join("audit.jsonl");
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(ApiError::internal(error)),
    };
    let events = content
        .lines()
        .rev()
        .take(250)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();
    Ok(Json(json!({"events":events,"limit":250})))
}

async fn list_users(State(state): State<AppState>) -> ApiResult {
    let users = state
        .users
        .read()
        .await
        .iter()
        .map(|user| json!({"username":user.username,"role":user.role,"created_at":user.created_at}))
        .collect::<Vec<_>>();
    Ok(Json(json!({"users":users})))
}

async fn create_user(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(body): Json<CreateUserRequest>,
) -> ApiResult {
    let username = body.username.trim();
    if !valid_username(username) || body.password.len() < 12 || body.password.len() > 256 {
        return Err(ApiError::bad_request(
            "Username must be 3–32 characters and password at least 12 characters.",
        ));
    }
    let role = body.role.unwrap_or_else(|| "member".into());
    if !matches!(role.as_str(), "admin" | "member") {
        return Err(ApiError::bad_request("Role must be admin or member."));
    }
    let mut users = state.users.write().await;
    if users
        .iter()
        .any(|user| user.username.eq_ignore_ascii_case(username))
    {
        return Err(ApiError::conflict("That username already exists."));
    }
    users.push(UserAccount {
        username: username.to_ascii_lowercase(),
        password_hash: password_hash(&body.password).map_err(ApiError::internal)?,
        role: role.clone(),
        created_at: Utc::now(),
    });
    save_users(&state, &users)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "user_created",
        &session.username,
        &format!("{username}:{role}"),
    );
    Ok(Json(json!({"ok":true,"username":username,"role":role})))
}

async fn delete_user(
    State(state): State<AppState>,
    AxumPath(username): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    let actor = session.username;
    let mut users = state.users.write().await;
    if users.iter().filter(|user| user.role == "admin").count() <= 1
        && users
            .iter()
            .any(|user| user.username == username && user.role == "admin")
    {
        return Err(ApiError::conflict(
            "You cannot delete the last administrator.",
        ));
    }
    let before = users.len();
    users.retain(|user| !user.username.eq_ignore_ascii_case(&username));
    if users.len() == before {
        return Err(ApiError::not_found("User not found."));
    }
    save_users(&state, &users)
        .await
        .map_err(ApiError::internal)?;
    drop(users);
    let mut sessions = state.sessions.lock().await;
    sessions.retain(|_, session| !session.username.eq_ignore_ascii_case(&username));
    audit_event(&state, "user_deleted", &actor, &username);
    Ok(Json(json!({"ok":true})))
}

async fn change_password(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(body): Json<Value>,
) -> ApiResult {
    let old = body
        .get("current_password")
        .and_then(Value::as_str)
        .unwrap_or("");
    let new = body
        .get("new_password")
        .and_then(Value::as_str)
        .unwrap_or("");
    if new.len() < 12 || new.len() > 256 {
        return Err(ApiError::bad_request(
            "New password must be at least 12 characters.",
        ));
    }
    let mut users = state.users.write().await;
    let user = users
        .iter_mut()
        .find(|user| user.username == session.username)
        .ok_or_else(|| ApiError::not_found("Account not found"))?;
    if !password_matches(old, &user.password_hash) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "Current password is incorrect".into(),
        ));
    }
    user.password_hash = password_hash(new).map_err(ApiError::internal)?;
    save_users(&state, &users)
        .await
        .map_err(ApiError::internal)?;
    drop(users);
    // Keep the current browser session, revoke the user's other sessions.
    let mut sessions = state.sessions.lock().await;
    sessions.retain(|_, active| {
        active.username != session.username || active.csrf_token == session.csrf_token
    });
    audit_event(
        &state,
        "password_changed",
        &session.username,
        "Account password updated; other sessions revoked",
    );
    Ok(Json(json!({"ok":true})))
}

async fn get_curseforge_status(State(state): State<AppState>) -> ApiResult {
    let configured = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .as_ref()
        .is_some_and(|key| !key.is_empty())
        || env::var("CURSEFORGE_API_KEY").is_ok();
    Ok(Json(json!({"configured":configured})))
}

async fn save_curseforge_key(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(body): Json<CurseForgeKeyRequest>,
) -> ApiResult {
    let key = body.api_key.trim();
    if key.len() < 20 || key.len() > 512 {
        return Err(ApiError::bad_request(
            "That does not look like a valid CurseForge API key.",
        ));
    }
    let mut settings = state.provider_settings.write().await;
    settings.curseforge_api_key = Some(key.to_string());
    let tmp = state.provider_file.with_extension("json.tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(&*settings).map_err(ApiError::internal)?,
    )
    .map_err(ApiError::internal)?;
    #[cfg(unix)]
    {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(ApiError::internal)?;
    }
    fs::rename(tmp, &state.provider_file).map_err(ApiError::internal)?;
    audit_event(
        &state,
        "curseforge_key_saved",
        &session.username,
        "API key updated",
    );
    Ok(Json(json!({"ok":true,"configured":true})))
}

async fn persist_config(state: &AppState, config: AppConfig) -> Result<()> {
    let path = state.config_file.clone();
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(&config)?;
    tokio::fs::write(&tmp, bytes).await?;
    #[cfg(unix)]
    {
        tokio::fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).await?;
    }
    tokio::fs::rename(tmp, path).await?;
    Ok(())
}

async fn overview(State(state): State<AppState>) -> ApiResult {
    let (server_count, running) = {
        let config = state.config.read().await;
        let runtime = state.runtime.lock().await;
        let running = config
            .servers
            .iter()
            .filter(|s| runtime.get(&s.id).and_then(|r| r.pid).is_some())
            .count();
        (config.servers.len(), running)
    };
    let mut sys = state.system.lock().await;
    sys.refresh_memory();
    sys.refresh_cpu_usage();
    let total = sys.total_memory();
    let used = sys.used_memory();
    Ok(Json(json!({
        "server_count": server_count, "running_count": running,
        "cpu_percent": sys.global_cpu_usage(),
        "memory_used": used, "memory_total": total,
        "memory_percent": if total > 0 { (used as f64 / total as f64) * 100.0 } else { 0.0 }
    })))
}

fn push_diagnostic_check(checks: &mut Vec<Value>, level: &str, title: &str, detail: String) {
    checks.push(json!({"level": level, "title": title, "detail": detail}));
}

async fn doctor_summary(State(state): State<AppState>) -> ApiResult {
    let mut checks: Vec<Value> = Vec::new();

    let config = state.config.read().await.clone();
    let users = state.users.read().await.clone();
    let admin_count = users.iter().filter(|user| user.role == "admin").count();
    let running_count = {
        let runtime = state.runtime.lock().await;
        config
            .servers
            .iter()
            .filter(|server| runtime.get(&server.id).and_then(|rt| rt.pid).is_some())
            .count()
    };
    if admin_count == 0 {
        push_diagnostic_check(
            &mut checks,
            "danger",
            "No administrator account",
            "Create an administrator account before using the panel.".into(),
        );
    } else {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Administrator account configured",
            format!("{admin_count} administrator account(s) are registered."),
        );
    }

    let probe_dir = |directory: &Path| -> Result<()> {
        fs::create_dir_all(directory)?;
        let probe = directory.join(format!(".doctor-write-{}", Uuid::new_v4()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(b"BlockHarbor Doctor write test")?;
        file.sync_all()?;
        drop(file);
        fs::remove_file(probe)?;
        Ok(())
    };
    match probe_dir(&state.data_dir) {
        Ok(()) => push_diagnostic_check(
            &mut checks,
            "good",
            "Panel data directory writable",
            "BlockHarbor can create and remove a temporary file in its data directory.".into(),
        ),
        Err(error) => push_diagnostic_check(
            &mut checks,
            "danger",
            "Panel data directory is not writable",
            format!("Check ownership and free disk space: {error}"),
        ),
    }
    match probe_dir(&state.data_dir.join("backups")) {
        Ok(()) => push_diagnostic_check(
            &mut checks,
            "good",
            "Backup storage writable",
            "The backup directory accepts new files.".into(),
        ),
        Err(error) => push_diagnostic_check(
            &mut checks,
            "danger",
            "Backup storage is not writable",
            format!("Backups may fail. Check permissions and available disk space: {error}"),
        ),
    }

    #[cfg(unix)]
    for (label, path) in [
        ("Panel configuration", &state.config_file),
        ("User database", &state.users_file),
        ("Provider credentials", &state.provider_file),
    ] {
        if path.exists() {
            match fs::metadata(path) {
                Ok(metadata) if metadata.permissions().mode() & 0o077 == 0 => push_diagnostic_check(&mut checks, "good", label, "File permissions are restricted to the owner.".into()),
                Ok(_) => push_diagnostic_check(&mut checks, "warn", label, "File permissions allow group or other access. Restrict this file to mode 0600.".into()),
                Err(error) => push_diagnostic_check(&mut checks, "warn", label, format!("Could not inspect file permissions: {error}")),
            }
        }
    }

    let bind = env::var("PANEL_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into());
    match bind.parse::<SocketAddr>() {
        Ok(address) if address.ip().is_loopback() => push_diagnostic_check(
            &mut checks,
            "good",
            "Panel bound to loopback",
            format!(
                "The panel listens on {address}; remote access requires an explicit proxy or tunnel."
            ),
        ),
        Ok(address) => {
            let secure = state.cookie_secure;
            push_diagnostic_check(
                &mut checks,
                if secure { "warn" } else { "danger" },
                "Panel listens on a non-loopback address",
                format!(
                    "The panel listens on {address}. It does not terminate TLS itself. Restrict access with a firewall and trusted HTTPS reverse proxy; set secure cookies only when HTTPS is correctly terminated."
                ),
            );
        }
        Err(_) => push_diagnostic_check(
            &mut checks,
            "warn",
            "Panel bind setting is unusual",
            "PANEL_BIND could not be parsed as a socket address.".into(),
        ),
    }

    let unreadable_import_roots: Vec<String> = state
        .import_roots
        .iter()
        .filter(|root| !root.as_path().is_dir() || fs::read_dir(root.as_path()).is_err())
        .map(|root| root.display().to_string())
        .collect();
    if unreadable_import_roots.is_empty() {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Import roots accessible",
            format!(
                "All {} configured import root(s) are readable.",
                state.import_roots.len()
            ),
        );
    } else {
        push_diagnostic_check(
            &mut checks,
            "warn",
            "Some import roots are unavailable",
            format!(
                "These paths cannot be read: {}. Check the service account permissions and PANEL_IMPORT_ROOTS.",
                unreadable_import_roots.join(", ")
            ),
        );
    }

    let mut missing_servers = Vec::new();
    for server in &config.servers {
        if !server.workdir.is_dir() {
            missing_servers.push(server.name.clone());
        }
    }
    if missing_servers.is_empty() {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Registered server directories",
            format!(
                "All {} registered server directories exist.",
                config.servers.len()
            ),
        );
    } else {
        push_diagnostic_check(
            &mut checks,
            "danger",
            "Missing server directories",
            format!(
                "{} server folder(s) are missing: {}.",
                missing_servers.len(),
                missing_servers.join(", ")
            ),
        );
    }

    let mut backup_count = 0usize;
    let mut backup_bytes = 0u64;
    let mut latest_backup: Option<std::time::SystemTime> = None;
    for server in &config.servers {
        let directory = state.data_dir.join("backups").join(&server.id);
        for entry in fs::read_dir(directory)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
        {
            let path = entry.path();
            if !entry.file_type().map(|ty| ty.is_file()).unwrap_or(false) {
                continue;
            }
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".tar.gz"))
                && let Ok(metadata) = entry.metadata()
            {
                backup_count += 1;
                backup_bytes = backup_bytes.saturating_add(metadata.len());
                if let Ok(modified) = metadata.modified()
                    && latest_backup
                        .map(|previous| modified > previous)
                        .unwrap_or(true)
                {
                    latest_backup = Some(modified);
                }
            }
        }
    }
    if backup_count == 0 {
        push_diagnostic_check(&mut checks, "warn", "No backups found", "Create a backup before upgrading server software, installing untrusted plugins or changing world settings.".into());
    } else {
        let age = latest_backup
            .and_then(|time| time.elapsed().ok())
            .map(|duration| duration.as_secs() / 3600);
        if age.is_some_and(|hours| hours > 7 * 24) {
            push_diagnostic_check(
                &mut checks,
                "warn",
                "Latest backup is older than seven days",
                format!(
                    "Found {backup_count} backup archive(s), totaling {}. Create a fresh backup.",
                    backup_bytes
                ),
            );
        } else {
            push_diagnostic_check(
                &mut checks,
                "good",
                "Backup archives found",
                format!(
                    "Found {backup_count} archive(s), totaling {}.",
                    backup_bytes
                ),
            );
        }
    }

    let curseforge_configured = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .as_ref()
        .is_some_and(|key| !key.trim().is_empty());
    push_diagnostic_check(
        &mut checks,
        "info",
        "CurseForge integration",
        if curseforge_configured {
            "An administrator has configured a CurseForge API key.".into()
        } else {
            "CurseForge is optional and not configured. Modrinth remains available without a key."
                .into()
        },
    );

    let mut host = state.system.lock().await;
    host.refresh_memory();
    host.refresh_cpu_usage();
    let host_cpu = host.global_cpu_usage();
    let total_memory = host.total_memory();
    let available_memory = host.available_memory();
    drop(host);
    if host_cpu >= 95.0 {
        push_diagnostic_check(
            &mut checks,
            "warn",
            "Host CPU under heavy load",
            format!(
                "Whole-machine CPU usage is about {host_cpu:.0}%. Check other processes before blaming a Minecraft server."
            ),
        );
    } else {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Host CPU load",
            format!("Whole-machine CPU usage is about {host_cpu:.0}%."),
        );
    }
    if total_memory > 0 {
        let available_pct = available_memory as f64 / total_memory as f64 * 100.0;
        if available_pct < 10.0 {
            push_diagnostic_check(
                &mut checks,
                "danger",
                "Very low available host memory",
                format!("Only about {available_pct:.0}% of physical RAM is currently available."),
            );
        } else if available_pct < 20.0 {
            push_diagnostic_check(
                &mut checks,
                "warn",
                "Host memory headroom is low",
                format!("About {available_pct:.0}% of physical RAM is available."),
            );
        } else {
            push_diagnostic_check(
                &mut checks,
                "good",
                "Host memory headroom",
                format!("About {available_pct:.0}% of physical RAM is available."),
            );
        }
    }

    let good = checks
        .iter()
        .filter(|check| check["level"] == "good")
        .count();
    let warn = checks
        .iter()
        .filter(|check| check["level"] == "warn")
        .count();
    let danger = checks
        .iter()
        .filter(|check| check["level"] == "danger")
        .count();
    let info = checks
        .iter()
        .filter(|check| check["level"] == "info")
        .count();
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "servers": config.servers.len(),
        "running": running_count,
        "good": good,
        "warn": warn,
        "danger": danger,
        "info": info,
        "backup_count": backup_count,
        "backup_bytes": backup_bytes,
        "checks": checks
    })))
}

async fn list_servers(State(state): State<AppState>) -> ApiResult {
    let config = state.config.read().await;
    let runtime = state.runtime.lock().await;
    let mut servers = Vec::new();
    for def in &config.servers {
        let rt = runtime.get(&def.id);
        let pid = rt.and_then(|r| r.pid);
        let uptime = rt.and_then(|r| r.started.map(|s| s.elapsed().as_secs()));
        servers.push(ServerView {
            id: def.id.clone(),
            name: def.name.clone(),
            status: if pid.is_some() {
                "online".into()
            } else {
                "offline".into()
            },
            pid,
            uptime_seconds: uptime,
            software: if def.software.is_empty() {
                "Imported Java server".into()
            } else {
                def.software.clone()
            },
            auto_allocate: def.auto_allocate,
            is_native: def.executable.is_some(),
            current_rss_bytes: rt.map(|r| r.current_rss_bytes).unwrap_or(0),
            peak_rss_bytes: rt.map(|r| r.peak_rss_bytes).unwrap_or(0),
            configured_heap_mib: arg_xmx_mib(&def.args).unwrap_or(0),
            current_cpu_percent: rt.map(|r| r.current_cpu_percent).unwrap_or(0.0),
            tps_1m: rt.and_then(|r| r.tps_1m),
            mspt: rt.and_then(|r| r.mspt),
            minecraft_version: def.minecraft_version.clone(),
            software_version: def.software_version.clone(),
            recommended_java: def.recommended_java,
        });
    }
    Ok(Json(json!(servers)))
}

async fn get_definition(
    state: &AppState,
    id: &str,
) -> std::result::Result<ServerDefinition, ApiError> {
    state
        .config
        .read()
        .await
        .servers
        .iter()
        .find(|s| s.id == id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("Server not found"))
}

async fn start_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    let pid = launch_for_id(&state, &id).await?;
    audit_event(&state, "server_started", &session.username, &id);
    Ok(Json(json!({"ok":true,"pid":pid})))
}

fn spawn_log_reader<R>(state: AppState, id: String, reader: R)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            append_log(&state, &id, line).await;
        }
    });
}

async fn append_log(state: &AppState, id: &str, text: String) {
    let line = LogLine {
        time: Local::now().format("%H:%M:%S").to_string(),
        text: text.clone(),
    };
    let mut runtime = state.runtime.lock().await;
    if let Some(rt) = runtime.get_mut(id) {
        if text.contains("Can't keep up") || text.to_ascii_lowercase().contains("overloaded") {
            rt.lag_warnings = rt.lag_warnings.saturating_add(1);
        }
        if text.contains("TPS from last 1m")
            && let Some(numbers) = text.rsplit(':').next()
            && let Some(first) = numbers
                .split(',')
                .next()
                .and_then(|value| value.trim().parse::<f32>().ok())
        {
            rt.tps_1m = Some(first.clamp(0.0, 20.0));
        }
        if let Some(value) = parse_mspt(&text) {
            rt.mspt = Some(value);
        }
        rt.logs.push_back(line);
        while rt.logs.len() > MAX_LOG_LINES {
            rt.logs.pop_front();
        }
    }
}

fn parse_mspt(text: &str) -> Option<f32> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("server tick times") {
        let values = text.split_once(':')?.1;
        let first_window = values.split(',').next()?.trim();
        let triplet = first_window.split_whitespace().last()?;
        return triplet.split('/').next()?.parse::<f32>().ok();
    }
    if (lower.contains("mean tick time") || lower.contains("average mspt")) && lower.contains("ms")
    {
        let end = lower.find("ms")?;
        return lower[..end]
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .rfind(|part| !part.is_empty())?
            .parse::<f32>()
            .ok();
    }
    None
}

async fn stop_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    stop_id(&state, &id).await?;
    audit_event(&state, "server_stopped", &session.username, &id);
    Ok(Json(json!({"ok":true,"stopped":true})))
}

async fn stop_id(state: &AppState, id: &str) -> std::result::Result<(), ApiError> {
    let (pid, stdin) = {
        let runtime = state.runtime.lock().await;
        let rt = runtime
            .get(id)
            .ok_or_else(|| ApiError::conflict("Server is not running"))?;
        let pid = rt
            .pid
            .ok_or_else(|| ApiError::conflict("Server is not running"))?;
        (pid, rt.stdin.clone())
    };
    if let Some(stdin) = stdin {
        let mut input = stdin.lock().await;
        let _ = input.write_all(b"stop\n").await;
        let _ = input.flush().await;
    }
    for _ in 0..30 {
        if !is_running(state, id).await {
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
    for _ in 0..8 {
        if !is_running(state, id).await {
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
    for _ in 0..6 {
        if !is_running(state, id).await {
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err(ApiError::conflict(
        "The process did not exit; refusing to start a second copy",
    ))
}

async fn is_running(state: &AppState, id: &str) -> bool {
    state
        .runtime
        .lock()
        .await
        .get(id)
        .and_then(|r| r.pid)
        .is_some()
}

async fn restart_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    if is_running(&state, &id).await {
        stop_id(&state, &id).await?;
    }
    launch_for_id(&state, &id).await?;
    audit_event(&state, "server_restarted", &session.username, &id);
    Ok(Json(json!({"ok":true,"restarted":true})))
}

async fn launch_for_id(state: &AppState, id: &str) -> std::result::Result<u32, ApiError> {
    // Serialize startup attempts per server. The lock is held until the child
    // has been spawned and its runtime entry has been registered.
    let start_lock = {
        let mut locks = state.start_locks.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let _start_guard = start_lock.lock().await;

    if is_running(state, id).await {
        return Err(ApiError::conflict("This server is already running."));
    }
    let def = get_definition(state, id).await?;
    let workdir = fs::canonicalize(&def.workdir)
        .map_err(|_| ApiError::bad_request("Server directory does not exist"))?;
    let executable = def.executable.as_deref().unwrap_or(&def.java);
    let mut cmd = Command::new(executable);
    // Do not leak panel credentials or configuration into server/plugin
    // processes. Preserve only the small set of conventional runtime vars.
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "TMPDIR",
        "JAVA_HOME",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.args(&def.args)
        .current_dir(&workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::bad_request(format!("Could not launch server: {e}")))?;
    let pid = child
        .id()
        .ok_or_else(|| ApiError::internal("Could not read child PID"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ApiError::internal("Could not open server stdin"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    state.runtime.lock().await.insert(
        id.to_string(),
        Runtime {
            pid: Some(pid),
            stdin: Some(Arc::new(Mutex::new(stdin))),
            started: Some(Instant::now()),
            logs: VecDeque::new(),
            current_rss_bytes: 0,
            peak_rss_bytes: 0,
            current_cpu_percent: 0.0,
            last_cpu_ticks: None,
            last_cpu_sample: None,
            tps_1m: None,
            mspt: None,
            lag_warnings: 0,
        },
    );
    if let Some(out) = stdout {
        spawn_log_reader(state.clone(), id.to_string(), out);
    }
    if let Some(err) = stderr {
        spawn_log_reader(state.clone(), id.to_string(), err);
    }
    let state2 = state.clone();
    let id2 = id.to_string();
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_secs(2)).await;
            // Sample process RSS regularly; Allocate intentionally uses peak RSS, not Xmx.
            let rss = process_rss_bytes(pid);
            let cpu_ticks = process_cpu_ticks(pid);
            {
                let mut runtime = state2.runtime.lock().await;
                if let Some(rt) = runtime.get_mut(&id2) {
                    if let Some(value) = rss {
                        rt.current_rss_bytes = value;
                        rt.peak_rss_bytes = rt.peak_rss_bytes.max(value);
                    }
                    if let Some(ticks) = cpu_ticks {
                        let now = Instant::now();
                        if let (Some(previous), Some(sampled)) =
                            (rt.last_cpu_ticks, rt.last_cpu_sample)
                        {
                            let elapsed = now.duration_since(sampled).as_secs_f32().max(0.001);
                            rt.current_cpu_percent =
                                ticks.saturating_sub(previous) as f32 / (100.0 * elapsed) * 100.0;
                        }
                        rt.last_cpu_ticks = Some(ticks);
                        rt.last_cpu_sample = Some(now);
                    }
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    info!(server=%id2, %status, "Server process exited");
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(server=%id2, %error, "Unable to poll server process");
                    break;
                }
            }
        }
        let peak = {
            let mut runtime = state2.runtime.lock().await;
            if let Some(rt) = runtime.get_mut(&id2) {
                let p = rt.peak_rss_bytes;
                rt.pid = None;
                rt.stdin = None;
                rt.started = None;
                rt.current_rss_bytes = 0;
                p
            } else {
                0
            }
        };
        if peak > 0 {
            apply_auto_allocation(&state2, &id2, peak).await;
        }
    });
    Ok(pid)
}

fn process_rss_bytes(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(kib.saturating_mul(1024))
}

fn process_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat.get(close + 1..)?.split_whitespace().collect();
    let user = fields.get(11)?.parse::<u64>().ok()?;
    let system = fields.get(12)?.parse::<u64>().ok()?;
    Some(user.saturating_add(system))
}

fn parse_java_memory_arg(args: &[String], prefix: &str) -> Option<u64> {
    let value = args.iter().find_map(|arg| arg.strip_prefix(prefix))?;
    let (number, unit) = value.split_at(
        value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len()),
    );
    let amount = number.parse::<u64>().ok()?;
    match unit.to_ascii_lowercase().as_str() {
        "g" | "gb" => Some(amount.saturating_mul(1024)),
        "m" | "mb" => Some(amount),
        "k" | "kb" => Some(amount / 1024),
        "" => Some(amount / (1024 * 1024)),
        _ => None,
    }
}

fn arg_xmx_mib(args: &[String]) -> Option<u64> {
    parse_java_memory_arg(args, "-Xmx")
}
fn arg_xms_mib(args: &[String]) -> Option<u64> {
    parse_java_memory_arg(args, "-Xms")
}

fn parse_java_major_from_output(output: &str) -> Option<u64> {
    let line = output.lines().find(|line| {
        line.to_ascii_lowercase().contains("version")
            || line.to_ascii_lowercase().contains("openjdk")
    })?;
    let token = line
        .split(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .find(|part| part.chars().any(|ch| ch.is_ascii_digit()))?;
    let mut parts = token.split('.');
    let first = parts.next()?.parse::<u64>().ok()?;
    if first == 1 {
        parts.next()?.parse::<u64>().ok()
    } else {
        Some(first)
    }
}

async fn apply_auto_allocation(state: &AppState, id: &str, peak_rss: u64) {
    let mut config = state.config.write().await;
    let Some(index) = config.servers.iter().position(|server| server.id == id) else {
        return;
    };
    if !config.servers[index].auto_allocate || config.servers[index].executable.is_some() {
        return;
    }
    let mut system = state.system.lock().await;
    system.refresh_memory();
    let total_mib = (system.total_memory() / (1024 * 1024)).max(512);
    let reserve_mib = (total_mib / 5).max(1024);
    let host_budget = total_mib.saturating_sub(reserve_mib);
    let other_allocations: u64 = config
        .servers
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, server)| arg_xmx_mib(&server.args).unwrap_or(1024))
        .sum();
    let this_budget = host_budget.saturating_sub(other_allocations);
    let observed_mib = peak_rss / (1024 * 1024);
    let requested_mib = observed_mib.saturating_add(512);
    let target_mib = requested_mib.min(this_budget);
    if target_mib < observed_mib.saturating_add(128) {
        return;
    }
    let server = &mut config.servers[index];
    server.args.retain(|arg| !arg.starts_with("-Xmx"));
    let flag = format!("-Xmx{target_mib}M");
    let insert_at = server
        .args
        .iter()
        .position(|arg| arg == "-jar")
        .unwrap_or(0);
    server.args.insert(insert_at, flag);
    let snapshot = config.clone();
    drop(system);
    drop(config);
    if let Err(error) = persist_config(state, snapshot).await {
        warn!(server=%id, %error, "Could not persist BlockHarbor Allocate recommendation");
    }
}

async fn send_command(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<CommandRequest>,
) -> ApiResult {
    let command = body.command.trim();
    if command.is_empty()
        || command.len() > 2048
        || command.chars().any(|c| matches!(c, '\n' | '\r' | '\0'))
    {
        return Err(ApiError::bad_request(
            "Enter one command (maximum 2048 characters)",
        ));
    }
    let stdin = state
        .runtime
        .lock()
        .await
        .get(&id)
        .and_then(|r| r.stdin.clone())
        .ok_or_else(|| ApiError::conflict("Server is not running"))?;
    let mut input = stdin.lock().await;
    input
        .write_all(command.as_bytes())
        .await
        .map_err(ApiError::internal)?;
    input.write_all(b"\n").await.map_err(ApiError::internal)?;
    input.flush().await.map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_command_sent",
        &session.username,
        &format!("server={id}; command_length={}", command.len()),
    );
    Ok(Json(json!({"ok":true})))
}

async fn get_logs(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> ApiResult {
    let runtime = state.runtime.lock().await;
    let lines = runtime
        .get(&id)
        .map(|r| r.logs.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(Json(json!(lines)))
}

async fn import_crafty(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(body): Json<ImportRequest>,
) -> ApiResult {
    let name = body.name.trim().to_string();
    if name.is_empty() || name.len() > 48 {
        return Err(ApiError::bad_request("Server name must be 1–48 characters"));
    }
    if body.java.trim().is_empty() {
        return Err(ApiError::bad_request("Java executable is required"));
    }
    if body.args.is_empty() || body.args.len() > 80 || body.args.iter().any(|a| a.len() > 2048) {
        return Err(ApiError::bad_request(
            "Provide 1–80 startup arguments, one argument per line",
        ));
    }
    if body.args.iter().any(|a| a.contains('\0')) {
        return Err(ApiError::bad_request(
            "Startup arguments contain an invalid character",
        ));
    }
    let source = fs::canonicalize(&body.source)
        .map_err(|_| ApiError::bad_request("Source folder does not exist or is inaccessible"))?;
    if !source.is_dir() {
        return Err(ApiError::bad_request("Source must be a directory"));
    }
    let panel_data = fs::canonicalize(&state.data_dir).map_err(ApiError::internal)?;
    let panel_servers =
        fs::canonicalize(state.data_dir.join("servers")).map_err(ApiError::internal)?;
    if source.starts_with(&panel_data)
        || panel_data.starts_with(&source)
        || panel_servers == source
        || panel_servers.starts_with(&source)
    {
        return Err(ApiError::bad_request(
            "Do not import from or into BlockHarbor's own data directory.",
        ));
    }
    let looks_like_minecraft = source.join("server.properties").is_file()
        || fs::read_dir(&source)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
            });
    if !looks_like_minecraft {
        return Err(ApiError::bad_request(
            "This folder does not look like a Minecraft server root (no server.properties or top-level .jar found). Select the actual server folder.",
        ));
    }
    let mut allowed = false;
    for root in &state.import_roots {
        if let Ok(root) = fs::canonicalize(root)
            && source.starts_with(root)
        {
            allowed = true;
            break;
        }
    }
    if !allowed {
        return Err(ApiError::bad_request(
            "Source is outside PANEL_IMPORT_ROOTS. Add its parent folder to that setting and restart BlockHarbor.",
        ));
    }
    let id = Uuid::new_v4().to_string();
    let target = state.data_dir.join("servers").join(&id);
    let staging = state
        .data_dir
        .join("servers")
        .join(format!(".{id}.importing"));
    let source_copy = source.clone();
    let staging_copy = staging.clone();
    tokio::task::spawn_blocking(move || copy_tree(&source_copy, &staging_copy))
        .await
        .map_err(ApiError::internal)??;
    fs::rename(&staging, &target).map_err(ApiError::internal)?;
    let mut args = body.args;
    // If the form's default server.jar placeholder was left in place and there is
    // exactly one top-level jar, select that jar automatically.
    if let Some(index) = args.iter().position(|arg| arg == "server.jar") {
        let mut jars: Vec<String> = fs::read_dir(&source)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().map(|ty| ty.is_file()).unwrap_or(false))
            .filter_map(|entry| {
                let path = entry.path();
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .filter(|ext| ext.eq_ignore_ascii_case("jar"))
                    .and_then(|_| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().to_string())
                    })
            })
            .collect();
        jars.sort();
        if jars.len() == 1 {
            args[index] = jars.remove(0);
        }
    }
    let def = ServerDefinition {
        id: id.clone(),
        name: name.clone(),
        workdir: target,
        java: body.java,
        args,
        created_at: Utc::now(),
        software: "Imported Java server".into(),
        executable: None,
        auto_allocate: false,
        minecraft_version: String::new(),
        software_version: String::new(),
        recommended_java: None,
    };
    let config_copy = {
        let mut config = state.config.write().await;
        config.servers.push(def);
        config.clone()
    };
    persist_config(&state, config_copy)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_imported",
        &session.username,
        &name.to_string(),
    );
    Ok(Json(
        json!({"ok":true,"id":id,"message":"Files imported. Review the startup arguments, then start the server."}),
    ))
}

async fn create_server(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    mut multipart: Multipart,
) -> ApiResult {
    let mut name = String::new();
    let mut software = String::new();
    let mut game_version = String::new();
    let mut java = default_java();
    let mut memory_mib: u64 = 4096;
    let mut eula_accepted = false;
    let mut auto_allocate = false;
    let mut upload_name = String::new();
    let mut upload_bytes: Option<Vec<u8>> = None;
    while let Some(field) = multipart.next_field().await.map_err(ApiError::internal)? {
        let field_name = field.name().unwrap_or_default().to_string();
        if field_name == "upload" {
            upload_name = field.file_name().unwrap_or("server-upload").to_string();
            let bytes = field.bytes().await.map_err(ApiError::internal)?;
            if bytes.is_empty() || bytes.len() > 512 * 1024 * 1024 {
                return Err(ApiError::bad_request(
                    "Upload must be between 1 byte and 512 MiB.",
                ));
            }
            upload_bytes = Some(bytes.to_vec());
        } else {
            let value = field.text().await.map_err(ApiError::internal)?;
            match field_name.as_str() {
                "name" => name = value.trim().to_string(),
                "software" => software = value.trim().to_string(),
                "game_version" => game_version = value.trim().to_string(),
                "java" => java = value.trim().to_string(),
                "memory_mib" => memory_mib = value.trim().parse().unwrap_or(0),
                "eula_accepted" => eula_accepted = value == "true",
                "auto_allocate" => auto_allocate = value == "true",
                _ => {}
            }
        }
    }
    if name.is_empty() || name.len() > 48 {
        return Err(ApiError::bad_request(
            "Server name must be 1–48 characters.",
        ));
    }
    if !(512..=131072).contains(&memory_mib) {
        return Err(ApiError::bad_request(
            "Memory must be between 512 MiB and 131072 MiB.",
        ));
    }
    let native = matches!(
        software.as_str(),
        "Pumpkin"
            | "Calcite"
            | "BeichenMC"
            | "Soulshale"
            | "gritmc"
            | "Coral"
            | "Infrarust"
            | "Temper"
            | "Spinel"
            | "Steel MC"
            | "PicoLimbo"
            | "KittyMC"
            | "Oxide"
            | "PKMC"
            | "FerrumC"
            | "Hyperion"
            | "Cactus"
            | "Valence"
            | "Bamboo"
            | "MCHPRS"
            | "Feather"
    );
    let known_java = matches!(
        software.as_str(),
        "Paper" | "Purpur" | "Folia" | "Fabric" | "Forge" | "NeoForge" | "Quilt"
    );
    if !native && !known_java {
        return Err(ApiError::bad_request(
            "Choose a supported server software entry.",
        ));
    }
    if !eula_accepted {
        return Err(ApiError::bad_request(
            "You must confirm Minecraft's EULA before creating a server.",
        ));
    }
    if !native && java.trim().is_empty() {
        return Err(ApiError::bad_request("Java executable is required."));
    }
    let bytes = upload_bytes.ok_or_else(|| {
        ApiError::bad_request("Choose the server JAR or native server binary to upload.")
    })?;
    let filename = safe_filename(&upload_name);
    if native && filename.is_empty() {
        return Err(ApiError::bad_request(
            "Could not determine the uploaded binary filename.",
        ));
    }
    if !native && !upload_name.to_ascii_lowercase().ends_with(".jar") {
        return Err(ApiError::bad_request(
            "Java server software must be uploaded as a .jar file.",
        ));
    }

    let id = Uuid::new_v4().to_string();
    let workdir = state.data_dir.join("servers").join(&id);
    fs::create_dir_all(&workdir).map_err(ApiError::internal)?;
    fs::write(
        workdir.join("eula.txt"),
        "# Accepted through BlockHarbor's server creation flow.\neula=true\n",
    )
    .map_err(ApiError::internal)?;
    let executable = if native {
        let path = workdir.join("server");
        fs::write(&path, &bytes).map_err(ApiError::internal)?;
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&path)
                .map_err(ApiError::internal)?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).map_err(ApiError::internal)?;
        }
        Some(path.to_string_lossy().to_string())
    } else {
        fs::write(workdir.join("server.jar"), &bytes).map_err(ApiError::internal)?;
        let properties = "# Generated by BlockHarbor\nserver-port=25565\nmax-players=20\nview-distance=8\nsimulation-distance=6\nmotd=A Minecraft Server\nonline-mode=true\nenable-command-block=false\nsync-chunk-writes=true\n".to_string();
        fs::write(workdir.join("server.properties"), properties).map_err(ApiError::internal)?;
        None
    };
    let args = if native {
        Vec::new()
    } else {
        vec![
            "-Xms512M".into(),
            format!("-Xmx{memory_mib}M"),
            "-XX:+UseG1GC".into(),
            "-XX:+ParallelRefProcEnabled".into(),
            "-jar".into(),
            "server.jar".into(),
            "--nogui".into(),
        ]
    };
    let def = ServerDefinition {
        id: id.clone(),
        name,
        workdir: workdir.clone(),
        java,
        args,
        created_at: Utc::now(),
        software: software.clone(),
        executable,
        auto_allocate,
        minecraft_version: game_version.clone(),
        software_version: "Uploaded native build".into(),
        recommended_java: None,
    };
    let snapshot = {
        let mut config = state.config.write().await;
        config.servers.push(def);
        config.clone()
    };
    persist_config(&state, snapshot)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_created_from_upload",
        &session.username,
        &format!("{} {}", software, game_version),
    );
    Ok(Json(
        json!({"ok":true,"id":id,"message":"Server created. Review its files and startup settings before making it public."}),
    ))
}

#[derive(Clone)]
struct ServerArtifact {
    url: String,
    filename: String,
    software_version: String,
    installer: String,
    allowed_domain: &'static str,
    expected_sha256: Option<String>,
}

fn metadata_client() -> Result<reqwest::Client, ApiError> {
    let version = env!("CARGO_PKG_VERSION");
    let user_agent = match env::var("PANEL_CONTACT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(contact) => format!("BlockHarbor/{version} ({contact})"),
        None => {
            format!("BlockHarbor/{version} (self-hosted Minecraft server panel; set PANEL_CONTACT)")
        }
    };
    reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(ApiError::internal)
}

async fn json_get(client: &reqwest::Client, url: &str) -> Result<Value, ApiError> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|error| {
            ApiError::bad_request(format!("Upstream metadata request failed: {error}"))
        })?;
    response.json::<Value>().await.map_err(ApiError::internal)
}

fn safe_download_client(
    allowed_domains: &'static [&'static str],
) -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .user_agent(format!("BlockHarbor/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(180))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let url = attempt.url();
            let host = url.host_str().unwrap_or("").to_ascii_lowercase();
            let trusted = url.scheme() == "https"
                && allowed_domains
                    .iter()
                    .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
            if trusted {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(ApiError::internal)
}

async fn read_response_limited(
    mut response: reqwest::Response,
    max_bytes: usize,
    description: &str,
) -> Result<Vec<u8>, ApiError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(ApiError::bad_request(format!(
            "{description} exceeds the {} MiB download limit.",
            max_bytes / (1024 * 1024)
        )));
    }
    let mut bytes =
        Vec::with_capacity(response.content_length().unwrap_or(0).min(max_bytes as u64) as usize);
    while let Some(chunk) = response.chunk().await.map_err(ApiError::internal)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ApiError::bad_request(format!(
                "{description} exceeded the {} MiB download limit.",
                max_bytes / (1024 * 1024)
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{description} download was empty."
        )));
    }
    Ok(bytes)
}

fn safe_server_subdirectory(workdir: &Path, folder: &str) -> Result<PathBuf, ApiError> {
    if !matches!(folder, "plugins" | "mods") {
        return Err(ApiError::bad_request("Invalid package directory."));
    }
    let root = fs::canonicalize(workdir).map_err(ApiError::internal)?;
    let candidate = root.join(folder);
    if let Ok(metadata) = fs::symlink_metadata(&candidate) {
        if metadata.file_type().is_symlink() {
            return Err(ApiError::bad_request(
                "Refusing to install packages through a symbolic link.",
            ));
        }
    } else {
        fs::create_dir_all(&candidate).map_err(ApiError::internal)?;
    }
    let canonical = fs::canonicalize(&candidate).map_err(ApiError::internal)?;
    if !canonical.starts_with(&root) || !canonical.is_dir() {
        return Err(ApiError::bad_request(
            "Package directory resolves outside the server folder.",
        ));
    }
    Ok(canonical)
}

async fn list_game_versions() -> ApiResult {
    let client = metadata_client()?;
    let data = json_get(
        &client,
        "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
    )
    .await?;
    let versions = data
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("Mojang version manifest is unavailable."))?;
    let release_versions: Vec<Value> = versions
        .iter()
        .filter(|version| version.get("type").and_then(Value::as_str) == Some("release"))
        .take(300)
        .map(|version| json!({"id":version.get("id").and_then(Value::as_str).unwrap_or_default()}))
        .collect();
    let latest = data
        .pointer("latest.release")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Json(json!({"versions":release_versions,"latest":latest})))
}

fn numeric_version_parts(value: &str) -> Vec<u64> {
    value
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0)
        })
        .collect()
}

fn version_parts_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let a = numeric_version_parts(left);
    let b = numeric_version_parts(right);
    for index in 0..a.len().max(b.len()) {
        match a
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&b.get(index).copied().unwrap_or(0))
        {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

fn pumpkin_tag_supports_version(tag: &str, game_version: &str) -> bool {
    let Some((_, range)) = tag.split_once('+') else {
        return false;
    };
    let Some((min, max)) = range.split_once('-') else {
        return range == game_version;
    };
    version_parts_cmp(game_version, min) != std::cmp::Ordering::Less
        && version_parts_cmp(game_version, max) != std::cmp::Ordering::Greater
}

fn verify_artifact_digest(
    bytes: &[u8],
    expected: &Option<String>,
    description: &str,
) -> Result<(), ApiError> {
    if let Some(expected) = expected {
        let actual = format!("{:x}", Sha256::digest(bytes));
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ApiError::bad_request(format!(
                "{description} SHA-256 checksum did not match the publisher's release metadata."
            )));
        }
    }
    Ok(())
}

fn extract_native_binary(archive_bytes: &[u8], binary_name: &str) -> Result<Vec<u8>, ApiError> {
    let decoder = GzDecoder::new(std::io::Cursor::new(archive_bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(ApiError::internal)?;
    for entry in entries {
        let entry = entry.map_err(ApiError::internal)?;
        let path = entry.path().map_err(ApiError::internal)?.into_owned();
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()) == Some(binary_name) {
            let mut bytes = Vec::new();
            entry
                .take(512 * 1024 * 1024)
                .read_to_end(&mut bytes)
                .map_err(ApiError::internal)?;
            if bytes.is_empty() {
                return Err(ApiError::bad_request(
                    "Native release archive contained an empty executable.",
                ));
            }
            return Ok(bytes);
        }
    }
    Err(ApiError::bad_request(format!(
        "Release archive did not contain the expected {binary_name} executable."
    )))
}

async fn resolve_server_artifact(
    software: &str,
    game_version: &str,
) -> Result<ServerArtifact, ApiError> {
    if game_version.is_empty()
        || game_version.len() > 24
        || !game_version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(ApiError::bad_request("Invalid Minecraft version."));
    }
    let client = metadata_client()?;
    match software {
        "Pumpkin" => {
            let releases = json_get(
                &client,
                "https://api.github.com/repos/Pumpkin-MC/Pumpkin/releases?per_page=40",
            )
            .await?;
            let releases = releases
                .as_array()
                .ok_or_else(|| ApiError::bad_request("Pumpkin release metadata is unavailable."))?;
            let release = releases
                .iter()
                .find(|release| {
                    if release.get("draft").and_then(Value::as_bool) == Some(true)
                        || release.get("prerelease").and_then(Value::as_bool) == Some(true)
                    {
                        return false;
                    }
                    let tag = release
                        .get("tag_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    pumpkin_tag_supports_version(tag, game_version)
                })
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No stable Pumpkin release currently advertises Minecraft {game_version}."
                    ))
                })?;
            let assets = release
                .get("assets")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ApiError::bad_request("Pumpkin release has no downloadable assets.")
                })?;
            let asset_name = match std::env::consts::ARCH {
                "x86_64" => "pumpkin-X64-Linux",
                "aarch64" => "pumpkin-ARM64-Linux",
                _ => {
                    return Err(ApiError::bad_request(
                        "Pumpkin automatic downloads support Linux x86_64 and aarch64 only.",
                    ));
                }
            };
            let asset = assets
                .iter()
                .find(|asset| asset.get("name").and_then(Value::as_str) == Some(asset_name))
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "This Pumpkin release has no {asset_name} asset."
                    ))
                })?;
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::bad_request("Pumpkin release asset URL is missing."))?;
            let tag = release
                .get("tag_name")
                .and_then(Value::as_str)
                .unwrap_or("latest");
            let digest = asset
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|value| value.strip_prefix("sha256:"))
                .map(str::to_string);
            Ok(ServerArtifact {
                url: url.into(),
                filename: "pumpkin-linux".into(),
                software_version: format!("Pumpkin {tag}"),
                installer: "native-binary".into(),
                allowed_domain: "github.com",
                expected_sha256: digest,
            })
        }
        "Soulshale" => {
            let releases = json_get(
                &client,
                "https://api.github.com/repos/hthoene/soulshale/releases?per_page=100",
            )
            .await?;
            let releases = releases.as_array().ok_or_else(|| {
                ApiError::bad_request("Soulshale release metadata is unavailable.")
            })?;
            let expected_tag_suffix = format!("+mc{game_version}");
            let release = releases.iter().find(|release| {
                let tag = release.get("tag_name").and_then(Value::as_str).unwrap_or_default();
                !tag.starts_with("dev-") && tag.ends_with(&expected_tag_suffix)
            }).ok_or_else(|| ApiError::bad_request(format!("No Soulshale release is published for Minecraft {game_version}. The current upstream release targets 26.4.1.")))?;
            let arch_suffix = match std::env::consts::ARCH {
                "x86_64" => "linux-x86_64",
                "aarch64" => "linux-aarch64",
                _ => {
                    return Err(ApiError::bad_request(
                        "Soulshale automatic downloads support Linux x86_64 and aarch64 only.",
                    ));
                }
            };
            let assets = release
                .get("assets")
                .and_then(Value::as_array)
                .ok_or_else(|| ApiError::bad_request("Soulshale release has no assets."))?;
            let asset = assets
                .iter()
                .find(|asset| {
                    let name = asset
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    name.starts_with("soulshale-")
                        && name.ends_with(arch_suffix)
                        && !name.contains("embed")
                })
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "Soulshale release has no {arch_suffix} executable."
                    ))
                })?;
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::bad_request("Soulshale release asset URL is missing."))?;
            let tag = release
                .get("tag_name")
                .and_then(Value::as_str)
                .unwrap_or("latest");
            let digest = asset
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|value| value.strip_prefix("sha256:"))
                .map(str::to_string);
            Ok(ServerArtifact {
                url: url.into(),
                filename: "soulshale-linux".into(),
                software_version: format!("Soulshale {tag}"),
                installer: "native-binary".into(),
                allowed_domain: "github.com",
                expected_sha256: digest,
            })
        }
        "FerrumC" | "Temper" | "Coral" => {
            let (repo, binary, target, version_ok, note) = match software {
                "FerrumC" => (
                    "ferrumc-rs/ferrumc",
                    "ferrumc",
                    if std::env::consts::ARCH == "x86_64" {
                        "x86_64-unknown-linux-musl"
                    } else if std::env::consts::ARCH == "aarch64" {
                        "aarch64-unknown-linux-musl"
                    } else {
                        "unsupported"
                    },
                    game_version == "1.21.8",
                    "FerrumC currently targets Minecraft 1.21.8 and is not actively maintained",
                ),
                "Temper" => (
                    "temper-mc/temper",
                    "temper",
                    if std::env::consts::ARCH == "x86_64" {
                        "x86_64-unknown-linux-gnu"
                    } else if std::env::consts::ARCH == "aarch64" {
                        "aarch64-unknown-linux-gnu"
                    } else {
                        "unsupported"
                    },
                    game_version == "26.2",
                    "Temper currently targets Minecraft 26.2",
                ),
                _ => (
                    "Rinny-Inc/Coral",
                    "coral",
                    if std::env::consts::ARCH == "x86_64" {
                        "x86_64"
                    } else if std::env::consts::ARCH == "aarch64" {
                        "aarch64"
                    } else {
                        "unsupported"
                    },
                    game_version == "1.8.9",
                    "Coral currently targets Minecraft 1.8.9",
                ),
            };
            if !version_ok {
                return Err(ApiError::bad_request(format!(
                    "{software}: {note}. Select a compatible Minecraft version."
                )));
            }
            if target == "unsupported" {
                return Err(ApiError::bad_request(format!(
                    "{software} automatic downloads do not support this CPU architecture."
                )));
            }
            let release = json_get(
                &client,
                &format!("https://api.github.com/repos/{repo}/releases/latest"),
            )
            .await?;
            let assets = release
                .get("assets")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ApiError::bad_request(format!("{software} has no published release assets."))
                })?;
            let suffix = if software == "Coral" {
                format!("coral-linux-{target}.tar.gz")
            } else {
                format!(
                    "{binary}-{}-{target}.tar.gz",
                    release
                        .get("tag_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            };
            let asset = assets
                .iter()
                .find(|asset| {
                    let name = asset
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if software == "Coral" {
                        name == suffix
                    } else {
                        name.contains(target)
                            && name.ends_with(".tar.gz")
                            && name.starts_with(binary)
                    }
                })
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No Linux {target} archive was published for {software}."
                    ))
                })?;
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::bad_request("GitHub release asset URL is missing."))?;
            let tag = release
                .get("tag_name")
                .and_then(Value::as_str)
                .unwrap_or("latest");
            let digest = asset
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|value| value.strip_prefix("sha256:"))
                .map(str::to_string);
            Ok(ServerArtifact {
                url: url.into(),
                filename: format!("{software}-release.tar.gz"),
                software_version: format!("{software} {tag}"),
                installer: format!("native-tar:{binary}"),
                allowed_domain: "github.com",
                expected_sha256: digest,
            })
        }
        "Paper" | "Folia" => {
            let project = if software == "Paper" {
                "paper"
            } else {
                "folia"
            };
            let data = json_get(
                &client,
                &format!(
                    "https://fill.papermc.io/v3/projects/{project}/versions/{game_version}/builds"
                ),
            )
            .await?;
            let builds = data.as_array().ok_or_else(|| {
                ApiError::bad_request(format!(
                    "No {software} builds are available for Minecraft {game_version}."
                ))
            })?;
            let build = builds
                .iter()
                .filter(|build| {
                    build
                        .get("channel")
                        .and_then(Value::as_str)
                        .map(|v| v.eq_ignore_ascii_case("stable"))
                        == Some(true)
                })
                .max_by_key(|build| build.get("id").and_then(Value::as_u64).unwrap_or(0))
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No stable {software} build exists for Minecraft {game_version}."
                    ))
                })?;
            let url = build
                .get("downloads")
                .and_then(|downloads| downloads.get("server:default"))
                .and_then(|server| server.get("url"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ApiError::bad_request("PaperMC did not return a server download.")
                })?;
            let id = build
                .get("id")
                .and_then(Value::as_u64)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "stable".into());
            Ok(ServerArtifact {
                url: url.into(),
                filename: "server.jar".into(),
                software_version: format!("{software} build {id}"),
                installer: "direct".into(),
                allowed_domain: "fill-data.papermc.io",
                expected_sha256: None,
            })
        }
        "Purpur" => {
            let data = json_get(
                &client,
                &format!("https://api.purpurmc.org/v2/purpur/{game_version}"),
            )
            .await?;
            let build = data
                .pointer("builds.latest")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No Purpur builds exist for Minecraft {game_version}."
                    ))
                })?;
            Ok(ServerArtifact {
                url: format!("https://api.purpurmc.org/v2/purpur/{game_version}/{build}/download"),
                filename: "server.jar".into(),
                software_version: format!("Purpur build {build}"),
                installer: "direct".into(),
                allowed_domain: "api.purpurmc.org",
                expected_sha256: None,
            })
        }
        "Fabric" => {
            let loaders: Value = json_get(
                &client,
                &format!("https://meta.fabricmc.net/v2/versions/loader/{game_version}"),
            )
            .await?;
            let loader = loaders
                .as_array()
                .and_then(|values| {
                    values
                        .iter()
                        .find(|item| {
                            item.pointer("loader.stable").and_then(Value::as_bool) == Some(true)
                        })
                        .or_else(|| values.first())
                })
                .and_then(|item| item.pointer("loader.version").and_then(Value::as_str))
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No Fabric loader is available for Minecraft {game_version}."
                    ))
                })?;
            let installers =
                json_get(&client, "https://meta.fabricmc.net/v2/versions/installer").await?;
            let installer = installers
                .as_array()
                .and_then(|values| {
                    values
                        .iter()
                        .find(|item| item.get("stable").and_then(Value::as_bool) == Some(true))
                        .or_else(|| values.first())
                })
                .and_then(|item| item.get("version").and_then(Value::as_str))
                .ok_or_else(|| {
                    ApiError::bad_request("Fabric installer metadata is unavailable.")
                })?;
            Ok(ServerArtifact {
                url: format!(
                    "https://meta.fabricmc.net/v2/versions/loader/{game_version}/{loader}/{installer}/server/jar"
                ),
                filename: "server.jar".into(),
                software_version: format!("Fabric Loader {loader}"),
                installer: "direct".into(),
                allowed_domain: "meta.fabricmc.net",
                expected_sha256: None,
            })
        }
        "Quilt" => {
            let loaders: Value = json_get(
                &client,
                &format!("https://meta.quiltmc.org/v3/versions/loader/{game_version}"),
            )
            .await?;
            let loader = loaders
                .as_array()
                .and_then(|values| values.first())
                .and_then(|item| item.get("version").and_then(Value::as_str))
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "No Quilt loader is available for Minecraft {game_version}."
                    ))
                })?;
            let installers =
                json_get(&client, "https://meta.quiltmc.org/v3/versions/installer").await?;
            let installer = installers
                .as_array()
                .and_then(|values| values.first())
                .and_then(|item| item.get("version").and_then(Value::as_str))
                .ok_or_else(|| ApiError::bad_request("Quilt installer metadata is unavailable."))?;
            Ok(ServerArtifact {
                url: format!(
                    "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/{installer}/quilt-installer-{installer}.jar"
                ),
                filename: "quilt-installer.jar".into(),
                software_version: format!("Quilt Loader {loader}"),
                installer: "quilt".into(),
                allowed_domain: "maven.quiltmc.org",
                expected_sha256: None,
            })
        }
        "Forge" => {
            let promos = json_get(
                &client,
                "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json",
            )
            .await?;
            let all = promos
                .get("promos")
                .and_then(Value::as_object)
                .ok_or_else(|| ApiError::bad_request("Forge promotions are unavailable."))?;
            let version = all
                .get(&format!("{game_version}-latest"))
                .or_else(|| all.get(&format!("{game_version}-recommended")))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "Forge has no published installer for Minecraft {game_version}."
                    ))
                })?;
            let full = format!("{game_version}-{version}");
            Ok(ServerArtifact {
                url: format!(
                    "https://maven.minecraftforge.net/net/minecraftforge/forge/{full}/forge-{full}-installer.jar"
                ),
                filename: "forge-installer.jar".into(),
                software_version: format!("Forge {version}"),
                installer: "forge".into(),
                allowed_domain: "maven.minecraftforge.net",
                expected_sha256: None,
            })
        }
        "NeoForge" => {
            let response = client.get("https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml").send().await.map_err(ApiError::internal)?
                .error_for_status().map_err(ApiError::internal)?.text().await.map_err(ApiError::internal)?;
            let prefix = game_version.strip_prefix("1.").unwrap_or(game_version);
            let mut versions = response
                .split("<version>")
                .skip(1)
                .filter_map(|part| part.split_once("</version>").map(|(v, _)| v.trim()))
                .filter(|version| version.starts_with(&format!("{prefix}.")))
                .collect::<Vec<_>>();
            versions.sort_by(|a, b| compare_dotted_versions(a, b));
            let version = versions.last().ok_or_else(|| {
                ApiError::bad_request(format!(
                    "NeoForge has no matching published build for Minecraft {game_version}."
                ))
            })?;
            Ok(ServerArtifact {
                url: format!(
                    "https://maven.neoforged.net/releases/net/neoforged/neoforge/{version}/neoforge-{version}-installer.jar"
                ),
                filename: "neoforge-installer.jar".into(),
                software_version: format!("NeoForge {version}"),
                installer: "forge".into(),
                allowed_domain: "maven.neoforged.net",
                expected_sha256: None,
            })
        }
        _ => Err(ApiError::bad_request(
            "This software does not have an automatic downloader yet. Use the upload workflow for native/experimental builds.",
        )),
    }
}

fn compare_dotted_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |value: &str| {
        value
            .split(['.', '-'])
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parse(a).cmp(&parse(b))
}

async fn minecraft_java_major(game_version: &str) -> Result<Option<u64>, ApiError> {
    let client = metadata_client()?;
    let manifest = json_get(
        &client,
        "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
    )
    .await?;
    let versions = manifest
        .get("versions")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("Mojang version manifest is unavailable."))?;
    let entry = versions
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(game_version))
        .ok_or_else(|| {
            ApiError::bad_request(
                "That Minecraft release is not listed in Mojang's release manifest.",
            )
        })?;
    let url = entry
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Minecraft version metadata URL is missing."))?;
    let metadata = json_get(&client, url).await?;
    Ok(metadata
        .pointer("javaVersion.majorVersion")
        .and_then(Value::as_u64))
}

async fn software_release_info(Query(query): Query<HashMap<String, String>>) -> ApiResult {
    let software = query.get("software").map(String::as_str).unwrap_or("");
    let game_version = query.get("game_version").map(String::as_str).unwrap_or("");
    let artifact = resolve_server_artifact(software, game_version).await?;
    let java_major = if artifact.installer.starts_with("native-") {
        None
    } else {
        minecraft_java_major(game_version).await.ok().flatten()
    };
    Ok(Json(
        json!({"software":software,"game_version":game_version,"release":artifact.software_version,"filename":artifact.filename,"java_major":java_major,"automatic":true,"native":artifact.installer.starts_with("native-")}),
    ))
}

fn find_file_recursive(root: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if depth > 8 {
        return None;
    }
    for entry in fs::read_dir(root).ok()? {
        let path = entry.ok()?.path();
        let metadata = fs::symlink_metadata(&path).ok()?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() && path.file_name().and_then(|value| value.to_str()) == Some(name) {
            return Some(path);
        }
        if metadata.is_dir()
            && let Some(found) = find_file_recursive(&path, name, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

async fn create_server_download(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
    Json(body): Json<CatalogCreateRequest>,
) -> ApiResult {
    let name = body.name.trim();
    if name.is_empty() || name.len() > 48 {
        return Err(ApiError::bad_request(
            "Server name must be 1–48 characters.",
        ));
    }
    if !body.eula_accepted {
        return Err(ApiError::bad_request(
            "You must accept the Minecraft EULA before installing a server.",
        ));
    }
    let memory_mib = body.memory_mib.unwrap_or(4096);
    if !(512..=131072).contains(&memory_mib) {
        return Err(ApiError::bad_request(
            "Memory must be between 512 MiB and 131072 MiB.",
        ));
    }
    let java = body
        .java
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(default_java);
    let artifact = resolve_server_artifact(&body.software, &body.game_version).await?;
    let allowed_domains: &'static [&'static str] = match artifact.allowed_domain {
        "fill-data.papermc.io" => &["fill-data.papermc.io"],
        "api.purpurmc.org" => &["api.purpurmc.org"],
        "meta.fabricmc.net" => &["meta.fabricmc.net"],
        "maven.quiltmc.org" => &["maven.quiltmc.org"],
        "maven.minecraftforge.net" => &["maven.minecraftforge.net"],
        "maven.neoforged.net" => &["maven.neoforged.net"],
        "github.com" => &["github.com", "release-assets.githubusercontent.com"],
        _ => return Err(ApiError::bad_request("Untrusted server download source.")),
    };
    let client = safe_download_client(allowed_domains)?;
    let response = client
        .get(&artifact.url)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|error| ApiError::bad_request(format!("Server download failed: {error}")))?;
    let final_host = response.url().host_str().unwrap_or_default();
    let trusted_host = final_host == artifact.allowed_domain
        || final_host.ends_with(&format!(".{}", artifact.allowed_domain))
        || (artifact.allowed_domain == "github.com"
            && final_host == "release-assets.githubusercontent.com");
    if !trusted_host {
        return Err(ApiError::bad_request(
            "The server download redirected to an untrusted host.",
        ));
    }
    let bytes = read_response_limited(response, 512 * 1024 * 1024, "Server installer").await?;
    verify_artifact_digest(&bytes, &artifact.expected_sha256, "Server installer")?;

    let id = Uuid::new_v4().to_string();
    let workdir = state.data_dir.join("servers").join(&id);
    fs::create_dir_all(&workdir).map_err(ApiError::internal)?;
    fs::write(workdir.join(&artifact.filename), &bytes).map_err(ApiError::internal)?;
    let mut executable = None;
    let args;
    if artifact.installer == "native-binary" || artifact.installer.starts_with("native-tar:") {
        let binary = if let Some(name) = artifact.installer.strip_prefix("native-tar:") {
            extract_native_binary(&bytes, name)?
        } else {
            bytes.clone()
        };
        let executable_path = workdir.join("server");
        fs::write(&executable_path, &binary).map_err(ApiError::internal)?;
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&executable_path)
                .map_err(ApiError::internal)?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&executable_path, permissions).map_err(ApiError::internal)?;
        }
        executable = Some(executable_path.to_string_lossy().to_string());
        args = Vec::new();
    } else if artifact.installer == "forge" {
        let output = tokio::time::timeout(
            Duration::from_secs(240),
            Command::new(&java)
                .arg("-jar")
                .arg(&artifact.filename)
                .arg("--installServer")
                .current_dir(&workdir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| ApiError::bad_request("The official mod-loader installer timed out."))?
        .map_err(ApiError::internal)?;
        if !output.status.success() {
            return Err(ApiError::bad_request(format!(
                "The mod-loader installer failed: {}",
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(1400)
                    .collect::<String>()
            )));
        }
        let unix_args = find_file_recursive(&workdir.join("libraries"), "unix_args.txt", 0).ok_or_else(|| ApiError::bad_request("Installer completed but did not create unix_args.txt; this loader version is not supported by the automatic launcher yet."))?;
        let relative = unix_args
            .strip_prefix(&workdir)
            .map_err(ApiError::internal)?
            .to_string_lossy()
            .replace('\\', "/");
        // Keep Xmx in the managed launch arguments so BlockHarbor Allocate can
        // update it consistently for Forge/NeoForge as well as ordinary JAR servers.
        let user_jvm_args_path = workdir.join("user_jvm_args.txt");
        let existing_user_args = fs::read_to_string(&user_jvm_args_path).unwrap_or_default();
        let mut user_jvm_args = existing_user_args
            .lines()
            .filter(|line| !line.trim().starts_with("-Xmx"))
            .map(str::to_string)
            .collect::<Vec<_>>();
        if !user_jvm_args
            .iter()
            .any(|line| line.trim().starts_with("-Xms"))
        {
            user_jvm_args.insert(0, "-Xms512M".into());
        }
        fs::write(
            &user_jvm_args_path,
            format!("{}\n", user_jvm_args.join("\n")),
        )
        .map_err(ApiError::internal)?;
        args = vec![
            format!("-Xmx{memory_mib}M"),
            "@user_jvm_args.txt".into(),
            format!("@{relative}"),
            "nogui".into(),
        ];
    } else if artifact.installer == "quilt" {
        let output = tokio::time::timeout(
            Duration::from_secs(240),
            Command::new(&java)
                .arg("-jar")
                .arg(&artifact.filename)
                .arg("install")
                .arg("server")
                .arg(&body.game_version)
                .arg("--download-server")
                .current_dir(&workdir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| ApiError::bad_request("The Quilt installer timed out."))?
        .map_err(ApiError::internal)?;
        if !output.status.success() {
            return Err(ApiError::bad_request(format!(
                "The Quilt installer failed: {}",
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(1400)
                    .collect::<String>()
            )));
        }
        if !workdir.join("quilt-server-launch.jar").exists() {
            return Err(ApiError::bad_request(
                "Quilt installer completed without quilt-server-launch.jar.",
            ));
        }
        args = vec![
            "-Xms512M".into(),
            format!("-Xmx{memory_mib}M"),
            "-jar".into(),
            "quilt-server-launch.jar".into(),
            "nogui".into(),
        ];
    } else {
        args = vec![
            "-Xms512M".into(),
            format!("-Xmx{memory_mib}M"),
            "-XX:+UseG1GC".into(),
            "-XX:+ParallelRefProcEnabled".into(),
            "-jar".into(),
            "server.jar".into(),
            "nogui".into(),
        ];
    }
    if artifact.installer.starts_with("native-") {
        let _ = fs::remove_file(workdir.join(&artifact.filename));
    }
    fs::write(
        workdir.join("eula.txt"),
        "# Accepted in BlockHarbor server creation.\neula=true\n",
    )
    .map_err(ApiError::internal)?;
    if executable.is_none() && !workdir.join("server.properties").exists() {
        fs::write(workdir.join("server.properties"), "# Generated by BlockHarbor\nserver-port=25565\nmax-players=20\nview-distance=8\nsimulation-distance=6\nmotd=A Minecraft Server\nonline-mode=true\nenable-command-block=false\nsync-chunk-writes=true\n").map_err(ApiError::internal)?;
    }
    let native_server = executable.is_some();
    let recommended_java = if native_server {
        None
    } else {
        minecraft_java_major(&body.game_version)
            .await
            .ok()
            .flatten()
    };
    let def = ServerDefinition {
        id: id.clone(),
        name: name.to_string(),
        workdir: workdir.clone(),
        java,
        args,
        created_at: Utc::now(),
        software: body.software.clone(),
        executable: executable.take(),
        auto_allocate: !native_server && body.auto_allocate.unwrap_or(false),
        minecraft_version: body.game_version.clone(),
        software_version: artifact.software_version.clone(),
        recommended_java,
    };
    let snapshot = {
        let mut config = state.config.write().await;
        config.servers.push(def);
        config.clone()
    };
    persist_config(&state, snapshot)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_created",
        &session.username,
        &format!("{} {} {}", body.software, body.game_version, name),
    );
    Ok(Json(
        json!({"ok":true,"id":id,"message":format!("Installed {} for Minecraft {}.", artifact.software_version, body.game_version),"software_version":artifact.software_version}),
    ))
}

async fn server_performance(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let (pid, cpu_percent, rss_bytes, peak_rss_bytes, tps_1m, mspt, lag_warnings) = {
        let runtime = state.runtime.lock().await;
        let rt = runtime.get(&id);
        (
            rt.and_then(|r| r.pid),
            rt.map(|r| r.current_cpu_percent).unwrap_or(0.0),
            rt.map(|r| r.current_rss_bytes).unwrap_or(0),
            rt.map(|r| r.peak_rss_bytes).unwrap_or(0),
            rt.and_then(|r| r.tps_1m),
            rt.and_then(|r| r.mspt),
            rt.map(|r| r.lag_warnings).unwrap_or(0),
        )
    };
    let mut system = state.system.lock().await;
    system.refresh_memory();
    system.refresh_cpu_usage();
    let host_cpu_percent = system.global_cpu_usage();
    let host_memory_used = system.used_memory();
    let host_memory_total = system.total_memory();
    Ok(Json(json!({
        "server":def.name,
        "host_cpu_percent":host_cpu_percent,
        "host_memory_used":host_memory_used,
        "host_memory_total":host_memory_total,
        "online":pid.is_some(),
        "pid":pid,
        "cpu_percent":cpu_percent,
        "rss_bytes":rss_bytes,
        "peak_rss_bytes":peak_rss_bytes,
        "tps_1m":tps_1m,
        "mspt":mspt,
        "lag_warnings":lag_warnings,
        "minecraft_version":def.minecraft_version,
        "software_version":def.software_version,
        "recommended_java":def.recommended_java
    })))
}

fn curseforge_loader_type(loader: &str) -> Option<&'static str> {
    match loader.to_ascii_lowercase().as_str() {
        "forge" => Some("1"),
        "fabric" => Some("4"),
        "quilt" => Some("5"),
        "neoforge" => Some("6"),
        _ => None,
    }
}

async fn search_curseforge(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let term = query.get("q").map(String::as_str).unwrap_or("").trim();
    if term.is_empty() || term.len() > 120 {
        return Err(ApiError::bad_request(
            "Enter a search term (1–120 characters).",
        ));
    }
    let kind = query.get("kind").map(String::as_str).unwrap_or("plugin");
    if !matches!(kind, "plugin" | "mod") {
        return Err(ApiError::bad_request("kind must be plugin or mod."));
    }
    let key = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .clone()
        .or_else(|| env::var("CURSEFORGE_API_KEY").ok())
        .ok_or_else(|| {
            ApiError::bad_request(
                "CurseForge needs your personal API key. Add it in Settings → Integrations.",
            )
        })?;
    let class_id = if kind == "plugin" { "5" } else { "6" };
    let client = metadata_client()?;
    let mut request = client
        .get("https://api.curseforge.com/v1/mods/search")
        .header("x-api-key", key)
        .query(&[
            ("gameId", "432"),
            ("classId", class_id),
            ("searchFilter", term),
            ("sortField", "2"),
            ("sortOrder", "desc"),
            ("pageSize", "24"),
            ("index", "0"),
        ]);
    if let Some(version) = query.get("game_version")
        && !version.is_empty()
    {
        request = request.query(&[("gameVersion", version)]);
    }
    if kind == "mod"
        && let Some(loader_type) = query
            .get("loader")
            .and_then(|loader| curseforge_loader_type(loader))
        && query
            .get("game_version")
            .is_some_and(|version| !version.is_empty())
    {
        request = request.query(&[("modLoaderType", loader_type)]);
    }
    let response = request
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|_| {
            ApiError::bad_request("CurseForge search failed. Check the API key and try again.")
        })?;
    let payload: Value = response.json().await.map_err(ApiError::internal)?;
    let hits = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results = hits
        .into_iter()
        .map(|hit| {
            json!({
                "mod_id":hit.get("id").and_then(Value::as_u64).unwrap_or(0),
                "name":hit.get("name").and_then(Value::as_str).unwrap_or("Unknown project"),
                "slug":hit.get("slug").and_then(Value::as_str).unwrap_or_default(),
                "summary":hit.get("summary").and_then(Value::as_str).unwrap_or_default(),
                "downloads":hit.get("downloadCount").and_then(Value::as_u64).unwrap_or(0),
                "logo":hit.pointer("logo.url").and_then(Value::as_str).unwrap_or_default()
            })
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({"results":results,"provider":"CurseForge"})))
}

async fn curseforge_files(
    State(state): State<AppState>,
    AxumPath(mod_id): AxumPath<u64>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let key = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .clone()
        .or_else(|| env::var("CURSEFORGE_API_KEY").ok())
        .ok_or_else(|| ApiError::bad_request("CurseForge API key is not configured."))?;
    let client = metadata_client()?;
    let mut request = client
        .get(format!("https://api.curseforge.com/v1/mods/{mod_id}/files"))
        .header("x-api-key", key)
        .query(&[("pageSize", "50"), ("index", "0")]);
    if let Some(version) = query.get("game_version")
        && !version.is_empty()
    {
        request = request.query(&[("gameVersion", version)]);
    }
    if query.get("kind").map(String::as_str) == Some("mod")
        && let Some(loader_type) = query
            .get("loader")
            .and_then(|loader| curseforge_loader_type(loader))
        && query
            .get("game_version")
            .is_some_and(|version| !version.is_empty())
    {
        request = request.query(&[("modLoaderType", loader_type)]);
    }
    let response = request
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|_| ApiError::bad_request("Could not retrieve CurseForge files."))?;
    let payload: Value = response.json().await.map_err(ApiError::internal)?;
    let files = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results = files.into_iter().filter(|file| file.get("isAvailable").and_then(Value::as_bool) != Some(false)).take(30).map(|file| json!({
        "file_id":file.get("id").and_then(Value::as_u64).unwrap_or(0),
        "name":file.get("displayName").and_then(Value::as_str).unwrap_or_else(|| file.get("fileName").and_then(Value::as_str).unwrap_or("file")),
        "filename":file.get("fileName").and_then(Value::as_str).unwrap_or("plugin.jar"),
        "release_type":file.get("releaseType").and_then(Value::as_u64).unwrap_or(0),
        "game_versions":file.get("gameVersions").cloned().unwrap_or(json!([])),
        "size":file.get("fileLength").and_then(Value::as_u64).unwrap_or(0)
    })).collect::<Vec<_>>();
    Ok(Json(json!({"files":results})))
}

async fn install_curseforge(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<CurseForgeInstallRequest>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    if def.executable.is_some() {
        return Err(ApiError::bad_request(
            "Mods and plugins are supported on Java servers only.",
        ));
    }
    if !matches!(body.kind.as_str(), "plugin" | "mod") {
        return Err(ApiError::bad_request("kind must be plugin or mod."));
    }
    if let Some(game_version) = body
        .game_version
        .as_deref()
        .filter(|version| !version.is_empty())
        && !def.minecraft_version.is_empty()
        && game_version != def.minecraft_version
    {
        return Err(ApiError::bad_request(
            "The selected Minecraft version does not match this server.",
        ));
    }
    if body.kind == "mod"
        && body
            .loader
            .as_deref()
            .is_some_and(|loader| curseforge_loader_type(loader).is_none())
    {
        return Err(ApiError::bad_request("Unsupported mod loader filter."));
    }
    let key = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .clone()
        .or_else(|| env::var("CURSEFORGE_API_KEY").ok())
        .ok_or_else(|| ApiError::bad_request("CurseForge API key is not configured."))?;
    let client = metadata_client()?;
    let file_payload: Value = client
        .get(format!(
            "https://api.curseforge.com/v1/mods/{}/files/{}",
            body.mod_id, body.file_id
        ))
        .header("x-api-key", &key)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|_| ApiError::bad_request("Could not retrieve the selected CurseForge file."))?
        .json()
        .await
        .map_err(ApiError::internal)?;
    let file = file_payload.get("data").unwrap_or(&file_payload);
    if !def.minecraft_version.is_empty() {
        let compatible = file
            .get("gameVersions")
            .and_then(Value::as_array)
            .is_some_and(|versions| {
                versions
                    .iter()
                    .any(|version| version.as_str() == Some(def.minecraft_version.as_str()))
            });
        if !compatible {
            return Err(ApiError::bad_request(
                "That CurseForge file does not list this server's Minecraft version.",
            ));
        }
    }
    let endpoint = format!(
        "https://api.curseforge.com/v1/mods/{}/files/{}/download-url",
        body.mod_id, body.file_id
    );
    let payload = client
        .get(endpoint)
        .header("x-api-key", &key)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|_| {
            ApiError::bad_request("CurseForge could not return a download URL for that file.")
        })?
        .json::<Value>()
        .await
        .map_err(ApiError::internal)?;
    let url = payload
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("CurseForge did not return a download URL."))?;
    let parsed = reqwest::Url::parse(url).map_err(ApiError::internal)?;
    if parsed.scheme() != "https"
        || !parsed.host_str().is_some_and(|host| {
            host == "forgecdn.net"
                || host.ends_with(".forgecdn.net")
                || host == "curseforge.com"
                || host.ends_with(".curseforge.com")
        })
    {
        return Err(ApiError::bad_request(
            "CurseForge returned an untrusted download host.",
        ));
    }
    let download_client = safe_download_client(&["forgecdn.net", "curseforge.com"])?;
    let response = download_client
        .get(url)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(ApiError::internal)?;
    if !response.url().host_str().is_some_and(|host| {
        host == "forgecdn.net"
            || host.ends_with(".forgecdn.net")
            || host == "curseforge.com"
            || host.ends_with(".curseforge.com")
    }) {
        return Err(ApiError::bad_request(
            "CurseForge download redirected to an untrusted host.",
        ));
    }
    let bytes = read_response_limited(response, 100 * 1024 * 1024, "CurseForge package").await?;
    let filename = file
        .get("fileName")
        .and_then(Value::as_str)
        .unwrap_or("curseforge-package.jar");
    if !filename.to_ascii_lowercase().ends_with(".jar")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
    {
        return Err(ApiError::bad_request(
            "CurseForge returned an unsafe or non-JAR filename.",
        ));
    }
    let folder = if body.kind == "plugin" {
        "plugins"
    } else {
        "mods"
    };
    let target_dir = safe_server_subdirectory(&def.workdir, folder)?;
    let target = target_dir.join(filename);
    if target.exists() && !body.replace_existing {
        return Err(ApiError::conflict("A file with that name already exists."));
    }
    let old_path = body
        .existing_filename
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(|name| target_dir.join(safe_filename(name)));
    let temp = target_dir.join(format!(".{filename}.blockharbor-download"));
    fs::write(&temp, &bytes).map_err(ApiError::internal)?;
    fs::rename(&temp, &target).map_err(ApiError::internal)?;
    if let Some(old) = old_path
        && old != target
        && old.exists()
    {
        fs::remove_file(old).map_err(ApiError::internal)?;
    }
    let manifest_path = def.workdir.join("blockharbor-curseforge.json");
    let mut manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|value| serde_json::from_slice(&value).ok())
        .unwrap_or_default();
    manifest.retain(|entry| {
        !(entry.get("mod_id").and_then(Value::as_u64) == Some(body.mod_id)
            && entry.get("kind").and_then(Value::as_str) == Some(body.kind.as_str()))
    });
    manifest.push(json!({"mod_id":body.mod_id,"file_id":body.file_id,"filename":filename,"kind":body.kind,"loader":body.loader,"game_version":def.minecraft_version,"installed_at":Utc::now()}));
    fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).map_err(ApiError::internal)?,
    )
    .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "curseforge_install",
        &session.username,
        &format!("{} {} {}", body.kind, body.mod_id, filename),
    );
    Ok(Json(
        json!({"ok":true,"filename":filename,"folder":folder,"message":"Downloaded from CurseForge. Restart the server to load it."}),
    ))
}

async fn check_curseforge_updates(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let manifest_path = def.workdir.join("blockharbor-curseforge.json");
    let manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if manifest.is_empty() {
        return Ok(Json(
            json!({"updates":[],"checked":true,"message":"No CurseForge packages tracked yet."}),
        ));
    }
    let key = state
        .provider_settings
        .read()
        .await
        .curseforge_api_key
        .clone()
        .or_else(|| env::var("CURSEFORGE_API_KEY").ok())
        .ok_or_else(|| ApiError::bad_request("CurseForge API key is not configured."))?;
    let client = metadata_client()?;
    let mut updates = Vec::new();
    for entry in manifest.into_iter().take(100) {
        let Some(mod_id) = entry.get("mod_id").and_then(Value::as_u64) else {
            continue;
        };
        let current_id = entry.get("file_id").and_then(Value::as_u64).unwrap_or(0);
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("plugin");
        let game_version = entry
            .get("game_version")
            .and_then(Value::as_str)
            .unwrap_or(&def.minecraft_version);
        let mut request = client
            .get(format!("https://api.curseforge.com/v1/mods/{mod_id}/files"))
            .header("x-api-key", &key)
            .query(&[("pageSize", "50"), ("index", "0")]);
        if !game_version.is_empty() {
            request = request.query(&[("gameVersion", game_version)]);
        }
        if kind == "mod"
            && let Some(loader_type) = entry
                .get("loader")
                .and_then(Value::as_str)
                .and_then(curseforge_loader_type)
            && !game_version.is_empty()
        {
            request = request.query(&[("modLoaderType", loader_type)]);
        }
        let response = match request.send().await {
            Ok(response) if response.status().is_success() => response,
            _ => continue,
        };
        let payload: Value = match response.json().await {
            Ok(value) => value,
            Err(_) => continue,
        };
        let files = payload
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(latest) = files.first() else {
            continue;
        };
        let latest_id = latest.get("id").and_then(Value::as_u64).unwrap_or(0);
        if latest_id == 0 || latest_id == current_id {
            continue;
        }
        updates.push(json!({
            "mod_id":mod_id,
            "current_file_id":current_id,
            "latest_file_id":latest_id,
            "current_filename":entry.get("filename").and_then(Value::as_str).unwrap_or_default(),
            "latest_filename":latest.get("fileName").and_then(Value::as_str).unwrap_or_default(),
            "latest_version_number":latest.get("displayName").and_then(Value::as_str).unwrap_or("New file"),
            "kind":kind,
            "loader":entry.get("loader").and_then(Value::as_str).unwrap_or(""),
            "game_version":game_version
        }));
    }
    Ok(Json(
        json!({"updates":updates,"checked":true,"provider":"CurseForge"}),
    ))
}

async fn set_allocate(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<AllocateRequest>,
) -> ApiResult {
    let snapshot = {
        let mut config = state.config.write().await;
        let server = config
            .servers
            .iter_mut()
            .find(|server| server.id == id)
            .ok_or_else(|| ApiError::not_found("Server not found"))?;
        if server.executable.is_some() {
            return Err(ApiError::bad_request(
                "BlockHarbor Allocate currently supports JVM-based Java servers, not native Rust servers.",
            ));
        }
        server.auto_allocate = body.enabled;
        config.clone()
    };
    persist_config(&state, snapshot)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "allocate_setting_changed",
        &session.username,
        &format!("server={id}; enabled={}", body.enabled),
    );
    Ok(Json(
        json!({"ok":true,"enabled":body.enabled,"message":if body.enabled {"BlockHarbor Allocate will measure peak process memory and update -Xmx for the next start after the server stops."} else {"Automatic allocation disabled."}}),
    ))
}

fn update_properties(path: &Path, changes: &[(&str, String)]) -> Result<()> {
    let original = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = original.lines().map(str::to_string).collect();
    for (key, value) in changes {
        let mut found = false;
        for line in &mut lines {
            let trimmed = line.trim();
            if !trimmed.starts_with('#')
                && trimmed
                    .split_once('=')
                    .is_some_and(|(k, _)| k.trim() == *key)
            {
                *line = format!("{key}={value}");
                found = true;
                break;
            }
        }
        if !found {
            lines.push(format!("{key}={value}"));
        }
    }
    fs::write(path, format!("{}\n", lines.join("\n")))?;
    Ok(())
}

async fn optimize_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<OptimizeRequest>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    if def.executable.is_some() {
        return Err(ApiError::bad_request(
            "Java/Paper optimization settings do not apply to native server binaries.",
        ));
    }
    if !(2..=32).contains(&body.view_distance) || !(2..=32).contains(&body.simulation_distance) {
        return Err(ApiError::bad_request(
            "View and simulation distance must be between 2 and 32.",
        ));
    }
    if body.simulation_distance > body.view_distance {
        return Err(ApiError::bad_request(
            "Simulation distance should not exceed view distance.",
        ));
    }
    let properties = def.workdir.join("server.properties");
    let view = body.view_distance.to_string();
    let simulation = body.simulation_distance.to_string();
    tokio::task::spawn_blocking(move || {
        update_properties(
            &properties,
            &[("view-distance", view), ("simulation-distance", simulation)],
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    if body.add_gc_flags {
        let mut config = state.config.write().await;
        if let Some(server) = config.servers.iter_mut().find(|server| server.id == id) {
            for flag in [
                "-XX:+UseG1GC",
                "-XX:+ParallelRefProcEnabled",
                "-XX:MaxGCPauseMillis=200",
                "-XX:+DisableExplicitGC",
            ] {
                if !server.args.iter().any(|existing| existing == flag) {
                    let at = server
                        .args
                        .iter()
                        .position(|arg| arg == "-jar")
                        .unwrap_or(0);
                    server.args.insert(at, flag.to_string());
                }
            }
        }
        let snapshot = config.clone();
        drop(config);
        persist_config(&state, snapshot)
            .await
            .map_err(ApiError::internal)?;
    }
    audit_event(
        &state,
        "optimization_profile_applied",
        &session.username,
        &format!(
            "server={id}; profile={}; view={}; simulation={}; gc_flags={}",
            body.profile, body.view_distance, body.simulation_distance, body.add_gc_flags
        ),
    );
    Ok(Json(
        json!({"ok":true,"profile":body.profile,"message":"Optimization settings saved. Restart the server for startup flags and server.properties changes to take effect."}),
    ))
}

async fn server_diagnostics(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let mut checks: Vec<Value> = Vec::new();
    {
        let runtime = state.runtime.lock().await;
        if let Some(rt) = runtime.get(&id) {
            if rt.pid.is_some() {
                if rt.current_cpu_percent >= 90.0 {
                    push_diagnostic_check(
                        &mut checks,
                        "warn",
                        "High process CPU usage",
                        format!(
                            "The server process is using about {:.0}% of one CPU core. Use Spark to identify hot tasks or plugins before changing gameplay settings.",
                            rt.current_cpu_percent
                        ),
                    );
                } else {
                    push_diagnostic_check(
                        &mut checks,
                        "good",
                        "Process CPU sampling active",
                        format!(
                            "Current server process usage is about {:.0}% of one CPU core.",
                            rt.current_cpu_percent
                        ),
                    );
                }
                if let Some(tps) = rt.tps_1m {
                    if tps < 18.0 {
                        push_diagnostic_check(
                            &mut checks,
                            "warn",
                            "Low reported TPS",
                            format!(
                                "The server console reported {:.1} TPS for the last minute. Profile tick time and inspect entities, chunks and plugins.",
                                tps
                            ),
                        );
                    } else {
                        push_diagnostic_check(
                            &mut checks,
                            "good",
                            "Reported TPS",
                            format!(
                                "The server console reported {:.1} TPS for the last minute.",
                                tps
                            ),
                        );
                    }
                } else {
                    push_diagnostic_check(&mut checks, "info", "TPS telemetry not observed", "BlockHarbor will show TPS when the server emits a Paper/Spigot `tps` response. Run `tps` in the console to populate it.".into());
                }
                if let Some(mspt) = rt.mspt {
                    push_diagnostic_check(
                        &mut checks,
                        if mspt > 50.0 { "warn" } else { "good" },
                        "Mean tick time",
                        format!("The console reported {:.2} ms per tick.", mspt),
                    );
                }
                if rt.lag_warnings > 0 {
                    push_diagnostic_check(
                        &mut checks,
                        "warn",
                        "Server lag warnings observed",
                        format!(
                            "{} `Can't keep up` / overload warnings have appeared during this run.",
                            rt.lag_warnings
                        ),
                    );
                }
            } else {
                push_diagnostic_check(&mut checks, "info", "Performance sampling is idle", "Start the server and run `tps` in its console to collect process and TPS telemetry.".into());
            }
        }
    }

    // Host-wide pressure helps distinguish a busy server from a busy machine.
    let mut host = state.system.lock().await;
    host.refresh_memory();
    host.refresh_cpu_usage();
    let host_cpu = host.global_cpu_usage();
    let host_total = host.total_memory();
    let host_used = host.used_memory();
    drop(host);
    if host_cpu >= 90.0 {
        push_diagnostic_check(
            &mut checks,
            "warn",
            "Host CPU is saturated",
            format!(
                "The whole host is averaging {:.0}% CPU. Compare other processes before assuming Minecraft alone is responsible.",
                host_cpu
            ),
        );
    } else {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Host CPU headroom",
            format!("Current host-wide CPU usage is about {:.0}%.", host_cpu),
        );
    }
    if host_total > 0 {
        let pct = (host_used as f64 / host_total as f64) * 100.0;
        if pct >= 90.0 {
            push_diagnostic_check(
                &mut checks,
                "warn",
                "Host memory pressure",
                format!(
                    "The host is using {:.0}% of physical RAM. Swap activity can cause severe tick stalls; check other services and the operating system memory monitor.",
                    pct
                ),
            );
        } else {
            push_diagnostic_check(
                &mut checks,
                "good",
                "Host memory headroom",
                format!("The host is using {:.0}% of physical RAM.", pct),
            );
        }
    }

    if def.executable.is_some() {
        push_diagnostic_check(
            &mut checks,
            "good",
            "Native server runtime",
            "This server does not use a JVM heap. BlockHarbor will not apply Java flags to it."
                .into(),
        );
        push_diagnostic_check(&mut checks, "info", "Review native configuration", "Use the server project's own configuration and benchmark tools. Native server implementations can differ in feature parity and world compatibility.".into());
    } else {
        match tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(&def.java).arg("-version").output(),
        )
        .await
        {
            Ok(Ok(output)) => {
                let version_text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stderr),
                    String::from_utf8_lossy(&output.stdout)
                );
                let version_line = version_text
                    .lines()
                    .next()
                    .unwrap_or("Java runtime detected")
                    .trim()
                    .to_string();
                if let (Some(actual), Some(required)) = (
                    parse_java_major_from_output(&version_text),
                    def.recommended_java,
                ) {
                    if actual < required {
                        push_diagnostic_check(
                            &mut checks,
                            "danger",
                            "Java runtime is older than recommended",
                            format!(
                                "Detected Java {actual}, but Minecraft {} metadata recommends Java {required}. Select a newer Java executable.",
                                def.minecraft_version
                            ),
                        );
                    } else {
                        push_diagnostic_check(
                            &mut checks,
                            "good",
                            "Java runtime meets the recommended major version",
                            format!(
                                "Detected Java {actual}; Minecraft {} recommends Java {required}.",
                                def.minecraft_version
                            ),
                        );
                    }
                } else {
                    push_diagnostic_check(
                        &mut checks,
                        "good",
                        "Java runtime detected",
                        format!(
                            "{version_line} · Minecraft metadata recommends Java {} when known.",
                            def.recommended_java
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "version not specified".into())
                        ),
                    );
                }
            }
            Ok(Err(error)) => push_diagnostic_check(
                &mut checks,
                "warn",
                "Java runtime could not be launched",
                format!(
                    "Could not run '{} -version': {error}. Check the configured Java executable.",
                    def.java
                ),
            ),
            Err(_) => push_diagnostic_check(
                &mut checks,
                "warn",
                "Java version check timed out",
                "The configured Java executable did not respond within five seconds.".into(),
            ),
        }
        let mut system = state.system.lock().await;
        system.refresh_memory();
        let total_mib = (system.total_memory() / (1024 * 1024)).max(512);
        drop(system);
        let reserve_mib = (total_mib / 5).max(1024);
        let host_budget = total_mib.saturating_sub(reserve_mib);
        let config = state.config.read().await;
        let other_budget: u64 = config
            .servers
            .iter()
            .filter(|server| server.id != id)
            .map(|server| arg_xmx_mib(&server.args).unwrap_or(1024))
            .sum();
        drop(config);
        let this_budget = host_budget.saturating_sub(other_budget);
        let heap = arg_xmx_mib(&def.args).unwrap_or(0);
        if heap == 0 {
            push_diagnostic_check(&mut checks, "warn", "No maximum heap detected", "BlockHarbor could not find an -Xmx setting in this server's startup arguments. Set a safe heap limit before launching it.".into());
        } else if heap > this_budget {
            push_diagnostic_check(
                &mut checks,
                "danger",
                "Configured heap exceeds the estimated host budget",
                format!(
                    "This server is configured for {heap} MiB, while the estimated available budget after a safety reserve and other registered servers is {this_budget} MiB. Lower -Xmx or review the other server allocations."
                ),
            );
        } else {
            push_diagnostic_check(
                &mut checks,
                "good",
                "Heap budget looks reasonable",
                format!(
                    "Configured -Xmx is {heap} MiB; estimated budget for this server is {this_budget} MiB after reserving host memory."
                ),
            );
        }
        if def.args.iter().any(|arg| arg == "-XX:+UseG1GC") {
            push_diagnostic_check(
                &mut checks,
                "good",
                "G1 garbage collector flag found",
                "The startup command explicitly enables G1GC.".into(),
            );
        } else {
            push_diagnostic_check(&mut checks, "info", "Review the Java garbage collector", "For modern Java server versions, G1GC is a common baseline. Benchmark before adding extra JVM flags; more flags are not automatically faster.".into());
        }
        match (arg_xms_mib(&def.args), arg_xmx_mib(&def.args)) {
            (Some(minimum), Some(maximum)) if minimum > maximum => push_diagnostic_check(&mut checks, "danger", "Initial heap exceeds maximum heap", format!("-Xms is {minimum} MiB but -Xmx is {maximum} MiB. Lower -Xms or raise -Xmx.")),
            (Some(minimum), Some(maximum)) if minimum == maximum => push_diagnostic_check(&mut checks, "info", "Fixed-size Java heap", format!("-Xms and -Xmx are both {maximum} MiB. This can be intentional, but ensure the host has enough headroom.")),
            (Some(_), Some(_)) => push_diagnostic_check(&mut checks, "good", "Java heap bounds are consistent", "The initial heap does not exceed the configured maximum.".into()),
            _ => push_diagnostic_check(&mut checks, "info", "Java heap bounds partially configured", "Set valid -Xms and -Xmx values appropriate for the server and available host memory.".into()),
        }
        if let Some(jar_index) = def.args.iter().position(|arg| arg == "-jar") {
            if let Some(jar_name) = def.args.get(jar_index + 1) {
                let jar_path = Path::new(jar_name);
                let resolved_jar = if jar_path.is_absolute() {
                    jar_path.to_path_buf()
                } else {
                    def.workdir.join(jar_path)
                };
                if resolved_jar.is_file() {
                    push_diagnostic_check(
                        &mut checks,
                        "good",
                        "Startup JAR exists",
                        format!("The configured JAR '{}' is present.", jar_name),
                    );
                } else {
                    push_diagnostic_check(
                        &mut checks,
                        "danger",
                        "Configured startup JAR is missing",
                        format!(
                            "The launch arguments reference '{}', but that file was not found in the server directory.",
                            jar_name
                        ),
                    );
                }
            } else {
                push_diagnostic_check(
                    &mut checks,
                    "danger",
                    "Missing JAR argument",
                    "The startup arguments contain -jar without a following filename.".into(),
                );
            }
        }
        let eula_file = def.workdir.join("eula.txt");
        match fs::read_to_string(&eula_file) {
            Ok(contents) if contents.lines().any(|line| line.trim().eq_ignore_ascii_case("eula=true")) => push_diagnostic_check(&mut checks, "good", "Minecraft EULA accepted", "eula.txt contains eula=true.".into()),
            Ok(_) => push_diagnostic_check(&mut checks, "danger", "Minecraft EULA not accepted", "eula.txt does not contain eula=true. Review the Minecraft EULA and accept it manually before starting the server.".into()),
            Err(_) => push_diagnostic_check(&mut checks, "info", "EULA file not generated yet", "The server may create eula.txt on its first launch. Confirm the EULA before allowing the server to start.".into()),
        }

        let props_path = def.workdir.join("server.properties");
        let properties = fs::read_to_string(props_path).unwrap_or_default();
        let property = |key: &str| -> Option<String> {
            properties
                .lines()
                .map(str::trim)
                .filter(|line| !line.starts_with('#'))
                .find_map(|line| {
                    line.split_once('=')
                        .filter(|(k, _)| k.trim() == key)
                        .map(|(_, v)| v.trim().to_string())
                })
        };
        let view = property("view-distance").and_then(|v| v.parse::<u8>().ok());
        match view {
            Some(value) if value > 10 => push_diagnostic_check(
                &mut checks,
                "warn",
                "High view distance",
                format!(
                    "view-distance is {value}. Consider 6–8 if chunk generation or bandwidth is a bottleneck."
                ),
            ),
            Some(value) if value > 8 => push_diagnostic_check(
                &mut checks,
                "info",
                "View distance could be reduced",
                format!(
                    "view-distance is {value}. A value around 6–8 can reduce chunk and network work, with a gameplay trade-off."
                ),
            ),
            Some(value) => push_diagnostic_check(
                &mut checks,
                "good",
                "View distance is moderate",
                format!("view-distance is {value}."),
            ),
            None => push_diagnostic_check(
                &mut checks,
                "info",
                "View distance not found",
                "BlockHarbor could not read view-distance from server.properties.".into(),
            ),
        }
        let simulation = property("simulation-distance").and_then(|v| v.parse::<u8>().ok());
        match simulation {
            Some(value) if value > 8 => push_diagnostic_check(
                &mut checks,
                "warn",
                "High simulation distance",
                format!(
                    "simulation-distance is {value}. Consider 4–6 if entity ticking or CPU load is high."
                ),
            ),
            Some(value) if value > 6 => push_diagnostic_check(
                &mut checks,
                "info",
                "Simulation distance could be reduced",
                format!(
                    "simulation-distance is {value}. Lower values reduce active entity and block ticking, but change gameplay."
                ),
            ),
            Some(value) => push_diagnostic_check(
                &mut checks,
                "good",
                "Simulation distance is moderate",
                format!("simulation-distance is {value}."),
            ),
            None => push_diagnostic_check(
                &mut checks,
                "info",
                "Simulation distance not found",
                "BlockHarbor could not read simulation-distance from server.properties.".into(),
            ),
        }
        if property("online-mode").as_deref() == Some("false") {
            push_diagnostic_check(&mut checks, "danger", "Online-mode is disabled", "Offline mode allows username impersonation unless the server is behind a correctly configured, trusted proxy. Do not expose it directly to the Internet.".into());
        } else {
            push_diagnostic_check(
                &mut checks,
                "good",
                "Online authentication enabled",
                "online-mode is not disabled in server.properties.".into(),
            );
        }
    }

    let (current_rss, peak_rss) = {
        let runtime = state.runtime.lock().await;
        let process = runtime.get(&id);
        (
            process
                .map(|runtime| runtime.current_rss_bytes)
                .unwrap_or(0),
            process.map(|runtime| runtime.peak_rss_bytes).unwrap_or(0),
        )
    };
    let count_jars = |folder: &Path| -> usize {
        fs::read_dir(folder)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
            })
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
            })
            .count()
    };
    let plugin_count = count_jars(&def.workdir.join("plugins"));
    let mod_count = count_jars(&def.workdir.join("mods"));
    push_diagnostic_check(
        &mut checks,
        "info",
        "Installed JAR inventory",
        format!(
            "Detected {plugin_count} plugin JAR(s) and {mod_count} mod JAR(s). BlockHarbor does not infer compatibility from filenames; check each project's supported Minecraft version and loader."
        ),
    );

    Ok(Json(json!({
        "server":def.name,
        "is_native":def.executable.is_some(),
        "current_rss_bytes":current_rss,
        "peak_rss_bytes":peak_rss,
        "checks":checks
    })))
}

async fn bored2join_command(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<CommandRequest>,
) -> ApiResult {
    // Deliberately shares the same one-line validation and stdin path as the console.
    send_command(State(state), AxumPath(id), Extension(session), Json(body)).await
}

async fn search_modrinth(Query(query): Query<HashMap<String, String>>) -> ApiResult {
    let term = query.get("q").map(String::as_str).unwrap_or("").trim();
    if term.is_empty() || term.len() > 120 {
        return Err(ApiError::bad_request(
            "Enter a search term (1–120 characters).",
        ));
    }
    let kind = query.get("kind").map(String::as_str).unwrap_or("plugin");
    if !matches!(kind, "plugin" | "mod") {
        return Err(ApiError::bad_request("kind must be plugin or mod."));
    }
    let project_facet = if kind == "plugin" {
        "all_project_types:plugin"
    } else {
        "project_type:mod"
    };
    let mut facets: Vec<Vec<String>> = vec![vec![project_facet.to_string()]];
    if let Some(loader) = query.get("loader").filter(|value| !value.is_empty()) {
        let category = match loader.as_str() {
            "paper" => "paper",
            "purpur" => "purpur",
            "spigot" => "spigot",
            "fabric" => "fabric",
            "forge" => "forge",
            "neoforge" => "neoforge",
            "quilt" => "quilt",
            _ => "",
        };
        if !category.is_empty() {
            facets.push(vec![format!("categories:{category}")]);
        }
    }
    if let Some(version) = query.get("game_version").filter(|value| !value.is_empty())
        && version.len() <= 16
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        facets.push(vec![format!("versions:{version}")]);
    }
    let facets_json = serde_json::to_string(&facets).map_err(ApiError::internal)?;
    let client = reqwest::Client::builder()
        .user_agent(format!("BlockHarbor/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(ApiError::internal)?;
    let response = client
        .get("https://api.modrinth.com/v2/search")
        .query(&[
            ("query", term),
            ("facets", facets_json.as_str()),
            ("limit", "24"),
            ("index", "relevance"),
        ])
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|error| ApiError::bad_request(format!("Modrinth search failed: {error}")))?;
    let data: Value = response.json().await.map_err(ApiError::internal)?;
    let hits = data
        .get("hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results: Vec<Value> = hits.into_iter().map(|hit| json!({
        "project_id": hit.get("project_id").and_then(Value::as_str).unwrap_or_default(),
        "slug": hit.get("slug").and_then(Value::as_str).unwrap_or_default(),
        "title": hit.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
        "description": hit.get("description").and_then(Value::as_str).unwrap_or_default(),
        "icon_url": hit.get("icon_url").and_then(Value::as_str).unwrap_or_default(),
        "downloads": hit.get("downloads").and_then(Value::as_u64).unwrap_or(0),
        "project_type": hit.get("project_type").and_then(Value::as_str).unwrap_or(kind),
        "latest_version": hit.get("latest_version").and_then(Value::as_str).unwrap_or_default()
    })).collect();
    Ok(Json(json!({"results":results,"provider":"Modrinth"})))
}

async fn install_modrinth(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<ModInstallRequest>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    if def.executable.is_some() {
        return Err(ApiError::bad_request(
            "Modrinth JAR installation is available for Java servers only.",
        ));
    }
    if !matches!(body.kind.as_str(), "plugin" | "mod") {
        return Err(ApiError::bad_request("kind must be plugin or mod."));
    }
    if body.version_id.is_empty()
        || body.version_id.len() > 32
        || !body.version_id.chars().all(|c| c.is_ascii_alphanumeric())
        || body.project_id.is_empty()
        || body.project_id.len() > 32
        || !body.project_id.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(ApiError::bad_request("Invalid Modrinth identifier."));
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("BlockHarbor/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(ApiError::internal)?;
    let version: Value = client
        .get(format!(
            "https://api.modrinth.com/v2/version/{}",
            body.version_id
        ))
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(ApiError::internal)?
        .json()
        .await
        .map_err(ApiError::internal)?;
    if !body.game_version.is_empty() {
        let compatible = version
            .get("game_versions")
            .and_then(Value::as_array)
            .is_some_and(|versions| {
                versions
                    .iter()
                    .any(|value| value.as_str() == Some(body.game_version.as_str()))
            });
        if !compatible {
            return Err(ApiError::bad_request(
                "That file version does not support the selected Minecraft version.",
            ));
        }
    }
    if !body.loader.is_empty() {
        let compatible = version
            .get("loaders")
            .and_then(Value::as_array)
            .is_some_and(|loaders| {
                loaders
                    .iter()
                    .any(|value| value.as_str() == Some(body.loader.as_str()))
            });
        if !compatible {
            return Err(ApiError::bad_request(
                "That file version does not support the selected loader.",
            ));
        }
    }
    let files = version
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("Modrinth version has no downloadable files."))?;
    let file = files
        .iter()
        .find(|file| file.get("primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| files.first())
        .ok_or_else(|| ApiError::bad_request("Modrinth version has no downloadable files."))?;
    let url = file
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Modrinth did not provide a download URL."))?;
    let parsed = reqwest::Url::parse(url).map_err(ApiError::internal)?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("cdn.modrinth.com") {
        return Err(ApiError::bad_request(
            "The download URL is not an approved Modrinth CDN address.",
        ));
    }
    let filename = file
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("mod.jar");
    if !filename.to_ascii_lowercase().ends_with(".jar")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
    {
        return Err(ApiError::bad_request(
            "Modrinth returned an unsafe or unsupported filename.",
        ));
    }
    let download_client = safe_download_client(&["cdn.modrinth.com"])?;
    let response = download_client
        .get(url)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(ApiError::internal)?;
    if response.url().host_str() != Some("cdn.modrinth.com") {
        return Err(ApiError::bad_request(
            "Modrinth download redirected to an untrusted host.",
        ));
    }
    let bytes = read_response_limited(response, 100 * 1024 * 1024, "Modrinth package").await?;
    let folder = if body.kind == "plugin" {
        "plugins"
    } else {
        "mods"
    };
    let target_dir = safe_server_subdirectory(&def.workdir, folder)?;
    let target = target_dir.join(filename);
    if target.exists() && !body.replace_existing {
        return Err(ApiError::conflict(
            "A file with that name already exists. Use the updater or remove it first.",
        ));
    }
    let old_path = if let Some(old_name) = body.existing_filename.as_deref() {
        if !old_name.is_empty() {
            if old_name.contains('/') || old_name.contains('\\') || old_name.contains("..") {
                return Err(ApiError::bad_request("Unsafe existing filename."));
            }
            Some(target_dir.join(old_name))
        } else {
            None
        }
    } else {
        None
    };
    let temp = target_dir.join(format!(".{filename}.blockharbor-download"));
    fs::write(&temp, &bytes).map_err(ApiError::internal)?;
    fs::rename(&temp, &target).map_err(ApiError::internal)?;
    if let Some(old) = old_path
        && old != target
        && old.exists()
    {
        fs::remove_file(old).map_err(ApiError::internal)?;
    }
    let manifest_path = def.workdir.join("blockharbor-modrinth.json");
    let mut manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    manifest.retain(|entry| {
        !(entry.get("project_id").and_then(Value::as_str) == Some(body.project_id.as_str())
            && entry.get("kind").and_then(Value::as_str) == Some(body.kind.as_str()))
    });
    manifest.push(json!({
        "project_id":body.project_id,"version_id":body.version_id,"filename":filename,
        "kind":body.kind,"loader":body.loader,"game_version":body.game_version,
        "installed_at":Utc::now()
    }));
    fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).map_err(ApiError::internal)?,
    )
    .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "modrinth_install",
        &session.username,
        &format!("{} {}", body.kind, filename),
    );
    Ok(Json(
        json!({"ok":true,"filename":filename,"folder":folder,"message":"Downloaded from Modrinth. Restart the server to load it."}),
    ))
}

fn require_pumpkin(def: &ServerDefinition) -> Result<(), ApiError> {
    if def.software != "Pumpkin" {
        return Err(ApiError::bad_request(
            "Pumpkin Market is only available for Pumpkin servers.",
        ));
    }
    Ok(())
}

async fn search_pumpkin_market(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    require_pumpkin(&def)?;
    let q = query.get("q").map(|value| value.trim()).unwrap_or("");
    if q.is_empty() || q.len() > 120 {
        return Err(ApiError::bad_request(
            "Enter a Pumpkin plugin search query (1–120 characters).",
        ));
    }
    let client = metadata_client()?;
    let response = client
        .get("https://market.pumpkinmc.org/api/v1/rest/plugins")
        .query(&[("q", q), ("limit", "30"), ("page", "1")])
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|error| {
            ApiError::bad_request(format!("Pumpkin Market request failed: {error}"))
        })?;
    let plugins: Vec<Value> = response.json().await.map_err(ApiError::internal)?;
    let results: Vec<Value> = plugins
        .iter()
        .map(|plugin| {
            json!({
                "id":plugin.get("id").and_then(Value::as_i64).unwrap_or(0),
                "public_id":plugin.get("public_id").and_then(Value::as_str).unwrap_or_default(),
                "name":plugin.get("name").and_then(Value::as_str).unwrap_or("Untitled plugin"),
                "version":plugin.get("version").and_then(Value::as_str).unwrap_or(""),
                "category":plugin.get("category").and_then(Value::as_str).unwrap_or(""),
                "type":plugin.get("type").and_then(Value::as_str).unwrap_or("free"),
                "price":plugin.get("price").and_then(Value::as_f64).unwrap_or(0.0),
                "downloads":plugin.get("downloads").and_then(Value::as_i64).unwrap_or(0),
                "author":plugin.get("dev_name").and_then(Value::as_str).unwrap_or("Unknown"),
                "preview_url":plugin.get("preview_url").and_then(Value::as_str).unwrap_or("")
            })
        })
        .collect();
    Ok(Json(
        json!({"results":results,"provider":"Pumpkin Market","server":def.name}),
    ))
}

fn pumpkin_download_filename(headers: &HeaderMap, fallback: &str) -> String {
    let raw = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix("filename=")
                    .map(|name| name.trim().trim_matches('"').to_string())
            })
        })
        .unwrap_or_else(|| fallback.to_string());
    raw.rsplit(['/', '\\'])
        .next()
        .unwrap_or("plugin.wasm")
        .to_string()
}

async fn install_pumpkin_market(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<PumpkinInstallRequest>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    require_pumpkin(&def)?;
    let public_id = body.public_id.trim();
    if public_id.is_empty()
        || public_id.len() > 64
        || !public_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(ApiError::bad_request("Invalid Pumpkin Market plugin ID."));
    }
    let client = metadata_client()?;
    let metadata: Value = json_get(
        &client,
        &format!("https://market.pumpkinmc.org/api/v1/rest/plugins/{public_id}"),
    )
    .await?;
    let plugin_name = metadata
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Pumpkin plugin")
        .to_string();
    let current_version = metadata
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let download_client = safe_download_client(&["market.pumpkinmc.org"])?;
    let mut download_request = download_client.get(format!(
        "https://market.pumpkinmc.org/api/v1/rest/plugins/{public_id}/download"
    ));
    if let Ok(token) = env::var("PUMPKIN_MARKET_TOKEN")
        && !token.trim().is_empty()
    {
        download_request = download_request.bearer_auth(token.trim());
    }
    let response = download_request
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(|error| {
            ApiError::bad_request(format!("Pumpkin Market download failed: {error}"))
        })?;
    if response.url().host_str() != Some("market.pumpkinmc.org") {
        return Err(ApiError::bad_request(
            "Pumpkin Market redirected the plugin download to an untrusted host.",
        ));
    }
    let filename = pumpkin_download_filename(
        response.headers(),
        &format!("{}.wasm", safe_filename(&plugin_name)),
    );
    if !filename.to_ascii_lowercase().ends_with(".wasm")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.len() > 180
    {
        return Err(ApiError::bad_request(
            "Pumpkin Market returned an unsafe or unsupported plugin filename.",
        ));
    }
    let bytes = read_response_limited(response, 100 * 1024 * 1024, "Pumpkin plugin").await?;
    if bytes.len() < 8 || &bytes[..4] != b"\0asm" {
        return Err(ApiError::bad_request(
            "Pumpkin Market download is not a valid WebAssembly module.",
        ));
    }
    let target_dir = safe_server_subdirectory(&def.workdir, "plugins")?;
    let target = target_dir.join(&filename);
    if target.exists() && !body.replace_existing {
        return Err(ApiError::conflict(
            "That plugin filename already exists. Use update or remove the existing file first.",
        ));
    }
    let old_path = body
        .existing_filename
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(|name| {
            if name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err(ApiError::bad_request("Unsafe existing plugin filename."));
            }
            Ok(target_dir.join(name))
        })
        .transpose()?;
    let temp = target_dir.join(format!(".{filename}.blockharbor-download"));
    fs::write(&temp, &bytes).map_err(ApiError::internal)?;
    fs::rename(&temp, &target).map_err(ApiError::internal)?;
    if let Some(old) = old_path
        && old != target
        && old.exists()
    {
        fs::remove_file(old).map_err(ApiError::internal)?;
    }
    let manifest_path = def.workdir.join("blockharbor-pumpkin.json");
    let mut manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    manifest.retain(|entry| entry.get("public_id").and_then(Value::as_str) != Some(public_id));
    manifest.push(json!({"public_id":public_id,"name":plugin_name,"version":current_version,"filename":filename,"installed_at":Utc::now()}));
    fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).map_err(ApiError::internal)?,
    )
    .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "pumpkin_market_install",
        &session.username,
        &format!("{} {}", public_id, filename),
    );
    Ok(Json(
        json!({"ok":true,"filename":filename,"version":current_version,"message":"Downloaded the Pumpkin Market WASM plugin. Restart Pumpkin to load it."}),
    ))
}

async fn check_pumpkin_market_updates(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    require_pumpkin(&def)?;
    let manifest_path = def.workdir.join("blockharbor-pumpkin.json");
    let manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let client = metadata_client()?;
    let mut updates = Vec::new();
    for entry in manifest {
        let public_id = entry
            .get("public_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let current = entry
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if public_id.is_empty() || name.is_empty() {
            continue;
        }
        let response = client
            .get("https://market.pumpkinmc.org/api/v1/rest/check-update")
            .query(&[("plugin_name", name), ("current_version", current)])
            .send()
            .await;
        let Ok(response) = response else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let payload: Value = match response.json().await {
            Ok(value) => value,
            Err(_) => continue,
        };
        if payload.get("update_available").and_then(Value::as_bool) == Some(true) {
            updates.push(json!({"public_id":public_id,"name":name,"current_version":current,"latest_version":payload.get("latest_version").and_then(Value::as_str).unwrap_or("latest"),"current_filename":entry.get("filename").and_then(Value::as_str).unwrap_or("")}));
        }
    }
    Ok(Json(
        json!({"updates":updates,"checked":true,"provider":"Pumpkin Market"}),
    ))
}

async fn update_pumpkin_market_plugin(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<PumpkinInstallRequest>,
) -> ApiResult {
    install_pumpkin_market(
        State(state),
        AxumPath(id),
        Extension(session),
        Json(PumpkinInstallRequest {
            public_id: body.public_id,
            replace_existing: true,
            existing_filename: body.existing_filename,
        }),
    )
    .await
}

async fn github_latest_blockharbor_release() -> Result<Value, ApiError> {
    let client = metadata_client()?;
    let mut request =
        client.get("https://api.github.com/repos/IshikDeveloper/blockharbor/releases/latest");
    if let Ok(token) = env::var("BLOCKHARBOR_GITHUB_TOKEN")
        && !token.trim().is_empty()
    {
        request = request.bearer_auth(token.trim());
    }
    let response = request.send().await.map_err(ApiError::internal)?;
    if response.status() == StatusCode::NOT_FOUND
        || response.status() == StatusCode::UNAUTHORIZED
        || response.status() == StatusCode::FORBIDDEN
    {
        return Err(ApiError::bad_request(
            "BlockHarbor updates need a GitHub token with read access to IshikDeveloper/blockharbor. Set BLOCKHARBOR_GITHUB_TOKEN in the panel service environment.",
        ));
    }
    response
        .error_for_status()
        .map_err(ApiError::internal)?
        .json::<Value>()
        .await
        .map_err(ApiError::internal)
}

async fn check_updates(State(state): State<AppState>) -> ApiResult {
    let current = env!("CARGO_PKG_VERSION");
    let mut server_updates = Vec::new();
    let definitions = state.config.read().await.servers.clone();
    for def in definitions {
        let running = is_running(&state, &def.id).await;
        match resolve_server_artifact(&def.software, &def.minecraft_version).await {
            Ok(artifact) => server_updates.push(json!({"id":def.id,"name":def.name,"software":def.software,"minecraft_version":def.minecraft_version,"current_version":def.software_version,"latest_version":artifact.software_version,"available":artifact.software_version != def.software_version,"can_update":!running && !matches!(artifact.installer.as_str(), "forge" | "quilt"),"running":running,"reason":if running {"Stop the server before updating."} else if matches!(artifact.installer.as_str(), "forge" | "quilt") {"This installer layout needs a manual loader update."} else {"A backup is created automatically before replacement."}})),
            Err(error) => server_updates.push(json!({"id":def.id,"name":def.name,"software":def.software,"minecraft_version":def.minecraft_version,"current_version":def.software_version,"available":false,"can_update":false,"running":running,"reason":error.1})),
        }
    }
    let app_release = match github_latest_blockharbor_release().await {
        Ok(release) => {
            json!({"available":true,"current_version":current,"latest_version":release.get("tag_name").and_then(Value::as_str).unwrap_or("unknown"),"url":release.get("html_url").and_then(Value::as_str).unwrap_or(""),"assets":release.get("assets").cloned().unwrap_or(Value::Array(vec![]))})
        }
        Err(error) => json!({"available":false,"current_version":current,"message":error.1}),
    };
    Ok(Json(
        json!({"blockharbor":app_release,"servers":server_updates}),
    ))
}

async fn stage_blockharbor_update(
    State(state): State<AppState>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    let release = github_latest_blockharbor_release().await?;
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("The GitHub release has no downloadable assets."))?;
    let asset_name = match std::env::consts::ARCH {
        "x86_64" => "blockharbor-linux-x86_64.tar.gz",
        "aarch64" => "blockharbor-linux-aarch64.tar.gz",
        _ => {
            return Err(ApiError::bad_request(
                "No BlockHarbor release binary is published for this architecture.",
            ));
        }
    };
    let asset = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(asset_name))
        .ok_or_else(|| ApiError::bad_request(format!("Release is missing {asset_name}.")))?;
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Release asset URL is missing."))?;
    let client = safe_download_client(&["github.com", "release-assets.githubusercontent.com"])?;
    let mut request = client.get(url);
    if let Ok(token) = env::var("BLOCKHARBOR_GITHUB_TOKEN")
        && !token.trim().is_empty()
    {
        request = request.bearer_auth(token.trim());
    }
    let response = request
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(ApiError::internal)?;
    let archive = read_response_limited(response, 250 * 1024 * 1024, "BlockHarbor update").await?;
    let expected = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix("sha256:"))
        .map(str::to_string);
    verify_artifact_digest(&archive, &expected, "BlockHarbor update")?;
    let binary = extract_native_binary(&archive, "blockharbor")?;
    let raw_version = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .trim_start_matches('v');
    let version = raw_version.to_string();
    let directory_name = safe_filename(raw_version);
    if directory_name.is_empty() {
        return Err(ApiError::bad_request(
            "The release tag cannot be used as an update directory name.",
        ));
    }
    let directory = state.data_dir.join("updates").join(directory_name);
    fs::create_dir_all(&directory).map_err(ApiError::internal)?;
    let staged = directory.join("blockharbor");
    fs::write(&staged, binary).map_err(ApiError::internal)?;
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&staged)
            .map_err(ApiError::internal)?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&staged, permissions).map_err(ApiError::internal)?;
    }
    let current_exe = std::env::current_exe().map_err(ApiError::internal)?;
    audit_event(
        &state,
        "blockharbor_update_staged",
        &session.username,
        &version,
    );
    let staged_text = staged.to_string_lossy().to_string();
    let current_text = current_exe.to_string_lossy().to_string();
    let command = format!(
        "sudo install -m 0755 {} {}",
        shell_single_quote(&staged_text),
        shell_single_quote(&current_text)
    );
    Ok(Json(
        json!({"ok":true,"version":version,"staged_path":staged,"install_path":current_exe,"command":command,"message":"Update staged. Stop BlockHarbor before running the install command; the running executable cannot safely replace itself."}),
    ))
}

async fn update_server_software(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    if is_running(&state, &id).await {
        return Err(ApiError::conflict(
            "Stop this server before updating its software.",
        ));
    }
    let artifact = resolve_server_artifact(&def.software, &def.minecraft_version).await?;
    if matches!(artifact.installer.as_str(), "forge" | "quilt") {
        return Err(ApiError::bad_request(
            "This loader uses a generated launcher layout; update it manually after creating a backup.",
        ));
    }
    let allowed_domains: &'static [&'static str] = match artifact.allowed_domain {
        "fill-data.papermc.io" => &["fill-data.papermc.io"],
        "api.purpurmc.org" => &["api.purpurmc.org"],
        "meta.fabricmc.net" => &["meta.fabricmc.net"],
        "github.com" => &["github.com", "release-assets.githubusercontent.com"],
        _ => return Err(ApiError::bad_request("Untrusted server update source.")),
    };
    let client = safe_download_client(allowed_domains)?;
    let response = client
        .get(&artifact.url)
        .send()
        .await
        .map_err(ApiError::internal)?
        .error_for_status()
        .map_err(ApiError::internal)?;
    let final_host = response.url().host_str().unwrap_or_default();
    let trusted = final_host == artifact.allowed_domain
        || final_host.ends_with(&format!(".{}", artifact.allowed_domain))
        || (artifact.allowed_domain == "github.com"
            && final_host == "release-assets.githubusercontent.com");
    if !trusted {
        return Err(ApiError::bad_request(
            "Server update redirected to an untrusted host.",
        ));
    }
    let bytes = read_response_limited(response, 512 * 1024 * 1024, "Server update").await?;
    verify_artifact_digest(&bytes, &artifact.expected_sha256, "Server update")?;
    let _ = create_backup(
        State(state.clone()),
        AxumPath(id.clone()),
        Extension(session.clone()),
    )
    .await?;
    if artifact.installer.starts_with("native-") {
        let binary = if let Some(name) = artifact.installer.strip_prefix("native-tar:") {
            extract_native_binary(&bytes, name)?
        } else {
            bytes
        };
        let target = def.workdir.join("server");
        let temp = def.workdir.join(".server.blockharbor-update");
        fs::write(&temp, binary).map_err(ApiError::internal)?;
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&temp)
                .map_err(ApiError::internal)?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&temp, permissions).map_err(ApiError::internal)?;
        }
        fs::rename(&temp, &target).map_err(ApiError::internal)?;
    } else {
        let target = def.workdir.join("server.jar");
        let temp = def.workdir.join(".server.jar.blockharbor-update");
        fs::write(&temp, bytes).map_err(ApiError::internal)?;
        fs::rename(&temp, &target).map_err(ApiError::internal)?;
    }
    let snapshot = {
        let mut config = state.config.write().await;
        if let Some(entry) = config.servers.iter_mut().find(|entry| entry.id == id) {
            entry.software_version = artifact.software_version.clone();
        }
        config.clone()
    };
    persist_config(&state, snapshot)
        .await
        .map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_software_updated",
        &session.username,
        &format!("{} -> {}", def.name, artifact.software_version),
    );
    Ok(Json(
        json!({"ok":true,"version":artifact.software_version,"message":"Server software updated. Your automatic pre-update backup is available in Backups."}),
    ))
}

async fn check_mod_updates(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let manifest_path = def.workdir.join("blockharbor-modrinth.json");
    let manifest: Vec<Value> = fs::read(&manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let client = reqwest::Client::builder()
        .user_agent(format!("BlockHarbor/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(ApiError::internal)?;
    let mut updates = Vec::new();
    for entry in manifest {
        let project = entry
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let loader = entry
            .get("loader")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let game = entry
            .get("game_version")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("plugin");
        if project.is_empty() {
            continue;
        }
        let mut request = client.get(format!(
            "https://api.modrinth.com/v2/project/{project}/version"
        ));
        if !loader.is_empty() {
            request = request.query(&[("loaders", format!(r#"["{loader}"]"#))]);
        }
        if !game.is_empty() {
            request = request.query(&[("game_versions", format!(r#"["{game}"]"#))]);
        }
        let response = match request.send().await {
            Ok(response) if response.status().is_success() => response,
            _ => continue,
        };
        let versions: Vec<Value> = match response.json().await {
            Ok(versions) => versions,
            Err(_) => continue,
        };
        let Some(latest) = versions.first() else {
            continue;
        };
        let latest_id = latest.get("id").and_then(Value::as_str).unwrap_or_default();
        let current_id = entry
            .get("version_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !latest_id.is_empty() && latest_id != current_id {
            let files = latest.get("files").and_then(Value::as_array);
            let latest_file = files.and_then(|files| {
                files
                    .iter()
                    .find(|file| file.get("primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| files.first())
            });
            updates.push(json!({
                "project_id":project,"current_version_id":current_id,"latest_version_id":latest_id,
                "current_filename":entry.get("filename").and_then(Value::as_str).unwrap_or_default(),
                "latest_filename":latest_file.and_then(|file| file.get("filename")).and_then(Value::as_str).unwrap_or_default(),
                "latest_version_number":latest.get("version_number").and_then(Value::as_str).unwrap_or_default(),
                "kind":kind,"loader":loader,"game_version":game
            }));
        }
    }
    Ok(Json(json!({"updates":updates,"checked":true})))
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if ty.is_symlink() {
            continue;
        }
        if ty.is_dir() {
            copy_tree(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
        }
    }
    Ok(())
}

async fn list_backups(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> ApiResult {
    get_definition(&state, &id).await?;
    let directory = state.data_dir.join("backups").join(&id);
    let mut backups = Vec::new();
    for entry in fs::read_dir(&directory)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
    {
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().to_string();
        if !filename.ends_with(".tar.gz") || filename.contains('/') || filename.contains('\\') {
            continue;
        }
        if let Ok(metadata) = entry.metadata() {
            backups.push(json!({
                "filename": filename,
                "size_bytes": metadata.len(),
                "modified": metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map(|duration| duration.as_secs())
            }));
        }
    }
    backups.sort_by(|left, right| right["modified"].as_u64().cmp(&left["modified"].as_u64()));
    Ok(Json(json!({"backups":backups})))
}

async fn download_backup(
    State(state): State<AppState>,
    AxumPath((id, filename)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    get_definition(&state, &id).await?;
    if filename.len() > 180
        || !filename.ends_with(".tar.gz")
        || !filename
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        || filename.contains("..")
    {
        return Err(ApiError::bad_request("Invalid backup filename."));
    }
    let directory = state.data_dir.join("backups").join(&id);
    let canonical_dir = fs::canonicalize(&directory)
        .map_err(|_| ApiError::not_found("No backups exist for this server."))?;
    let path = fs::canonicalize(directory.join(&filename))
        .map_err(|_| ApiError::not_found("Backup not found."))?;
    if path.parent() != Some(canonical_dir.as_path()) || !path.is_file() {
        return Err(ApiError::not_found("Backup not found."));
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(ApiError::internal)?;
    let size = file.metadata().await.map_err(ApiError::internal)?.len();
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/gzip"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        axum::http::HeaderValue::from_str(&size.to_string()).map_err(ApiError::internal)?,
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .map_err(ApiError::internal)?,
    );
    Ok(response)
}

async fn create_backup(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    if is_running(&state, &id).await {
        return Err(ApiError::conflict(
            "Stop this server before creating a backup. Live directory archives are not guaranteed to be consistent.",
        ));
    }
    let source = fs::canonicalize(&def.workdir).map_err(ApiError::internal)?;
    let backup_dir = state.data_dir.join("backups").join(&id);
    fs::create_dir_all(&backup_dir).map_err(ApiError::internal)?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let suffix = Uuid::new_v4().simple().to_string();
    let filename = format!(
        "{}-{stamp}-{}.tar.gz",
        safe_filename(&def.name),
        &suffix[..8]
    );
    let output = backup_dir.join(&filename);
    let output_task = output.clone();
    let archive_result = tokio::task::spawn_blocking(move || -> Result<()> {
        let file = File::create(&output_task)?;
        let encoder = GzEncoder::new(file, Compression::fast());
        let mut archive = tar::Builder::new(encoder);
        archive.append_dir_all(".", &source)?;
        let encoder = archive.into_inner()?;
        encoder.finish()?;
        Ok(())
    })
    .await
    .map_err(ApiError::internal)?;
    if let Err(error) = archive_result {
        let _ = fs::remove_file(&output);
        return Err(ApiError::internal(error));
    }
    audit_event(
        &state,
        "backup_created",
        &session.username,
        &format!("{}:{}", id, filename),
    );
    Ok(Json(json!({"ok":true,"filename":filename})))
}
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn safe_filename(input: &str) -> String {
    let out: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    out.trim_matches('-').to_lowercase()
}

async fn list_files(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<FileQuery>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
    let rel = query.path.unwrap_or_default();
    let dir = safe_existing_path(&root, &rel).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !dir.is_dir() {
        return Err(ApiError::bad_request("Path is not a directory"));
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(ApiError::internal)? {
        let entry = entry.map_err(ApiError::internal)?;
        let ty = entry.file_type().map_err(ApiError::internal)?;
        if ty.is_symlink() {
            continue;
        }
        let meta = entry.metadata().map_err(ApiError::internal)?;
        entries.push(json!({"name":entry.file_name().to_string_lossy(),"kind":if ty.is_dir(){"directory"}else{"file"},"size":meta.len()}));
    }
    entries.sort_by(|a, b| {
        let ad = a["kind"] == "directory";
        let bd = b["kind"] == "directory";
        bd.cmp(&ad).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    Ok(Json(json!({"path":rel,"entries":entries})))
}

async fn upload_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    mut multipart: Multipart,
) -> ApiResult {
    let mut directory = String::new();
    let mut uploaded: Option<(String, Vec<u8>)> = None;
    while let Some(field) = multipart.next_field().await.map_err(ApiError::internal)? {
        let field_name = field.name().unwrap_or_default().to_string();
        match field_name.as_str() {
            "directory" => {
                directory = field.text().await.map_err(ApiError::internal)?;
            }
            "file" => {
                let filename = field.file_name().unwrap_or_default().to_string();
                let bytes = field.bytes().await.map_err(ApiError::internal)?.to_vec();
                uploaded = Some((filename, bytes));
            }
            _ => {}
        }
    }
    let (filename, bytes) =
        uploaded.ok_or_else(|| ApiError::bad_request("Choose a file to upload."))?;
    let name_path = Path::new(&filename);
    if filename.is_empty()
        || filename.len() > 255
        || name_path.components().count() != 1
        || !matches!(name_path.components().next(), Some(Component::Normal(_)))
        || filename.chars().any(|ch| matches!(ch, '/' | '\\' | '\0'))
    {
        return Err(ApiError::bad_request("Invalid upload filename."));
    }
    let def = get_definition(&state, &id).await?;
    let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
    let dir =
        safe_existing_path(&root, &directory).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !dir.is_dir() {
        return Err(ApiError::bad_request(
            "Upload destination is not a directory.",
        ));
    }
    let target = dir.join(&filename);
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ApiError::conflict("A file with that name already exists."));
        }
        Err(error) => return Err(ApiError::internal(error)),
    };
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&target);
        return Err(ApiError::internal(error));
    }
    audit_event(
        &state,
        "server_file_uploaded",
        &session.username,
        &format!("server={id}; path={directory}/{filename}"),
    );
    Ok(Json(json!({"ok":true,"name":filename,"size":bytes.len()})))
}

async fn download_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<FileQuery>,
) -> Response {
    let result = async {
        let def = get_definition(&state, &id).await?;
        let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
        let rel = query
            .path
            .ok_or_else(|| ApiError::bad_request("File path is required"))?;
        let rel_path = PathBuf::from(&rel);
        validate_relative(&rel_path).map_err(|e| ApiError::bad_request(e.to_string()))?;
        let unresolved = root.join(&rel_path);
        let meta = fs::symlink_metadata(&unresolved).map_err(ApiError::internal)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(ApiError::bad_request(
                "Only regular, non-symbolic-link files can be downloaded.",
            ));
        }
        let path =
            safe_existing_path(&root, &rel).map_err(|e| ApiError::bad_request(e.to_string()))?;
        let meta = fs::metadata(&path).map_err(ApiError::internal)?;
        if meta.len() > 512 * 1024 * 1024 {
            return Err(ApiError::bad_request(
                "File exceeds the 512 MiB download limit.",
            ));
        }
        let bytes = fs::read(&path).map_err(ApiError::internal)?;
        let filename = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("download");
        let safe_name: String = filename
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ' ') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let disposition = format!("attachment; filename=\"{}\"", safe_name.replace('"', "_"));
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_DISPOSITION, disposition)
            .body(Body::from(bytes))
            .map_err(ApiError::internal)
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn rename_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<RenameFileRequest>,
) -> ApiResult {
    let old_rel = PathBuf::from(&body.path);
    validate_relative(&old_rel).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let new_name = body.new_name.trim();
    let new_component = Path::new(new_name);
    if new_name.is_empty()
        || new_name.len() > 255
        || new_component.components().count() != 1
        || !matches!(
            new_component.components().next(),
            Some(Component::Normal(_))
        )
        || new_name.chars().any(|ch| matches!(ch, '/' | '\\' | '\0'))
    {
        return Err(ApiError::bad_request("Enter a valid new filename."));
    }
    let def = get_definition(&state, &id).await?;
    let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
    let unresolved = root.join(&old_rel);
    let meta = fs::symlink_metadata(&unresolved).map_err(ApiError::internal)?;
    if meta.file_type().is_symlink() {
        return Err(ApiError::bad_request(
            "Symbolic links cannot be renamed through BlockHarbor.",
        ));
    }
    let source =
        safe_existing_path(&root, &body.path).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !source.is_file() && !source.is_dir() {
        return Err(ApiError::bad_request(
            "Only regular files and directories can be renamed.",
        ));
    }
    let parent_rel = old_rel.parent().unwrap_or(Path::new(""));
    let parent = safe_existing_path(&root, &parent_rel.to_string_lossy())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let destination = parent.join(new_name);
    if destination.exists() || fs::symlink_metadata(&destination).is_ok() {
        return Err(ApiError::conflict("An item with that name already exists."));
    }
    fs::rename(&source, &destination).map_err(ApiError::internal)?;
    audit_event(
        &state,
        "server_file_renamed",
        &session.username,
        &format!("server={id}; from={}; to={new_name}", body.path),
    );
    Ok(Json(json!({"ok":true,"name":new_name})))
}

async fn read_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<FileQuery>,
) -> ApiResult {
    let def = get_definition(&state, &id).await?;
    let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
    let rel = query
        .path
        .ok_or_else(|| ApiError::bad_request("File path is required"))?;
    let path = safe_existing_path(&root, &rel).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let meta = fs::metadata(&path).map_err(ApiError::internal)?;
    if !meta.is_file() {
        return Err(ApiError::bad_request("Not a regular file"));
    }
    if meta.len() > MAX_TEXT_FILE_BYTES {
        return Err(ApiError::bad_request(
            "File is larger than 1 MB; editor only opens small text files",
        ));
    }
    let content = fs::read_to_string(&path)
        .map_err(|_| ApiError::bad_request("File is not valid UTF-8 text"))?;
    Ok(Json(json!({"path":rel,"content":content})))
}

async fn save_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(session): Extension<Session>,
    Json(body): Json<SaveFileRequest>,
) -> ApiResult {
    if body.content.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(ApiError::bad_request("Editor limit is 1 MB"));
    }
    let def = get_definition(&state, &id).await?;
    let root = fs::canonicalize(def.workdir).map_err(ApiError::internal)?;
    let rel = PathBuf::from(&body.path);
    validate_relative(&rel).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let filename = rel
        .file_name()
        .ok_or_else(|| ApiError::bad_request("Invalid filename"))?;
    let parent_rel = rel.parent().unwrap_or(Path::new(""));
    let parent = safe_existing_path(&root, &parent_rel.to_string_lossy())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !parent.is_dir() {
        return Err(ApiError::bad_request("Parent path is not a directory"));
    }
    let target = parent.join(filename);
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.file_type().is_symlink() {
            return Err(ApiError::bad_request(
                "Symbolic links cannot be edited through BlockHarbor.",
            ));
        }
        let canonical = fs::canonicalize(&target).map_err(ApiError::internal)?;
        if !canonical.starts_with(&root) || !canonical.is_file() {
            return Err(ApiError::bad_request("Unsafe file path"));
        }
    }
    // Atomically replace the leaf entry instead of truncating it in place.
    // If the leaf is swapped for a symlink after validation, rename replaces
    // that symlink rather than following it.
    let temporary = parent.join(format!(".blockharbor-save-{}", Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(body.content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, &target)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(ApiError::internal(error));
    }
    audit_event(
        &state,
        "server_file_saved",
        &session.username,
        &format!("server={id}; path={}", body.path),
    );
    Ok(Json(json!({"ok":true})))
}

fn validate_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("Path is empty");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            _ => bail!("Path traversal is not allowed"),
        }
    }
    Ok(())
}

fn safe_existing_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let rel = PathBuf::from(relative);
    if !relative.is_empty() {
        validate_relative(&rel)?;
    }
    let candidate = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let canonical = fs::canonicalize(candidate)?;
    if !canonical.starts_with(root) {
        bail!("Path escapes server directory");
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paper_mspt_output() {
        let output = "Server tick times (avg/min/max) from last 5s, 10s, 60s: 23.4/18.0/31.2, 24.1/19.0/33.0, 25.0/20.0/34.0";
        assert_eq!(parse_mspt(output), Some(23.4));
    }

    #[test]
    fn parses_legacy_mspt_output() {
        assert_eq!(parse_mspt("Mean tick time: 12.75 ms"), Some(12.75));
    }

    #[test]
    fn parses_java_heap_suffixes() {
        assert_eq!(arg_xmx_mib(&["-Xmx4G".into()]), Some(4096));
        assert_eq!(arg_xmx_mib(&["-Xmx512M".into()]), Some(512));
        assert_eq!(arg_xmx_mib(&["-Xmx1024K".into()]), Some(1));
        assert_eq!(arg_xmx_mib(&["-Xmxnope".into()]), None);
    }

    #[test]
    fn parses_java_major_versions() {
        assert_eq!(
            parse_java_major_from_output("openjdk version \"21.0.4\" 2024-07-16"),
            Some(21)
        );
        assert_eq!(
            parse_java_major_from_output("java version \"1.8.0_412\""),
            Some(8)
        );
        assert_eq!(
            parse_java_major_from_output("openjdk 25 2026-09-15"),
            Some(25)
        );
    }

    #[test]
    fn parses_initial_heap_and_compares_bounds() {
        assert_eq!(arg_xms_mib(&["-Xms2G".into()]), Some(2048));
        assert_eq!(arg_xmx_mib(&["-Xmx4G".into()]), Some(4096));
        assert_eq!(arg_xms_mib(&["-Xmsinvalid".into()]), None);
    }

    #[test]
    fn compares_dotted_versions_numerically() {
        assert_eq!(
            compare_dotted_versions("21.10.2", "21.9.99"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn blocks_relative_path_traversal() {
        assert!(validate_relative(Path::new("plugins/example.jar")).is_ok());
        assert!(validate_relative(Path::new("../outside.txt")).is_err());
        assert!(validate_relative(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn pumpkin_release_ranges_match_minecraft_versions() {
        assert!(pumpkin_tag_supports_version("0.3.0+26.4-26.70", "26.4.1"));
        assert!(pumpkin_tag_supports_version("0.2.2+26.3-26.60", "26.3"));
        assert!(!pumpkin_tag_supports_version("0.3.0+26.4-26.70", "26.3.9"));
    }

    #[test]
    fn shell_paths_are_quoted_safely() {
        assert_eq!(shell_single_quote("/tmp/has space"), "'/tmp/has space'");
        assert_eq!(shell_single_quote("/tmp/it's"), "'/tmp/it'\\''s'");
    }

    #[test]
    fn verifies_release_sha256_digests() {
        let bytes = b"blockharbor";
        let good = format!("{:x}", Sha256::digest(bytes));
        assert!(verify_artifact_digest(bytes, &Some(good), "test").is_ok());
        assert!(verify_artifact_digest(bytes, &Some("deadbeef".into()), "test").is_err());
    }

    #[test]
    fn usernames_are_restricted_to_safe_characters() {
        assert!(valid_username("panel.admin_1"));
        assert!(!valid_username("../admin"));
        assert!(!valid_username("ab"));
    }
}
