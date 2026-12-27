//! hive-agentd: runs the owner's agents, one container each.
//!
//! Only hive-api talks to it, over the private compose network, with a shared
//! bearer token. It is the only service with the Docker socket. It generates
//! each agent's key and never returns it; the owner's phone signs the agent's
//! NIP-OA authorization, which this service checks against the claimed owner
//! before it starts anything. Provider API keys are stored here and are never
//! returned either.
//!
//! Lifecycle: `create` (key reserved, state `awaiting_authorization`) →
//! `authorize` (tag checked, desired `running`) → the reconciler starts the
//! container. `stop` sets desired `stopped` and survives restarts; a crash is
//! retried by Docker (`on-failure:5`), then reported as `failed`.

mod docker;
mod profile;
mod store;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;

use store::{AgentRecord, Desired, Provider, ProviderKind, Store};

/// Everything the handlers share.
#[derive(Clone)]
pub struct App {
    store: Arc<Store>,
    token: Arc<String>,
    owner_file: PathBuf,
    docker: Arc<docker::Docker>,
    /// One reconcile at a time, so a request and the loop never both create a container.
    reconcile: Arc<tokio::sync::Mutex<()>>,
    /// Agents whose profile task is running now (at most one each).
    profiles: Arc<std::sync::Mutex<Profiles>>,
    /// The last sign-in check per subscription CLI (not persisted).
    sign_ins: Arc<std::sync::Mutex<HashMap<&'static str, serde_json::Value>>>,
    /// One sign-in check at a time (each check container has a fixed name).
    checks: Arc<tokio::sync::Mutex<()>>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let data = PathBuf::from(env("AGENTD_DATA_DIR").unwrap_or_else(|| "/data".into()));
    let token_file = env("AGENTD_TOKEN_FILE").context("AGENTD_TOKEN_FILE is required")?;
    let token = std::fs::read_to_string(&token_file)
        .context("could not read AGENTD_TOKEN_FILE")?
        .trim()
        .to_string();
    if token.len() < 32 {
        anyhow::bail!("the agentd token must be at least 32 characters");
    }
    let docker = docker::Docker {
        image: env("AGENTD_AGENT_IMAGE").context("AGENTD_AGENT_IMAGE is required")?,
        network: env("AGENTD_NETWORK").context("AGENTD_NETWORK is required")?,
        relay_url: env("AGENTD_RELAY_URL").context("AGENTD_RELAY_URL is required")?,
        run_dir: data.join("run"),
        memory: env("AGENTD_AGENT_MEMORY").unwrap_or_else(|| "1g".into()),
        cpus: env("AGENTD_AGENT_CPUS").unwrap_or_else(|| "1".into()),
        add_host: match env("AGENTD_AGENT_ADD_HOST") {
            Some(h) => Some(docker::check_add_host(&h)?),
            None => None,
        },
        bin: "docker".into(),
        profile_timeout: docker::PROFILE_TIMEOUT,
        cleanup_timeout: docker::CLEANUP_TIMEOUT,
        cli_image: env("AGENTD_CLI_IMAGE"),
        login_prefix: login_prefix(env("AGENTD_LOGIN_VOLUME_PREFIX"))?,
        cli_memory: env("AGENTD_CLI_MEMORY").unwrap_or_else(|| "2g".into()),
        check_timeout: docker::CHECK_TIMEOUT,
    };
    let app = App {
        store: Arc::new(Store::open(&data).await?),
        token: Arc::new(token),
        owner_file: PathBuf::from(
            env("AGENTD_OWNER_FILE").context("AGENTD_OWNER_FILE is required")?,
        ),
        docker: Arc::new(docker),
        reconcile: Arc::new(tokio::sync::Mutex::new(())),
        profiles: Arc::default(),
        sign_ins: Arc::default(),
        checks: Arc::default(),
    };
    app.docker
        .ensure_network()
        .await
        .map_err(anyhow::Error::msg)
        .context("agent network")?;
    tokio::spawn(reconcile_loop(app.clone()));
    let addr: SocketAddr = env("AGENTD_BIND")
        .unwrap_or_else(|| "0.0.0.0:3300".into())
        .parse()?;
    let router = Router::new()
        .route("/agents", get(list_agents).post(create_agent))
        .route("/agents/{id}", get(get_agent).delete(delete_agent))
        .route("/agents/{id}/authorize", post(authorize_agent))
        .route("/agents/{id}/start", post(start_agent))
        .route("/agents/{id}/stop", post(stop_agent))
        .route("/providers", get(list_providers))
        .route("/providers/{id}", put(put_provider).delete(delete_provider))
        .route("/providers/{id}/check", post(check_provider))
        .route("/capabilities", get(capabilities))
        .route("/health", get(|| async { "ok" }))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "hive-agentd listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

/// The sign-in volume prefix (`<compose project>_login-`): a Docker volume
/// name start, so letters, digits, `_`, `.` and `-` only.
fn login_prefix(value: Option<String>) -> anyhow::Result<String> {
    let prefix = value.unwrap_or_else(|| "hive_login-".into());
    let ok = prefix.len() <= 64
        && prefix.starts_with(|c: char| c.is_ascii_alphanumeric())
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !ok {
        anyhow::bail!("AGENTD_LOGIN_VOLUME_PREFIX is not a volume name prefix: {prefix:?}");
    }
    Ok(prefix)
}

async fn shutdown() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

fn err(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}

fn authorized(app: &App, headers: &HeaderMap) -> bool {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(given) = value.strip_prefix("Bearer ") else {
        return false;
    };
    given.len() == app.token.len() && bool::from(given.as_bytes().ct_eq(app.token.as_bytes()))
}

macro_rules! guard {
    ($app:expr, $headers:expr) => {
        if !authorized(&$app, &$headers) {
            return err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    };
}

async fn owner(app: &App) -> Result<String, (StatusCode, &'static str)> {
    let raw = tokio::fs::read(&app.owner_file)
        .await
        .map_err(|_| (StatusCode::CONFLICT, "this server has not been claimed yet"))?;
    let value: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "owner file unreadable"))?;
    value
        .get("pubkey")
        .and_then(|p| p.as_str())
        .map(str::to_string)
        .ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "owner file has no pubkey",
        ))
}

async fn view(app: &App, record: &AgentRecord) -> serde_json::Value {
    match app.docker.inspect(&record.id).await {
        Ok(container) => record.view(container.as_ref()),
        Err(message) => {
            let mut out = record.view(None);
            out["lastError"] = json!(message);
            out
        }
    }
}

async fn list_agents(State(app): State<App>, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let mut out = Vec::new();
    for record in app.store.agents().await {
        out.push(view(&app, &record).await);
    }
    Json(json!({ "agents": out })).into_response()
}

async fn get_agent(State(app): State<App>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    guard!(app, headers);
    match app.store.agent(&id).await {
        Some(record) => Json(view(&app, &record).await).into_response(),
        None => err(StatusCode::NOT_FOUND, "no such agent"),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateBody {
    name: String,
    instructions: String,
    provider_id: String,
    model: String,
    /// Optional client id for this create (e.g. a UUID). A retry with the
    /// same id and intent returns the first agent; another intent is a 409.
    #[serde(default)]
    request_id: Option<String>,
}

async fn create_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Response {
    guard!(app, headers);
    if let Err((status, message)) = owner(&app).await {
        return err(status, message);
    }
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return err(StatusCode::BAD_REQUEST, "name must be 1 to 60 characters");
    }
    if body.instructions.len() > 20_000 {
        return err(
            StatusCode::BAD_REQUEST,
            "instructions are too long (20,000 bytes at most)",
        );
    }
    if body.model.trim().is_empty() || body.model.len() > 200 {
        return err(StatusCode::BAD_REQUEST, "model is required");
    }
    let Some(provider) = app.store.provider(&body.provider_id).await else {
        return err(StatusCode::BAD_REQUEST, "no such provider connection");
    };
    if provider.kind.subscription().is_some() && app.docker.cli_image.is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "this server does not offer subscription agents",
        );
    }
    let created = match body.request_id.as_deref() {
        None => app
            .store
            .create_agent(
                name,
                &body.instructions,
                &body.provider_id,
                body.model.trim(),
            )
            .await
            .map(|record| (StatusCode::CREATED, record, false))
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e)),
        Some(request_id) if !store::valid_request_id(request_id) => Err(err(
            StatusCode::BAD_REQUEST,
            "requestId must be 8 to 64 letters, digits, '-' or '_'",
        )),
        Some(request_id) => {
            let intent = store::CreateIntent {
                name,
                instructions: &body.instructions,
                provider_id: &body.provider_id,
                model: body.model.trim(),
            };
            match app.store.create_agent_once(request_id, &intent).await {
                Ok(store::Created::New(record)) => Ok((StatusCode::CREATED, record, false)),
                Ok(store::Created::Replayed(record)) => Ok((StatusCode::OK, record, true)),
                Err(store::CreateRefusal::Conflict) => Err(err(
                    StatusCode::CONFLICT,
                    "this requestId was already used for a different agent",
                )),
                Err(store::CreateRefusal::Deleted) => Err(err(
                    StatusCode::GONE,
                    "this requestId created an agent that has since been deleted",
                )),
                Err(store::CreateRefusal::Io(e)) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, e)),
            }
        }
    };
    match created {
        Ok((status, record, replayed)) => {
            let preimage = store::auth_preimage(&record.pubkey);
            let mut out = view(&app, &record).await;
            out["authPreimage"] = json!(preimage);
            if let Some(request_id) = &record.request_id {
                out["requestId"] = json!(request_id);
            }
            out["replayed"] = json!(replayed);
            (status, Json(out)).into_response()
        }
        Err(response) => response,
    }
}

/// What this agentd supports, for hive-api's public handshake.
/// Subscriptions are offered only with an agent-cli image configured.
async fn capabilities(State(app): State<App>, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let subscriptions = app.docker.cli_image.is_some();
    let mut capabilities = CAPABILITIES.to_vec();
    if subscriptions {
        capabilities.extend(SUBSCRIPTION_CAPABILITIES);
    }
    let kinds: Vec<&str> = ProviderKind::ALL
        .iter()
        .filter(|k| subscriptions || k.subscription().is_none())
        .map(|k| k.name())
        .collect();
    Json(json!({ "capabilities": capabilities, "providerKinds": kinds })).into_response()
}

/// Feature names clients may rely on. Add one per contract; never reuse.
const CAPABILITIES: &[&str] = &[
    "agents-v1",
    "agent-create-request-id-v1",
    "agent-auth-preimage-v1",
    "agent-start-stop-v1",
    "providers-v1",
    "provider-create-only-v1",
];

/// With subscriptions: the `*-subscription` kinds (no key; the owner signs
/// in on the server) and `POST /providers/{id}/check`.
const SUBSCRIPTION_CAPABILITIES: &[&str] = &["subscription-providers-v1", "provider-check-v1"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizeBody {
    auth_tag: String,
}

async fn authorize_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AuthorizeBody>,
) -> Response {
    guard!(app, headers);
    let owner = match owner(&app).await {
        Ok(owner) => owner,
        Err((status, message)) => return err(status, message),
    };
    let Some(record) = app.store.agent(&id).await else {
        return err(StatusCode::NOT_FOUND, "no such agent");
    };
    if let Err(e) = store::verify_auth_tag(&body.auth_tag, &owner, &record.pubkey) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    let record = match app.store.authorize(&id, &body.auth_tag).await {
        Ok(record) => record,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    reconcile_one(&app, &record, false).await;
    Json(view(&app, &record).await).into_response()
}

async fn set_desired(app: App, headers: HeaderMap, id: String, desired: Desired) -> Response {
    guard!(app, headers);
    let record = match app.store.set_desired(&id, desired).await {
        Ok(Some(record)) => record,
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such agent"),
        Err(e) => return err(StatusCode::CONFLICT, e),
    };
    let cancelled = if desired == Desired::Stopped {
        cancel_profile(&app, &id).await
    } else {
        Ok(())
    };
    // An explicit Start must recover a clean exit or used-up retries, which
    // the background loop deliberately leaves alone.
    reconcile_one(&app, &record, desired == Desired::Running).await;
    if let Err(e) = cancelled {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    Json(view(&app, &record).await).into_response()
}

async fn start_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    set_desired(app, headers, id, Desired::Running).await
}

async fn stop_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    set_desired(app, headers, id, Desired::Stopped).await
}

async fn delete_agent(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    guard!(app, headers);
    if app.store.agent(&id).await.is_none() {
        return err(StatusCode::NOT_FOUND, "no such agent");
    }
    if let Err(e) = cancel_profile(&app, &id).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    // Reconciliation must not recreate the container between removal and
    // committing the deletion. It re-reads the record under this same lock.
    let turn = app.reconcile.lock().await;
    if let Err(e) = app.docker.remove(&id).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let deleted = app.store.delete_agent(&id).await;
    drop(turn);
    // A loop pass may have started a task between the first cancel and here.
    let cancelled = cancel_profile(&app, &id).await;
    match deleted.and(cancelled) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// A provider's view plus, for a subscription, its last sign-in check.
fn provider_view(app: &App, provider: &Provider) -> serde_json::Value {
    let mut view = provider.view();
    if let Some(cli) = provider.kind.subscription() {
        let last = app.sign_ins.lock().unwrap().get(cli).cloned();
        view["signIn"] = last.unwrap_or(serde_json::Value::Null);
    }
    view
}

async fn list_providers(State(app): State<App>, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let providers: Vec<_> = app
        .store
        .providers()
        .await
        .iter()
        .map(|p| provider_view(&app, p))
        .collect();
    Json(json!({ "providers": providers })).into_response()
}

/// Check a subscription's sign-in now: `{signedIn, models, error, checkedAt}`.
/// Always 200 for a subscription connection; `signedIn` says how it went.
async fn check_provider(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    guard!(app, headers);
    let Some(provider) = app.store.provider(&id).await else {
        return err(StatusCode::NOT_FOUND, "no such provider connection");
    };
    let Some(cli) = provider.kind.subscription() else {
        return err(
            StatusCode::BAD_REQUEST,
            "only subscription connections have a sign-in to check",
        );
    };
    // One at a time, and never queued behind another: a waiting request
    // would outlive the apps' 30 s limit.
    let Ok(_one_at_a_time) = app.checks.try_lock() else {
        return err(
            StatusCode::CONFLICT,
            "a sign-in check is already running; try again in a moment",
        );
    };
    let checked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let result = match app.docker.check_login(cli).await {
        Ok(answer) => {
            let (signed_in, models, error) = docker::sign_in_result(&answer);
            json!({
                "signedIn": signed_in,
                "models": models,
                "error": error,
                "checkedAt": checked_at,
            })
        }
        Err(error) => json!({
            "signedIn": false,
            "models": [],
            "error": error,
            "checkedAt": checked_at,
        }),
    };
    app.sign_ins.lock().unwrap().insert(cli, result.clone());
    Json(result).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderBody {
    kind: ProviderKind,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    /// Add only: 409 if the id exists (never replaces or reuses a stored key).
    #[serde(default)]
    create_only: bool,
}

async fn put_provider(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ProviderBody>,
) -> Response {
    guard!(app, headers);
    if body.kind.subscription().is_some() && app.docker.cli_image.is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "this server does not offer subscription agents",
        );
    }
    if body.create_only {
        return match app
            .store
            .create_provider(&id, body.kind, body.base_url, body.api_key)
            .await
        {
            Ok(provider) => (StatusCode::CREATED, Json(provider.view())).into_response(),
            Err(store::ProviderRefusal::Exists) => err(
                StatusCode::CONFLICT,
                "a provider connection with this id already exists",
            ),
            Err(store::ProviderRefusal::Invalid(e)) => err(StatusCode::BAD_REQUEST, e),
        };
    }
    match app
        .store
        .put_provider(&id, body.kind, body.base_url, body.api_key)
        .await
    {
        Ok(provider) => Json(provider.view()).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_provider(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    guard!(app, headers);
    match app.store.delete_provider(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such provider connection"),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

/// Make the container match the record. `force` is the first pass after this
/// service starts (normally a host restart) or the owner's explicit Start:
/// an agent the owner wants running is started once, whatever its last exit was.
async fn reconcile_one(app: &App, record: &AgentRecord, force: bool) {
    let id = record.id.clone();
    {
        let _turn = app.reconcile.lock().await;
        // Re-read under the lock: the record may have changed since it was fetched.
        let Some(record) = app.store.agent(&id).await else {
            return;
        };
        let record = &record;
        let container = match app.docker.inspect(&record.id).await {
            Ok(container) => container,
            Err(error) => {
                if record.last_error.as_ref() != Some(&error) {
                    let _ = app.store.set_error(&record.id, Some(error)).await;
                }
                return;
            }
        };
        let result = match (record.desired, record.auth_tag.is_some(), container) {
            (Desired::Running, true, None) => match app.store.launch(record).await {
                Ok(launch) => app.docker.run(&record.id, &launch).await,
                Err(e) => Err(e),
            },
            (Desired::Running, true, Some(c)) if c.should_start(force) => {
                app.docker.start(&record.id).await
            }
            (Desired::Stopped, _, Some(c)) if c.running => app.docker.stop(&record.id).await,
            _ => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(agent = %record.id, %error, "reconcile failed");
            let _ = app.store.set_error(&record.id, Some(error)).await;
        } else if record.last_error.is_some() {
            let _ = app.store.set_error(&record.id, None).await;
        }
    }
    // Outside the lifecycle lock: a slow relay never holds up Start or Stop.
    ensure_profile(app, &id).await;
}

/// The running profile tasks, at most one per agent.
#[derive(Default)]
struct Profiles {
    next: u64,
    tasks: HashMap<String, ProfileTask>,
}

struct ProfileTask {
    generation: u64,
    /// Set once the task is registered; until then it waits and does nothing.
    abort: Option<tokio::task::AbortHandle>,
    /// Closes when the task has ended (finished or aborted).
    done: tokio::sync::watch::Receiver<()>,
}

/// Clears an agent's in-flight mark when its profile task ends, however it
/// ends (done, failed or aborted), but only its own mark. Dropping it also
/// closes the task's `done` channel.
struct InFlight {
    profiles: Arc<std::sync::Mutex<Profiles>>,
    id: String,
    generation: u64,
    _done: tokio::sync::watch::Sender<()>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut profiles = self.profiles.lock().unwrap();
        if profiles.tasks.get(&self.id).map(|t| t.generation) == Some(self.generation) {
            profiles.tasks.remove(&self.id);
        }
    }
}

/// Give the agent a display name on the relay, in the background. Best
/// effort: it never touches the agent's container and never blocks the
/// lifecycle; a failure is logged and retried on the next pass. At most one
/// task runs per agent; Stop and Delete cancel it. Returns the task when one
/// was started.
async fn ensure_profile(app: &App, id: &str) -> Option<tokio::task::JoinHandle<()>> {
    if !app.store.agent(id).await?.needs_profile() {
        return None;
    }
    let (done_tx, done_rx) = tokio::sync::watch::channel(());
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let generation = {
        let mut profiles = app.profiles.lock().unwrap();
        if profiles.tasks.contains_key(id) {
            return None;
        }
        profiles.next += 1;
        let generation = profiles.next;
        profiles.tasks.insert(
            id.to_string(),
            ProfileTask {
                generation,
                abort: None,
                done: done_rx,
            },
        );
        generation
    };
    let guard = InFlight {
        profiles: app.profiles.clone(),
        id: id.to_string(),
        generation,
        _done: done_tx,
    };
    let task_app = app.clone();
    let task = tokio::spawn(async move {
        let guard = guard;
        // Do nothing until registered: a cancel before that means never start.
        if go_rx.await.is_err() {
            return;
        }
        publish_profile(&task_app, &guard.id).await;
    });
    register(app, id, generation, &task, go_tx);
    Some(task)
}

/// Install the task's abort handle and let it begin, unless a cancel removed
/// its entry first: then it is aborted and never begins. Returns whether it
/// may run.
fn register(
    app: &App,
    id: &str,
    generation: u64,
    task: &tokio::task::JoinHandle<()>,
    go: tokio::sync::oneshot::Sender<()>,
) -> bool {
    let mut profiles = app.profiles.lock().unwrap();
    match profiles.tasks.get_mut(id) {
        Some(entry) if entry.generation == generation => {
            entry.abort = Some(task.abort_handle());
            go.send(()).is_ok()
        }
        _ => {
            task.abort();
            false
        }
    }
}

/// Cancel the agent's profile task (Stop, Delete) and wait, bounded, until it
/// has ended and its helper container is gone. A helper that has not yet been
/// handed its request then never sends it. A request already sent is not
/// recalled.
async fn cancel_profile(app: &App, id: &str) -> Result<(), String> {
    let task = app.profiles.lock().unwrap().tasks.remove(id);
    let mut ended = Ok(());
    if let Some(task) = task {
        if let Some(abort) = &task.abort {
            abort.abort();
        }
        let mut done = task.done;
        ended = tokio::time::timeout(app.docker.cleanup_timeout, async {
            while done.changed().await.is_ok() {}
        })
        .await
        .map_err(|_| "the profile task did not stop in time".to_string());
    }
    // Always, even with no task left: a helper an earlier cleanup could not
    // remove is removed now, so a repeated Stop or Delete recovers it.
    let cleaned = app.docker.cleanup_profile_helper(id).await;
    ended.and(cleaned)
}

async fn publish_profile(app: &App, id: &str) {
    match profile_step(app, id).await {
        Ok(false) => {}
        Ok(true) => {
            if let Err(error) = app.store.set_profile_published(id).await {
                tracing::warn!(agent = %id, %error, "could not record the profile");
            }
        }
        Err(error) => tracing::warn!(agent = %id, %error, "profile not published; will retry"),
    }
}

/// `Ok(true)`: the agent has a profile now (it had one, or the relay accepted
/// ours). `Ok(false)`: nothing to do any more.
async fn profile_step(app: &App, id: &str) -> Result<bool, String> {
    // Re-check now: the agent may have been stopped, deleted or named meanwhile.
    let Some(record) = app.store.agent(id).await else {
        return Ok(false);
    };
    if !record.needs_profile() {
        return Ok(false);
    }
    let auth_tag = record.auth_tag.clone().unwrap_or_default();
    let keys = app.store.agent_keys(id).await?;
    let base = profile::http_base(&app.docker.relay_url);
    let query = profile::query_request(&keys, &base)?;
    let answer = app
        .docker
        .send(id, &query, &auth_tag, still_wanted(app, id, &record.name))
        .await?;
    if profile::has_profile(profile::split_status(&answer)?, &keys.public_key().to_hex())? {
        return Ok(true); // never replace a profile the agent or owner set
    }
    // Re-check before writing: Stop or Delete may have landed during the query.
    if !still_wanted(app, id, &record.name).await {
        return Ok(false);
    }
    let event = profile::profile_event(&keys, &auth_tag, &record.name)?;
    let submit = profile::submit_request(&keys, &base, &event)?;
    // And once more at the last moment, when the helper is up and waiting.
    let answer = app
        .docker
        .send(id, &submit, &auth_tag, still_wanted(app, id, &record.name))
        .await?;
    profile::check_accepted(profile::split_status(&answer)?, &event.id.to_hex())?;
    Ok(true)
}

/// The agent still exists, is authorized, wanted running, unnamed, and has
/// this name.
async fn still_wanted(app: &App, id: &str, name: &str) -> bool {
    app.store
        .agent(id)
        .await
        .is_some_and(|now| now.needs_profile() && now.name == name)
}

async fn reconcile_loop(app: App) {
    let mut boot = true;
    loop {
        for record in app.store.agents().await {
            reconcile_one(&app, &record, boot).await;
        }
        boot = false;
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    //! The lifecycle and the profile against a fake `docker` that keeps
    //! container state in files and answers the profile helper's requests.
    use super::*;
    use std::time::Instant;
    use store::{CreateIntent, Created};

    const FAKE: &str = r#"#!/bin/bash
d="$FAKE_DIR"
printf '%s\n' "$*" >> "$d/calls"
last="${@: -1}"
setting() { cat "$d/$1" 2>/dev/null || echo "$2"; }
case "$1" in
  volume|image) [ "$2" = inspect ] || exit 1
       [ -f "$d/$1-$last" ] && { echo '[{}]'; exit 0; }
       echo "Error: No such $1: $last" >&2; exit 1;;
  inspect|rm) case "$last" in *-profile) [ -f "$d/docker_down" ] && {
             echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock" >&2; exit 1; };; esac;;&
  inspect) case "$last" in *-profile) ;; *)
             [ -f "$d/inspect_hang" ] && exec sleep 30
             [ -f "$d/inspect_failed" ] && { echo "daemon unavailable" >&2; exit 1; };;
           esac
           [ -f "$d/c-$last" ] && { cat "$d/c-$last"; exit 0; }
           echo "Error: No such container: $last" >&2; exit 1;;
  run) prev=; n=; envf=
       for a in "$@"; do
         [ "$prev" = --name ] && n=$a; [ "$prev" = --env-file ] && envf=$a; prev=$a
       done
       case "$n" in
         hive-login-check-*)
           [ -f "$d/check_hang" ] && sleep 30
           [ -f "$d/check" ] && { cat "$d/check"; exit 0; }
           echo '{"signedIn":false,"error":"Authentication required"}'; exit 0;;
         *-profile)
           # The helper lives apart from this client, like a real container:
           # killing the client leaves it running; only `rm` stops it. It
           # gets the request only through stdin, as in SEND_SCRIPT.
           marker="$d/c-$n"; out="$d/out-$n"; rm -f "$out" "$out.tmp"
           echo helper > "$marker"
           bash -c '
             d=$1; marker=$2; out=$3
             IFS= read -r url && IFS= read -r auth && IFS= read -r tag && IFS= read -r body &&
               IFS= read -r end && [ "$end" = END ] || { echo eof >> "$d/eof"; exit 0; }
             echo "$url" >> "$d/started"
             sleep "$(cat "$d/sleep" 2>/dev/null || echo 0)"
             [ -f "$marker" ] || exit 0
             echo "$url" >> "$d/sent"
             case "$url" in
               */query) printf "%s\n200" "$(cat "$d/query" 2>/dev/null || echo "[]")" > "$out.tmp";;
               */events) id=$(printf "%s" "$body" | grep -o "\"id\":\"[0-9a-f]\{64\}\"" | cut -d"\"" -f4)
                         printf "{\"event_id\":\"%s\",\"accepted\":%s}\n200" "$id" "$(cat "$d/accept" 2>/dev/null || echo true)" > "$out.tmp";;
             esac
             mv "$out.tmp" "$out"; rm -f "$marker"
           ' -- "$d" "$marker" "$out" <&0 >/dev/null 2>&1 &
           sleep "$(setting ready_delay 0)"
           echo READY
           while :; do
             [ -f "$out" ] && break
             [ -f "$marker" ] || { [ -f "$out" ] && break; exit 1; }
             sleep 0.02
           done
           cat "$out"
           exit 0;;
       esac
       echo 'true|running|0|0|t' > "$d/c-$n";;
  stop|start) [ -f "$d/c-$last" ] || exit 1
       [ "$1" = stop ] && echo 'false|exited|0|0|t' > "$d/c-$last" || echo 'true|running|0|0|t' > "$d/c-$last";;
  rm) case "$last" in *-profile) sleep "$(setting rm_sleep 0)";;
         hive-login-check-*) [ -f "$d/check_hang" ] && sleep 30
           while [ -f "$d/rm_hold" ]; do sleep 0.05; done;; esac; rm -f "$d/c-$last";;
esac
"#;

    struct Fixture {
        app: App,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn set(&self, name: &str, value: &str) {
            std::fs::write(self.dir.path().join(name), value).unwrap();
        }
        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }
        fn container(&self, id: &str) -> String {
            self.read(&format!("c-hive-agent-{id}"))
        }
        async fn agent(&self, name: &str) -> AgentRecord {
            let intent = CreateIntent {
                name,
                instructions: "",
                provider_id: "p",
                model: "m",
            };
            let request = format!("request-{name}-0001");
            let Ok(Created::New(record)) =
                self.app.store.create_agent_once(&request, &intent).await
            else {
                panic!("create");
            };
            let tag = serde_json::json!(["auth", "ab".repeat(32), "", "cd".repeat(64)]).to_string();
            self.app.store.authorize(&record.id, &tag).await.unwrap()
        }
        async fn record(&self, id: &str) -> AgentRecord {
            self.app.store.agent(id).await.unwrap()
        }
        async fn profiles_idle(&self) {
            let start = Instant::now();
            while !self.app.profiles.lock().unwrap().tasks.is_empty() {
                assert!(
                    start.elapsed() < Duration::from_secs(15),
                    "profile task never ended"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    async fn fixture(profile_timeout: Duration, cleanup_timeout: Duration) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("docker");
        std::fs::write(&bin, FAKE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The fake finds its state directory through the environment.
        std::env::set_var("FAKE_DIR", dir.path());
        let store = Store::open(&dir.path().join("data")).await.unwrap();
        store
            .put_provider("p", ProviderKind::Anthropic, None, Some("k".into()))
            .await
            .unwrap();
        let app = App {
            store: Arc::new(store),
            token: Arc::new("t".repeat(32)),
            owner_file: dir.path().join("owner.json"),
            docker: Arc::new(docker::Docker {
                image: "agent-image".into(),
                network: "agents".into(),
                relay_url: "wss://hive.example".into(),
                run_dir: dir.path().join("run"),
                memory: "1g".into(),
                cpus: "1".into(),
                add_host: None,
                bin: bin.to_string_lossy().into(),
                profile_timeout,
                cleanup_timeout,
                cli_image: Some("agent-cli-image".into()),
                login_prefix: "hive_login-".into(),
                cli_memory: "2g".into(),
                check_timeout: Duration::from_secs(5),
            }),
            reconcile: Arc::new(tokio::sync::Mutex::new(())),
            profiles: Arc::default(),
            sign_ins: Arc::default(),
            checks: Arc::default(),
        };
        Fixture { app, dir }
    }

    async fn subscription_agent(fx: &Fixture) -> AgentRecord {
        fx.app
            .store
            .put_provider("sub", ProviderKind::ClaudeSubscription, None, None)
            .await
            .unwrap();
        let record = fx
            .app
            .store
            .create_agent("Cleo", "", "sub", "claude-opus-5-5")
            .await
            .unwrap();
        let tag = serde_json::json!(["auth", "ab".repeat(32), "", "cd".repeat(64)]).to_string();
        let record = fx.app.store.authorize(&record.id, &tag).await.unwrap();
        // It has a profile, so these tests see only the agent's own container.
        fx.app
            .store
            .set_profile_published(&record.id)
            .await
            .unwrap();
        fx.record(&record.id).await
    }

    /// A subscription agent waits for the owner's sign-in, then runs the
    /// agent-cli image with only its sign-in volume mounted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subscription_agent_starts_only_once_signed_in() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let a = subscription_agent(&fx).await;
        reconcile_one(&fx.app, &a, false).await;
        assert!(
            fx.container(&a.id).is_empty(),
            "no container before sign-in"
        );
        let error = fx.record(&a.id).await.last_error.unwrap_or_default();
        assert!(error.contains("sudo ./hive login claude"), "{error}");
        // The image is there but no sign-in volume yet: still waiting, and
        // agentd never creates the volume itself.
        fx.set("image-agent-cli-image", "");
        reconcile_one(&fx.app, &a, false).await;
        assert!(fx.container(&a.id).is_empty());
        assert!(!fx.read("calls").contains("volume create"));
        // The volume alone is not a sign-in: `./hive login` may still be
        // copying into it. Only the `-ready` marker makes it one.
        fx.set("volume-hive_login-claude", "");
        reconcile_one(&fx.app, &a, false).await;
        assert!(fx.container(&a.id).is_empty(), "no start before -ready");
        // Signed in: it starts, on the CLI image, with the volume at /login.
        fx.set("volume-hive_login-claude-ready", "");
        reconcile_one(&fx.app, &a, false).await;
        assert!(fx.container(&a.id).starts_with("true"));
        assert_eq!(fx.record(&a.id).await.last_error, None);
        let calls = fx.read("calls");
        let run = calls
            .lines()
            .find(|l| l.contains("run --detach") && l.contains(&format!("hive-agent-{} ", a.id)))
            .unwrap();
        assert!(
            run.contains("--mount type=volume,source=hive_login-claude,target=/login"),
            "{run}"
        );
        assert!(run.ends_with(" agent-cli-image"), "{run}");
        assert!(run.contains("--memory 2g"), "{run}");
        // API-key agents still run the pinned agent image, with no mount.
        let b = fx.agent("Beta").await;
        reconcile_one(&fx.app, &b, false).await;
        let calls = fx.read("calls");
        let run = calls
            .lines()
            .find(|l| l.contains("run --detach") && l.contains(&format!("hive-agent-{} ", b.id)))
            .unwrap();
        assert!(!run.contains("--mount"), "{run}");
        assert!(run.ends_with(" agent-image"), "{run}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn checking_a_sign_in_reports_models_or_the_reason() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        subscription_agent(&fx).await;
        let check = || async {
            let response =
                check_provider(State(fx.app.clone()), bearer(), Path("sub".into())).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let first = check().await;
        assert_eq!(first["signedIn"], false);
        assert!(first["error"]
            .as_str()
            .unwrap()
            .contains("sudo ./hive login claude"));
        fx.set("image-agent-cli-image", "");
        fx.set("volume-hive_login-claude", "");
        fx.set("volume-hive_login-claude-ready", "");
        let second = check().await;
        assert_eq!(second["signedIn"], false);
        assert!(second["error"]
            .as_str()
            .unwrap()
            .contains("Authentication required"));
        fx.set(
            "check",
            "some progress line\n{\"signedIn\":true,\"models\":[\"default\",\"opus\",7]}",
        );
        let third = check().await;
        assert_eq!(third["signedIn"], true);
        assert_eq!(third["models"], serde_json::json!(["default", "opus"]));
        assert_eq!(third["error"], serde_json::Value::Null);
        fx.set("check", "<html>");
        let garbled = check().await;
        assert_eq!(
            garbled["signedIn"], false,
            "an unreadable answer is not a sign-in"
        );
        let calls = fx.read("calls");
        let run = calls
            .lines()
            .rfind(|l| l.contains("hive-login-check-claude"))
            .unwrap();
        assert!(
            run.contains("--entrypoint /opt/hive/bin/hive-check agent-cli-image claude"),
            "{run}"
        );
        // The list shows the last check; API kinds have none.
        let listed = list_providers(State(fx.app.clone()), bearer()).await;
        let bytes = axum::body::to_bytes(listed.into_body(), 1 << 20)
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let providers = listed["providers"].as_array().unwrap();
        let sub = providers.iter().find(|p| p["id"] == "sub").unwrap();
        assert_eq!(
            sub["signIn"]["signedIn"], false,
            "the last check, the garbled one"
        );
        assert!(sub["signIn"]["checkedAt"].is_string());
        let api = providers.iter().find(|p| p["id"] == "p").unwrap();
        assert!(api.get("signIn").is_none());
        let refused = check_provider(State(fx.app.clone()), bearer(), Path("p".into())).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        // A second check while one runs is told so at once, not queued.
        let held = fx.app.checks.clone().try_lock_owned().unwrap();
        let busy = check_provider(State(fx.app.clone()), bearer(), Path("sub".into())).await;
        assert_eq!(busy.status(), StatusCode::CONFLICT);
        drop(held);
        // The cap covers the whole check: with Docker hung on both the run
        // and the removal, the answer still comes in time.
        fx.set("check_hang", "1");
        let start = Instant::now();
        let hung = check().await;
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(hung["signedIn"], false);
        assert!(
            hung["error"].as_str().unwrap().contains("timed out"),
            "{hung}"
        );
        std::fs::remove_file(fx.dir.path().join("check_hang")).unwrap();

        // A retry while the timed-out attempt's cleanup is still pending:
        // the cleanup reaches Docker only after the retry started, and must
        // name the first attempt's container, never the retry's.
        fx.set("check_hang", "1");
        fx.set("rm_hold", "1");
        let timed_out = check().await;
        assert_eq!(timed_out["signedIn"], false);
        std::fs::remove_file(fx.dir.path().join("check_hang")).unwrap();
        fx.set("check", r#"{"signedIn":true,"models":[]}"#);
        let retry = check().await;
        assert_eq!(retry["signedIn"], true, "{retry}");
        std::fs::remove_file(fx.dir.path().join("rm_hold")).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let calls = fx.read("calls");
        let runs: Vec<&str> = calls
            .lines()
            .filter(|l| l.starts_with("run --rm --name hive-login-check-claude-"))
            .map(|l| l.split_whitespace().nth(3).unwrap())
            .collect();
        let (first, second) = (runs[runs.len() - 2], runs[runs.len() - 1]);
        assert_ne!(first, second, "each attempt has its own container");
        let removed: Vec<&str> = calls
            .lines()
            .filter_map(|l| l.strip_prefix("rm --force "))
            .collect();
        assert!(removed.contains(&first), "{calls}");
        assert!(
            !removed.contains(&second),
            "the retry's container was removed: {calls}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn subscriptions_are_offered_only_with_a_cli_image() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let body = |r: Response| async move {
            let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let with = body(capabilities(State(fx.app.clone()), bearer()).await).await;
        assert!(with["providerKinds"]
            .as_array()
            .unwrap()
            .contains(&"grok-subscription".into()));
        assert!(with["capabilities"]
            .as_array()
            .unwrap()
            .contains(&"provider-check-v1".into()));
        let mut docker = (*fx.app.docker).clone();
        docker.cli_image = None;
        let app = App {
            docker: Arc::new(docker),
            ..fx.app.clone()
        };
        let without = body(capabilities(State(app.clone()), bearer()).await).await;
        assert_eq!(
            without["providerKinds"],
            serde_json::json!(["anthropic", "openai-compatible", "openrouter"])
        );
        assert!(!without["capabilities"]
            .as_array()
            .unwrap()
            .contains(&"provider-check-v1".into()));
        let put = put_provider(
            State(app),
            bearer(),
            Path("claude".into()),
            Json(
                serde_json::from_value(serde_json::json!({"kind": "claude-subscription"})).unwrap(),
            ),
        )
        .await;
        assert_eq!(put.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn login_prefixes_are_volume_names() {
        assert_eq!(login_prefix(None).unwrap(), "hive_login-");
        assert_eq!(
            login_prefix(Some("hivereview_login-".into())).unwrap(),
            "hivereview_login-"
        );
        for bad in ["", "-x", "a b", "a/b", "x;rm"] {
            assert!(login_prefix(Some(bad.into())).is_err(), "{bad:?}");
        }
    }

    async fn timed(f: impl std::future::Future<Output = ()>) -> Duration {
        let start = Instant::now();
        f.await;
        start.elapsed()
    }

    // FAKE_DIR is process-wide, so these tests share one lock.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_profile_never_holds_up_stop_or_other_agents() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        fx.set("sleep", "2");
        let a = fx.agent("Alpha").await;
        let b = fx.agent("Beta").await;
        let quick = Duration::from_millis(1500);

        assert!(timed(reconcile_one(&fx.app, &a, false)).await < quick);
        assert!(
            fx.container(&a.id).starts_with("true"),
            "started without waiting"
        );
        assert!(
            fx.app.profiles.lock().unwrap().tasks.contains_key(&a.id),
            "profile in flight"
        );

        // While Alpha's helper is still waiting on the relay:
        assert!(
            timed(reconcile_one(&fx.app, &b, false)).await < quick,
            "other agents"
        );
        assert!(fx.container(&b.id).starts_with("true"));
        let stopped = fx
            .app
            .store
            .set_desired(&a.id, Desired::Stopped)
            .await
            .unwrap()
            .unwrap();
        assert!(
            timed(reconcile_one(&fx.app, &stopped, false)).await < quick,
            "Stop"
        );
        assert!(fx.container(&a.id).starts_with("false"), "stopped at once");
        // A loop pass meanwhile starts no second helper.
        reconcile_one(&fx.app, &b, false).await;

        fx.profiles_idle().await;
        // The profile work finishing later never touches the worker.
        assert!(fx.container(&a.id).starts_with("false"), "still stopped");
        reconcile_one(&fx.app, &fx.record(&a.id).await, false).await;
        assert!(
            fx.container(&a.id).starts_with("false"),
            "and after another pass"
        );
        let calls = fx.read("calls");
        assert!(
            !calls.contains(&format!("start hive-agent-{}", a.id)),
            "{calls}"
        );
        let runs = calls
            .lines()
            .filter(|l| l.contains("run --detach") && l.contains(&format!("hive-agent-{} ", a.id)))
            .count();
        assert_eq!(runs, 1, "{calls}");
        assert!(fx.record(&b.id).await.profile_published);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_publish_is_not_recorded_and_is_retried() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        fx.set("accept", "false");
        let a = fx.agent("Alpha").await;
        ensure_profile(&fx.app, &a.id).await.unwrap().await.unwrap();
        assert!(
            !fx.record(&a.id).await.profile_published,
            "accepted:false is a failure"
        );
        fx.set("accept", "\"true\"");
        ensure_profile(&fx.app, &a.id).await.unwrap().await.unwrap();
        assert!(
            !fx.record(&a.id).await.profile_published,
            "only a JSON true counts"
        );
        fx.set("accept", "true");
        ensure_profile(&fx.app, &a.id).await.unwrap().await.unwrap();
        assert!(fx.record(&a.id).await.profile_published);
        assert!(
            ensure_profile(&fx.app, &a.id).await.is_none(),
            "published once"
        );
        assert_eq!(
            fx.read("sent")
                .lines()
                .filter(|l| l.ends_with("/events"))
                .count(),
            3
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_existing_profile_even_unreadable_is_kept() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let a = fx.agent("Alpha").await;
        let keys = fx.app.store.agent_keys(&a.id).await.unwrap();
        let existing = serde_json::json!([{
            "kind": 0, "pubkey": keys.public_key().to_hex(), "content": "not json"
        }]);
        fx.set("query", &existing.to_string());
        ensure_profile(&fx.app, &a.id).await.unwrap().await.unwrap();
        assert!(fx.record(&a.id).await.profile_published);
        assert!(
            !fx.read("sent").contains("/events"),
            "nothing was published over it"
        );
        // A garbled query answer is an error, not "no profile".
        let b = fx.agent("Beta").await;
        fx.set("query", "<html>bad gateway</html>");
        ensure_profile(&fx.app, &b.id).await.unwrap().await.unwrap();
        assert!(!fx.record(&b.id).await.profile_published);
        assert!(!fx.read("sent").contains("/events"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hung_helper_and_its_cleanup_are_bounded() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_millis(400), Duration::from_millis(300)).await;
        let a = fx.agent("Alpha").await;
        // A helper that never answers, then a leftover helper that never goes away.
        for (sleep, rm_sleep) in [("30", "0"), ("0", "30"), ("30", "30")] {
            fx.set("sleep", sleep);
            fx.set("rm_sleep", rm_sleep);
            let elapsed = timed(async {
                ensure_profile(&fx.app, &a.id).await.unwrap().await.unwrap();
            })
            .await;
            assert!(
                elapsed < Duration::from_secs(3),
                "{sleep}/{rm_sleep} took {elapsed:?}"
            );
            assert!(
                fx.record(&a.id).await.needs_profile(),
                "retried on a later pass"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_or_deleted_agents_get_no_helper() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let a = fx.agent("Alpha").await;
        fx.app
            .store
            .set_desired(&a.id, Desired::Stopped)
            .await
            .unwrap();
        assert!(ensure_profile(&fx.app, &a.id).await.is_none());
        fx.app.store.delete_agent(&a.id).await.unwrap();
        assert!(ensure_profile(&fx.app, &a.id).await.is_none());
        assert!(fx.read("sent").is_empty());
    }

    async fn wait_sent(fx: &Fixture, what: &str) {
        let start = Instant::now();
        while !fx.read("started").contains(what) {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "{what} never sent"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn bearer() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", "t".repeat(32)).parse().unwrap(),
        );
        headers
    }

    /// Sol\x27s probe: Stop or Delete persisted while the query is out. No
    /// profile is written after it, even without the task being aborted.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_profile_write_after_stop_or_delete_lands_during_the_query() {
        let _serial = SERIAL.lock().await;
        let mut published_after = Vec::new();
        for action in ["stop", "delete"] {
            let fx = fixture(Duration::from_secs(5), Duration::from_secs(1)).await;
            fx.set("sleep", "0.3");
            let a = fx.agent("Alpha").await;
            let task = ensure_profile(&fx.app, &a.id).await.unwrap();
            wait_sent(&fx, "/query").await;
            if action == "stop" {
                fx.app
                    .store
                    .set_desired(&a.id, Desired::Stopped)
                    .await
                    .unwrap();
            } else {
                fx.app.store.delete_agent(&a.id).await.unwrap();
            }
            task.await.unwrap();
            if fx.read("sent").lines().any(|l| l.ends_with("/events")) {
                published_after.push(action);
            }
        }
        assert!(
            published_after.is_empty(),
            "profile POST after state change: {published_after:?}"
        );
    }

    #[tokio::test]
    async fn stalled_inspection_releases_the_lifecycle_lock() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(5), Duration::from_millis(500)).await;
        let agent = fx.agent("Example").await;
        fx.set("inspect_hang", "");
        tokio::time::timeout(
            Duration::from_secs(5),
            reconcile_one(&fx.app, &agent, false),
        )
        .await
        .unwrap();
        assert!(fx.app.reconcile.try_lock().is_ok());
        assert_eq!(
            fx.record(&agent.id).await.last_error.as_deref(),
            Some("Container inspection timed out")
        );
        assert!(!fx.read("calls").lines().any(|l| l.starts_with("run ")));
    }

    #[tokio::test]
    async fn failed_inspection_preserves_the_agent_for_retry() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(5), Duration::from_secs(1)).await;
        let agent = fx.agent("Alpha").await;
        let marker = format!("c-hive-agent-{}", agent.id);
        fx.set(&marker, "true|running|0|0|t");
        fx.set("inspect_failed", "");
        reconcile_one(&fx.app, &agent, false).await;
        assert!(!fx.read("calls").lines().any(|l| l.starts_with("run ")));
        assert!(fx.record(&agent.id).await.last_error.is_some());
        assert!(view(&fx.app, &agent).await["lastError"].is_string());
        let delete = || delete_agent(State(fx.app.clone()), bearer(), Path(agent.id.clone()));
        assert_eq!(delete().await.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(fx.app.store.agent(&agent.id).await.is_some());
        assert!(!fx.container(&agent.id).is_empty());

        std::fs::remove_file(fx.dir.path().join("inspect_failed")).unwrap();
        for broken in ["incomplete", "true|running|0|oops|t"] {
            fx.set(&marker, broken);
            assert_eq!(delete().await.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(fx.app.store.agent(&agent.id).await.is_some());
        }
        fx.set(&marker, "true|running|0|0|t");
        assert_eq!(delete().await.status(), StatusCode::NO_CONTENT);
        assert!(fx.app.store.agent(&agent.id).await.is_none());
        assert!(fx.container(&agent.id).is_empty());
    }

    /// The Stop and Delete handlers abort a hung profile task at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_and_delete_abort_the_profile_task() {
        let _serial = SERIAL.lock().await;
        for action in ["stop", "delete"] {
            let fx = fixture(Duration::from_secs(20), Duration::from_secs(1)).await;
            fx.set("sleep", "30");
            let a = fx.agent("Alpha").await;
            let task = ensure_profile(&fx.app, &a.id).await.unwrap();
            wait_sent(&fx, "/query").await;
            let elapsed = timed(async {
                let response = if action == "stop" {
                    stop_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await
                } else {
                    delete_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await
                };
                assert!(
                    response.status().is_success(),
                    "{action}: {}",
                    response.status()
                );
            })
            .await;
            assert!(
                elapsed < Duration::from_secs(3),
                "{action} took {elapsed:?}"
            );
            let joined = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap();
            assert!(joined.unwrap_err().is_cancelled(), "{action}");
            assert!(fx.app.profiles.lock().unwrap().tasks.is_empty(), "{action}");
            assert!(!fx.read("sent").contains("/events"), "{action}");
            let helper = format!("c-hive-agent-{}-profile", a.id);
            assert!(
                fx.read(&helper).is_empty(),
                "{action}: helper gone before success"
            );
            if action == "delete" {
                let calls = fx.read("calls");
                assert!(
                    calls.contains(&format!("rm --force hive-agent-{}-profile", a.id)),
                    "{calls}"
                );
            }
        }
    }

    /// A finished task never clears a newer task\x27s mark.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_one_task_per_agent_and_marks_stay_their_own() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(1)).await;
        fx.set("accept", "false");
        fx.set("sleep", "0.2");
        let a = fx.agent("Alpha").await;
        let first = ensure_profile(&fx.app, &a.id).await.unwrap();
        assert!(
            ensure_profile(&fx.app, &a.id).await.is_none(),
            "one at a time"
        );
        first.await.unwrap();
        let second = ensure_profile(&fx.app, &a.id).await.unwrap();
        assert!(fx.app.profiles.lock().unwrap().tasks.contains_key(&a.id));
        second.await.unwrap();
        assert!(fx.app.profiles.lock().unwrap().tasks.is_empty());
    }

    /// Sol's probe: the helper outlives its killed docker client and already
    /// holds the /events request. Stop must remove it before reporting
    /// success, so it never sends.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_removes_a_helper_that_outlives_its_client() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(20), Duration::from_secs(2)).await;
        fx.set("sleep", "0.5");
        let a = fx.agent("Alpha").await;
        let task = ensure_profile(&fx.app, &a.id).await.unwrap();
        wait_sent(&fx, "/events").await;
        assert!(!fx.read("sent").contains("/events"), "write not yet sent");
        let response = stop_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await;
        assert!(response.status().is_success());
        let helper = format!("c-hive-agent-{}-profile", a.id);
        assert!(
            fx.read(&helper).is_empty(),
            "helper removed before Stop returned"
        );
        let left: Vec<_> = std::fs::read_dir(fx.dir.path().join("run"))
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "env files left after the abort: {left:?}");
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(fx.record(&a.id).await.desired, Desired::Stopped);
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !fx.read("sent").contains("/events"),
            "the surviving helper sent /events"
        );
    }

    /// A helper Docker brings up after agentd gave up never gets a request:
    /// Stop lands while the helper exists but before it says READY.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_helper_never_gets_the_request() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(20), Duration::from_secs(2)).await;
        fx.set("ready_delay", "1");
        let a = fx.agent("Alpha").await;
        let task = ensure_profile(&fx.app, &a.id).await.unwrap();
        let helper = format!("c-hive-agent-{}-profile", a.id);
        let start = Instant::now();
        while fx.read(&helper).is_empty() {
            assert!(start.elapsed() < Duration::from_secs(3));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let response = stop_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await;
        assert!(response.status().is_success());
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            fx.read("started").is_empty(),
            "the helper was handed a request"
        );
        assert!(!fx.read("eof").is_empty(), "it read end-of-file instead");
        assert!(fx.read("sent").is_empty());
    }

    /// The last check runs when the helper is up: a Stop persisted then (no
    /// abort) means the /events request is never handed over.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_write_is_checked_again_once_the_helper_is_up() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(20), Duration::from_secs(2)).await;
        let a = fx.agent("Alpha").await;
        wait_ready_then(&fx, &a.id, "/query", || async {
            fx.app
                .store
                .set_desired(&a.id, Desired::Stopped)
                .await
                .unwrap();
        })
        .await;
        fx.profiles_idle().await;
        assert!(
            !fx.read("started").contains("/events"),
            "{}",
            fx.read("started")
        );
    }

    /// Start the task with READY held back on the second helper run, so the
    /// state change lands between the query and the write's go check.
    async fn wait_ready_then<F, Fut>(fx: &Fixture, id: &str, after: &str, change: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let task = ensure_profile(&fx.app, id).await.unwrap();
        // The query completes; hold READY on the next helper.
        let start = Instant::now();
        while !fx.read("sent").contains(after) {
            assert!(start.elapsed() < Duration::from_secs(3));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fx.set("ready_delay", "0.5");
        let helper = format!("c-hive-agent-{id}-profile");
        // Wait for the /events helper to exist (READY not yet given).
        let start = Instant::now();
        loop {
            if !fx.read(&helper).is_empty()
                && fx.read("calls").matches("--interactive").count() >= 2
            {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3), "no second helper");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        change().await;
        task.await.unwrap();
    }

    /// Cancel racing registration, many times: every task ends, no mark is
    /// left behind, and nothing hangs.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_racing_registration_leaves_nothing_behind() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let a = fx.agent("Alpha").await;
        fx.set("accept", "false"); // keep it unnamed so every round starts a task
        for _ in 0..30 {
            let (task, cancelled) = tokio::join!(
                ensure_profile(&fx.app, &a.id),
                cancel_profile(&fx.app, &a.id)
            );
            cancelled.unwrap();
            if let Some(task) = task {
                let _ = tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap();
            }
            cancel_profile(&fx.app, &a.id).await.unwrap();
            fx.profiles_idle().await;
        }
    }

    /// The registration window: a cancel that removes the entry before the
    /// abort handle is installed. The task is aborted and never begins.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_before_registration_means_the_task_never_begins() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(10), Duration::from_secs(2)).await;
        let a = fx.agent("Alpha").await;
        let (done_tx, done_rx) = tokio::sync::watch::channel(());
        fx.app.profiles.lock().unwrap().tasks.insert(
            a.id.clone(),
            ProfileTask {
                generation: 7,
                abort: None,
                done: done_rx,
            },
        );
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let task = tokio::spawn(async move {
            let _done = done_tx;
            if go_rx.await.is_err() {
                return;
            }
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // The cancel lands first: it takes the entry (nothing to abort yet)
        // and waits for the task to end, which happens once registration
        // sees the entry gone.
        let app = fx.app.clone();
        let id = a.id.clone();
        let cancel = tokio::spawn(async move { cancel_profile(&app, &id).await });
        while !fx.app.profiles.lock().unwrap().tasks.is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(!register(&fx.app, &a.id, 7, &task, go_tx));
        let _ = task.await;
        cancel.await.unwrap().unwrap();
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "the task began"
        );
        assert!(fx.app.profiles.lock().unwrap().tasks.is_empty());
    }

    /// Sol's probe: Docker unreachable during cleanup. Stop must report the
    /// failure (not success), and a later Stop, once Docker is back, must
    /// still find and remove the helper before it sends.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_cleanup_is_reported_and_a_retry_recovers_the_helper() {
        let _serial = SERIAL.lock().await;
        let fx = fixture(Duration::from_secs(20), Duration::from_millis(400)).await;
        fx.set("sleep", "2");
        let a = fx.agent("Alpha").await;
        let task = ensure_profile(&fx.app, &a.id).await.unwrap();
        wait_sent(&fx, "/events").await;
        fx.set("docker_down", "1");
        let helper = format!("c-hive-agent-{}-profile", a.id);
        let first = stop_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await;
        assert_eq!(
            first.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "no false success"
        );
        assert!(!fx.read(&helper).is_empty(), "the helper is still there");
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(fx.record(&a.id).await.desired, Desired::Stopped);
        // The task has ended; the retry must still clean up.
        std::fs::remove_file(fx.dir.path().join("docker_down")).unwrap();
        let retry = stop_agent(State(fx.app.clone()), bearer(), Path(a.id.clone())).await;
        assert!(retry.status().is_success(), "{}", retry.status());
        assert!(fx.read(&helper).is_empty(), "removed by the retry");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            !fx.read("sent").contains("/events"),
            "the orphan sent /events"
        );
    }
}
