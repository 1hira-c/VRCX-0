//! VRChat sign-in lifecycle for the Web host.
//!
//! Desktop restores the saved account from its single login page and recovers background
//! sessions through `RuntimeHostActions`. The Web host keeps those exact paths: startup and
//! every browser tab use the throttled `start_auto_login`, joined into one request, and
//! runtime auth failures use the desktop recovery checks.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use tokio_util::sync::CancellationToken;
use vrcx_0_application::auth::{AutoLoginOutcome, LoginSessionState, SavedAuthSnapshot};
use vrcx_0_application_core::{RuntimeAuthScopeSnapshot, RuntimeVrchatAuthFailurePayload};
use vrcx_0_application_realtime::RealtimeTransportStartResult;
use vrcx_0_runtime_host_desktop::{auth_failure, RuntimeHostActions};

use crate::state::AppState;

/// Same cap as the login page countdown (`MAX_AUTO_LOGIN_DELAY_SECONDS`).
const MAX_AUTO_LOGIN_DELAY_SECONDS: i64 = 10;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StartupLoginPlan {
    pub user_id: String,
    pub delay: Duration,
}

/// Mirrors `executeReactAutoLogin`: only the last signed-in account is restored, after the
/// user's optional auto-login delay.
pub(crate) fn startup_login_plan(snapshot: &SavedAuthSnapshot) -> Option<StartupLoginPlan> {
    let user_id = snapshot.last_user_logged_in.as_deref().unwrap_or("").trim();
    if user_id.is_empty() {
        return None;
    }
    let seconds = if snapshot.auto_login_delay_enabled {
        snapshot
            .auto_login_delay_seconds
            .clamp(0, MAX_AUTO_LOGIN_DELAY_SECONDS)
    } else {
        0
    };
    Some(StartupLoginPlan {
        user_id: user_id.to_string(),
        delay: Duration::from_secs(seconds.unsigned_abs()),
    })
}

pub(crate) type AutoLoginResult = Result<AutoLoginOutcome, String>;
type SharedLogin = Shared<BoxFuture<'static, AutoLoginResult>>;

struct InFlightLogin {
    id: u64,
    user_id: String,
    login: SharedLogin,
    callers: Arc<AtomicUsize>,
    task: tokio::task::AbortHandle,
}

struct SignedIn {
    user_id: String,
    scope_generation: u64,
    outcome: AutoLoginOutcome,
}

#[derive(Default)]
struct CoordinatorState {
    next_id: u64,
    in_flight: Option<InFlightLogin>,
    signed_in: Option<SignedIn>,
}

impl CoordinatorState {
    fn live_sign_in(
        &self,
        user_id: &str,
        scope: &RuntimeAuthScopeSnapshot,
    ) -> Option<AutoLoginOutcome> {
        let signed_in = self.signed_in.as_ref()?;
        (signed_in.user_id == user_id
            && scope.active
            && scope.current_user_id == user_id
            && scope.generation == signed_in.scope_generation)
            .then(|| signed_in.outcome.clone())
    }
}

pub(crate) struct JoinedLogin {
    pub result: AutoLoginResult,
    /// Another caller (startup or a browser tab) received this same outcome.
    pub shared: bool,
}

/// Desktop has one login page, so one saved-account restore runs at a time. Browser tabs and
/// the startup task join it instead of superseding each other, which would repeat requests and
/// spend the per-hour auto-login allowance.
#[derive(Default)]
pub(crate) struct AutoLoginCoordinator {
    state: Arc<Mutex<CoordinatorState>>,
}

impl AutoLoginCoordinator {
    /// Shutdown only: stops an in-flight login so it cannot outlive the runtime being stopped.
    /// Waiting callers receive an error.
    pub(crate) fn abort(&self) {
        if let Some(in_flight) = self.state.lock().unwrap().in_flight.take() {
            in_flight.task.abort();
        }
    }

    pub(crate) async fn run(
        &self,
        user_id: &str,
        scope: impl Fn() -> RuntimeAuthScopeSnapshot + Send + 'static,
        start: impl FnOnce() -> BoxFuture<'static, AutoLoginResult>,
    ) -> JoinedLogin {
        let user_id = user_id.trim().to_string();
        let (login, callers) = {
            let mut state = self.state.lock().unwrap();
            // A tab can decide to restore just before it sees the server's new session.
            if let Some(outcome) = state.live_sign_in(&user_id, &scope()) {
                return JoinedLogin {
                    result: Ok(outcome),
                    shared: true,
                };
            }
            match state.in_flight.as_ref() {
                Some(in_flight) if in_flight.user_id == user_id => {
                    in_flight.callers.fetch_add(1, Ordering::AcqRel);
                    (in_flight.login.clone(), Arc::clone(&in_flight.callers))
                }
                _ => {
                    state.next_id += 1;
                    let id = state.next_id;
                    let login = start();
                    let coordinator = Arc::clone(&self.state);
                    let owner = user_id.clone();
                    // Runs to completion even if every caller stops waiting: an abandoned
                    // login would otherwise keep the login runtime's network gate forever.
                    // Server shutdown aborts it instead (see `abort`).
                    let task = tokio::spawn(async move {
                        let result = login.await;
                        let mut state = coordinator.lock().unwrap();
                        if state.in_flight.as_ref().is_some_and(|login| login.id == id) {
                            state.in_flight = None;
                            if let Ok(
                                outcome @ AutoLoginOutcome::Session(
                                    LoginSessionState::Authenticated { .. },
                                ),
                            ) = &result
                            {
                                let current = scope();
                                state.signed_in = (current.active
                                    && current.current_user_id == owner)
                                    .then(|| SignedIn {
                                        user_id: owner,
                                        scope_generation: current.generation,
                                        outcome: outcome.clone(),
                                    });
                            }
                        }
                        result
                    });
                    let abort = task.abort_handle();
                    let login = async move {
                        task.await
                            .unwrap_or_else(|error| Err(format!("Automatic login failed: {error}")))
                    }
                    .boxed()
                    .shared();
                    let callers = Arc::new(AtomicUsize::new(1));
                    state.in_flight = Some(InFlightLogin {
                        id,
                        user_id,
                        login: login.clone(),
                        callers: Arc::clone(&callers),
                        task: abort,
                    });
                    (login, callers)
                }
            }
        };
        let result = login.await;
        JoinedLogin {
            result,
            shared: callers.load(Ordering::Acquire) > 1,
        }
    }
}

/// The desktop host's auth-failure checks: only 401 and realtime 403 failures for the current
/// auth scope and realtime transport. Events from replaced sessions are ignored.
pub(crate) fn recovery_applies(
    scope: &RuntimeAuthScopeSnapshot,
    active_transport: Option<&RealtimeTransportStartResult>,
    failure: &RuntimeVrchatAuthFailurePayload,
) -> bool {
    auth_failure::is_actionable_runtime_auth_failure(failure)
        && auth_failure::runtime_auth_failure_matches_scope(scope, failure)
        && auth_failure::runtime_auth_failure_transport_matches(
            active_transport,
            failure.realtime_transport.as_ref(),
        )
}

/// Browser-only host: no window, tray, or OS notifications, but desktop background auth recovery.
pub(crate) struct WebRuntimeHostActions {
    pub runtime: Weak<AppState>,
    pub handle: tokio::runtime::Handle,
    pub shutdown: CancellationToken,
}

impl RuntimeHostActions for WebRuntimeHostActions {
    fn focus_main_window(&self) {}

    fn set_tray_icon_notification(&self, _notify: bool) {}

    fn refresh_tray_menu(&self) {}

    fn vrchat_auth_failed(&self, failure: &RuntimeVrchatAuthFailurePayload) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        if self.shutdown.is_cancelled()
            || !recovery_applies(
                &runtime.0.auth_scope_snapshot(),
                runtime.0.active_realtime_transport().as_ref(),
                failure,
            )
        {
            return;
        }
        let failure = failure.clone();
        let shutdown = self.shutdown.clone();
        self.handle.spawn(async move {
            // As on desktop, a login that replaced the scope before this task ran wins.
            if !auth_failure::runtime_auth_failure_matches_scope(
                &runtime.0.auth_scope_snapshot(),
                &failure,
            ) {
                return;
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = runtime.0.recover_background_auth_after_failure(failure.reason) => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use vrcx_0_application::auth::{
        AuthenticatedRuntimeSession, AutoLoginTerminalOutcome, SavedAuthAutoLoginStatus,
    };
    use vrcx_0_application_core::RuntimeRealtimeTransportEpoch;
    use vrcx_0_core::OwnerId;

    fn snapshot(user: Option<&str>, delay_enabled: bool, delay: i64) -> SavedAuthSnapshot {
        SavedAuthSnapshot {
            last_user_logged_in: user.map(str::to_string),
            saved_credentials_list: Vec::new(),
            auto_login_delay_enabled: delay_enabled,
            auto_login_delay_seconds: delay,
            auto_login_status: SavedAuthAutoLoginStatus::NotConfigured,
            auto_login_reason: String::new(),
        }
    }

    #[test]
    fn startup_plan_matches_the_login_page() {
        assert_eq!(startup_login_plan(&snapshot(None, true, 5)), None);
        assert_eq!(startup_login_plan(&snapshot(Some("  "), true, 5)), None);
        let plan = |enabled, seconds| {
            startup_login_plan(&snapshot(Some(" usr_1 "), enabled, seconds)).unwrap()
        };
        assert_eq!(plan(false, 5).user_id, "usr_1");
        assert_eq!(plan(false, 5).delay, Duration::ZERO);
        assert_eq!(plan(true, 5).delay, Duration::from_secs(5));
        assert_eq!(plan(true, 99).delay, Duration::from_secs(10));
        assert_eq!(plan(true, -3).delay, Duration::ZERO);
    }

    fn scope(user: &str, generation: u64, active: bool) -> RuntimeAuthScopeSnapshot {
        RuntimeAuthScopeSnapshot {
            current_user_id: user.into(),
            endpoint: "https://api.vrchat.cloud/api/1".into(),
            generation,
            active,
        }
    }

    fn authenticated() -> AutoLoginOutcome {
        AutoLoginOutcome::Session(LoginSessionState::Authenticated {
            session: AuthenticatedRuntimeSession::from_user(
                serde_json::json!({"id": "usr_1", "displayName": "One"}),
                "https://api.vrchat.cloud/api/1".into(),
                "wss://pipeline.vrchat.cloud".into(),
            ),
            snapshot: None,
        })
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_login_and_reuse_its_session() {
        let coordinator = Arc::new(AutoLoginCoordinator::default());
        let starts = Arc::new(AtomicUsize::new(0));
        let signed_in = Arc::new(AtomicBool::new(false));
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let current_scope = {
            let signed_in = Arc::clone(&signed_in);
            move || scope("usr_1", 7, signed_in.load(Ordering::Acquire))
        };
        let start = {
            let starts = Arc::clone(&starts);
            let signed_in = Arc::clone(&signed_in);
            move || {
                starts.fetch_add(1, Ordering::AcqRel);
                async move {
                    gate.await.unwrap();
                    signed_in.store(true, Ordering::Release);
                    Ok(authenticated())
                }
                .boxed()
            }
        };
        let first = {
            let coordinator = Arc::clone(&coordinator);
            let current_scope = current_scope.clone();
            tokio::spawn(async move { coordinator.run("usr_1", current_scope, start).await })
        };
        tokio::task::yield_now().await;
        let second = {
            let coordinator = Arc::clone(&coordinator);
            let current_scope = current_scope.clone();
            tokio::spawn(async move {
                coordinator
                    .run("usr_1", current_scope, || {
                        unreachable!("joins the running login")
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        release.send(()).unwrap();
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert!(first.shared && second.shared);
        assert!(matches!(
            second.result,
            Ok(AutoLoginOutcome::Session(
                LoginSessionState::Authenticated { .. }
            ))
        ));
        assert_eq!(starts.load(Ordering::Acquire), 1);

        // A late tab reuses the live session instead of calling VRChat again.
        let late = coordinator
            .run("usr_1", current_scope.clone(), || {
                unreachable!("session is live")
            })
            .await;
        assert!(late.result.is_ok());

        // After the session ends, a new login page view retries, like desktop.
        signed_in.store(false, Ordering::Release);
        let retry = coordinator
            .run("usr_1", current_scope, || {
                async {
                    Ok(AutoLoginOutcome::Terminal(
                        AutoLoginTerminalOutcome::Expired {
                            snapshot: Box::new(snapshot(None, false, 0)),
                        },
                    ))
                }
                .boxed()
            })
            .await;
        assert!(!retry.shared);
        assert!(matches!(
            retry.result,
            Ok(AutoLoginOutcome::Terminal(
                AutoLoginTerminalOutcome::Expired { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn failures_are_not_reused_after_the_attempt_finishes() {
        let coordinator = AutoLoginCoordinator::default();
        let starts = AtomicUsize::new(0);
        for _ in 0..2 {
            let result = coordinator
                .run(
                    "usr_1",
                    || scope("", 0, false),
                    || {
                        starts.fetch_add(1, Ordering::AcqRel);
                        async { Err("network unavailable".to_string()) }.boxed()
                    },
                )
                .await;
            assert!(!result.shared);
            assert!(result.result.is_err());
        }
        assert_eq!(starts.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn shutdown_abort_releases_waiting_callers() {
        let coordinator = Arc::new(AutoLoginCoordinator::default());
        let (started, entered) = tokio::sync::oneshot::channel::<()>();
        let waiting = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move {
                coordinator
                    .run(
                        "usr_1",
                        || scope("", 0, false),
                        move || {
                            async move {
                                started.send(()).unwrap();
                                std::future::pending::<AutoLoginResult>().await
                            }
                            .boxed()
                        },
                    )
                    .await
            })
        };
        entered.await.unwrap();
        coordinator.abort();
        let joined = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(joined.result.is_err());
        assert!(coordinator.state.lock().unwrap().in_flight.is_none());
    }

    fn failure(
        status_code: i32,
        transport: Option<RuntimeRealtimeTransportEpoch>,
    ) -> RuntimeVrchatAuthFailurePayload {
        RuntimeVrchatAuthFailurePayload {
            owner_user_id: OwnerId::new("usr_1"),
            endpoint: "https://api.vrchat.cloud/api/1".into(),
            path: "auth/user".into(),
            reason: "Missing Credentials".into(),
            status_code,
            auth_scope_generation: 7,
            realtime_transport: transport,
        }
    }

    #[test]
    fn recovery_uses_desktop_failure_and_stale_session_checks() {
        let live = scope("usr_1", 7, true);
        let transport = RealtimeTransportStartResult {
            generation: 2,
            client_run_id: 3,
            session_generation: 4,
        };
        let epoch = |generation| RuntimeRealtimeTransportEpoch {
            client_run_id: 3,
            generation,
            session_generation: 4,
        };
        assert!(recovery_applies(&live, None, &failure(401, None)));
        assert!(recovery_applies(
            &live,
            Some(&transport),
            &failure(403, Some(epoch(2)))
        ));
        // Plain HTTP 403s are permission errors, not session loss.
        assert!(!recovery_applies(
            &live,
            Some(&transport),
            &failure(403, None)
        ));
        assert!(!recovery_applies(&live, None, &failure(500, None)));
        // Failures from a replaced login or realtime connection are ignored.
        assert!(!recovery_applies(
            &scope("usr_1", 8, true),
            None,
            &failure(401, None)
        ));
        assert!(!recovery_applies(
            &scope("usr_1", 7, false),
            None,
            &failure(401, None)
        ));
        assert!(!recovery_applies(
            &live,
            Some(&transport),
            &failure(401, Some(epoch(1)))
        ));
    }
}
