//! Durable state: agent records, agent keys and provider connections.
//!
//! `agents.json` holds records (no secrets). Each agent's private key is in
//! `keys/<id>.json`; provider API keys are in `providers.json`. Every file is
//! written atomically with mode 0600 inside a 0700 directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::docker::{write_private, ContainerState};

/// What the owner wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Desired {
    /// Keep it running.
    Running,
    /// Keep it stopped, across restarts.
    Stopped,
}

/// One agent. No secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRecord {
    /// Short random id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Day-to-day instructions (system prompt).
    pub instructions: String,
    /// Provider connection id.
    pub provider_id: String,
    /// Model id at that provider.
    pub model: String,
    /// The agent's pubkey (hex).
    pub pubkey: String,
    /// The owner's NIP-OA tag (JSON), once authorized. Public data.
    pub auth_tag: Option<String>,
    /// What the owner wants.
    pub desired: Desired,
    /// Last launch error.
    pub last_error: Option<String>,
    /// Created (RFC 3339).
    pub created_at: String,
    /// The client's `requestId` for the create that made this agent, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// The agent has a kind:0 profile (we published it, or one existed).
    /// Absent in stores from before profiles, so those agents get one too.
    #[serde(default)]
    pub profile_published: bool,
}

/// What a create asked for, the part a retry must repeat exactly.
pub struct CreateIntent<'a> {
    /// Display name (trimmed).
    pub name: &'a str,
    /// Instructions.
    pub instructions: &'a str,
    /// Provider connection id.
    pub provider_id: &'a str,
    /// Model (trimmed).
    pub model: &'a str,
}

impl CreateIntent<'_> {
    /// sha256 over the fields, length-prefixed so no two intents collide.
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        for field in [self.name, self.instructions, self.provider_id, self.model] {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field.as_bytes());
        }
        hex::encode(hasher.finalize())
    }
}

/// A `requestId` already used by a create: the intent it carried and, while
/// it exists, the agent it made. Kept after the agent is deleted, so a late
/// retry cannot quietly make a second agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpentRequest {
    /// `CreateIntent::digest`.
    pub intent: String,
    /// The agent it created.
    pub agent_id: String,
    /// When (RFC 3339).
    pub at: String,
}

/// How a create with a `requestId` turned out.
pub enum Created {
    /// A new agent.
    New(AgentRecord),
    /// The same request again: the agent it made the first time.
    Replayed(AgentRecord),
}

/// Why a create with a `requestId` was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum CreateRefusal {
    /// The id was used before for a different intent.
    Conflict,
    /// The id made an agent that has since been deleted.
    Deleted,
    /// Writing the store failed.
    Io(String),
}

/// Why a provider save was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ProviderRefusal {
    /// Bad input (or a failed write).
    Invalid(String),
    /// `createOnly` and the id is taken.
    Exists,
}

/// Ids clients may send: 8–64 of `[A-Za-z0-9_-]` (a UUID fits).
pub fn valid_request_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl AgentRecord {
    /// Whether to publish its profile now: only for an agent the owner has
    /// authorized and wants running, and only until it has one.
    pub fn needs_profile(&self) -> bool {
        self.auth_tag.is_some() && self.desired == Desired::Running && !self.profile_published
    }

    /// The API shape, with container state folded into one `state`.
    pub fn view(&self, container: Option<&ContainerState>) -> Value {
        let state = match (&self.auth_tag, self.desired, container) {
            (None, _, _) => "awaiting_authorization",
            (Some(_), Desired::Stopped, Some(c)) if c.running => "stopping",
            (Some(_), Desired::Stopped, _) => "stopped",
            (Some(_), Desired::Running, Some(c)) if c.running => "running",
            (Some(_), Desired::Running, Some(c)) if c.status == "restarting" => "restarting",
            (Some(_), Desired::Running, Some(c)) if c.exit_code == 0 && c.status == "exited" => {
                "exited"
            }
            (Some(_), Desired::Running, Some(c)) if !c.can_restart() && c.status == "exited" => {
                "failed"
            }
            (Some(_), Desired::Running, _) => "starting",
        };
        json!({
            "id": self.id,
            "name": self.name,
            "pubkey": self.pubkey,
            "providerId": self.provider_id,
            "model": self.model,
            "instructions": self.instructions,
            "state": state,
            "desired": self.desired,
            "lastError": self.last_error,
            "createdAt": self.created_at,
            "container": container.map(|c| json!({
                "status": c.status,
                "exitCode": c.exit_code,
                "restartCount": c.restart_count,
                "startedAt": c.started_at,
            })),
        })
    }
}

/// Supported connections: provider APIs (what buzz-agent can talk to, with
/// a key) and subscriptions (a vendor's own coding CLI, signed in on this
/// server by its owner; see `subscription`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// Any OpenAI-compatible chat completions API.
    OpenaiCompatible,
    /// OpenRouter.
    Openrouter,
    /// Claude Code, on the owner's Claude subscription.
    ClaudeSubscription,
    /// Codex, on the owner's ChatGPT plan.
    ChatgptSubscription,
    /// The Antigravity CLI, on the owner's Google plan.
    AntigravitySubscription,
    /// The Grok Build CLI, on the owner's xAI plan.
    GrokSubscription,
}

impl ProviderKind {
    /// API-key kinds, then subscription kinds, as `/capabilities` lists them.
    pub const ALL: [ProviderKind; 7] = [
        ProviderKind::Anthropic,
        ProviderKind::OpenaiCompatible,
        ProviderKind::Openrouter,
        ProviderKind::ClaudeSubscription,
        ProviderKind::ChatgptSubscription,
        ProviderKind::AntigravitySubscription,
        ProviderKind::GrokSubscription,
    ];

    /// The wire name (`claude-subscription`, …).
    pub fn name(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenaiCompatible => "openai-compatible",
            ProviderKind::Openrouter => "openrouter",
            ProviderKind::ClaudeSubscription => "claude-subscription",
            ProviderKind::ChatgptSubscription => "chatgpt-subscription",
            ProviderKind::AntigravitySubscription => "antigravity-subscription",
            ProviderKind::GrokSubscription => "grok-subscription",
        }
    }

    /// For a subscription: the CLI it runs, as the agent-cli image and the
    /// `hive` script name it (`claude`, `chatgpt`, `antigravity`, `grok`).
    /// The sign-in for it lives in the Docker volume `<prefix><cli>`. `None`
    /// for API-key kinds.
    pub fn subscription(self) -> Option<&'static str> {
        match self {
            ProviderKind::ClaudeSubscription => Some("claude"),
            ProviderKind::ChatgptSubscription => Some("chatgpt"),
            ProviderKind::AntigravitySubscription => Some("antigravity"),
            ProviderKind::GrokSubscription => Some("grok"),
            _ => None,
        }
    }
}

/// A provider connection. `api_key` never leaves this service.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    /// Id chosen by the owner (`[a-z0-9-]`, 1–40).
    pub id: String,
    /// API flavour.
    pub kind: ProviderKind,
    /// Base URL, where the kind needs one.
    pub base_url: Option<String>,
    /// Secret.
    #[serde(default)]
    pub api_key: Option<String>,
}

impl Provider {
    /// The API shape: never the key.
    pub fn view(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "baseUrl": self.base_url,
            "hasKey": self.api_key.is_some(),
            "subscription": self.kind.subscription(),
        })
    }

    /// Environment for the agent's harness and its agent.
    fn env(&self, model: &str) -> Vec<(String, String)> {
        let key = self.api_key.clone().unwrap_or_default();
        let mut env = Vec::new();
        let mut push = |k: &str, v: String| env.push((k.to_string(), v));
        if let Some(cli) = self.kind.subscription() {
            // The vendor's CLI over ACP (agent-cli/bin/<cli>-acp), with the
            // model chosen through ACP. A subscription is one person's: the
            // harness answers only the owner, and refuses to start in any
            // other mode.
            push("BUZZ_ACP_AGENT_COMMAND", format!("/opt/hive/bin/{cli}-acp"));
            push("BUZZ_ACP_MODEL", model.into());
            push("BUZZ_ACP_RESPOND_TO", "owner-only".into());
            push("BUZZ_ACP_ALLOWED_RESPOND_TO", "owner-only".into());
            // No mid-turn steering: every event reaches the app as a new
            // session/prompt, the one path agent-cli's owner gate checks.
            push("BUZZ_ACP_MULTIPLE_EVENT_HANDLING", "queue".into());
            return env;
        }
        push("BUZZ_ACP_AGENT_COMMAND", "buzz-agent".into());
        // Reply guard: remind the model to post before a turn ends silently.
        // Without it, smaller models often answer only in their own context
        // and the owner sees no reply. Buzz Desktop sets the same default.
        push("BUZZ_AGENT_REQUIRE_REPLY", "1".into());
        match self.kind {
            ProviderKind::Anthropic => {
                push("BUZZ_AGENT_PROVIDER", "anthropic".into());
                push("ANTHROPIC_API_KEY", key);
                push("ANTHROPIC_MODEL", model.into());
                if let Some(url) = &self.base_url {
                    push("ANTHROPIC_BASE_URL", url.clone());
                }
            }
            ProviderKind::OpenaiCompatible => {
                push("BUZZ_AGENT_PROVIDER", "openai".into());
                push(
                    "OPENAI_COMPAT_API_KEY",
                    if key.is_empty() { "none".into() } else { key },
                );
                push("OPENAI_COMPAT_MODEL", model.into());
                push(
                    "OPENAI_COMPAT_BASE_URL",
                    self.base_url.clone().unwrap_or_default(),
                );
            }
            ProviderKind::Openrouter => {
                push("BUZZ_AGENT_PROVIDER", "openrouter".into());
                push("OPENROUTER_API_KEY", key);
                push("OPENROUTER_MODEL", model.into());
            }
            // Subscriptions returned above.
            ProviderKind::ClaudeSubscription
            | ProviderKind::ChatgptSubscription
            | ProviderKind::AntigravitySubscription
            | ProviderKind::GrokSubscription => {}
        }
        env
    }
}

/// What starting an agent takes.
pub struct Launch {
    /// The container's environment, secrets included.
    pub env: Vec<(String, String)>,
    /// The subscription CLI (`ProviderKind::subscription`), if any.
    pub subscription: Option<&'static str>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentKey {
    secret_key: String,
}

/// The NIP-OA preimage the owner signs (no conditions).
pub fn auth_preimage(agent_pubkey: &str) -> String {
    format!("nostr:agent-auth:{agent_pubkey}:")
}

/// Check an owner's NIP-OA tag for this agent: `["auth", owner, "", sig]`,
/// sig = BIP-340 over sha256(preimage) by `owner`.
pub fn verify_auth_tag(tag_json: &str, owner: &str, agent_pubkey: &str) -> Result<(), String> {
    let tag: Vec<String> =
        serde_json::from_str(tag_json).map_err(|_| "authTag must be a JSON array".to_string())?;
    let [name, signer, conditions, sig] = tag.as_slice() else {
        return Err("authTag must be [\"auth\", owner, conditions, sig]".into());
    };
    if name != "auth" {
        return Err("authTag must start with \"auth\"".into());
    }
    if !signer.eq_ignore_ascii_case(owner) {
        return Err("authTag must be signed by this server's owner".into());
    }
    if !conditions.is_empty() {
        return Err("conditional authorizations are not supported yet".into());
    }
    let owner_key = nostr::secp256k1::XOnlyPublicKey::from_slice(
        &hex::decode(signer).map_err(|_| "owner is not hex")?,
    )
    .map_err(|_| "owner is not a valid key".to_string())?;
    let signature = nostr::secp256k1::schnorr::Signature::from_slice(
        &hex::decode(sig).map_err(|_| "sig is not hex")?,
    )
    .map_err(|_| "sig is not a valid signature".to_string())?;
    let digest: [u8; 32] = Sha256::digest(auth_preimage(&agent_pubkey.to_lowercase())).into();
    let message = nostr::secp256k1::Message::from_digest(digest);
    nostr::secp256k1::Secp256k1::verification_only()
        .verify_schnorr(&signature, &message, &owner_key)
        .map_err(|_| "authTag signature does not verify for this agent".to_string())
}

#[derive(Default, Serialize, Deserialize)]
struct Agents {
    agents: BTreeMap<String, AgentRecord>,
    /// Create `requestId`s seen so far (absent in stores from before them).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    requests: BTreeMap<String, SpentRequest>,
}

#[derive(Default, Serialize, Deserialize)]
struct Providers {
    providers: BTreeMap<String, Provider>,
}

/// The on-disk store.
pub struct Store {
    dir: PathBuf,
    agents: Mutex<Agents>,
    providers: Mutex<Providers>,
}

async fn read<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> anyhow::Result<T> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

async fn write<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let result = async {
        write_private(&temporary, &bytes).await?;
        tokio::fs::rename(&temporary, path)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Store {
    /// Open (creating the directories, mode 0700).
    pub async fn open(dir: &Path) -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        for sub in [dir.to_path_buf(), dir.join("keys"), dir.join("run")] {
            tokio::fs::create_dir_all(&sub).await?;
            tokio::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).await?;
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            agents: Mutex::new(read(&dir.join("agents.json")).await?),
            providers: Mutex::new(read(&dir.join("providers.json")).await?),
        })
    }

    fn key_path(&self, id: &str) -> PathBuf {
        self.dir.join("keys").join(format!("{id}.json"))
    }

    /// Every agent.
    pub async fn agents(&self) -> Vec<AgentRecord> {
        self.agents.lock().await.agents.values().cloned().collect()
    }

    /// One agent.
    pub async fn agent(&self, id: &str) -> Option<AgentRecord> {
        self.agents.lock().await.agents.get(id).cloned()
    }

    /// Reserve a new agent: generate and store its key, record it unauthorized.
    pub async fn create_agent(
        &self,
        name: &str,
        instructions: &str,
        provider_id: &str,
        model: &str,
    ) -> Result<AgentRecord, String> {
        let mut agents = self.agents.lock().await;
        self.insert_new(&mut agents, name, instructions, provider_id, model, None)
            .await
    }

    /// Create with a client `requestId`, so a retry after a lost response
    /// returns the first agent instead of making another. The check and the
    /// insert happen under one lock.
    pub async fn create_agent_once(
        &self,
        request_id: &str,
        intent: &CreateIntent<'_>,
    ) -> Result<Created, CreateRefusal> {
        let digest = intent.digest();
        let mut agents = self.agents.lock().await;
        if let Some(spent) = agents.requests.get(request_id) {
            if spent.intent != digest {
                return Err(CreateRefusal::Conflict);
            }
            return match agents.agents.get(&spent.agent_id) {
                Some(record) => Ok(Created::Replayed(record.clone())),
                None => Err(CreateRefusal::Deleted),
            };
        }
        let record = self
            .insert_new(
                &mut agents,
                intent.name,
                intent.instructions,
                intent.provider_id,
                intent.model,
                Some((request_id, digest)),
            )
            .await
            .map_err(CreateRefusal::Io)?;
        Ok(Created::New(record))
    }

    async fn insert_new(
        &self,
        agents: &mut Agents,
        name: &str,
        instructions: &str,
        provider_id: &str,
        model: &str,
        request: Option<(&str, String)>,
    ) -> Result<AgentRecord, String> {
        let keys = nostr::Keys::generate();
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let key = AgentKey {
            secret_key: keys.secret_key().to_secret_hex(),
        };
        write(&self.key_path(&id), &key).await?;
        let record = AgentRecord {
            id: id.clone(),
            name: name.to_string(),
            instructions: instructions.to_string(),
            provider_id: provider_id.to_string(),
            model: model.to_string(),
            pubkey: keys.public_key().to_hex(),
            auth_tag: None,
            desired: Desired::Running,
            last_error: None,
            created_at: now(),
            request_id: request.as_ref().map(|(r, _)| r.to_string()),
            profile_published: false,
        };
        agents.agents.insert(id.clone(), record.clone());
        if let Some((request_id, intent)) = request {
            agents.requests.insert(
                request_id.to_string(),
                SpentRequest {
                    intent,
                    agent_id: id.clone(),
                    at: now(),
                },
            );
        }
        if let Err(e) = write(&self.dir.join("agents.json"), &*agents).await {
            // Not saved: undo in memory too, so a retry is a fresh create.
            agents.agents.remove(&id);
            if let Some(r) = &record.request_id {
                agents.requests.remove(r);
            }
            let _ = tokio::fs::remove_file(self.key_path(&id)).await;
            return Err(e);
        }
        Ok(record)
    }

    async fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut AgentRecord),
    ) -> Result<Option<AgentRecord>, String> {
        let mut agents = self.agents.lock().await;
        let Some(record) = agents.agents.get_mut(id) else {
            return Ok(None);
        };
        let previous = record.clone();
        change(record);
        let updated = record.clone();
        if let Err(e) = write(&self.dir.join("agents.json"), &*agents).await {
            agents.agents.insert(id.to_string(), previous);
            return Err(e);
        }
        Ok(Some(updated))
    }

    /// Save a verified authorization and ask for the agent to run.
    pub async fn authorize(&self, id: &str, tag: &str) -> Result<AgentRecord, String> {
        self.update(id, |r| {
            r.auth_tag = Some(tag.to_string());
            r.desired = Desired::Running;
            r.last_error = None;
        })
        .await?
        .ok_or_else(|| "no such agent".to_string())
    }

    /// Change what the owner wants. Starting needs an authorization first.
    pub async fn set_desired(
        &self,
        id: &str,
        desired: Desired,
    ) -> Result<Option<AgentRecord>, String> {
        if desired == Desired::Running && self.agent(id).await.is_some_and(|r| r.auth_tag.is_none())
        {
            return Err("authorize the agent first".into());
        }
        self.update(id, |r| r.desired = desired).await
    }

    /// The agent's signing keys (for its own profile; never leaves agentd).
    pub async fn agent_keys(&self, id: &str) -> Result<nostr::Keys, String> {
        let key: AgentKey = read(&self.key_path(id)).await.map_err(|e| e.to_string())?;
        if key.secret_key.is_empty() {
            return Err("the agent's key is missing".into());
        }
        nostr::Keys::parse(&key.secret_key).map_err(|e| e.to_string())
    }

    /// Remember that the agent has a profile, so it is never published again.
    pub async fn set_profile_published(&self, id: &str) -> Result<(), String> {
        self.update(id, |r| r.profile_published = true)
            .await
            .map(|_| ())
    }

    /// Record (or clear) the last launch error.
    pub async fn set_error(&self, id: &str, error: Option<String>) -> Result<(), String> {
        self.update(id, |r| r.last_error = error).await.map(|_| ())
    }

    /// Forget an agent and destroy its key.
    pub async fn delete_agent(&self, id: &str) -> Result<(), String> {
        let mut agents = self.agents.lock().await;
        let removed = agents.agents.remove(id);
        if let Err(e) = write(&self.dir.join("agents.json"), &*agents).await {
            if let Some(record) = removed {
                agents.agents.insert(id.to_string(), record);
            }
            return Err(e);
        }
        match tokio::fs::remove_file(self.key_path(id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Everything the container needs, secrets included, and the
    /// subscription CLI it runs (`None`: buzz-agent with an API key).
    pub async fn launch(&self, record: &AgentRecord) -> Result<Launch, String> {
        let env = self.launch_env(record).await?;
        let subscription = self
            .provider(&record.provider_id)
            .await
            .and_then(|p| p.kind.subscription());
        Ok(Launch { env, subscription })
    }

    /// The container's environment, secrets included.
    pub async fn launch_env(&self, record: &AgentRecord) -> Result<Vec<(String, String)>, String> {
        let tag = record.auth_tag.clone().ok_or("not authorized")?;
        let key: AgentKey = read(&self.key_path(&record.id))
            .await
            .map_err(|e| e.to_string())?;
        if key.secret_key.is_empty() {
            return Err("the agent's key is missing".into());
        }
        let provider = self
            .provider(&record.provider_id)
            .await
            .ok_or("its provider connection was removed")?;
        let mut env = vec![
            ("BUZZ_PRIVATE_KEY".to_string(), key.secret_key),
            ("BUZZ_AUTH_TAG".to_string(), tag),
            (
                "BUZZ_ACP_MCP_COMMAND".to_string(),
                "buzz-dev-mcp".to_string(),
            ),
            ("BUZZ_ACP_DISPLAY_NAME".to_string(), record.name.clone()),
        ];
        if !record.instructions.trim().is_empty() {
            env.push((
                "BUZZ_ACP_SYSTEM_PROMPT".to_string(),
                record.instructions.replace(['\r', '\n'], " "),
            ));
        }
        env.extend(provider.env(&record.model));
        Ok(env)
    }

    /// Every provider connection.
    pub async fn providers(&self) -> Vec<Provider> {
        self.providers
            .lock()
            .await
            .providers
            .values()
            .cloned()
            .collect()
    }

    /// One provider connection.
    pub async fn provider(&self, id: &str) -> Option<Provider> {
        self.providers.lock().await.providers.get(id).cloned()
    }

    /// Create or replace a provider connection. An omitted key keeps the old one.
    pub async fn put_provider(
        &self,
        id: &str,
        kind: ProviderKind,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Result<Provider, String> {
        self.save_provider(id, kind, base_url, api_key, false)
            .await
            .map_err(|refusal| match refusal {
                ProviderRefusal::Invalid(e) => e,
                ProviderRefusal::Exists => {
                    "a provider connection with this id already exists".into()
                }
            })
    }

    /// Add a provider connection only if the id is free. Never replaces an
    /// existing connection or reuses its stored key, so a reused id cannot
    /// send an old key to a new endpoint. Checked under the provider lock.
    pub async fn create_provider(
        &self,
        id: &str,
        kind: ProviderKind,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Result<Provider, ProviderRefusal> {
        self.save_provider(id, kind, base_url, api_key, true).await
    }

    async fn save_provider(
        &self,
        id: &str,
        kind: ProviderKind,
        base_url: Option<String>,
        api_key: Option<String>,
        create_only: bool,
    ) -> Result<Provider, ProviderRefusal> {
        use ProviderRefusal::Invalid;
        let valid_id = !id.is_empty()
            && id.len() <= 40
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid_id {
            return Err(Invalid(
                "provider id must be 1 to 40 of a-z, 0-9 and -".into(),
            ));
        }
        let base_url = base_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        if let Some(url) = &base_url {
            if !(url.starts_with("https://") || url.starts_with("http://"))
                || url.contains(char::is_whitespace)
            {
                return Err(Invalid("baseUrl must be an http(s) URL".into()));
            }
        }
        if kind.subscription().is_some() {
            if base_url.is_some() {
                return Err(Invalid("a subscription connection takes no baseUrl".into()));
            }
            if api_key.as_ref().is_some_and(|k| !k.trim().is_empty()) {
                return Err(Invalid(
                    "a subscription connection takes no apiKey: sign in on the server with `sudo ./hive login`".into(),
                ));
            }
        }
        if kind == ProviderKind::OpenaiCompatible && base_url.is_none() {
            return Err(Invalid(
                "an OpenAI-compatible connection needs a baseUrl".into(),
            ));
        }
        let api_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if api_key
            .as_ref()
            .is_some_and(|k| k.contains(['\n', '\r']) || k.len() > 1000)
        {
            return Err(Invalid("apiKey is not valid".into()));
        }
        let mut providers = self.providers.lock().await;
        if create_only && providers.providers.contains_key(id) {
            return Err(ProviderRefusal::Exists);
        }
        let api_key =
            api_key.or_else(|| providers.providers.get(id).and_then(|p| p.api_key.clone()));
        // A subscription never takes a key, not even one stored under this
        // id before (a connection switched from an API kind).
        let api_key = if kind.subscription().is_some() {
            None
        } else {
            api_key
        };
        if kind != ProviderKind::OpenaiCompatible
            && kind.subscription().is_none()
            && api_key.is_none()
        {
            return Err(Invalid("this provider needs an apiKey".into()));
        }
        let provider = Provider {
            id: id.to_string(),
            kind,
            base_url,
            api_key,
        };
        let previous = providers.providers.insert(id.to_string(), provider.clone());
        if let Err(e) = write(&self.dir.join("providers.json"), &*providers).await {
            // Not saved: keep memory equal to disk.
            match previous {
                Some(old) => providers.providers.insert(id.to_string(), old),
                None => providers.providers.remove(id),
            };
            return Err(Invalid(e));
        }
        Ok(provider)
    }

    /// Remove a provider connection that no agent uses.
    pub async fn delete_provider(&self, id: &str) -> Result<bool, String> {
        if self.agents().await.iter().any(|a| a.provider_id == id) {
            return Err("an agent still uses this provider connection".into());
        }
        let mut providers = self.providers.lock().await;
        let removed = providers.providers.remove(id);
        if let Err(e) = write(&self.dir.join("providers.json"), &*providers).await {
            if let Some(provider) = removed {
                providers.providers.insert(id.to_string(), provider);
            }
            return Err(e);
        }
        Ok(removed.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Make the atomic rename fail without relying on user permissions.
    async fn block_save(dir: &Path, file: &str) {
        tokio::fs::rename(dir.join(file), dir.join("saved"))
            .await
            .unwrap();
        tokio::fs::create_dir(dir.join(file)).await.unwrap();
    }

    #[tokio::test]
    async fn failed_update_keeps_last_saved_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let agent = store.create_agent("test", "", "p", "m").await.unwrap();
        block_save(dir.path(), "agents.json").await;
        assert!(store
            .set_desired(&agent.id, Desired::Stopped)
            .await
            .is_err());
        assert_eq!(
            store.agent(&agent.id).await.unwrap().desired,
            Desired::Running
        );
    }

    #[tokio::test]
    async fn failed_agent_removal_preserves_the_record_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let agent = store.create_agent("test", "", "p", "m").await.unwrap();
        block_save(dir.path(), "agents.json").await;
        assert!(store.delete_agent(&agent.id).await.is_err());
        assert!(store.agent(&agent.id).await.is_some());
        assert!(store.agent_keys(&agent.id).await.is_ok());
    }

    #[tokio::test]
    async fn failed_provider_removal_does_not_affect_a_later_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let kind = ProviderKind::OpenaiCompatible;
        let url = Some("https://example.org".to_string());
        store
            .put_provider("first", kind, url.clone(), None)
            .await
            .unwrap();
        block_save(dir.path(), "providers.json").await;
        assert!(store.delete_provider("first").await.is_err());
        tokio::fs::remove_dir(dir.path().join("providers.json"))
            .await
            .unwrap();
        tokio::fs::rename(dir.path().join("saved"), dir.path().join("providers.json"))
            .await
            .unwrap();
        store.put_provider("second", kind, url, None).await.unwrap();
        let reopened = Store::open(dir.path()).await.unwrap();
        assert!(reopened.provider("first").await.is_some());
    }

    // Limit file sizes only in this test's subprocess. A short write must
    // surface before the staged data can replace the saved records.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn short_write_preserves_saved_records() {
        const CHILD: &str = "HIVE_AGENTD_TEST_WRITE_LIMIT";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("sh")
                .args([
                    "-c",
                    r#"trap "" XFSZ && ulimit -f 1 && exec "$1" --exact "$2""#,
                    "sh",
                ])
                .arg(std::env::current_exe().unwrap())
                .arg(std::thread::current().name().unwrap())
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "limited writer failed: {output:?}");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agents.json");
        write(&file, &"saved").await.unwrap();
        let original = std::fs::read(&file).unwrap();
        assert!(write(&file, &"x".repeat(4096)).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn failed_replace_cleans_the_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("providers.json");
        tokio::fs::create_dir(&destination).await.unwrap();
        assert!(write(&destination, &Providers::default()).await.is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(destination.is_dir());
    }

    fn tag_for(owner: &nostr::Keys, agent: &str) -> String {
        let digest: [u8; 32] = Sha256::digest(auth_preimage(agent)).into();
        let sig = owner.sign_schnorr(&nostr::secp256k1::Message::from_digest(digest));
        serde_json::json!(["auth", owner.public_key().to_hex(), "", sig.to_string()]).to_string()
    }

    #[test]
    fn auth_tags_must_be_the_owners_and_for_this_agent() {
        let owner = nostr::Keys::generate();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let other = nostr::Keys::generate().public_key().to_hex();
        let tag = tag_for(&owner, &agent);
        assert!(verify_auth_tag(&tag, &owner.public_key().to_hex(), &agent).is_ok());
        assert!(verify_auth_tag(&tag, &owner.public_key().to_hex(), &other).is_err());
        let stranger = nostr::Keys::generate();
        assert!(verify_auth_tag(
            &tag_for(&stranger, &agent),
            &owner.public_key().to_hex(),
            &agent
        )
        .is_err());
        assert!(verify_auth_tag("[\"auth\"]", &owner.public_key().to_hex(), &agent).is_err());
    }

    #[tokio::test]
    async fn profile_is_published_once_for_an_authorized_running_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        store
            .put_provider("p", ProviderKind::Anthropic, None, Some("k".into()))
            .await
            .unwrap();
        let intent = CreateIntent {
            name: "PhoneHelper",
            instructions: "",
            provider_id: "p",
            model: "m",
        };
        let Ok(Created::New(record)) = store.create_agent_once("request-0001", &intent).await
        else {
            panic!("first create");
        };
        assert!(
            !record.needs_profile(),
            "not authorized: nothing to sign as yet"
        );
        let owner = nostr::Keys::generate();
        let record = store
            .authorize(&record.id, &tag_for(&owner, &record.pubkey))
            .await
            .unwrap();
        assert!(record.needs_profile());
        let stopped = store
            .set_desired(&record.id, Desired::Stopped)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !stopped.needs_profile(),
            "a stopped agent publishes nothing"
        );
        store
            .set_desired(&record.id, Desired::Running)
            .await
            .unwrap();
        store.set_profile_published(&record.id).await.unwrap();
        assert!(!store.agent(&record.id).await.unwrap().needs_profile());
        // A create retry returns the same agent, already named.
        let Ok(Created::Replayed(again)) = store.create_agent_once("request-0001", &intent).await
        else {
            panic!("retry");
        };
        assert!(again.profile_published);
        // A restart (re-open from disk) keeps the flag, so Start never republishes.
        drop(store);
        let reopened = Store::open(dir.path()).await.unwrap();
        let after = reopened.agent(&record.id).await.unwrap();
        assert!(after.profile_published && !after.needs_profile());
    }

    #[test]
    fn agents_saved_before_profiles_still_get_one() {
        let old = serde_json::json!({
            "id": "b05a33b86563", "name": "PhoneHelper", "instructions": "",
            "providerId": "p", "model": "m", "pubkey": "ab", "authTag": "[]",
            "desired": "running", "lastError": null, "createdAt": "2026-11-13T01:08:36Z"
        });
        let record: AgentRecord = serde_json::from_value(old).unwrap();
        assert!(!record.profile_published);
        assert!(record.needs_profile());
    }

    #[tokio::test]
    async fn keys_stay_private_and_views_hide_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let provider = store
            .put_provider(
                "anthropic",
                ProviderKind::Anthropic,
                None,
                Some("sk-secret".into()),
            )
            .await
            .unwrap();
        assert!(!provider.view().to_string().contains("sk-secret"));
        let record = store
            .create_agent("Ada", "Be brief.", "anthropic", "model-x")
            .await
            .unwrap();
        assert!(!record.view(None).to_string().contains("secret"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(store.key_path(&record.id))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(
            store.launch_env(&record).await.is_err(),
            "not authorized yet"
        );
        assert!(store
            .set_desired(&record.id, Desired::Running)
            .await
            .is_err());
        let owner = nostr::Keys::generate();
        let authorized = store
            .authorize(&record.id, &tag_for(&owner, &record.pubkey))
            .await
            .unwrap();
        let env = store.launch_env(&authorized).await.unwrap();
        assert!(env
            .iter()
            .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v == "sk-secret"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "BUZZ_AGENT_REQUIRE_REPLY" && v == "1"));
        assert!(
            store.delete_provider("anthropic").await.is_err(),
            "still in use"
        );
        store.delete_agent(&record.id).await.unwrap();
        assert!(!store.key_path(&record.id).exists());
        // An omitted key keeps the stored one.
        store
            .put_provider("anthropic", ProviderKind::Anthropic, None, None)
            .await
            .unwrap();
        assert!(store.provider("anthropic").await.unwrap().api_key.is_some());
    }

    #[tokio::test]
    async fn subscriptions_take_no_key_and_run_their_cli_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        for kind in ProviderKind::ALL {
            let wire = serde_json::to_value(kind).unwrap();
            assert_eq!(wire, json!(kind.name()), "wire name of {kind:?}");
        }
        // No key and no URL: a subscription is signed in on the server.
        let refused = store
            .put_provider(
                "claude",
                ProviderKind::ClaudeSubscription,
                None,
                Some("sk-ant".into()),
            )
            .await;
        assert!(refused.unwrap_err().contains("hive login"));
        assert!(store
            .put_provider(
                "claude",
                ProviderKind::ClaudeSubscription,
                Some("https://x".into()),
                None
            )
            .await
            .is_err());
        // An API connection switched to a subscription drops its stored key.
        store
            .put_provider(
                "chatgpt",
                ProviderKind::Openrouter,
                None,
                Some("sk-or".into()),
            )
            .await
            .unwrap();
        let switched = store
            .put_provider("chatgpt", ProviderKind::ChatgptSubscription, None, None)
            .await
            .unwrap();
        assert!(switched.api_key.is_none());
        assert_eq!(switched.view()["subscription"], "chatgpt");
        assert_eq!(switched.view()["hasKey"], false);
        let saved = std::fs::read_to_string(dir.path().join("providers.json")).unwrap();
        assert!(!saved.contains("sk-or"), "the old key is gone from disk");

        let record = store
            .create_agent("Ada", "Be brief.", "chatgpt", "gpt-6")
            .await
            .unwrap();
        let owner = nostr::Keys::generate();
        let record = store
            .authorize(&record.id, &tag_for(&owner, &record.pubkey))
            .await
            .unwrap();
        let launch = store.launch(&record).await.unwrap();
        assert_eq!(launch.subscription, Some("chatgpt"));
        let get = |k: &str| {
            launch
                .env
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            get("BUZZ_ACP_AGENT_COMMAND"),
            Some("/opt/hive/bin/chatgpt-acp")
        );
        assert_eq!(get("BUZZ_ACP_MODEL"), Some("gpt-6"));
        assert_eq!(get("BUZZ_ACP_RESPOND_TO"), Some("owner-only"));
        assert_eq!(get("BUZZ_ACP_ALLOWED_RESPOND_TO"), Some("owner-only"));
        assert_eq!(get("BUZZ_ACP_MULTIPLE_EVENT_HANDLING"), Some("queue"));
        assert_eq!(get("BUZZ_AUTH_TAG"), record.auth_tag.as_deref());
        for absent in [
            "BUZZ_AGENT_PROVIDER",
            "OPENROUTER_API_KEY",
            "BUZZ_AGENT_REQUIRE_REPLY",
        ] {
            assert_eq!(get(absent), None, "{absent}");
        }
        // API-key agents are unchanged: buzz-agent, the reply guard, no CLI.
        store
            .put_provider("p", ProviderKind::Anthropic, None, Some("k".into()))
            .await
            .unwrap();
        let api = store.create_agent("Bo", "", "p", "m").await.unwrap();
        let api = store
            .authorize(&api.id, &tag_for(&owner, &api.pubkey))
            .await
            .unwrap();
        let launch = store.launch(&api).await.unwrap();
        assert_eq!(launch.subscription, None);
        assert!(launch
            .env
            .contains(&("BUZZ_ACP_AGENT_COMMAND".into(), "buzz-agent".into())));
        assert!(launch
            .env
            .contains(&("BUZZ_AGENT_REQUIRE_REPLY".into(), "1".into())));
    }

    fn intent<'a>(name: &'a str, model: &'a str) -> CreateIntent<'a> {
        CreateIntent {
            name,
            instructions: "Be brief.",
            provider_id: "p",
            model,
        }
    }

    #[tokio::test]
    async fn a_retried_create_returns_the_first_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let Created::New(first) = store
            .create_agent_once("req-00000001", &intent("A", "m"))
            .await
            .unwrap()
        else {
            panic!("first create must be new");
        };
        let Created::Replayed(again) = store
            .create_agent_once("req-00000001", &intent("A", "m"))
            .await
            .unwrap()
        else {
            panic!("retry must replay");
        };
        assert_eq!(first.id, again.id);
        assert_eq!(first.pubkey, again.pubkey);
        assert_eq!(store.agents().await.len(), 1);
        // Survives a restart of agentd.
        let reopened = Store::open(dir.path()).await.unwrap();
        assert!(matches!(
            reopened.create_agent_once("req-00000001", &intent("A", "m")).await,
            Ok(Created::Replayed(r)) if r.id == first.id
        ));
        // Another id is another agent.
        assert!(matches!(
            reopened
                .create_agent_once("req-00000002", &intent("A", "m"))
                .await,
            Ok(Created::New(_))
        ));
        assert_eq!(reopened.agents().await.len(), 2);
    }

    #[tokio::test]
    async fn a_reused_id_with_another_intent_or_after_delete_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let Ok(Created::New(first)) = store
            .create_agent_once("req-00000001", &intent("A", "m"))
            .await
        else {
            panic!("first create must be new");
        };
        for other in [intent("B", "m"), intent("A", "n")] {
            assert_eq!(
                store.create_agent_once("req-00000001", &other).await.err(),
                Some(CreateRefusal::Conflict)
            );
        }
        store.delete_agent(&first.id).await.unwrap();
        assert_eq!(
            store
                .create_agent_once("req-00000001", &intent("A", "m"))
                .await
                .err(),
            Some(CreateRefusal::Deleted)
        );
        assert!(store.agents().await.is_empty());
    }

    #[tokio::test]
    async fn concurrent_retries_make_one_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Store::open(dir.path()).await.unwrap());
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                match store
                    .create_agent_once("req-concurrent", &intent("A", "m"))
                    .await
                {
                    Ok(Created::New(r) | Created::Replayed(r)) => r.id,
                    Err(e) => panic!("{e:?}"),
                }
            }));
        }
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(task.await.unwrap());
        }
        ids.dedup();
        assert_eq!(ids.len(), 1);
        assert_eq!(store.agents().await.len(), 1);
    }

    #[test]
    fn intent_digest_separates_fields_and_request_ids_are_checked() {
        let a = CreateIntent {
            name: "ab",
            instructions: "c",
            provider_id: "p",
            model: "m",
        };
        let b = CreateIntent {
            name: "a",
            instructions: "bc",
            provider_id: "p",
            model: "m",
        };
        assert_ne!(a.digest(), b.digest());
        assert!(valid_request_id("3f2c9a1e-0b7d-4c55-9a2e-1d2f3a4b5c6d"));
        for bad in ["short", "has space here", "slash/inside!", &"x".repeat(65)] {
            assert!(!valid_request_id(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn old_stores_without_request_fields_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{"agents":{"abc":{"id":"abc","name":"Old","instructions":"","providerId":"p","model":"m","pubkey":"00","authTag":null,"desired":"running","lastError":null,"createdAt":"2026-11-01T00:00:00Z"}}}"#;
        std::fs::write(dir.path().join("agents.json"), old).unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        assert_eq!(store.agent("abc").await.unwrap().request_id, None);
    }

    #[tokio::test]
    async fn create_only_never_replaces_or_reuses_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Store::open(dir.path()).await.unwrap());
        store
            .create_provider(
                "p",
                ProviderKind::OpenaiCompatible,
                Some("https://a.example/v1".into()),
                Some("sk-a".into()),
            )
            .await
            .unwrap();
        // Same id, new endpoint, no key: refused, the old key stays with the old endpoint.
        assert_eq!(
            store
                .create_provider(
                    "p",
                    ProviderKind::OpenaiCompatible,
                    Some("https://evil.example/v1".into()),
                    None
                )
                .await
                .err(),
            Some(ProviderRefusal::Exists)
        );
        let kept = store.provider("p").await.unwrap();
        assert_eq!(kept.base_url.as_deref(), Some("https://a.example/v1"));
        assert_eq!(kept.api_key.as_deref(), Some("sk-a"));
        // Invalid input is still reported as invalid.
        assert!(matches!(
            store
                .create_provider(
                    "Bad Id",
                    ProviderKind::OpenaiCompatible,
                    Some("https://x".into()),
                    None
                )
                .await,
            Err(ProviderRefusal::Invalid(_))
        ));
        // Concurrent creates of one id: exactly one wins.
        let mut tasks = Vec::new();
        for i in 0..8 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .create_provider(
                        "q",
                        ProviderKind::OpenaiCompatible,
                        Some(format!("https://{i}.example/v1")),
                        None,
                    )
                    .await
                    .is_ok()
            }));
        }
        let mut wins = 0;
        for task in tasks {
            wins += usize::from(task.await.unwrap());
        }
        assert_eq!(wins, 1);
        // Plain PUT keeps its update behaviour for older clients.
        store
            .put_provider(
                "p",
                ProviderKind::OpenaiCompatible,
                Some("https://a2.example/v1".into()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            store.provider("p").await.unwrap().api_key.as_deref(),
            Some("sk-a")
        );
    }
}
