//! The Docker CLI, called with fixed argument vectors (never a shell).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

/// Docker gives up restarting a crashing agent after this many tries.
pub const MAX_RESTARTS: i64 = 5;

/// How agent containers are launched.
#[derive(Clone)]
pub struct Docker {
    /// Agent image, pinned by digest.
    pub image: String,
    /// Network for agents: not the private service network.
    pub network: String,
    /// Relay URL the agents dial (the public one; the relay picks its tenant from the host).
    pub relay_url: String,
    /// Where short-lived env files are written.
    pub run_dir: PathBuf,
    /// Memory limit per agent (`docker run --memory`).
    pub memory: String,
    /// CPU limit per agent (`docker run --cpus`).
    pub cpus: String,
    /// `name:host-gateway` (`docker run --add-host`): agents reach the relay's
    /// public name through this host, not through DNS. Containers cannot
    /// resolve Tailscale names, and home routers often cannot loop a public
    /// address back in.
    pub add_host: Option<String>,
    /// The docker CLI to run (`docker`; tests use a fake).
    pub bin: String,
    /// How long the profile helper may run.
    pub profile_timeout: Duration,
    /// How long removing a leftover profile helper may take.
    pub cleanup_timeout: Duration,
    /// Image for subscription agents (agent-cli/, built by `./hive login`).
    /// `None`: subscriptions are not offered.
    pub cli_image: Option<String>,
    /// Subscription sign-ins are the volumes `<login_prefix><cli>`.
    pub login_prefix: String,
    /// Memory limit for a subscription agent (its CLI needs more).
    pub cli_memory: String,
    /// How long a sign-in check may run.
    pub check_timeout: Duration,
}

/// How long a sign-in check may take: the CLI starts and opens one session.
/// Inside the Hive apps' 30 s request limit (the check itself gives up at 24 s).
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(28);

/// What `docker inspect` says about an agent's container.
#[derive(Debug, Clone)]
pub struct ContainerState {
    /// Running now.
    pub running: bool,
    /// Docker's status word (created, running, exited, restarting…).
    pub status: String,
    /// Last exit code.
    pub exit_code: i64,
    /// Docker restarts so far.
    pub restart_count: i64,
    /// When it last started (RFC 3339).
    pub started_at: String,
}

impl ContainerState {
    /// A crash we may still retry. A clean exit (code 0) is final until the
    /// owner starts the agent again; so is a crash loop that used up its tries.
    pub fn can_restart(&self) -> bool {
        self.exit_code != 0 && self.restart_count < MAX_RESTARTS && self.status != "restarting"
    }

    /// Whether the reconciler should `docker start` this container. `force` is
    /// the owner's explicit Start (or the first pass after boot): a clean exit
    /// or used-up retries don't block it then.
    pub fn should_start(&self, force: bool) -> bool {
        !self.running && self.status != "restarting" && (force || self.can_restart())
    }
}

/// Accept `<dns-name>:host-gateway` only: a name the relay is reached by,
/// pointed at this Docker host. Anything else is a configuration mistake.
pub fn check_add_host(value: &str) -> anyhow::Result<String> {
    let Some(host) = value.strip_suffix(":host-gateway") else {
        anyhow::bail!("AGENTD_AGENT_ADD_HOST must be <name>:host-gateway, got {value:?}");
    };
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    let is_ip = host.parse::<std::net::IpAddr>().is_ok();
    if is_ip || host.len() > 253 || !host.contains('.') || !host.split('.').all(label_ok) {
        anyhow::bail!("AGENTD_AGENT_ADD_HOST needs a DNS name, got {host:?}");
    }
    Ok(value.to_ascii_lowercase())
}

/// Container name for an agent id.
pub fn name(id: &str) -> String {
    format!("hive-agent-{id}")
}

/// Name of the short-lived container that publishes an agent's profile.
fn profile_name(id: &str) -> String {
    format!("hive-agent-{id}-profile")
}

/// How long the profile container may take before it is removed.
pub const PROFILE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long removing a leftover profile container may take.
pub const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Deletes a file when dropped (also on task abort, which skips any code after
/// the await it was cancelled at).
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Docker's answer for a container that does not exist (old and new wording).
fn is_not_found(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("no such container") || e.contains("no such object")
}

/// Docker's answer for a volume or image that does not exist.
fn is_missing(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("no such volume") || e.contains("no such image") || e.contains("no such object")
}

/// Name of one sign-in check's short-lived container: unique per attempt,
/// so a late cleanup of a timed-out attempt can only remove that attempt.
fn check_name(cli: &str) -> String {
    let attempt = uuid::Uuid::new_v4().simple().to_string();
    format!("hive-login-check-{cli}-{}", &attempt[..12])
}

/// What to tell the owner when a subscription has no sign-in yet.
pub fn sign_in_hint(cli: &str) -> String {
    format!("not signed in to {cli} yet: run `sudo ./hive login {cli}` on your server")
}

/// The sign-in check's answer (agent-cli/lib/acp-check.js): `signedIn`, and
/// `models` or `error`. Anything else is reported as not signed in.
pub fn sign_in_result(answer: &serde_json::Value) -> (bool, Vec<String>, Option<String>) {
    let signed_in = answer["signedIn"].as_bool() == Some(true);
    let models = answer["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str())
        .filter(|m| !m.is_empty() && m.len() <= 200)
        .take(100)
        .map(str::to_string)
        .collect();
    let error = answer["error"]
        .as_str()
        .map(|e| e.chars().take(600).collect::<String>())
        .or_else(|| (!signed_in).then(|| "not signed in".to_string()));
    (signed_in, models, error)
}

/// Run by bash in the agent image. It says READY, then waits for one
/// pre-signed request on stdin (URL, Authorization, auth tag, body, then
/// `END`, one per line) and sends it, printing `<body>\n<http status>`.
/// agentd writes the request only after its last check that the agent still
/// wants it, so a helper that agentd gave up on (Stop, Delete, a timeout, or
/// one Docker created too late) reads end-of-file and sends nothing. It gets
/// no key, only one-shot NIP-98 headers for this exact URL and body, passed to
/// curl as literal arguments. agentd reads the answer itself (see `profile`).
pub const SEND_SCRIPT: &str = r#"set -u
echo READY
IFS= read -r url && IFS= read -r auth && IFS= read -r tag && IFS= read -r body &&
  IFS= read -r end && [ "$end" = END ] || exit 0
exec curl -sS --max-time "$HIVE_CURL_TIMEOUT" -X POST "$url" \
  -H "Authorization: $auth" -H "x-auth-tag: $tag" \
  -H "Content-Type: application/json" --data-raw "$body" -w '\n%{http_code}'
"#;

async fn docker(bin: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("could not run docker: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "docker {}: {}",
            args.first().copied().unwrap_or(""),
            stderr.trim()
        ))
    }
}

impl Docker {
    async fn cmd(&self, args: &[&str]) -> Result<String, String> {
        docker(&self.bin, args).await
    }

    /// Create the agents' network if it does not exist. Compose cannot do it:
    /// no compose service joins this network.
    pub async fn ensure_network(&self) -> Result<(), String> {
        if self
            .cmd(&["network", "inspect", "--format", "{{.Name}}", &self.network])
            .await
            .is_ok()
        {
            return Ok(());
        }
        self.cmd(&[
            "network",
            "create",
            "--driver",
            "bridge",
            "--label",
            "hive=agents",
            &self.network,
        ])
        .await
        .map(|_| ())
    }

    /// The container's state, or `None` when there is no container.
    pub async fn inspect(&self, id: &str) -> Result<Option<ContainerState>, String> {
        let format = "{{.State.Running}}|{{.State.Status}}|{{.State.ExitCode}}|{{.RestartCount}}|{{.State.StartedAt}}";
        let out = match tokio::time::timeout(
            self.cleanup_timeout,
            self.cmd(&[
                "inspect",
                "--type",
                "container",
                "--format",
                format,
                &name(id),
            ]),
        )
        .await
        .map_err(|_| "Container inspection timed out")?
        {
            Ok(out) => out,
            Err(error) if is_not_found(&error) => return Ok(None),
            Err(_) => return Err("Could not inspect the agent container".into()),
        };
        let parts: Vec<&str> = out.split('|').collect();
        let [running, status, exit_code, restarts, started] = parts.as_slice() else {
            return Err("Incomplete container state".into());
        };
        let invalid = "Invalid container state";
        if status.is_empty() || started.is_empty() {
            return Err(invalid.into());
        }
        Ok(Some(ContainerState {
            running: running.parse().map_err(|_| invalid)?,
            status: status.to_string(),
            exit_code: exit_code.parse().map_err(|_| invalid)?,
            restart_count: restarts.parse().map_err(|_| invalid)?,
            started_at: started.to_string(),
        }))
    }

    /// The volume holding a subscription's sign-in.
    pub fn login_volume(&self, cli: &str) -> String {
        format!("{}{cli}", self.login_prefix)
    }

    /// The empty volume `./hive login` creates once the sign-in is stored
    /// and verified, and `./hive logout` removes first: the readiness signal.
    pub fn ready_volume(&self, cli: &str) -> String {
        format!("{}{cli}-ready", self.login_prefix)
    }

    /// Whether a volume or image exists. Only Docker saying "no such" is a
    /// no; any other failure is an error.
    async fn exists(&self, what: &str, name: &str) -> Result<bool, String> {
        match self.cmd(&[what, "inspect", name]).await {
            Ok(_) => Ok(true),
            Err(e) if is_missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The subscription image and sign-in volume an agent on `cli` needs,
    /// or why it cannot start yet. Ready only once `./hive login` has
    /// published the `-ready` marker, which it does after the sign-in is
    /// copied and verified. Never creates either volume (Docker would create
    /// an empty one).
    pub async fn subscription_ready(&self, cli: &str) -> Result<(String, String), String> {
        let image = self
            .cli_image
            .clone()
            .ok_or("this server does not offer subscription agents")?;
        let volume = self.login_volume(cli);
        if !self.exists("image", &image).await?
            || !self.exists("volume", &self.ready_volume(cli)).await?
            || !self.exists("volume", &volume).await?
        {
            return Err(sign_in_hint(cli));
        }
        Ok((image, volume))
    }

    /// Ask the subscription CLI for a session, as an agent would, in a
    /// short-lived container with the sign-in mounted. Returns the check's
    /// JSON answer (see `sign_in_result`), or why it could not run. Bounded
    /// by `check_timeout`; the container is removed however it ends.
    pub async fn check_login(&self, cli: &str) -> Result<serde_json::Value, String> {
        // The whole check, Docker preparation included, within the cap.
        let name = check_name(cli);
        match tokio::time::timeout(self.check_timeout, self.check_login_unbounded(cli, &name)).await
        {
            Ok(result) => result,
            Err(_) => {
                // Answer now; remove this attempt's container in the
                // background (bounded too), so a stuck Docker cannot hold the
                // reply. A retry runs under another name, so this removal can
                // never reach it.
                let docker = self.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        docker.cleanup_timeout,
                        docker.cmd(&["rm", "--force", &name]),
                    )
                    .await;
                });
                Err("the sign-in check timed out; try again".into())
            }
        }
    }

    async fn check_login_unbounded(
        &self,
        cli: &str,
        name: &str,
    ) -> Result<serde_json::Value, String> {
        let (image, volume) = self.subscription_ready(cli).await?;
        let mount = format!("type=volume,source={volume},target=/login");
        let label = format!("hive.login-check={cli}");
        let mut args: Vec<&str> = vec![
            "run",
            "--rm",
            "--name",
            name,
            "--label",
            &label,
            "--network",
            &self.network,
            "--mount",
            &mount,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            &self.cli_memory,
            "--pids-limit",
            "256",
            "--entrypoint",
            "/opt/hive/bin/hive-check",
        ];
        if let Some(host) = &self.add_host {
            args.extend(["--add-host", host]);
        }
        args.extend([image.as_str(), cli]);
        let out = self.cmd(&args).await.map_err(|e| {
            let e: String = e.chars().take(600).collect();
            format!("the sign-in check could not run: {e}")
        })?;
        let last = out.lines().last().unwrap_or_default();
        serde_json::from_str(last)
            .map_err(|_| "the sign-in check gave an unreadable answer".to_string())
    }

    /// Create and start the agent's container. Secrets go through an env file
    /// that exists only while `docker run` reads it. A subscription agent
    /// runs the agent-cli image with its sign-in volume at /login.
    pub async fn run(&self, id: &str, launch: &crate::store::Launch) -> Result<(), String> {
        let (image, memory, mount) = match launch.subscription {
            Some(cli) => {
                let (image, volume) = self.subscription_ready(cli).await?;
                let mount = format!("type=volume,source={volume},target=/login");
                (image, self.cli_memory.clone(), Some(mount))
            }
            None => (self.image.clone(), self.memory.clone(), None),
        };
        let env_file = self.env_file(id, &launch.env).await?;
        let name = name(id);
        let label = format!("hive.agent={id}");
        let env_path = env_file.to_string_lossy().to_string();
        let restart = format!("on-failure:{MAX_RESTARTS}");
        let mut args: Vec<&str> = vec![
            "run",
            "--detach",
            "--name",
            &name,
            "--label",
            &label,
            "--restart",
            &restart,
            "--network",
            &self.network,
            "--env-file",
            &env_path,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            &memory,
            "--cpus",
            &self.cpus,
            "--pids-limit",
            "512",
            "--log-opt",
            "max-size=10m",
            "--log-opt",
            "max-file=3",
        ];
        if let Some(host) = &self.add_host {
            args.extend(["--add-host", host]);
        }
        if let Some(mount) = &mount {
            args.extend(["--mount", mount]);
        }
        args.push(&image);
        let result = self.cmd(&args).await;
        let _ = tokio::fs::remove_file(&env_file).await;
        result.map(|_| ())
    }

    /// Write the agent's env file (mode 0600). The caller removes it as soon
    /// as `docker run` has read it.
    async fn env_file(&self, file: &str, env: &[(String, String)]) -> Result<PathBuf, String> {
        tokio::fs::create_dir_all(&self.run_dir)
            .await
            .map_err(|e| e.to_string())?;
        let path = self.run_dir.join(format!("{file}.env"));
        let mut text = String::new();
        for (key, value) in env {
            if value.contains('\n') || key.contains('=') {
                return Err(format!("{key} cannot be passed to the agent (newline)"));
            }
            text.push_str(&format!("{key}={value}\n"));
        }
        text.push_str(&format!("BUZZ_RELAY_URL={}\n", self.relay_url));
        write_private(&path, text.as_bytes()).await?;
        Ok(path)
    }

    /// Send one signed request for the agent from a short-lived helper
    /// container on the agents' network, so it reaches the relay the same way
    /// the agent does. `go` is awaited once the helper is up, right before the
    /// request is handed over; if it says no, nothing is sent. Returns the
    /// helper's output (`<body>\n<status>`). Everything is time-bounded, and
    /// on any failure the helper container is removed.
    pub async fn send(
        &self,
        id: &str,
        request: &crate::profile::Request,
        auth_tag: &str,
        go: impl std::future::Future<Output = bool>,
    ) -> Result<String, String> {
        let name = profile_name(id);
        let mut payload = String::new();
        for line in [
            &request.url,
            &request.auth,
            &auth_tag.to_string(),
            &request.body,
        ] {
            if line.contains('\n') || line.contains('\r') {
                return Err("a profile request cannot contain a newline".into());
            }
            payload.push_str(line);
            payload.push('\n');
        }
        payload.push_str("END\n");
        // A helper left by an earlier pass holds the name; clear it first, bounded.
        self.cleanup_profile_helper(id).await?;
        let curl_timeout = self
            .profile_timeout
            .as_secs()
            .saturating_sub(2)
            .max(1)
            .to_string();
        let env_file = self
            .env_file(&name, &[("HIVE_CURL_TIMEOUT".to_string(), curl_timeout)])
            .await?;
        // Removed however this ends, including when Stop or Delete aborts us.
        let env_file = RemoveOnDrop(env_file);
        let env_path = env_file.0.to_string_lossy().to_string();
        let label = format!("hive.agent-profile={id}");
        let mut args: Vec<&str> = vec![
            "run",
            "--interactive",
            "--rm",
            "--name",
            &name,
            "--label",
            &label,
            "--network",
            &self.network,
            "--env-file",
            &env_path,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "128m",
            "--pids-limit",
            "32",
            "--entrypoint",
            "/bin/bash",
        ];
        if let Some(host) = &self.add_host {
            args.extend(["--add-host", host]);
        }
        args.extend([self.image.as_str(), "-c", SEND_SCRIPT]);
        let result = tokio::time::timeout(
            self.profile_timeout,
            self.converse(&args, payload.as_bytes(), go),
        )
        .await;
        drop(env_file);
        let result = result.unwrap_or_else(|_| Err("the profile helper timed out".into()));
        if result.is_err() {
            // The client is gone (killed on drop); the helper may not be.
            let _ = self.cleanup_profile_helper(id).await;
        }
        result
    }

    /// Run the helper: wait for READY, ask `go`, hand over the request, read
    /// the answer. Dropping this future kills the docker client and closes
    /// the helper's stdin.
    async fn converse(
        &self,
        args: &[&str],
        payload: &[u8],
        go: impl std::future::Future<Output = bool>,
    ) -> Result<String, String> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let mut child = Command::new(&self.bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("could not run docker: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("no helper stdin")?;
        let mut stdout = tokio::io::BufReader::new(child.stdout.take().ok_or("no helper stdout")?);
        let mut stderr = child.stderr.take().ok_or("no helper stderr")?;
        let mut ready = String::new();
        stdout
            .read_line(&mut ready)
            .await
            .map_err(|e| e.to_string())?;
        if ready.trim_end() != "READY" {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text).await;
            return Err(format!("the profile helper did not start: {}", text.trim()));
        }
        if !go.await {
            return Err("the agent no longer wants a profile".into());
        }
        stdin.write_all(payload).await.map_err(|e| e.to_string())?;
        drop(stdin);
        let mut answer = String::new();
        stdout
            .read_to_string(&mut answer)
            .await
            .map_err(|e| e.to_string())?;
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text).await;
            return Err(format!("the profile helper failed: {}", text.trim()));
        }
        Ok(answer.trim().to_string())
    }

    /// Remove the agent's profile helper and confirm it is gone, all within
    /// `cleanup_timeout`. Repeats the removal while the helper still shows,
    /// in case Docker finished creating it after the client was killed.
    pub async fn cleanup_profile_helper(&self, id: &str) -> Result<(), String> {
        let name = profile_name(id);
        let mut last = String::from("no attempt finished");
        let gone = async {
            loop {
                if let Err(e) = self.cmd(&["rm", "--force", &name]).await {
                    last = e;
                }
                let probe = self
                    .cmd(&[
                        "inspect",
                        "--type",
                        "container",
                        "--format",
                        "{{.Id}}",
                        &name,
                    ])
                    .await;
                match probe {
                    // Only Docker saying so counts as gone; any other failure
                    // (daemon down, timeout) is retried, then reported.
                    Err(e) if is_not_found(&e) => return,
                    Err(e) => last = e,
                    Ok(_) => last = format!("{name} is still there"),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        match tokio::time::timeout(self.cleanup_timeout, gone).await {
            Ok(()) => Ok(()),
            Err(_) => Err(format!(
                "could not confirm the profile helper {name} is gone: {last}"
            )),
        }
    }

    /// Start an existing, stopped container.
    pub async fn start(&self, id: &str) -> Result<(), String> {
        self.cmd(&["start", &name(id)]).await.map(|_| ())
    }

    /// Stop the container (it stays, so its state survives).
    pub async fn stop(&self, id: &str) -> Result<(), String> {
        self.cmd(&["stop", "--time", "20", &name(id)])
            .await
            .map(|_| ())
    }

    /// Remove the container if it exists.
    pub async fn remove(&self, id: &str) -> Result<(), String> {
        let _ = self.cleanup_profile_helper(id).await;
        if self.inspect(id).await?.is_none() {
            return Ok(());
        }
        tokio::time::timeout(
            self.cleanup_timeout,
            self.cmd(&["rm", "--force", &name(id)]),
        )
        .await
        .map_err(|_| "Container removal timed out")?
        .map(|_| ())
    }
}

/// Write a file only its owner can read.
pub async fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let _ = tokio::fs::remove_file(path).await;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes).await.map_err(|e| e.to_string())?;
    // Tokio may report a failed buffered write only on flush. Check it before rename.
    file.flush().await.map_err(|e| e.to_string())?;
    file.sync_all().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(exit_code: i64, restart_count: i64) -> ContainerState {
        ContainerState {
            running: false,
            status: "exited".into(),
            exit_code,
            restart_count,
            started_at: String::new(),
        }
    }

    /// SEND_SCRIPT against a fake `curl` that logs one argument per line.
    #[test]
    fn send_script_passes_signed_values_as_literal_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let fake = dir.path().join("curl");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/bash\nprintf '%s\\n' \"$@\" > '{}'\nprintf '[]\\n200'\n",
                log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let body = r#"{"content":"{\"display_name\":\"A $HOME `x` 'q'\"}"}"#;
        let run = |stdin: &str| {
            use std::io::Write;
            let mut child = std::process::Command::new("bash")
                .args(["-c", SEND_SCRIPT])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .env("HIVE_CURL_TIMEOUT", "5")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        // No request, a cut-off one, or one without END: nothing is sent.
        for partial in [
            "".to_string(),
            "https://h/events\nNostr abc=\n".to_string(),
            format!("https://h/events\nNostr abc=\n[]\n{body}\n"),
            format!("https://h/events\nNostr abc=\n[]\n{body}\nEND"),
        ] {
            let out = run(&partial);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "READY\n",
                "{partial:?}"
            );
            assert!(!log.exists(), "curl ran for {partial:?}");
        }
        let out = run(&format!(
            "https://h/events\nNostr abc=\n[\"auth\",\"ab\",\"\",\"cd\"]\n{body}\nEND\n"
        ));
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "READY\n[]\n200");
        let args = std::fs::read_to_string(&log).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let after = |flag: &str| {
            args.iter()
                .position(|a| *a == flag)
                .map(|i| args[i + 1].to_string())
        };
        assert_eq!(
            after("--data-raw").as_deref(),
            Some(body),
            "body is sent byte for byte"
        );
        assert_eq!(after("--max-time").as_deref(), Some("5"));
        assert!(args.contains(&"Authorization: Nostr abc="));
        assert!(args.contains(&r#"x-auth-tag: ["auth","ab","","cd"]"#));
        assert!(args.contains(&"https://h/events"));
    }

    #[test]
    fn only_dockers_not_found_counts_as_gone() {
        assert!(is_not_found(
            "docker inspect: Error: No such container: hive-agent-x-profile"
        ));
        assert!(is_not_found(
            "docker inspect: error: no such object: hive-agent-x-profile"
        ));
        assert!(!is_not_found(
            "docker inspect: Cannot connect to the Docker daemon at unix:///var/run/docker.sock"
        ));
        assert!(!is_not_found(
            "could not run docker: No such file or directory"
        ));
        assert!(!is_not_found(""));
    }

    #[test]
    fn add_host_takes_only_a_dns_name_and_host_gateway() {
        assert_eq!(
            check_add_host("Hive.example.test:host-gateway").unwrap(),
            "hive.example.test:host-gateway"
        );
        assert!(check_add_host("hive.example.com:host-gateway").is_ok());
        for bad in [
            "hive.example.com",
            "hive.example.com:1.2.3.4",
            "192.0.2.10:host-gateway",
            "localhost:host-gateway",
            "-bad.example.com:host-gateway",
            "a b.example.com:host-gateway",
            "x.example.com --privileged:host-gateway",
        ] {
            assert!(check_add_host(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn reconciler_retries_only_fresh_crashes() {
        assert!(exited(1, 0).should_start(false));
        assert!(
            !exited(0, 0).should_start(false),
            "clean exit is final for the loop"
        );
        assert!(
            !exited(1, MAX_RESTARTS).should_start(false),
            "used-up retries are final for the loop"
        );
    }

    #[test]
    fn explicit_start_recovers_clean_exit_and_used_up_retries() {
        assert!(exited(0, 0).should_start(true));
        assert!(exited(1, MAX_RESTARTS).should_start(true));
        let running = ContainerState {
            running: true,
            status: "running".into(),
            ..exited(0, 0)
        };
        assert!(!running.should_start(true));
        let restarting = ContainerState {
            status: "restarting".into(),
            ..exited(1, 1)
        };
        assert!(
            !restarting.should_start(true),
            "Docker is already restarting it"
        );
    }
}
