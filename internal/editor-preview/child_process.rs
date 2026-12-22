// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use std::{cell::RefCell, ffi::OsString, fmt::Write, path::PathBuf, sync::Arc};

#[cfg(feature = "preview-process")]
use std::{io::BufRead, rc::Rc};

use i_slint_live_preview::protocol::{LspToPreviewMessage, PreviewTarget, PreviewToLspMessage};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::mpsc,
    task::JoinHandle,
};

struct ChildProcessLspToPreviewInner {
    communication_handle: JoinHandle<Result<(), String>>,
    to_child_sender: mpsc::UnboundedSender<String>,
}

pub type PreviewStartedCallback = Arc<dyn Fn(u32) + Send + Sync>;

pub struct ChildProcessLspToPreview {
    inner: RefCell<Option<ChildProcessLspToPreviewInner>>,
    executable: PathBuf,
    arguments: Vec<OsString>,
    preview_to_lsp_channel: mpsc::UnboundedSender<PreviewToLspMessage>,
    on_started: Option<PreviewStartedCallback>,
}

impl ChildProcessLspToPreview {
    pub fn new(
        executable: PathBuf,
        arguments: Vec<OsString>,
        preview_to_lsp_channel: mpsc::UnboundedSender<PreviewToLspMessage>,
    ) -> Self {
        Self {
            inner: RefCell::new(None),
            executable,
            arguments,
            preview_to_lsp_channel,
            on_started: None,
        }
    }

    pub fn with_started_callback(mut self, callback: Option<PreviewStartedCallback>) -> Self {
        self.on_started = callback;
        self
    }

    fn preview_is_running(&self) -> bool {
        self.inner.borrow().as_ref().is_some_and(|inner| !inner.communication_handle.is_finished())
    }

    pub fn start_preview(&self) -> crate::Result<()> {
        if self.preview_is_running() {
            return Ok(());
        }
        self.inner.borrow_mut().take();

        let mut child = tokio::process::Command::new(&self.executable)
            .args(&self.arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;

        tracing::debug!("Preview process spawned (PID {:?})", child.id());
        let process_id = child.id().expect("Preview process has no PID");
        let mut on_started = self.on_started.clone();

        let from_child = child.stdout.take().expect("Child has no stdout");
        let mut to_child = child.stdin.take().expect("Child has no stdin");

        let channel = self.preview_to_lsp_channel.clone();

        let communication_handle = tokio::spawn(async move {
            let _exited_guard = scopeguard::guard(channel.clone(), |channel| {
                channel.send(PreviewToLspMessage::Exited).ok();
            });
            let reader = tokio::io::BufReader::new(from_child);
            let mut lines = reader.lines();
            while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
                if let Ok(message) = serde_json::from_str(&line) {
                    if let Some(on_started) = on_started.take() {
                        on_started(process_id);
                    }
                    let _ = channel.send(message);
                }
            }

            let exit_status = child.wait().await.map_err(|error| error.to_string());

            if exit_status.map(|exit_status| !exit_status.success()).unwrap_or(true) {
                let message =
                    "The Slint live preview crashed! Please open a bug on the [Slint bug tracker](https://github.com/slint-ui/slint/issues)."
                        .to_string();
                tracing::error!("{message}");

                let _ = channel.send(PreviewToLspMessage::SendShowMessage {
                    message: lsp_types::ShowMessageParams {
                        typ: lsp_types::MessageType::ERROR,
                        message,
                    },
                });
            }
            Ok(())
        });

        let (to_child_sender, mut to_child_receiver) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(mut message) = to_child_receiver.recv().await {
                message.push('\n');
                if let Err(error) = to_child.write_all(message.as_bytes()).await {
                    tracing::error!("Failed writing to preview child process: {error}");
                    break;
                }
            }
        });

        *self.inner.borrow_mut() =
            Some(ChildProcessLspToPreviewInner { communication_handle, to_child_sender });

        Ok(())
    }

    pub(crate) fn send_running(&self, message: &LspToPreviewMessage) {
        if let Some(inner) = self.inner.borrow().as_ref()
            && let Ok(message) = serde_json::to_string(message)
        {
            let _ = inner.to_child_sender.send(message);
        }
    }
}

impl Drop for ChildProcessLspToPreview {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.borrow_mut().take() {
            let message = serde_json::to_string(&LspToPreviewMessage::Quit).unwrap();
            let _ = inner.to_child_sender.send(message);
        }
    }
}

impl crate::LspToPreview for ChildProcessLspToPreview {
    fn send(&self, message: &LspToPreviewMessage) {
        if self.preview_is_running() {
            self.send_running(message);
        } else if matches!(message, LspToPreviewMessage::ShowPreview(_))
            && let Err(error) = self.start_preview()
        {
            tracing::error!("Failed starting preview: {error}");
        }
    }

    fn preview_target(&self) -> PreviewTarget {
        PreviewTarget::ChildProcess
    }
}

#[cfg(feature = "preview-process")]
pub struct RemoteControlledPreviewToLsp {}

#[cfg(feature = "preview-process")]
impl RemoteControlledPreviewToLsp {
    /// Creates a `RemoteControlledPreviewToLsp` connector.
    ///
    /// The application's lifetime is bound to stdin.
    /// The OS cleans up the reader thread when the process exits.
    ///
    /// Note: If the Slint backend has not been set yet, this will set a backend with the
    /// default Slint BackendSelector.
    pub fn new(
        message_handler: impl Fn(LspToPreviewMessage) -> crate::Result<()> + Send + 'static,
        connection_closed: impl Fn() + Send + 'static,
    ) -> Self {
        // Ensure the backend is set up before the reader thread starts. This fixes
        // bug #10274 on macOS where a race condition was causing the reader thread to already
        // process messages before the event loop was running.
        //
        // Use .ok() to ignore any errors, as the backend might already be set by the user and that's fine.
        slint_interpreter::BackendSelector::new().select().ok();

        std::thread::spawn(move || -> Result<(), String> {
            let reader = std::io::BufReader::new(std::io::stdin().lock());
            for line in reader.lines() {
                let Ok(line) = line else {
                    tracing::debug!("Preview: stdin closed, quitting");
                    connection_closed();
                    return Ok(());
                };
                if let Ok(message) = serde_json::from_str(&line) {
                    message_handler(message).map_err(|error| {
                        let error = error.to_string();
                        tracing::error!(
                            "Failed to queue message onto event loop - reader thread will exit: {error}"
                        );
                        error
                    })?;
                }
            }
            tracing::debug!("Preview: stdin EOF, quitting");
            connection_closed();
            Ok(())
        });
        Self {}
    }
}

#[cfg(feature = "preview-process")]
impl crate::PreviewToLsp for RemoteControlledPreviewToLsp {
    #[allow(clippy::print_stdout)]
    fn send(&self, message: &PreviewToLspMessage) -> crate::Result<()> {
        let message = serde_json::to_string(message).map_err(|error| error.to_string())?;
        println!("{message}");
        Ok(())
    }
}

#[cfg(feature = "preview-process")]
pub fn run() -> crate::Result<()> {
    run_with_window_setup(async |_| {})
}

#[cfg(feature = "preview-process")]
pub fn run_with_window_setup(
    prepare_window: impl AsyncFnOnce(&slint_interpreter::Window) + 'static,
) -> crate::Result<()> {
    let (to_preview, from_editor) = mpsc::unbounded_channel();
    let to_editor = Rc::new(RemoteControlledPreviewToLsp::new(
        move |message| {
            to_preview.send(message)?;
            Ok(())
        },
        || {
            slint_interpreter::quit_event_loop().ok();
        },
    )) as Rc<dyn crate::PreviewToLsp>;

    slint_interpreter::spawn_local(async_compat::Compat::new(async move {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async move {
                if let Err(error) = i_slint_live_preview::preview_sessions::run_with_channels(
                    from_editor,
                    to_editor,
                    prepare_window,
                )
                .await
                {
                    tracing::error!("Preview error: {error}");
                }
                slint_interpreter::quit_event_loop().ok();
            })
            .await;
    }))?;
    slint_interpreter::run_event_loop()?;
    Ok(())
}

#[cfg(feature = "dynamic-roots")]
#[derive(Clone)]
pub(crate) struct ResolvedCargoConfig {
    /// The filepath to cargo, or an executable name to search `$PATH` for.
    executable: PathBuf,
    /// The arguments provided to cargo.
    args: Vec<String>,
    /// Whether "--manifest-path [`Self::manifest_path`]" should be appended to args
    /// when invoking cargo.
    should_append_manifest: bool,
}

/// A configuration object for cargo invocations.
#[cfg(feature = "dynamic-roots")]
#[derive(Clone)]
pub(crate) enum CargoConfig {
    /// The actual configuration values, used to generate the cli args for cargo
    Unresolved {
        /// The filepath to cargo, defaults to searching `$PATH` for "cargo.exe" on windows,
        /// otherwise just "cargo".
        executable: Option<PathBuf>,
        /// which cargo command to use for determining the out-dir of a crate,
        /// defaults to "check".
        command: Option<String>,
        /// Extra arguments provided in addition to [`Self::BASE_ARGS`] and `--manifest-dir <path>`.
        extra_args: Vec<String>,
        /// Replace ALL arguments to `cargo <command>`.
        override_command: Option<Vec<String>>,
    },
    /// A mostly pre-resolved form of the config, used to avoid duplicate work for
    /// consecutive checks on a project root's cached crate manifest.
    Resolved(ResolvedCargoConfig),
}

/// Parse the stdout content of a cargo command. It is expected that each line is its own JSON object.
#[cfg(feature = "dynamic-roots")]
fn parse_for_outdir(manifest_path: &std::path::Path, messages: &str) -> Option<PathBuf> {
    use serde_json::Value;
    use std::path::Path;

    let mut id: Option<String> = None;
    for line in messages.lines() {
        let mut value: Value = serde_json::from_str(line)
            .map_err(|e| tracing::error!("Failed to parse JSON: {e}"))
            .ok()?;

        let Some(message) = value.as_object_mut() else {
            tracing::error!("Invalid Cargo message: Expected object, got {value:?}");
            return None;
        };

        let Some(Value::String(reason)) = message.get("reason") else {
            tracing::error!("Invalid Cargo message: Expected key 'reason' was not found or was not a string");
            return None;
        };

        match (&id, reason.as_str()) {
            (None, "compiler-artifact") => {
                let Some(Value::String(msg_manifest_path)) = message.get("manifest_path") else {
                    tracing::error!("Invalid Cargo message: Expected key 'manifest_path' was not found or was not a string");
                    return None;
                };

                let Ok(msg_manifest_path) = Path::new(msg_manifest_path.as_str()).canonicalize() else {
                    tracing::error!("Failed to canonicalize path: {msg_manifest_path}");
                    continue;
                };

                if !msg_manifest_path.eq(manifest_path) {
                    continue;
                }

                let Some(Value::String(package_id)) = message.get("package_id") else {
                    tracing::error!("Invalid Cargo message: Expected key 'package_id' was not found or was not a string");
                    return None;
                };

                tracing::debug!("identified package_id: {package_id}");

                id = Some(package_id.clone());
            },
            (Some(id), "build-script-executed") => {
                let Some(Value::String(package_id)) = message.get_mut("package_id").map(Value::take) else {
                    tracing::error!("Invalid Cargo message: Expected key 'package_id' was not found or was not a string");
                    return None;
                };

                if !package_id.eq(id) {
                    continue;
                }

                let Some(Value::String(out_dir)) = message.get_mut("out_dir").map(Value::take) else {
                    tracing::error!("Invalid Cargo message: Expected key 'out_dir' was not found or was not a string");
                    return None;
                };

                let Ok(out_dir) = Path::new(&out_dir).canonicalize() else {
                    tracing::error!("Failed to canonicalize path: {out_dir}");
                    return None;
                };

                return Some(out_dir);
            }
            _ => continue,
        }
    }

    tracing::debug!("Failed to identify build script out-dir. Does the crate have a build script?");
    None
}

/// Parse the stdout content of a cargo command. It is expected that each line is its own JSON object.
#[cfg(feature = "dynamic-roots")]
async fn parse_for_outdir_async(
    manifest_path: &std::path::Path,
    mut lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
) -> Option<PathBuf> {
    use serde_json::Value;
    use std::path::Path;

    let mut id: Option<String> = None;
    let mut state: Option<Option<PathBuf>> = None;

    while let Some(line) = lines.next_line().await
        .map_err(|err| tracing::error!("Failed to read cargo's stdout: {err}"))
        .ok()? {

        let None = &state else {
            continue;
        };

        let mut value: Value = match serde_json::from_str(&line) {
            Ok(inner) => inner,
            Err(e) => {
                tracing::error!("Failed to parse JSON: {e}");
                state = Some(None);
                continue;
            }
        };

        let Some(message) = value.as_object_mut() else {
            tracing::error!("Invalid JSON: Expected object, got {value:?}");
            state = Some(None);
            continue;
        };

        let Some(Value::String(reason)) = message.get("reason") else {
            tracing::error!("Invalid JSON: Expected key 'reason' was not found or was not a string");
            state = Some(None);
            continue;
        };

        match (&id, reason.as_str()) {
            (None, "compiler-artifact") => {
                let Some(Value::String(msg_manifest_path)) = message.get("manifest_path") else {
                    tracing::error!("Invalid JSON: Expected key 'manifest_path' was not found or was not a string");
                    state = Some(None);
                    continue;
                };

                let Ok(msg_manifest_path) = Path::new(msg_manifest_path.as_str()).canonicalize() else {
                    tracing::error!("Failed to canonicalize path: {msg_manifest_path}");
                    continue;
                };

                if !msg_manifest_path.eq(manifest_path) {
                    continue;
                }

                let Some(Value::String(package_id)) = message.get("package_id") else {
                    tracing::error!("Invalid JSON: Expected key 'package_id' was not found or was not a string");
                    state = Some(None);
                    continue;
                };

                id = Some(package_id.clone());
            },
            (Some(id), "build-script-executed") => {
                let Some(Value::String(package_id)) = message.get_mut("package_id").map(Value::take) else {
                    tracing::error!("Invalid JSON: Expected key 'package_id' was not found or was not a string");
                    state = Some(None);
                    continue;
                };

                if !package_id.eq(id) {
                    continue;
                }

                let Some(Value::String(out_dir)) = message.get_mut("out_dir").map(Value::take) else {
                    tracing::error!("Invalid JSON: Expected key 'out_dir' was not found or was not a string");
                    state = Some(None);
                    continue;
                };

                let Ok(out_dir) = Path::new(&out_dir).canonicalize() else {
                    tracing::error!("Failed to canonicalize path: {out_dir}");
                    state = Some(None);
                    continue;
                };

                state = Some(Some(out_dir));
            }
            _ => continue,
        }
    }

    match state {
        Some(inner) => inner,
        None => {
            tracing::debug!("Failed to identify build script out-dir. Does the crate have a build script?");
            None
        }
    }
}

#[cfg(feature = "dynamic-roots")]
impl ResolvedCargoConfig {
    fn execute(&self, manifest_path: &std::path::Path) -> crate::Result<std::process::Output> {
        let mut command = std::process::Command::new(&self.executable);
        command.args(&self.args);

        if self.should_append_manifest {
            command
                .arg("--manifest-path")
                .arg(manifest_path);
        }

        command
            .output()
            .map_err(Into::into)
    }

    fn execute_async(
        &self,
        manifest_path: &std::path::Path,
    ) -> crate::Result<(tokio::process::Child, tokio::process::ChildStdout, tokio::process::ChildStderr)> {
        let mut command = tokio::process::Command::new(&self.executable);
        command.args(&self.args);

        if self.should_append_manifest {
            command
                .arg("--manifest-path")
                .arg(manifest_path);
        }

        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map(|mut child| {
                let stdout = child.stdout.take().unwrap();
                let stderr = child.stderr.take().unwrap();
                (child, stdout, stderr)
            })
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "testing"))]
    fn report_error(&self, manifest_path: &std::path::Path, msg: &str) {
        let mut args = self.args.join(" ");

        if self.should_append_manifest {
            args.push_str(" --manifest-path \"");
            args.push_str(manifest_path.to_str().unwrap());
            args.push('"');
        }

        tracing::error!(
            "Cargo invocation (`{} {}`) failed: \n{msg}",
            self.executable.display(),
            args,
        );
    }

    #[cfg(not(any(test, feature = "testing")))]
    fn report_error(&self, manifest_path: &std::path::Path, msg: &str) {
        tracing::error!("Cargo invocation failed:\n{msg}");
    }
}

#[cfg(feature = "dynamic-roots")]
impl CargoConfig {
    pub(crate) const CARGO_MANIFEST_NAME: &str = "Cargo.toml";
    const BASE_ARGS: &[&str] = &["--quiet", "--message-format=json", "--offline"];

    #[must_use]
    fn resolved(&mut self) -> &ResolvedCargoConfig {
        use std::path::Path;

        match self {
            Self::Unresolved { executable, command, extra_args, override_command } => {
                let cargo = executable.as_deref().unwrap_or(Path::new("cargo")).to_path_buf();
                let command = std::iter::once(command.as_deref().unwrap_or("check").to_owned());
                let (should_append_manifest, args): (bool, Vec<String>) = match override_command {
                    Some(base_args) => (false, command.chain(base_args.iter().cloned()).collect()),
                    None => (
                        true,
                        command
                            .chain(Self::BASE_ARGS.iter().map(|&s| s.to_string()))
                            // .chain(["--manifest-path".to_owned(), manifest_path.clone()].into_iter())
                            .chain(extra_args.iter().cloned())
                            .collect()
                    )
                };
        
                *self = Self::Resolved(ResolvedCargoConfig{
                    executable: cargo,
                    args,
                    should_append_manifest,
                });

                self.resolved()
            },
            Self::Resolved(inner) => inner,
        }
    }

    /// Invoke a cargo command, formatted as JSON, and parse it to determine the $OUT_DIR of
    /// a project root's crate's build script.
    /// 
    /// # Note
    /// The provided `manifest_path` is expected to already be canonicalized. This function
    /// will always return `None` when it is not.
    #[allow(unused)]
    pub(crate) fn query_for_outdir(&mut self, manifest_path: impl AsRef<std::path::Path>) -> Option<PathBuf> {
        let manifest_path = manifest_path.as_ref();

        tracing::debug!("invoking cargo on a manifest located at \"{}\"", manifest_path.display());

        let resolved = self.resolved();

        let output = resolved.execute(manifest_path).ok()?;
        if !output.status.success() {
            resolved.report_error(manifest_path, &String::from_utf8_lossy(&output.stderr));
            return None;
        }

        parse_for_outdir(manifest_path, &String::from_utf8_lossy(&output.stdout))
    }

    /// Invoke a cargo command, formatted as JSON, and parse it to determine the $OUT_DIR of
    /// a project root's crate's build script.
    /// 
    /// # Note
    /// The provided `manifest_path` is expected to already be canonicalized. This function
    /// will always return `None` when it is not.
    #[allow(unused)]
    pub(crate) async fn query_for_outdir_async(&mut self, manifest_path: impl AsRef<std::path::Path>) -> Option<PathBuf> {
        use tokio::io::{AsyncReadExt as _, BufReader};

        let manifest_path = manifest_path.as_ref();

        tracing::debug!("invoking cargo on a manifest located at \"{}\"", manifest_path.display());
        
        let resolved = self.resolved();

        let (mut subprocess, mut stdout, mut stderr) = resolved.execute_async(manifest_path)
            .map_err(|err| resolved.report_error(manifest_path, &err.to_string()))
            .ok()?;

        let stderr_task = tokio::spawn(async move {
            let mut stderr = BufReader::new(stderr);
            let mut errs = String::new();
            stderr.read_to_string(&mut errs).await?;
            Ok::<_, std::io::Error>(errs)
        });

        let lines = BufReader::new(stdout).lines();
        let result = parse_for_outdir_async(manifest_path, lines).await;

        let status = subprocess.wait().await
            .map_err(|err| resolved.report_error(manifest_path, &err.to_string()))
            .ok()?;

        if !status.success() {
            let task_result = match stderr_task.await {
                Ok(Ok(inner)) => inner,
                Ok(Err(err)) => {
                    tracing::error!("failed to read cargo invocation's stderr: {err}");
                    return None;
                },
                Err(err) => {
                    tracing::error!("task to drain cargo invocation's stdout failed: {err}");
                    return None;
                },
            };

            resolved.report_error(manifest_path, &task_result);
            None
        } else {
            result
        }
    }
}

#[cfg(feature = "dynamic-roots")]
impl std::default::Default for CargoConfig {
    fn default() -> Self {
        Self::Unresolved {
            executable: Default::default(),
            command: Default::default(),
            extra_args: Default::default(),
            override_command: Default::default(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::LspToPreview;
    use std::io::{BufRead, Write};

    pub(crate) fn fixture_config(name: &str) -> (PathBuf, Vec<OsString>) {
        (
            std::env::current_exe().unwrap(),
            vec![
                "--exact".into(),
                format!("child_process::tests::{name}").into(),
                "--ignored".into(),
                "--nocapture".into(),
                "--skip".into(),
                "preview-transport-child-fixture".into(),
            ],
        )
    }

    pub(crate) fn component() -> i_slint_live_preview::protocol::PreviewComponent {
        i_slint_live_preview::protocol::PreviewComponent {
            url: lsp_types::Url::parse("file:///fixture.slint").unwrap(),
            component: Some("Fixture".into()),
        }
    }

    fn fixture_started() -> bool {
        if !std::env::args().any(|argument| argument == "preview-transport-child-fixture") {
            return false;
        }
        println!();
        println!(
            "{}",
            serde_json::to_string(&PreviewToLspMessage::DebugMessage {
                location: None,
                message: std::process::id().to_string(),
            })
            .unwrap()
        );
        println!(
            "{}",
            serde_json::to_string(&PreviewToLspMessage::RequestState {
                files: Vec::new(),
                settings: Vec::new(),
            })
            .unwrap()
        );
        std::io::stdout().flush().unwrap();
        true
    }

    #[cfg(feature = "dynamic-roots")]
    #[inline(always)]
    fn crate_meta() -> (PathBuf, String) {
        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_PATH"))
            .canonicalize()
            .unwrap();
        let package_name = env!("CARGO_PKG_NAME").to_owned();

        (manifest_path, package_name)
    }

    #[test]
    #[ignore]
    fn echo_child() {
        if !fixture_started() {
            return;
        }
        for line in std::io::stdin().lock().lines() {
            let line = line.unwrap();
            if matches!(serde_json::from_str(&line), Ok(LspToPreviewMessage::Quit)) {
                std::process::exit(0);
            }
            println!(
                "{}",
                serde_json::to_string(&PreviewToLspMessage::DebugMessage {
                    location: None,
                    message: line,
                })
                .unwrap()
            );
            std::io::stdout().flush().unwrap();
        }
    }

    #[test]
    #[ignore]
    fn crashing_child() {
        if !fixture_started() {
            return;
        }
        std::process::exit(23);
    }

    pub(crate) async fn receive(
        receiver: &mut mpsc::UnboundedReceiver<PreviewToLspMessage>,
    ) -> PreviewToLspMessage {
        tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn started(
        receiver: &mut mpsc::UnboundedReceiver<PreviewToLspMessage>,
    ) -> u32 {
        let PreviewToLspMessage::DebugMessage { message, .. } = receive(receiver).await else {
            panic!("Expected process ID");
        };
        let process_id = message.parse().unwrap();
        assert!(matches!(receive(receiver).await, PreviewToLspMessage::RequestState { .. }));
        process_id
    }

    pub(crate) fn assert_reaped(process_id: u32) {
        #[cfg(target_os = "linux")]
        assert!(!std::path::Path::new(&format!("/proc/{process_id}")).exists());
        #[cfg(not(target_os = "linux"))]
        let _ = process_id;
    }

    #[tokio::test]
    async fn started_notification_does_not_gate_protocol_messages() {
        let (executable, arguments) = fixture_config("echo_child");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let (ui_sender, mut ui_queue) = mpsc::unbounded_channel();
        let transport = ChildProcessLspToPreview::new(executable, arguments, sender)
            .with_started_callback(Some(Arc::new(move |process_id| {
                ui_sender.send(process_id).unwrap();
            })));
        transport.start_preview().unwrap();
        let process_id = started(&mut receiver).await;
        transport.send_running(&LspToPreviewMessage::ShowPreview(component()));
        assert!(matches!(receive(&mut receiver).await, PreviewToLspMessage::DebugMessage { .. }));
        assert_eq!(ui_queue.try_recv().unwrap(), process_id);
        assert!(ui_queue.try_recv().is_err());
        transport.send_running(&LspToPreviewMessage::Quit);
        assert!(matches!(receive(&mut receiver).await, PreviewToLspMessage::Exited));
        assert_reaped(process_id);
    }

    #[tokio::test]
    async fn explicit_start_forwards_without_automatic_restart() {
        let (executable, arguments) = fixture_config("echo_child");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let transport = ChildProcessLspToPreview::new(executable, arguments, sender);
        assert!(receiver.try_recv().is_err());
        transport.start_preview().unwrap();
        let process_id = started(&mut receiver).await;
        transport.start_preview().unwrap();
        transport.send_running(&LspToPreviewMessage::ShowPreview(component()));
        let PreviewToLspMessage::DebugMessage { message, .. } = receive(&mut receiver).await else {
            panic!("Expected forwarded preview request");
        };
        assert!(
            matches!(serde_json::from_str(&message), Ok(LspToPreviewMessage::ShowPreview(current)) if current == component())
        );
        transport.send(&LspToPreviewMessage::Quit);
        assert!(matches!(receive(&mut receiver).await, PreviewToLspMessage::Exited));
        assert_reaped(process_id);
        transport.send_running(&LspToPreviewMessage::ShowPreview(component()));
        assert!(receiver.try_recv().is_err());
        assert!(!transport.preview_is_running());
    }

    #[tokio::test]
    async fn unexpected_exit_reports_crash_and_reaps_child() {
        let (executable, arguments) = fixture_config("crashing_child");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let transport = ChildProcessLspToPreview::new(executable, arguments, sender);
        transport.start_preview().unwrap();
        let process_id = started(&mut receiver).await;
        let PreviewToLspMessage::SendShowMessage { message } = receive(&mut receiver).await else {
            panic!("Expected crash report");
        };
        assert_eq!(message.typ, lsp_types::MessageType::ERROR);
        assert!(message.message.contains("https://github.com/slint-ui/slint/issues"));
        assert!(matches!(receive(&mut receiver).await, PreviewToLspMessage::Exited));
        assert_reaped(process_id);
    }

    #[tokio::test]
    async fn automatic_start_and_quit_on_drop() {
        let (executable, arguments) = fixture_config("echo_child");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let transport = ChildProcessLspToPreview::new(executable, arguments, sender);
        transport.send(&LspToPreviewMessage::ShowPreview(component()));
        let process_id = started(&mut receiver).await;
        drop(transport);
        assert!(matches!(receive(&mut receiver).await, PreviewToLspMessage::Exited));
        assert_reaped(process_id);
    }

    #[cfg(feature = "dynamic-roots")]
    #[test]
    fn cargo_check_self_with_defaults() {
        let (manifest_path, package_name) = crate_meta();

        let Some(path) = crate::test::forward_traces!(
            tracing::Level::DEBUG, "cargo-check-self-with-defaults", stdout,
            || CargoConfig::default().query_for_outdir(manifest_path.as_path()),
        ) else {
            panic!("CargoConfig::default() failed to find out-dir for {}", manifest_path.display());
        };

        // default config doesn't necessarily have the same configuration as the current test,
        // so we can't assume an exact match
        assert!(path.ends_with("out"));
        assert!(path.is_dir());
        assert!(path.parent().unwrap().parent().unwrap().ends_with(&package_name));
    }

    #[cfg(feature = "dynamic-roots")]
    #[tokio::test]
    async fn cargo_check_self_with_defaults_async() {
        let (manifest_path, package_name) = crate_meta();

        let Some(path) = crate::test::forward_traces!(
            tracing::Level::DEBUG, "cargo-check-self-with-defaults", stdout,
            async || CargoConfig::default().query_for_outdir_async(manifest_path.as_path()).await,
        ).await else {
            panic!("CargoConfig::default() failed to find out-dir for {}", manifest_path.display());
        };

        // default config doesn't necessarily have the same configuration as the current test,
        // so we can't assume an exact match
        assert!(path.ends_with("out"));
        assert!(path.is_dir());
        assert!(path.parent().unwrap().parent().unwrap().ends_with(&package_name));
    }

    #[cfg(feature = "dynamic-roots")]
    const TESTING_BACKEND_PACKAGE_NAME: &str = "i-slint-backend-testing";
    
    #[cfg(feature = "dynamic-roots")]
    fn get_testing_backend_manifest_path(manifest_path: &std::path::Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        const TESTING_BACKEND_DIR_NAME: &str = "testing";

        manifest_path
            .parent().unwrap()
            .join("../backends")
            .join(TESTING_BACKEND_DIR_NAME)
            .join(CargoConfig::CARGO_MANIFEST_NAME)
            .canonicalize()
            .map_err(Into::into)
            .and_then(|path| {
                if path.is_file() {
                    Ok(path)
                } else {
                    Err(format!("Path is not a file: {}", path.display()).into())
                }
            })
    }

    #[cfg(feature = "dynamic-roots")]
    #[test]
    fn cargo_default_checks_multiple_crates() {
        let (manifest_path, _) = crate_meta();
        let testing_backend_manifest = get_testing_backend_manifest_path(&manifest_path).expect("Failed to find testing backend's manifest");
        
        let Some(path) = crate::test::forward_traces!(
            tracing::Level::DEBUG, "cargo-check-self-with-defaults", stdout,
            || {
                let mut cargo_config = CargoConfig::default();
                cargo_config.query_for_outdir(manifest_path.as_path())?;
                cargo_config.query_for_outdir(testing_backend_manifest.as_path())
            },
        ) else {
            panic!(
                "CargoConfig::default() failed to find out-dir for {} and/or {}",
                manifest_path.display(),
                testing_backend_manifest.display(),
            );
        };

        // default config doesn't necessarily have the same configuration as the current test,
        // so we can't assume an exact match
        assert!(path.ends_with("out"));
        assert!(path.is_dir());
        assert!(path.parent().unwrap().parent().unwrap().ends_with(TESTING_BACKEND_PACKAGE_NAME));
    }

    #[cfg(feature = "dynamic-roots")]
    #[tokio::test]
    async fn cargo_default_checks_multiple_crates_async() {
        let (manifest_path, _) = crate_meta();
        let testing_backend_manifest = get_testing_backend_manifest_path(&manifest_path).expect("Failed to find testing backend's manifest");

        let Some(path) = crate::test::forward_traces!(
            tracing::Level::DEBUG, "cargo-check-self-with-defaults-async", stdout,
            async || {
                let mut cargo_config = CargoConfig::default();
                cargo_config.query_for_outdir_async(manifest_path.as_path()).await?;
                cargo_config.query_for_outdir_async(testing_backend_manifest.as_path()).await
            },
        ).await else {
            panic!("CargoConfig::default() failed to find out-dir for {}", manifest_path.display());
        };

        // default config doesn't necessarily have the same configuration as the current test,
        // so we can't assume an exact match
        assert!(path.ends_with("out"), "{}", path.display());
        assert!(path.is_dir(), "{}", path.display());
        assert!(path.parent().unwrap().parent().unwrap().ends_with(TESTING_BACKEND_PACKAGE_NAME));
    }
}
