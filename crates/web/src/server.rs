use crate::{
    auth::{startup_login_plan, AutoLoginCoordinator, JoinedLogin, WebRuntimeHostActions},
    commands,
    error::AppError,
    state::AppState,
};
use axum::{
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, FutureExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    convert::Infallible,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, OnceCell, Semaphore};
use tower_http::services::ServeDir;
use vrcx_0_application::auth::{
    AutoLoginOutcome, AutoLoginStartInput, LoginSessionCancelInput, LoginSessionState,
};
use vrcx_0_application_core::{GuiRuntimeMode, RuntimeEventSink};
use vrcx_0_contracts::annual_recap::AnnualRecapInput;
use vrcx_0_local_server::{generate_token, tokens_match};
use vrcx_0_runtime_host_desktop::{
    annual_recap_snapshot_exists, annual_recap_view_without_screenshots, AnnualRecapPreparation,
    AnnualRecapReadiness, DatabaseUpgradeLifecycle, DesktopRuntimeHostState, ScreenshotIndex,
};

const HOST_COMMANDS: &[&str] = &[
    "app__take_data_dir_migration_result",
    "app__take_pending_desktop_notification_activation",
    "app__append_error_log",
    "app__get_app_data_dir_state",
    "app__profile_restore_take_last_result",
    "app__shared_collection_import_status",
    "app__privacy_lock_setup_request_take",
    "app__drain_pending_deep_links",
    "app__runtime_background_job_record",
    "app__integration_api_status",
    "app__feed_logger_status",
    "app__get_host_capabilities",
    "app__startup_bootstrap_snapshot_get",
    "app__system_language",
    "app__system_culture",
    "app__backend_runtime_combined_snapshot_get",
    "app__ancillary_runtime_snapshot_get",
    "app__database_upgrade_preflight",
    "app__database_upgrade_run",
    "app__database_upgrade_progress",
    "app__database_upgrade_retry",
    "app__database_upgrade_start_fresh",
    "app__database_upgrade_failure_log_path",
    "app__get_legacy_vrcx_migration_status",
    "app__runtime_group_instances_refresh",
    "app__annual_recap_view",
    "app__web_startup_login_cancel",
];

struct WebAnnualRecapReadiness<'a>(&'a DesktopRuntimeHostState);

impl AnnualRecapReadiness for WebAnnualRecapReadiness<'_> {
    fn database_available(&self) -> bool {
        self.0.database_available()
    }

    fn screenshot_index(&self) -> ScreenshotIndex {
        ScreenshotIndex::Settled
    }

    fn rescan_screenshots(&self) {}
}

const SESSION_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
#[derive(Clone)]
pub struct WebState {
    pub runtime: Arc<AppState>,
    pub events: broadcast::Sender<Value>,
    pub shutdown: tokio_util::sync::CancellationToken,
    auth: Arc<WebAuth>,
    requests: Arc<Semaphore>,
    startup: Arc<OnceCell<()>>,
    /// Cancelled once a browser takes over VRChat sign-in; the startup login then stands down.
    startup_login_cancel: tokio_util::sync::CancellationToken,
    auto_login: Arc<AutoLoginCoordinator>,
    annual_recap: Arc<AnnualRecapPreparation>,
    restart: Arc<AtomicBool>,
}
struct WebSession {
    created: Instant,
    cookie_path: String,
}
struct WebAuth {
    token: String,
    sessions: Mutex<HashMap<String, WebSession>>,
    secure_cookie: bool,
}
impl WebState {
    pub fn new(runtime: Arc<AppState>, token: String, secure_cookie: bool) -> Self {
        let (events, _) = broadcast::channel(1024);
        let shutdown = tokio_util::sync::CancellationToken::new();
        runtime.0.set_runtime_event_sink(WebEvents(events.clone()));
        runtime.0.set_runtime_host_actions(WebRuntimeHostActions {
            runtime: Arc::downgrade(&runtime),
            handle: tokio::runtime::Handle::current(),
            shutdown: shutdown.clone(),
        });
        Self {
            runtime,
            events,
            shutdown,
            auth: Arc::new(WebAuth {
                token,
                sessions: Mutex::new(HashMap::new()),
                secure_cookie,
            }),
            requests: Arc::new(Semaphore::new(16)),
            startup: Arc::new(OnceCell::new()),
            startup_login_cancel: tokio_util::sync::CancellationToken::new(),
            auto_login: Arc::new(AutoLoginCoordinator::default()),
            annual_recap: Arc::new(AnnualRecapPreparation::default()),
            restart: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The process owns one startup task, which stays alive across recoverable DB failures.
    pub async fn start_backend(&self) {
        self.startup.get_or_init(|| self.start_backend_once()).await;
    }

    async fn start_backend_once(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        // This join is deliberately not cancelled: spawn_blocking migrations cannot be aborted.
        match self.runtime.0.database_upgrade().run().await {
            Ok(result) if result.status.is_ready() => {}
            result => {
                tracing::error!(?result, "Database startup needs attention in the browser");
            }
        }
        let mut ready = self.runtime.0.database_upgrade().readiness();
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return,
            result = ready.wait_for(|ready| *ready) => {
                if result.is_err() { return; }
            }
        }
        // No window exists, so the runtime always serves as desktop background mode.
        self.runtime
            .0
            .set_gui_backend_runtime_mode(GuiRuntimeMode::Background);
        self.runtime.0.start_data_services();
        self.startup_login().await;
    }

    /// The login page's restore, run once without a browser: same delay, throttle, and
    /// cookie-then-saved-credential order as desktop.
    async fn startup_login(&self) {
        let plan = || {
            self.runtime
                .0
                .saved_auth_snapshot()
                .inspect_err(|error| tracing::warn!(%error, "Saved accounts are unavailable"))
                .ok()
                .as_ref()
                .and_then(startup_login_plan)
        };
        let Some(initial) = plan() else {
            return;
        };
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return,
            _ = self.startup_login_cancel.cancelled() => return,
            _ = tokio::time::sleep(initial.delay) => {}
        }
        // The login page restarts its countdown when the saved account changes; skip instead.
        if plan().is_none_or(|current| current.user_id != initial.user_id) {
            return;
        }
        // Once sent, the request is not abandoned: browser actions supersede it through the
        // login runtime, and an unanswered verification challenge is cleaned up below.
        let joined = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return,
            joined = self.auto_login(&initial.user_id) => joined,
        };
        match joined.result {
            Ok(AutoLoginOutcome::Session(
                LoginSessionState::Challenge { attempt_id, .. }
                | LoginSessionState::DeviceApproval { attempt_id, .. },
            )) if !joined.shared => {
                // Only a browser can answer verification. Its login page restores again.
                self.runtime
                    .0
                    .cancel_login_session(LoginSessionCancelInput { attempt_id })
                    .await;
                tracing::warn!("Automatic login needs verification; sign in using the browser");
            }
            Ok(AutoLoginOutcome::Session(LoginSessionState::Authenticated { .. })) => {
                tracing::info!("Restored the saved VRChat account");
            }
            Ok(outcome) => {
                tracing::warn!(
                    ?outcome,
                    "Automatic login unavailable; sign in using the browser"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "Automatic login unavailable; sign in using the browser");
            }
        }
    }

    async fn auto_login(&self, user_id: &str) -> JoinedLogin {
        let scope_runtime = self.runtime.clone();
        let login_runtime = self.runtime.clone();
        let input = AutoLoginStartInput {
            user_id: user_id.to_string(),
        };
        self.auto_login
            .run(
                user_id,
                move || scope_runtime.0.auth_scope_snapshot(),
                move || {
                    async move {
                        login_runtime
                            .0
                            .start_auto_login(input)
                            .await
                            .map_err(|error| error.to_string())
                    }
                    .boxed()
                },
            )
            .await
    }

    fn ensure_auth_ready(&self) -> Result<(), AppError> {
        if !*self.runtime.0.database_upgrade().readiness().borrow() {
            return Err(vrcx_0_application_core::Error::Custom(
                "Database recovery must finish before signing in.".into(),
            )
            .into());
        }
        if self.shutdown.is_cancelled() {
            return Err(
                vrcx_0_application_core::Error::Custom("Server is shutting down.".into()).into(),
            );
        }
        Ok(())
    }

    /// Browser sign-in actions replace the pending startup login rather than wait behind it.
    fn take_over_sign_in(&self) -> Result<(), AppError> {
        self.ensure_auth_ready()?;
        self.startup_login_cancel.cancel();
        Ok(())
    }

    async fn wait_for_auth_startup(&self) -> Result<(), AppError> {
        self.ensure_auth_ready()?;
        self.start_backend().await;
        if self.shutdown.is_cancelled() {
            return Err(
                vrcx_0_application_core::Error::Custom("Server is shutting down.".into()).into(),
            );
        }
        Ok(())
    }

    pub async fn stop_backend(
        &self,
        startup: tokio::task::JoinHandle<()>,
    ) -> Result<(), tokio::task::JoinError> {
        self.shutdown.cancel();
        startup.await?;
        // A shared VRChat login keeps the runtime alive; requests waiting on it then finish.
        self.auto_login.abort();
        // Includes dispatch tasks whose HTTP clients disconnected during spawn_blocking.
        let _permits = self.requests.acquire_many(16).await.unwrap();
        let runtime = self.runtime.clone();
        tokio::task::spawn_blocking(move || {
            runtime.0.stop_for_application_exit("web-shutdown", || {})
        })
        .await
    }

    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::Acquire)
    }
}

impl DatabaseUpgradeLifecycle for WebState {
    fn stop_runtime_services(&self) {
        // Stop accepting work and cancel the readiness/auth wait before resetting the DB.
        // The current recovery request is drained before the runtime is rebuilt.
        self.shutdown.cancel();
    }

    fn request_restart(&self) {
        self.restart.store(true, Ordering::Release);
        self.shutdown.cancel();
    }
}
struct WebEvents(broadcast::Sender<Value>);
impl RuntimeEventSink for WebEvents {
    fn emit(&self, name: &str, payload: Value) {
        let _ = self.0.send(json!({"event": name, "payload": payload}));
    }
}
impl WebAuth {
    fn session(&self, headers: &HeaderMap) -> Option<String> {
        let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
        let value = cookie
            .split(';')
            .find_map(|entry| entry.trim().strip_prefix("vrcx0_session="))?;
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, created| created.created.elapsed() < SESSION_AGE);
        sessions.contains_key(value).then(|| value.to_string())
    }
    fn cookie(&self, value: &str, age: u64, path: &str) -> String {
        format!(
            "vrcx0_session={value}; Path={path}; HttpOnly; SameSite=Strict; Max-Age={age}{}",
            if self.secure_cookie { "; Secure" } else { "" }
        )
    }
}

pub fn router(state: WebState, static_dir: PathBuf) -> Router {
    let protected = Router::new()
        .route(
            "/api/session",
            get(|| async { Json(json!({"authenticated":true})) }).delete(logout),
        )
        .route("/api/capabilities", get(capabilities))
        .route("/api/invoke/{command}", post(invoke))
        .route("/api/events", get(events))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    Router::new()
        .merge(protected)
        .route("/api/login", post(login))
        .route("/healthz", get(|| async { Json(json!({"ok":true})) }))
        .fallback_service(ServeDir::new(static_dir).append_index_html_on_directories(true))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}
async fn security_headers(request: Request, next: Next) -> Response {
    // A non-simple header prevents cross-origin form/fetch CSRF. No CORS is enabled.
    if !matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && request
        .headers()
        .get("x-vrcx-web")
        .and_then(|h| h.to_str().ok())
        != Some("1")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
        .headers_mut()
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    // Home Assistant embeds the UI in a same-origin iframe.
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        "frame-ancestors 'self'".parse().unwrap(),
    );
    response
}
async fn authenticate(State(state): State<WebState>, request: Request, next: Next) -> Response {
    if state.auth.session(request.headers()).is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Login {
    token: String,
    #[serde(default = "root_cookie_path")]
    cookie_path: String,
}
fn root_cookie_path() -> String {
    "/".into()
}
fn valid_cookie_path(path: &str) -> bool {
    path.starts_with('/')
        && path.ends_with('/')
        && path.len() <= 512
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._~%".contains(&b))
}
async fn login(State(state): State<WebState>, Json(input): Json<Login>) -> Response {
    if !tokens_match(input.token.trim(), &state.auth.token) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !valid_cookie_path(&input.cookie_path) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(token) = generate_token() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut sessions = state.auth.sessions.lock().unwrap();
    sessions.retain(|_, created| created.created.elapsed() < SESSION_AGE);
    if sessions.len() >= 64 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    sessions.insert(
        token.clone(),
        WebSession {
            created: Instant::now(),
            cookie_path: input.cookie_path.clone(),
        },
    );
    (
        [(
            header::SET_COOKIE,
            state
                .auth
                .cookie(&token, SESSION_AGE.as_secs(), &input.cookie_path),
        )],
        Json(json!({"authenticated": true})),
    )
        .into_response()
}
async fn logout(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let path = state
        .auth
        .session(&headers)
        .and_then(|session| state.auth.sessions.lock().unwrap().remove(&session))
        .map(|session| session.cookie_path)
        .unwrap_or_else(root_cookie_path);
    (
        [(header::SET_COOKIE, state.auth.cookie("", 0, &path))],
        StatusCode::NO_CONTENT,
    )
        .into_response()
}
async fn capabilities() -> Json<Value> {
    Json(
        json!({"protocolVersion":1, "host":"server", "commands":commands::COMMANDS.iter().chain(HOST_COMMANDS).collect::<Vec<_>>(),
        "desktopAgents": {"supported":false,"devices":[]}, "capabilities": host_capabilities()}),
    )
}
fn host_capabilities() -> Value {
    let mut result =
        json!({"platform":"unknown","arch":std::env::consts::ARCH,"linuxPackageKind":"unknown"});
    for name in [
        "localDatabase",
        "websocketRuntime",
        "runtimeRealtimeTransport",
        "gameLogWatcher",
        "runtimeGameLogIngest",
        "runtimeGameLogSideEffects",
        "runtimeGameClientLifecycle",
        "gameProcessMonitor",
        "vrchatPathDiscovery",
        "steamLibraryDiscovery",
        "steamRuntimeIntegration",
        "registryPrefs",
        "gameLaunch",
        "vrchatLaunchPipe",
        "screenshotCache",
    ] {
        let enabled = matches!(
            name,
            "localDatabase" | "websocketRuntime" | "runtimeRealtimeTransport"
        );
        result[name] = json!({"supported":enabled,"enabled":enabled,"available":enabled, "reason":if enabled {None} else {Some("Requires a connected desktop agent (not implemented yet).")}});
    }
    result
}
async fn invoke(
    State(state): State<WebState>,
    Path(command): Path<String>,
    Json(args): Json<Value>,
) -> Response {
    if state.shutdown.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Ok(permit) = state.requests.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let handle = tokio::runtime::Handle::current();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        handle.block_on(dispatch(state, &command, args))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, Json(error)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn dispatch(state: WebState, command: &str, args: Value) -> Result<Value, AppError> {
    match command {
        // Sign-in, cancel, and logout supersede the startup login through the login runtime,
        // as on desktop, instead of waiting for it to finish.
        "app__vrchat_auth_session_start"
        | "app__vrchat_auth_session_cancel"
        | "app__vrchat_auth_session_end" => state.take_over_sign_in()?,
        // The browser's countdown was cancelled; the server's must not sign in either.
        "app__web_startup_login_cancel" => {
            state.startup_login_cancel.cancel();
            return Ok(Value::Null);
        }
        "app__vrchat_auth_session_respond"
        | "app__vrchat_auth_saved_credential_delete"
        | "app__vrchat_auth_saved_password_clear" => state.ensure_auth_ready()?,
        "app__vrchat_auth_auto_login_start" => {
            state.take_over_sign_in()?;
            let input: AutoLoginStartInput =
                serde_json::from_value(args.get("input").cloned().unwrap_or(Value::Null))?;
            return state
                .auto_login(&input.user_id)
                .await
                .result
                .map_err(|message| vrcx_0_application_core::Error::Custom(message).into())
                .and_then(|outcome| Ok(serde_json::to_value(outcome)?));
        }
        // A browser that loads during the startup login should see its result, not a 401.
        "app__vrchat_auth_current_user_get" => state.wait_for_auth_startup().await?,
        _ => {}
    }
    let runtime = &state.runtime.0;
    Ok(match command {
        "app__append_error_log" => {
            let entry: String =
                serde_json::from_value(args.get("entry").cloned().unwrap_or(Value::Null))?;
            runtime.append_error_log(&entry.chars().take(16384).collect::<String>());
            Value::Null
        }
        "app__get_app_data_dir_state" => serde_json::to_value(runtime.data_dir().state()?)?,
        "app__profile_restore_take_last_result" => {
            serde_json::to_value(runtime.profile_backup().take_last_restore_result()?)?
        }
        "app__shared_collection_import_status" => {
            serde_json::to_value(runtime.shared_collection_import_status())?
        }
        "app__take_data_dir_migration_result" => {
            serde_json::to_value(runtime.data_dir().take_last_result()?)?
        }
        "app__take_pending_desktop_notification_activation" => Value::Null,
        "app__privacy_lock_setup_request_take" => json!(false),
        "app__drain_pending_deep_links" => json!([]),
        "app__runtime_background_job_record" => {
            runtime.record_runtime_job(serde_json::from_value(
                args.get("input").cloned().unwrap_or(Value::Null),
            )?);
            Value::Null
        }
        "app__integration_api_status" => {
            serde_json::to_value(runtime.integration_api().status().await?)?
        }
        "app__feed_logger_status" => serde_json::to_value(runtime.feed_logger().probe().await?)?,
        "app__get_host_capabilities" => host_capabilities(),
        "app__startup_bootstrap_snapshot_get" => {
            let mut snapshot = serde_json::to_value(runtime.startup_bootstrap_snapshot()?)?;
            snapshot["hostCapabilities"] = host_capabilities();
            snapshot
        }
        "app__system_language" => json!(vrcx_0_runtime_host_desktop::system_language()),
        "app__system_culture" => json!(vrcx_0_runtime_host_desktop::system_culture()),
        "app__backend_runtime_combined_snapshot_get" => {
            serde_json::to_value(runtime.backend_runtime_combined_snapshot())?
        }
        "app__ancillary_runtime_snapshot_get" => {
            serde_json::to_value(runtime.ancillary_runtime_snapshot().await)?
        }
        "app__database_upgrade_preflight" => {
            serde_json::to_value(runtime.database_upgrade().preflight().await?)?
        }
        "app__database_upgrade_run" => {
            serde_json::to_value(runtime.database_upgrade().run().await?)?
        }
        "app__database_upgrade_progress" => {
            serde_json::to_value(runtime.database_upgrade().progress())?
        }
        "app__database_upgrade_retry" => {
            serde_json::to_value(runtime.database_upgrade().retry().await?)?
        }
        "app__database_upgrade_start_fresh" => json!(
            runtime
                .database_upgrade()
                .start_fresh(Arc::new(state.clone()))
                .await?
        ),
        "app__database_upgrade_failure_log_path" => {
            json!(runtime.database_upgrade().failure_log_path())
        }
        "app__get_legacy_vrcx_migration_status" => json!({"available":false,"detected":false}),
        "app__runtime_group_instances_refresh" => {
            runtime.refresh_runtime_group_instances().await;
            Value::Null
        }
        "app__annual_recap_view" => {
            let input: AnnualRecapInput =
                serde_json::from_value(args.get("input").cloned().unwrap_or(Value::Null))?;
            let snapshot_data = runtime.local_data().clone();
            let snapshot_input = input.clone();
            let readiness = WebAnnualRecapReadiness(runtime);
            let turn = state
                .annual_recap
                .turn(input.owner_user_id.as_str(), &readiness, move || {
                    annual_recap_snapshot_exists(&snapshot_data, &snapshot_input)
                })
                .await?;
            let local_data = runtime.local_data().clone();
            let home_world_id = runtime.home_world_id(&input.owner_user_id);
            let friend_ids = runtime.current_friend_ids(&input.owner_user_id);
            let view = turn
                .run(move |cancellation| {
                    annual_recap_view_without_screenshots(
                        &local_data,
                        home_world_id,
                        friend_ids,
                        input,
                        &|| cancellation.is_cancelled(),
                    )
                })
                .await?;
            serde_json::to_value(view)?
        }
        _ => return commands::dispatch(state.runtime, command, args).await,
    })
}
async fn events(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(session) = state.auth.session(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let receiver = state.events.subscribe();
    let stream = stream::unfold(
        (receiver, state.auth, session, state.shutdown),
        |(mut rx, auth, session, shutdown)| async move {
            loop {
                if !auth
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&session)
                    .is_some_and(|created| created.created.elapsed() < SESSION_AGE)
                {
                    return None;
                }
                let received = tokio::select! {
                    _ = shutdown.cancelled() => return None,
                    received = tokio::time::timeout(Duration::from_secs(15), rx.recv()) => received,
                };
                let value = match received {
                    Ok(Ok(value)) => value,
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                        json!({"event":"web:resync","payload":null})
                    }
                    Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                    Err(_) => continue,
                };
                if !auth
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&session)
                    .is_some_and(|created| created.created.elapsed() < SESSION_AGE)
                {
                    return None;
                }
                return Some((
                    Ok::<_, Infallible>(Event::default().json_data(value).unwrap()),
                    (rx, auth, session, shutdown),
                ));
            }
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_cookie_expires_and_is_not_the_access_token() {
        let auth = WebAuth {
            token: "access-token".into(),
            sessions: Mutex::new(HashMap::new()),
            secure_cookie: true,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "vrcx0_session=access-token".parse().unwrap(),
        );
        assert!(auth.session(&headers).is_none());
        auth.sessions.lock().unwrap().insert(
            "device-session".into(),
            WebSession {
                created: Instant::now(),
                cookie_path: "/".into(),
            },
        );
        headers.insert(
            header::COOKIE,
            "other=x; vrcx0_session=device-session".parse().unwrap(),
        );
        assert!(auth.session(&headers).is_some());
        auth.sessions.lock().unwrap().insert(
            "device-session".into(),
            WebSession {
                created: Instant::now() - SESSION_AGE,
                cookie_path: "/".into(),
            },
        );
        assert!(auth.session(&headers).is_none());
        assert!(auth
            .cookie("x", 10, "/api/hassio_ingress/test/")
            .contains("HttpOnly; SameSite=Strict; Max-Age=10; Secure"));
    }
    #[test]
    fn ingress_cookie_paths_cannot_inject_attributes() {
        assert!(valid_cookie_path("/api/hassio_ingress/test/"));
        assert!(!valid_cookie_path("/; Domain=example.com;/"));
        assert!(!valid_cookie_path("relative/"));
    }
    #[test]
    fn desktop_operations_are_not_exposed_by_the_web_bridge() {
        for forbidden in [
            "app__open_link",
            "app__get_file_base64",
            "app__write_config_file",
            "app__start_game_from_path",
            "app__open_file_selector_dialog",
            "app__annual_recap_photo",
            "app__annual_recap_audio_prepare",
            "app__run_screenshot_backfill",
        ] {
            assert!(!commands::COMMANDS.contains(&forbidden));
        }
        assert!(commands::COMMANDS.contains(&"app__vrchat_auth_session_start"));
        assert!(!host_capabilities()["gameLaunch"]["available"]
            .as_bool()
            .unwrap());
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use vrcx_0_application_core::{
        BackendRuntimeAuthStatus, BackendRuntimeMode, BackendRuntimePhase,
    };
    use vrcx_0_platform::app_paths::{AppDataDirResolution, AppDataDirSource};
    use vrcx_0_runtime_host_desktop::{DesktopRuntimeHostOptions, DesktopRuntimeHostState};

    fn test_runtime(dir: &std::path::Path) -> Arc<AppState> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        std::fs::create_dir_all(dir).unwrap();
        Arc::new(AppState(
            DesktopRuntimeHostState::new_server(DesktopRuntimeHostOptions {
                realtime_origin: "http://localhost:9000".into(),
                launched_from_autostart: false,
                app_data_dir: AppDataDirResolution {
                    current_dir: dir.to_path_buf(),
                    default_dir: dir.to_path_buf(),
                    persisted_dir: None,
                    cli_dir: Some(dir.to_path_buf()),
                    source: AppDataDirSource::Cli,
                },
                app_version: "test".into(),
                app_update_build_label: String::new(),
                app_update_build_badge: String::new(),
                app_update_check_disabled: true,
                updater_port: Arc::new(vrcx_0_application_core::NoopUpdaterPort),
                database_maintenance_cache_dir: Some(dir.join("maintenance-cache")),
                task_executor: Arc::new(crate::executor::TokioRuntimeTaskExecutor),
            })
            .unwrap(),
        ))
    }

    /// Startup reached sign-in, but sent nothing to VRChat because no account was saved.
    fn assert_started_without_saved_account(runtime: &AppState) {
        let snapshot = runtime.0.backend_runtime_snapshot();
        assert_eq!(snapshot.mode, BackendRuntimeMode::Background);
        assert_eq!(snapshot.phase, BackendRuntimePhase::Idle);
        assert_eq!(snapshot.auth_status, BackendRuntimeAuthStatus::Unknown);
    }

    async fn upgrade_request(app: Router, command: &str) -> Value {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/invoke/{command}"))
                    .header("content-type", "application/json")
                    .header("x-vrcx-web", "1")
                    .header("cookie", "vrcx0_session=upgrade-test")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    fn upgrade_router(state: &WebState, dir: PathBuf) -> Router {
        state.auth.sessions.lock().unwrap().insert(
            "upgrade-test".into(),
            WebSession {
                created: Instant::now(),
                cookie_path: "/".into(),
            },
        );
        router(state.clone(), dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn browser_retry_resumes_services_after_failed_or_interrupted_upgrade() {
        for failure in ["failed", "interrupted", "unreadable-status"] {
            let dir = std::env::temp_dir()
                .join(format!("vrcx-web-upgrade-{}", generate_token().unwrap()));
            std::fs::create_dir_all(&dir).unwrap();
            let db = vrcx_0_persistence::DatabaseService::new(&dir.join("VRCX-0.sqlite3")).unwrap();
            db.begin_upgrade_with_progress(0, 18, None, None, None, |_, _| {})
                .unwrap();
            if failure == "failed" {
                db.fail_upgrade("injected upgrade failure".into()).unwrap();
            }
            drop(db);
            if failure == "unreadable-status" {
                std::fs::write(dir.join("db-upgrade/upgrade-active.json"), "{").unwrap();
            }
            let runtime = test_runtime(&dir);
            let state = WebState::new(runtime.clone(), "test-token".into(), false);
            let app = upgrade_router(&state, dir.clone());
            let startup_state = state.clone();
            let mut startup = tokio::spawn(async move { startup_state.start_backend().await });
            let initial = upgrade_request(app.clone(), "app__database_upgrade_run").await;
            assert_eq!(
                initial["status"],
                if failure == "unreadable-status" {
                    "failed"
                } else {
                    "blocked"
                }
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut startup)
                    .await
                    .is_err()
            );
            assert_eq!(
                runtime.0.backend_runtime_snapshot().phase,
                BackendRuntimePhase::Idle
            );
            let checkpoint =
                dir.join("maintenance-cache/database-maintenance/wal-checkpoint-last-attempt.txt");
            assert!(!checkpoint.exists());

            // Two browser tabs may retry together. Both must release the same startup task.
            let (first, second) = tokio::join!(
                upgrade_request(app.clone(), "app__database_upgrade_retry"),
                upgrade_request(app.clone(), "app__database_upgrade_retry")
            );
            assert_eq!(first["status"], "upgraded");
            assert_eq!(second["status"], "upgraded");
            tokio::time::timeout(Duration::from_secs(5), startup)
                .await
                .unwrap()
                .unwrap();
            assert_started_without_saved_account(&runtime);
            tokio::time::timeout(Duration::from_secs(2), async {
                while !checkpoint.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();

            // Further successful run/retry requests must not restart login or reset its mode.
            runtime
                .0
                .set_gui_backend_runtime_mode(GuiRuntimeMode::Foreground);
            upgrade_request(app.clone(), "app__database_upgrade_run").await;
            upgrade_request(app.clone(), "app__database_upgrade_retry").await;
            assert_eq!(
                runtime.0.backend_runtime_snapshot().mode,
                BackendRuntimeMode::Foreground
            );
            drop(app);
            runtime.0.stop_for_application_exit("test", || {});
            drop(state);
            drop(runtime);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn already_ready_runtime_starts_once_without_http_upgrade() {
        let dir =
            std::env::temp_dir().join(format!("vrcx-web-ready-{}", generate_token().unwrap()));
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test-token".into(), false);
        assert_eq!(
            runtime.0.database_upgrade().run().await.unwrap().status,
            vrcx_0_application::profile::DatabaseUpgradeRunStatus::Upgraded
        );
        tokio::time::timeout(Duration::from_secs(5), state.start_backend())
            .await
            .unwrap();
        assert_started_without_saved_account(&runtime);
        runtime
            .0
            .set_gui_backend_runtime_mode(GuiRuntimeMode::Foreground);
        state.start_backend().await;
        assert_eq!(
            runtime.0.backend_runtime_snapshot().mode,
            BackendRuntimeMode::Foreground
        );
        runtime.0.stop_for_application_exit("test", || {});
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_runtime_retry_wakes_startup_without_http_dispatch() {
        let dir =
            std::env::temp_dir().join(format!("vrcx-web-direct-{}", generate_token().unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("db-upgrade")).unwrap();
        std::fs::write(dir.join("db-upgrade/upgrade-active.json"), "{").unwrap();
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test".into(), false);
        let startup_state = state.clone();
        let mut startup = tokio::spawn(async move { startup_state.start_backend().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut startup)
                .await
                .is_err()
        );
        runtime.0.database_upgrade().retry().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), startup)
            .await
            .unwrap()
            .unwrap();
        assert_started_without_saved_account(&runtime);
        runtime.0.stop_for_application_exit("test", || {});
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_recovery_archives_database_and_requests_server_restart() {
        let dir =
            std::env::temp_dir().join(format!("vrcx-web-fresh-{}", generate_token().unwrap()));
        std::fs::create_dir_all(dir.join("db-upgrade")).unwrap();
        std::fs::write(dir.join("db-upgrade/upgrade-active.json"), "{").unwrap();
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test".into(), false);
        let app = upgrade_router(&state, dir.clone());
        assert_eq!(
            upgrade_request(app.clone(), "app__database_upgrade_run").await["status"],
            "failed"
        );
        let startup_state = state.clone();
        let startup = tokio::spawn(async move { startup_state.start_backend().await });
        let recovery = upgrade_request(app.clone(), "app__database_upgrade_start_fresh").await;
        let recovery = std::path::Path::new(recovery.as_str().unwrap());
        assert!(recovery.join("VRCX-0.sqlite3").is_file());
        assert!(state.restart_requested());
        assert!(!*runtime.0.database_upgrade().readiness().borrow());
        state.stop_backend(startup).await.unwrap();
        drop(app);
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_joins_blocking_startup_and_disconnected_requests() {
        let dir = std::env::temp_dir().join(format!("vrcx-web-stop-{}", generate_token().unwrap()));
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test".into(), false);
        let (release_startup, startup_gate) = std::sync::mpsc::channel();
        let startup = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || startup_gate.recv().unwrap())
                .await
                .unwrap();
        });
        let permit = state.requests.clone().acquire_owned().await.unwrap();
        let (release_request, request_gate) = std::sync::mpsc::channel();
        // Dropping the handle models a disconnected client; blocking work retains its permit.
        drop(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            request_gate.recv().unwrap();
        }));
        let stop_state = state.clone();
        let mut stop = tokio::spawn(async move { stop_state.stop_backend(startup).await.unwrap() });
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut stop)
            .await
            .is_err());
        release_startup.send(()).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut stop)
            .await
            .is_err());
        release_request.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .unwrap()
            .unwrap();
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn invoke_request(command: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/invoke/{command}"))
            .header("content-type", "application/json")
            .header("x-vrcx-web", "1")
            .header("cookie", "vrcx0_session=upgrade-test")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn browser_sign_in_actions_do_not_wait_for_the_startup_login() {
        let dir =
            std::env::temp_dir().join(format!("vrcx-web-auth-start-{}", generate_token().unwrap()));
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test".into(), false);
        runtime.0.database_upgrade().run().await.unwrap();
        let app = upgrade_router(&state, dir.clone());
        let startup_state = state.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let startup = tokio::spawn(async move {
            startup_state
                .startup
                .get_or_init(|| async {
                    entered.send(()).unwrap();
                    gate.await.unwrap();
                })
                .await;
        });
        started.await.unwrap();
        // Desktop can cancel or log out while auto-login runs; the login runtime orders them.
        let cancel = tokio::time::timeout(
            Duration::from_secs(2),
            app.clone().oneshot(invoke_request(
                "app__vrchat_auth_session_cancel",
                json!({"input": {"attemptId": ""}}),
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(cancel.status(), StatusCode::OK);
        assert!(state.startup_login_cancel.is_cancelled());
        // The current-user probe still waits so a browser does not race the restore.
        let mut probe = tokio::spawn(app.clone().oneshot(invoke_request(
            "app__vrchat_auth_current_user_get",
            json!({}),
        )));
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut probe)
            .await
            .is_err());
        // Shut down first so the released probe resolves locally instead of calling VRChat.
        state.shutdown.cancel();
        release.send(()).unwrap();
        let probe = tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(probe.status(), StatusCode::BAD_REQUEST);
        state.stop_backend(startup).await.unwrap();
        drop(app);
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn startup_login_waits_for_the_delay_and_yields_to_the_browser() {
        let dir =
            std::env::temp_dir().join(format!("vrcx-web-auth-delay-{}", generate_token().unwrap()));
        let runtime = test_runtime(&dir);
        let state = WebState::new(runtime.clone(), "test".into(), false);
        runtime.0.database_upgrade().run().await.unwrap();
        runtime
            .0
            .config_set_values(
                [
                    ("lastUserLoggedIn", "usr_saved"),
                    ("autoLoginDelayEnabled", "true"),
                    ("autoLoginDelaySeconds", "10"),
                ]
                .map(|(key, value)| vrcx_0_contracts::ConfigWriteEntry {
                    key: key.into(),
                    value: value.into(),
                })
                .into(),
            )
            .unwrap();
        let saved = runtime.0.saved_auth_snapshot().unwrap();
        assert_eq!(saved.last_user_logged_in.as_deref(), Some("usr_saved"));
        assert_eq!(saved.auto_login_delay_seconds, 10);
        let app = upgrade_router(&state, dir.clone());
        let startup_state = state.clone();
        let mut startup = tokio::spawn(async move { startup_state.start_backend().await });
        // The countdown runs before any VRChat request, as on the login page.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut startup)
                .await
                .is_err()
        );
        assert_eq!(
            runtime.0.backend_runtime_snapshot().auth_status,
            BackendRuntimeAuthStatus::Unknown
        );
        // Cancelling the browser countdown also stops the server's.
        let cancel = app
            .clone()
            .oneshot(invoke_request("app__web_startup_login_cancel", json!({})))
            .await
            .unwrap();
        assert_eq!(cancel.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(2), startup)
            .await
            .unwrap()
            .unwrap();
        assert_started_without_saved_account(&runtime);
        drop(app);
        runtime.0.stop_for_application_exit("test", || {});
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn authentication_csrf_rpc_events_and_logout() {
        let dir = std::env::temp_dir().join(format!("vrcx-web-test-{}", generate_token().unwrap()));
        let runtime = test_runtime(&dir);
        let state = WebState::new(
            runtime.clone(),
            "a-test-access-token-at-least-32-characters".into(),
            true,
        );
        let app = router(state.clone(), dir.clone());
        let request = |method: &str, path: &str, cookie: Option<&str>, csrf: bool, body: Value| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json");
            if let Some(cookie) = cookie {
                builder = builder.header("cookie", cookie);
            }
            if csrf {
                builder = builder.header("x-vrcx-web", "1");
            }
            builder.body(Body::from(body.to_string())).unwrap()
        };
        let response = app
            .clone()
            .oneshot(request("GET", "/api/session", None, false, Value::Null))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let login_body = json!({"token":"a-test-access-token-at-least-32-characters"});
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/login",
                None,
                false,
                login_body.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/login",
                None,
                true,
                json!({"token":"wrong"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .clone()
            .oneshot(request("POST", "/api/login", None, true, login_body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert!(!cookie.contains("a-test-access"));
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/invoke/storage__set",
                Some(&cookie),
                true,
                json!({"key":"test", "value":"persisted"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/invoke/storage__get_all",
                Some(&cookie),
                true,
                json!({}),
            ))
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["test"],
            "persisted"
        );
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/api/invoke/app__open_link",
                Some(&cookie),
                true,
                json!({"url":"file:///etc/passwd"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                "/api/events",
                Some(&cookie),
                false,
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        state
            .events
            .send(json!({"event":"test", "payload":{"revision":1}}))
            .unwrap();
        let mut body = response.into_body();
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(frame.data_ref().unwrap())
            .unwrap()
            .contains("revision"));
        drop(body);
        let response = app
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/session",
                Some(&cookie),
                true,
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = app
            .oneshot(request(
                "GET",
                "/api/capabilities",
                Some(&cookie),
                false,
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        runtime.0.stop_for_application_exit("test", || {});
        drop(state);
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
