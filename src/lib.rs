//! `SandboxBackend` implementation backed by Apple Container
//! (<https://github.com/apple/container>), Apple's OCI container runtime
//! for macOS, driven through its `container` CLI.
//!
//! The `template` argument to [`SandboxBackend::create`] is a path to a
//! Containerfile/Dockerfile on the local machine (resolved by the service
//! layer from a template name). The provider builds an image from it
//! (using the Dockerfile's parent directory as the build context) and
//! starts a detached container. `image:<reference>|<UUID>` instead starts a
//! prebuilt image without host mounts. Prebuilt images use the default network.
//! Select another network or disable networking with `MAGICMTN_APPLE_CONTAINER_NETWORK`.
//!
//! Notes on the trait operations:
//! - `exec` maps to `container exec`.
//! - `ssh` has no direct equivalent; it is approximated by an interactive
//!   `container exec` shell attached to the current terminal.
//! - `scp` is implemented by streaming `tar` archives through
//!   `container exec`, so both `local` and `remote` are treated as
//!   directories.

/// Version of this independently released provider library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use uuid::Uuid;

use magicmtn_sdk::plugin::{ErrorCode, ProviderDiagnostics, ProviderError, ProviderFailure};
use magicmtn_sdk::{
    BoxFuture, ExecResult, ProviderSandbox, SandboxBackend, SandboxState, ScpDirection,
};

/// Disk bounds describe supported minimum-capacity requests against Apple's
/// sparse root disk. The host applies its own allocation ceiling (100 GiB in
/// MagicMtn core). The selected budget is recorded in sandbox metadata.
pub fn computer_offerings() -> Vec<magicmtn_sdk::computer::ComputerOffering> {
    use magicmtn_sdk::computer::{ComputerOffering, OperatingSystem};
    [(1, 1), (2, 4), (2, 8), (4, 8)]
        .into_iter()
        .map(|(vcpu, ram_gib)| ComputerOffering {
            id: format!("linux-{vcpu}cpu-{ram_gib}gib"),
            os: OperatingSystem::Linux,
            vcpu,
            ram_mib: ram_gib * 1024,
            min_disk_gib: 1,
            max_disk_gib: 512,
        })
        .collect()
}

fn failure(
    reason: &str,
    message: &str,
    action: &str,
    operation: &str,
    exit_code: Option<i32>,
) -> anyhow::Error {
    let mut context = std::collections::BTreeMap::from([("operation".into(), operation.into())]);
    if let Some(code) = exit_code {
        context.insert("exit_code".into(), code.to_string());
    }
    ProviderFailure {
        error: ProviderError {
            code: ErrorCode::UpstreamUnavailable,
            retryable: false,
            message: message.into(),
        },
        diagnostics: ProviderDiagnostics {
            reason: reason.into(),
            action: Some(action.into()),
            upstream_status: None,
            retry_after_ms: None,
            context,
        },
    }
    .into()
}
fn diagnose(error: anyhow::Error, operation: &str) -> anyhow::Error {
    if error.is::<ProviderFailure>() {
        return error;
    }
    let (reason, message, action) = if let Some(io) = error.downcast_ref::<std::io::Error>() {
        match io.kind() {
            std::io::ErrorKind::NotFound => (
                "prerequisite_missing",
                "Apple Container prerequisite was not found",
                "Check that Apple Container is installed and that the Dockerfile, image, or session still exists.",
            ),
            std::io::ErrorKind::PermissionDenied => (
                "permission_denied",
                "Apple Container host access was denied",
                "Check permissions for the provider user, container service, and build context.",
            ),
            _ => (
                "host_io_failed",
                "Apple Container host operation failed",
                "Inspect service health and sandbox state before retrying.",
            ),
        }
    } else if error.is::<serde_json::Error>() {
        (
            "invalid_response",
            "Apple Container returned an invalid response",
            "Check the installed container CLI version and service health.",
        )
    } else {
        (
            "invalid_state_or_request",
            "Apple Container request or sandbox state is invalid",
            "Check the template, canonical session identity, pinned image and network, and execution limits.",
        )
    };
    failure(reason, message, action, operation, None)
}

trait DiagnosticFuture<T>: std::future::Future<Output = Result<T>> + Send + Sized {
    fn diagnosed<'a>(self, operation: &'static str) -> BoxFuture<'a, T>
    where
        Self: 'a,
        T: Send + 'a,
    {
        Box::pin(async move { self.await.map_err(|error| diagnose(error, operation)) })
    }
}
impl<T, F: std::future::Future<Output = Result<T>> + Send> DiagnosticFuture<T> for F {}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

const CLI: &str = "container";

async fn capture_limited(
    mut input: impl AsyncRead + Unpin,
    limit: usize,
) -> Result<(String, bool)> {
    let mut output = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        let count = input.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let keep = count.min(limit.saturating_sub(output.len()));
        output.extend_from_slice(&chunk[..keep]);
        truncated |= keep < count;
    }
    Ok((String::from_utf8_lossy(&output).to_string(), truncated))
}

/// A `SandboxBackend` that runs sandboxes as local containers via the
/// Apple Container `container` CLI.
#[derive(Debug, Default, Clone)]
pub struct AppleContainerProvider;

impl AppleContainerProvider {
    pub fn new() -> Self {
        Self
    }

    /// Ensure the container system service is running.
    async fn ensure_system_running() -> Result<()> {
        match run(&["system", "status"]).await {
            Ok(_) => Ok(()),
            Err(_) => run(&["system", "start"]).await.map(|_| ()),
        }
    }
}

/// Run `container <args>` and return trimmed stdout, erroring on non-zero
/// exit with a sanitized diagnostic.
async fn run(args: &[&str]) -> Result<String> {
    run_cli(CLI, args).await
}

async fn run_cli(cli: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(cli)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("failed to run `{CLI}` — is Apple Container installed?"))?;

    if !output.status.success() {
        let operation = args
            .first()
            .copied()
            .filter(|op| {
                matches!(
                    *op,
                    "system"
                        | "list"
                        | "inspect"
                        | "stop"
                        | "delete"
                        | "image"
                        | "run"
                        | "build"
                        | "exec"
                )
            })
            .unwrap_or("runtime");
        return Err(failure(
            "cli_failed",
            "Apple Container CLI operation failed",
            "Inspect container system status and the selected image or sandbox. Check completion before retrying.",
            operation,
            output.status.code(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Container identity from a list or inspect record. Apple Container 0.10
/// moved it from the record root to `configuration.id`.
fn record_id(record: &serde_json::Value) -> Option<&str> {
    record["id"]
        .as_str()
        .or_else(|| record["configuration"]["id"].as_str())
}

/// Runtime state from a list or inspect record. Apple Container 0.10
/// flattened `status.state` into a `status` string.
fn record_state(record: &serde_json::Value) -> Option<&str> {
    record["status"]
        .as_str()
        .or_else(|| record["status"]["state"].as_str())
}

fn listed_state(body: &str, id: &str) -> Result<SandboxState> {
    let records: serde_json::Value = serde_json::from_str(body)?;
    let records = records
        .as_array()
        .context("invalid container list response")?;
    let mut state = None;
    for record in records {
        let record_id = record_id(record).context("missing container identity")?;
        if record_id == id {
            anyhow::ensure!(state.is_none(), "duplicate container identity");
            state = Some(match record_state(record) {
                Some("running") => SandboxState::Running,
                Some("stopped") => SandboxState::Stopped,
                _ => bail!("container runtime state is unknown or transitioning"),
            });
        }
    }
    Ok(state.unwrap_or(SandboxState::Missing))
}

async fn runtime_state(cli: &str, id: &str) -> Result<SandboxState> {
    // Absence is established by a successful full inventory, never by matching
    // an error string from inspect (which can also fail during an outage).
    run_cli(cli, &["system", "status"]).await?;
    listed_state(
        &run_cli(cli, &["list", "--all", "--format", "json"]).await?,
        id,
    )
}

async fn remove_container(cli: &str, id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty() && !id.starts_with('-'),
        "invalid container identity"
    );
    if runtime_state(cli, id).await? == SandboxState::Missing {
        return Ok(());
    }
    let _ = run_cli(cli, &["stop", id]).await;
    let deleted = run_cli(cli, &["delete", "--force", id]).await;
    // Another remover or a lost response may have already completed deletion.
    if runtime_state(cli, id).await? == SandboxState::Missing {
        return Ok(());
    }
    deleted?;
    bail!("container still exists after removal")
}

/// Single-quote a string for safe inclusion in a `sh -c` command line.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run a shell pipeline, erroring on non-zero exit.
async fn run_sh(script: &str) -> Result<()> {
    let status = Command::new("sh")
        .args(["-c", script])
        .stdout(Stdio::null())
        .status()
        .await
        .context("failed to spawn `sh`")?;
    if !status.success() {
        return Err(failure(
            "pipeline_failed",
            "Apple Container transfer failed",
            "Check host file-transfer prerequisites; inspect completion before retrying.",
            "transfer",
            status.code(),
        ));
    }
    Ok(())
}

async fn inspect_isolated(
    id: &str,
    image: &str,
    identity: Option<&str>,
    network: &str,
) -> anyhow::Result<Option<String>> {
    let body = run(&["inspect", id]).await?;
    let records: serde_json::Value = serde_json::from_str(&body)?;
    isolated_identity(&records[0], image, identity, network)
}

/// Verify that an inspected container is running, isolated, and still uses
/// the pinned image, returning its image identity.
fn isolated_identity(
    record: &serde_json::Value,
    image: &str,
    identity: Option<&str>,
    network: &str,
) -> anyhow::Result<Option<String>> {
    let c = &record["configuration"];
    anyhow::ensure!(
        record_state(record) == Some("running")
            && c["mounts"].as_array().is_some_and(Vec::is_empty)
            && matches_network(&c["networks"], network)
            && c["image"]["reference"]
                .as_str()
                .is_some_and(|r| r.ends_with(image)),
        "sandbox state/isolation/image changed"
    );
    let digest = c["image"]["descriptor"]["digest"].as_str();
    anyhow::ensure!(
        identity.is_none() || identity == digest,
        "sandbox image identity changed"
    );
    Ok(digest.map(str::to_owned))
}

fn matches_network(value: &serde_json::Value, network: &str) -> bool {
    value.as_array().is_some_and(|networks| {
        if network == "none" {
            networks.is_empty()
        } else {
            networks.len() == 1 && networks[0]["network"] == network
        }
    })
}

fn validate_network(network: &str) -> Result<()> {
    anyhow::ensure!(
        !network.is_empty()
            && network.len() <= 128
            && network
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && !network.starts_with('-'),
        "invalid Apple Container network name"
    );
    Ok(())
}

async fn create_image(spec: &str, vcpu: u32, ram_mib: u32) -> Result<ProviderSandbox> {
    let cpus = vcpu.to_string();
    let memory = format!("{ram_mib}M");
    let (image, session) = spec
        .rsplit_once('|')
        .context("image template requires session identity")?;
    let session = Uuid::parse_str(session).context("invalid session identity")?;
    anyhow::ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
        "invalid image"
    );
    AppleContainerProvider::ensure_system_running().await?;
    let name = format!("magicmtn-session-{session}");
    let network =
        std::env::var("MAGICMTN_APPLE_CONTAINER_NETWORK").unwrap_or_else(|_| "default".into());
    validate_network(&network)?;
    let mut args = vec![
        "run",
        "--detach",
        "--name",
        &name,
        "--network",
        &network,
        "--cpus",
        &cpus,
        "--memory",
        &memory,
        "--ulimit",
        "nproc=64:64",
        image,
        "/bin/sh",
        "-c",
        "while true; do sleep 3600; done",
    ];
    if network == "none" {
        args.insert(6, "--no-dns");
    }
    run(&args).await?;
    let identity = inspect_isolated(&name, image, None, &network).await?;
    Ok(ProviderSandbox {
        provider_id: name,
        status: Some("running".into()),
        create_time_ms: Some(now_ms()),
        metadata: Some(
            json!({"provider":"apple-container","image":image,"image_identity":identity,"isolated":true,"network":network}),
        ),
    })
}

impl SandboxBackend for AppleContainerProvider {
    fn prepare_image<'a>(
        &'a self,
        images: &'a std::collections::BTreeMap<String, magicmtn_sdk::image_registry::Image>,
    ) -> BoxFuture<'a, magicmtn_sdk::image_registry::PreparedImage> {
        async move {
                let platform = magicmtn_sdk::image_registry::local_platform()?;
                let image = images.get(platform).ok_or_else(|| {
                    failure(
                        "image_platform_missing",
                        "Image does not support this computer's platform",
                        "Select an image with a manifest for this host platform.",
                        "prepare_image",
                        None,
                    )
                })?;
                let reference = image.reference();
                anyhow::ensure!(
                    image
                        .digest
                        .strip_prefix("sha256:")
                        .is_some_and(|hash| hash.len() == 64
                            && hash.bytes().all(|byte| byte.is_ascii_hexdigit())),
                    "invalid image digest"
                );
                Self::ensure_system_running().await?;
                run(&["image", "pull", "--platform", platform, &reference]).await?;
                run(&["run","--rm","--network","none","--entrypoint","/bin/sh",&reference,"-c",
                "test -x /usr/local/bin/magicmtn-sandbox-agent && test -w /workspace && python3 -c 'import os;assert os.getuid()==10001 and os.getgid()==10001' && pi --version >/dev/null"]).await.context("image must include the MagicMtn sandbox runtime, Pi, and a writable /workspace for sandbox user 10001")?;
                Ok(magicmtn_sdk::image_registry::PreparedImage {
                    image: image.clone(),
                    platform: platform.into(),
                    artifact: reference,
                    configuration: Default::default(),
                })
            }.diagnosed("prepare_image")
    }
    fn status<'a>(&'a self, sandbox: &'a ProviderSandbox) -> BoxFuture<'a, SandboxState> {
        async move { runtime_state(CLI, &sandbox.provider_id).await }.diagnosed("status")
    }
    fn create_computer<'a>(
        &'a self,
        template: &'a str,
        _ttl_seconds: u32,
        allocation: &'a magicmtn_sdk::computer::ComputerAllocation,
        egress: &'a magicmtn_sdk::computer::EgressPolicy,
    ) -> BoxFuture<'a, ProviderSandbox> {
        if !matches!(egress, magicmtn_sdk::computer::EgressPolicy::Unrestricted) {
            return Box::pin(async {
                anyhow::bail!("this provider cannot enforce restricted egress")
            });
        }
        async move {
            let shape = computer_offerings()
                .into_iter()
                .find(|o| o.supports(allocation))
                .context("unsupported Apple Container computer allocation")?;
            let spec = template
                .strip_prefix("image:")
                .context("computer offerings require a prepared image")?;
            let mut sandbox = create_image(spec, shape.vcpu, shape.ram_mib).await?;
            sandbox.metadata.as_mut().unwrap()["computer_allocation"] = json!(allocation);
            Ok(sandbox)
        }
        .diagnosed("create")
    }
    fn create<'a>(
        &'a self,
        template: &'a str,
        egress: &'a magicmtn_sdk::computer::EgressPolicy,
    ) -> BoxFuture<'a, ProviderSandbox> {
        if !matches!(egress, magicmtn_sdk::computer::EgressPolicy::Unrestricted) {
            return Box::pin(async {
                anyhow::bail!("this provider cannot enforce restricted egress")
            });
        }
        async move {
            if let Some(spec) = template.strip_prefix("image:") {
                return create_image(spec, 1, 512).await;
            }
            let dockerfile = Path::new(template);
            if !dockerfile.is_file() {
                return Err(failure(
                    "template_not_found",
                    "Apple Container Dockerfile was not found",
                    "Supply an existing Dockerfile path or prepared image template.",
                    "create",
                    None,
                ));
            }
            let context = dockerfile
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let dockerfile = dockerfile
                .canonicalize()
                .with_context(|| format!("failed to resolve Dockerfile path: {template}"))?;

            Self::ensure_system_running().await?;

            let short_id = Uuid::new_v4().simple().to_string();
            let short_id = &short_id[..12];
            let image = format!("magicmtn-{short_id}");
            let name = format!("magicmtn-{short_id}");

            run(&[
                "build",
                "--tag",
                &image,
                "--file",
                &dockerfile.to_string_lossy(),
                &context.to_string_lossy(),
            ])
            .await
            .context("image build failed")?;

            run(&["run", "--detach", "--name", &name, &image])
                .await
                .context("container run failed")?;

            Ok(ProviderSandbox {
                provider_id: name.clone(),
                status: Some("running".to_string()),
                create_time_ms: Some(now_ms()),
                metadata: Some(json!({
                    "provider": "apple-container",
                    "image": image,
                })),
            })
        }
        .diagnosed("create")
    }

    fn ssh<'a>(&'a self, sandbox: &'a ProviderSandbox) -> BoxFuture<'a, ()> {
        async move {
            anyhow::ensure!(
                !sandbox.provider_id.is_empty() && !sandbox.provider_id.starts_with('-'),
                "invalid container identity"
            );
            if let Some(metadata) = &sandbox.metadata
                && (metadata["isolated"] == true
                    || sandbox.provider_id.starts_with("magicmtn-session-"))
            {
                inspect_isolated(
                    &sandbox.provider_id,
                    metadata["image"]
                        .as_str()
                        .context("sandbox image missing")?,
                    metadata["image_identity"].as_str(),
                    metadata["network"].as_str().unwrap_or("none"),
                )
                .await?;
            }
            // Apple Container has no SSH daemon; approximate with an
            // interactive shell via `container exec`.
            // The provider's standard I/O carries the plugin protocol, so
            // attach the interactive session to the controlling terminal.
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .context("interactive sandbox session requires a terminal")?;
            let tty_out = tty.try_clone()?;
            let tty_err = tty.try_clone()?;
            let status = Command::new(CLI)
                .args([
                    "exec",
                    "--interactive",
                    "--tty",
                    &sandbox.provider_id,
                    "/bin/sh",
                    "-l",
                ])
                .stdin(Stdio::from(tty))
                .stdout(Stdio::from(tty_out))
                .stderr(Stdio::from(tty_err))
                .status()
                .await
                .context("failed to spawn `container exec`")?;
            if !status.success() {
                bail!("interactive session exited with {status}");
            }
            Ok(())
        }
        .diagnosed("ssh")
    }

    fn terminate<'a>(&'a self, sandbox: &'a ProviderSandbox) -> BoxFuture<'a, ()> {
        async move { remove_container(CLI, &sandbox.provider_id).await }.diagnosed("terminate")
    }

    fn scp<'a>(
        &'a self,
        sandbox: &'a ProviderSandbox,
        local: &'a Path,
        remote: &'a Path,
        direction: ScpDirection,
    ) -> BoxFuture<'a, ()> {
        async move {
            let id = shell_quote(&sandbox.provider_id);
            let local = shell_quote(&local.to_string_lossy());
            let remote = shell_quote(&remote.to_string_lossy());
            let script = match direction {
                ScpDirection::ToSandbox => {
                    format!("tar -cf - -C {local} . | {CLI} exec -i {id} tar -xf - -C {remote}")
                }
                ScpDirection::FromSandbox => {
                    format!("{CLI} exec -i {id} tar -cf - -C {remote} . | tar -xf - -C {local}")
                }
            };
            run_sh(&script).await
        }
        .diagnosed("scp")
    }

    fn exec<'a>(
        &'a self,
        sandbox: &'a ProviderSandbox,
        command: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, String> {
        async move {
            if command.is_empty() {
                return Err(anyhow!("command must not be empty"));
            }
            let mut full = vec!["exec", sandbox.provider_id.as_str(), command];
            full.extend(args.iter().map(String::as_str));
            run(&full).await
        }
        .diagnosed("exec")
    }

    fn exec_bounded<'a>(
        &'a self,
        sandbox: &'a ProviderSandbox,
        command: &'a str,
        args: &'a [String],
        timeout_ms: u64,
        max_output_bytes: usize,
    ) -> BoxFuture<'a, ExecResult> {
        async move {
            anyhow::ensure!(
                (1..=30_000).contains(&timeout_ms) && (1..=16_384).contains(&max_output_bytes),
                "invalid exec limits"
            );
            anyhow::ensure!(
                !command.is_empty() && !command.contains('\0') && !command.starts_with('-'),
                "invalid program"
            );
            if let Some(metadata) = &sandbox.metadata
                && (metadata["isolated"] == true
                    || sandbox.provider_id.starts_with("magicmtn-session-"))
            {
                let image = metadata["image"]
                    .as_str()
                    .context("sandbox image missing")?;
                inspect_isolated(
                    &sandbox.provider_id,
                    image,
                    metadata["image_identity"].as_str(),
                    metadata["network"].as_str().unwrap_or("none"),
                )
                .await?;
            }
            let start = Instant::now();
            let mut child = Command::new(CLI)
                .arg("exec")
                .arg(&sandbox.provider_id)
                .arg(command)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let stdout = child.stdout.take().context("stdout unavailable")?;
            let stderr = child.stderr.take().context("stderr unavailable")?;
            let output = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
                let (out, err, status) = tokio::join!(
                    capture_limited(stdout, max_output_bytes),
                    capture_limited(stderr, max_output_bytes),
                    child.wait()
                );
                Ok::<_, anyhow::Error>((out?, err?, status?))
            })
            .await;
            match output {
                Ok(result) => {
                    let ((stdout, a), (stderr, b), status) = result?;
                    Ok(ExecResult {
                        stdout,
                        stderr,
                        exit_code: status.code(),
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        timed_out: false,
                        truncated: a || b,
                    })
                }
                Err(_) => {
                    let _ = child.kill().await;
                    Ok(ExecResult {
                        stdout: String::new(),
                        stderr: "command timed out".into(),
                        exit_code: None,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        timed_out: true,
                        truncated: false,
                    })
                }
            }
        }
        .diagnosed("exec_bounded")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn computer_selection_validates_before_invoking_the_runtime() {
        use magicmtn_sdk::computer::ComputerAllocation;
        let provider = AppleContainerProvider::new();
        for allocation in [
            ComputerAllocation {
                offering_id: "linux-1cpu-1gib".into(),
                disk_gib: 513,
            },
            ComputerAllocation {
                offering_id: "unknown".into(),
                disk_gib: 512,
            },
        ] {
            let error = provider
                .create_computer(
                    "image:test",
                    60,
                    &allocation,
                    &magicmtn_sdk::computer::EgressPolicy::Unrestricted,
                )
                .await
                .unwrap_err();
            let failure = error.downcast_ref::<ProviderFailure>().unwrap();
            assert_eq!(failure.diagnostics.reason, "invalid_state_or_request");
            assert_eq!(failure.diagnostics.context["operation"], "create");
        }
        let allocation = ComputerAllocation {
            offering_id: "linux-1cpu-1gib".into(),
            disk_gib: 10,
        };
        let error = provider
            .create_computer(
                "/tmp/Dockerfile",
                60,
                &allocation,
                &magicmtn_sdk::computer::EgressPolicy::Unrestricted,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<ProviderFailure>()
                .unwrap()
                .diagnostics
                .reason,
            "invalid_state_or_request"
        );
    }
    #[test]
    fn network_policy_is_explicit_and_pinned() {
        assert!(matches_network(&json!([]), "none"));
        assert!(matches_network(&json!([{"network":"default"}]), "default"));
        assert!(!matches_network(&json!([{"network":"default"}]), "none"));
        assert!(!matches_network(&json!([]), "default"));
        assert!(!matches_network(&json!([{"network":"other"}]), "default"));
        for invalid in ["", "--host", "default,mac=foo", "default\n"] {
            assert!(validate_network(invalid).is_err());
        }
    }
    #[test]
    fn inventory_observations_require_a_valid_full_response() {
        assert_eq!(listed_state("[]", "test").unwrap(), SandboxState::Missing);
        assert_eq!(
            listed_state(r#"[{"id":"test","status":{"state":"running"}}]"#, "test").unwrap(),
            SandboxState::Running
        );
        assert_eq!(
            listed_state(r#"[{"id":"test","status":{"state":"stopped"}}]"#, "test").unwrap(),
            SandboxState::Stopped
        );
        for body in [
            "{}",
            "garbage",
            "[{}]",
            r#"[{"id":"test","status":{"state":"starting"}}]"#,
            r#"[{"id":"test","status":{"state":"running"}},{"id":"test","status":{"state":"stopped"}}]"#,
            r#"[{"configuration":{"id":"test"},"status":"starting"}]"#,
        ] {
            assert!(listed_state(body, "test").is_err(), "{body}");
        }
    }

    #[test]
    fn inventory_accepts_flat_status_and_configuration_identity() {
        assert_eq!(
            listed_state(
                r#"[{"configuration":{"id":"test"},"status":"running"}]"#,
                "test"
            )
            .unwrap(),
            SandboxState::Running
        );
        assert_eq!(
            listed_state(
                r#"[{"configuration":{"id":"test"},"status":"stopped"}]"#,
                "test"
            )
            .unwrap(),
            SandboxState::Stopped
        );
        assert_eq!(
            listed_state(
                r#"[{"configuration":{"id":"other"},"status":"running"}]"#,
                "test"
            )
            .unwrap(),
            SandboxState::Missing
        );
    }

    #[test]
    fn isolation_check_accepts_both_status_shapes() {
        let record = |status: serde_json::Value| {
            json!({
                "status": status,
                "configuration": {
                    "mounts": [],
                    "networks": [{"network": "default"}],
                    "image": {
                        "reference": "ghcr.io/example/image@sha256:abc",
                        "descriptor": {"digest": "sha256:def"}
                    }
                }
            })
        };
        for status in [json!("running"), json!({"state": "running"})] {
            assert_eq!(
                isolated_identity(
                    &record(status),
                    "image@sha256:abc",
                    Some("sha256:def"),
                    "default"
                )
                .unwrap()
                .as_deref(),
                Some("sha256:def")
            );
        }
        for status in [json!("stopped"), json!({"state": "stopped"}), json!(null)] {
            assert!(
                isolated_identity(&record(status), "image@sha256:abc", None, "default").is_err()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn removal_recovers_a_lost_response_and_outages_are_not_absence() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir =
            Directory(std::env::temp_dir().join(format!("apple-lifecycle-{}", Uuid::new_v4())));
        std::fs::create_dir(&dir.0)?;
        let cli = dir.0.join("container");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
base=$(dirname "$0")
case "$1" in
  system) exit 0 ;;
  list) cat "$base/inventory" ;;
  stop) exit 0 ;;
  delete) echo x >> "$base/deletes"; echo '[]' > "$base/inventory"; exit 1 ;;
esac
"#,
        )?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(
            dir.0.join("inventory"),
            r#"[{"id":"test","status":{"state":"running"}}]"#,
        )?;
        let cli_str = cli.to_str().unwrap();
        remove_container(cli_str, "test").await?;
        remove_container(cli_str, "test").await?;
        assert_eq!(std::fs::read_to_string(dir.0.join("deletes"))?, "x\n");
        std::fs::write(&cli, "#!/bin/sh\nexit 1\n")?;
        assert!(runtime_state(cli_str, "test").await.is_err());
        assert!(remove_container(cli_str, "test").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn bounded_capture_drains_large_output() {
        let (mut writer, reader) = tokio::io::duplex(32);
        let write = async {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&vec![b'x'; 16384]).await.unwrap();
            drop(writer);
        };
        let (_, result) = tokio::join!(write, capture_limited(reader, 64));
        let (output, truncated) = result.unwrap();
        assert_eq!(output, "x".repeat(64));
        assert!(truncated);
    }

    #[tokio::test]
    async fn preparation_rejects_missing_host_platform_without_runtime_calls() {
        let result = AppleContainerProvider::new()
            .prepare_image(&std::collections::BTreeMap::new())
            .await;
        assert!(result.unwrap_err().to_string().contains("platform"));
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    #[tokio::test]
    async fn cli_failure_keeps_exit_code_without_arguments_or_stderr() {
        let error = run_cli(
            "/bin/sh",
            &[
                "-c",
                "printf private-stderr >&2; exit 17",
                "private-argument",
            ],
        )
        .await
        .unwrap_err();
        let failure = error.downcast_ref::<ProviderFailure>().unwrap();
        failure.validate().unwrap();
        assert_eq!(failure.diagnostics.reason, "cli_failed");
        assert_eq!(failure.diagnostics.context["exit_code"], "17");
        assert!(!serde_json::to_string(failure).unwrap().contains("private"));
        assert!(!failure.error.retryable);
    }
}
