//! Bounded asynchronous OpenSCAD subprocess execution.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use rustix::process::{Pid, Resource, Rlimit, Signal, kill_process_group, setrlimit};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

use crate::{discovery::is_executable_file, find_openscad};

/// The setting that says how much of one output stream of a tool run is kept.
pub const LOG_SETTING: &str = "PRINTABLE_TOOL_LOG_MAX_MIB";
const DEFAULT_LOG_BYTES: u64 = 8 * 1024 * 1024;
/// Largest file the version request may write; it writes none.
const READINESS_PROBE_FILE_BYTES: u64 = 64 * 1024;
const READINESS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ScadError {
    #[error("OpenSCAD CLI is unavailable; install it or set OPENSCAD_BIN")]
    Unavailable,
    #[error("OpenSCAD work budget must be positive")]
    InvalidBudget,
    #[error("OpenSCAD output file limit must be positive")]
    InvalidOutputLimit,
    #[error("OpenSCAD process could not start: {0}")]
    Spawn(std::io::Error),
    #[error("OpenSCAD process wait failed: {0}")]
    Wait(std::io::Error),
    #[error("OpenSCAD process cleanup failed: {0}")]
    Cleanup(std::io::Error),
    #[error("OpenSCAD process output failed: {0}")]
    Output(std::io::Error),
    #[error("OpenSCAD process task failed: {0}")]
    Task(String),
    #[error("OpenSCAD exceeded the caller-selected work budget{output}")]
    Timeout { output: String },
    #[error("OpenSCAD failed with status {status}: {diagnostic}")]
    Failed { status: String, diagnostic: String },
    #[error("{error}; the output of the run before it was: {output}")]
    LaterRun {
        error: Box<ScadError>,
        output: String,
    },
}

impl ScadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable | Self::Spawn(_) => "openscad_unavailable",
            Self::InvalidBudget | Self::InvalidOutputLimit => "validation",
            Self::Wait(_) | Self::Cleanup(_) | Self::Output(_) | Self::Task(_) => "openscad_io",
            Self::Timeout { .. } => "openscad_timeout",
            Self::Failed { .. } => "openscad_failed",
            Self::LaterRun { error, .. } => error.code(),
        }
    }
}

#[derive(Debug)]
pub struct RunOutput {
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl RunOutput {
    /// Add what this run wrote to the error of a later run of the same job.
    pub fn add_to(&self, error: ScadError) -> ScadError {
        match both_streams(&self.stdout, &self.stderr) {
            output if output.is_empty() => error,
            output => ScadError::LaterRun {
                error: Box::new(error),
                output,
            },
        }
    }
}

#[derive(Debug)]
pub struct ScadRunner {
    binary: Option<PathBuf>,
    log_bytes: u64,
    permits: Arc<Semaphore>,
    readiness: OnceCell<Result<(), String>>,
}

impl ScadRunner {
    pub fn discover(configured: Option<PathBuf>, concurrency: usize) -> Self {
        let binary = configured
            .filter(|path| is_executable_file(path))
            .or_else(find_openscad);
        Self {
            binary,
            log_bytes: DEFAULT_LOG_BYTES,
            permits: Arc::new(Semaphore::new(concurrency)),
            readiness: OnceCell::new(),
        }
    }

    /// Keep this much of each output stream of a run.
    pub fn with_log_bytes(mut self, bytes: u64) -> Self {
        self.log_bytes = bytes;
        self
    }

    pub fn binary(&self) -> Option<&Path> {
        self.binary.as_deref()
    }

    /// Whether the installed OpenSCAD answers a version request, or why not.
    pub async fn ready(&self) -> Result<(), String> {
        self.readiness
            .get_or_init(|| async {
                let Some(binary) = &self.binary else {
                    return Err(ScadError::Unavailable.to_string());
                };
                let args = vec!["--version".to_string()];
                let output = run_process(
                    binary,
                    &args,
                    READINESS_PROBE_TIMEOUT,
                    READINESS_PROBE_FILE_BYTES,
                    self.log_bytes,
                    &[],
                )
                .await
                .map_err(|error| error.to_string())?;
                if [&output.stdout, &output.stderr]
                    .iter()
                    .any(|text| text.contains("OpenSCAD version"))
                {
                    Ok(())
                } else {
                    Err(format!(
                        "{} --version did not name an OpenSCAD version: {}{}",
                        binary.display(),
                        output.stdout,
                        output.stderr
                    ))
                }
            })
            .await
            .clone()
    }

    /// Acquire capacity before snapshotting or other staging side effects.
    pub async fn acquire(self: &Arc<Self>) -> Result<ScadPermit, ScadError> {
        let binary = self.binary.clone().ok_or(ScadError::Unavailable)?;
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| ScadError::Task("OpenSCAD runner is shutting down".to_string()))?;
        Ok(ScadPermit {
            binary,
            log_bytes: self.log_bytes,
            _permit: permit,
            resources: Vec::new(),
            preparations: Vec::new(),
        })
    }
}

/// Configures a native invocation's command before it starts.
type Preparation = Box<dyn Fn(&mut std::process::Command) -> std::io::Result<()> + Send + Sync>;

pub struct ScadPermit {
    binary: PathBuf,
    log_bytes: u64,
    _permit: OwnedSemaphorePermit,
    preparations: Vec<Preparation>,
    resources: Vec<Box<dyn Send>>,
}

impl std::fmt::Debug for ScadPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScadPermit")
            .field("binary", &self.binary)
            .finish_non_exhaustive()
    }
}

impl ScadPermit {
    /// Prepare each native invocation's command before it starts, for
    /// example so that the process keeps its inputs protected for as long as
    /// it runs, including after worker loss.
    pub fn prepare_each(
        mut self,
        preparation: impl Fn(&mut std::process::Command) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.preparations.push(Box::new(preparation));
        self
    }

    /// Keep inputs and staging alive with the detached process and its output
    /// handling, even if the calling request stops awaiting the result.
    pub fn retain<T: Send + 'static>(mut self, resource: T) -> Self {
        self.resources.push(Box::new(resource));
        self
    }

    /// Run one argv-only command. The work budget covers process exit and
    /// complete output drainage, and `max_file_bytes` is inherited as the
    /// subprocess's per-file ceiling. The detached task retains the permit and
    /// cleanup responsibility if the calling request is cancelled.
    pub async fn run(
        self,
        args: Vec<String>,
        budget: Duration,
        max_file_bytes: u64,
    ) -> Result<(Self, RunOutput), ScadError> {
        if budget.is_zero() {
            return Err(ScadError::InvalidBudget);
        }
        if max_file_bytes == 0 {
            return Err(ScadError::InvalidOutputLimit);
        }
        let binary = self.binary.clone();
        tokio::spawn(async move {
            let output = run_process(
                &binary,
                &args,
                budget,
                max_file_bytes,
                self.log_bytes,
                &self.preparations,
            )
            .await?;
            Ok::<_, ScadError>((self, output))
        })
        .await
        .map_err(|error| ScadError::Task(error.to_string()))?
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }
}

async fn run_process(
    binary: &Path,
    args: &[String],
    budget: Duration,
    max_file_bytes: u64,
    log_bytes: u64,
    preparations: &[Preparation],
) -> Result<RunOutput, ScadError> {
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        command.process_group(0);
        // The closure runs after fork and before exec and performs only the
        // child-local, async-signal-safe setrlimit syscall.
        unsafe {
            command.pre_exec(move || {
                if max_file_bytes != u64::MAX {
                    setrlimit(
                        Resource::Fsize,
                        Rlimit {
                            current: Some(max_file_bytes),
                            maximum: Some(max_file_bytes),
                        },
                    )?;
                }
                Ok(())
            });
        }
    }
    for preparation in preparations {
        preparation(command.as_std_mut()).map_err(ScadError::Spawn)?;
    }
    let mut child = command.spawn().map_err(ScadError::Spawn)?;
    #[cfg(unix)]
    let cleanup_target = ProcessCleanupTarget(
        child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| {
                ScadError::Cleanup(std::io::Error::other(
                    "OpenSCAD process id unavailable after spawn",
                ))
            })?,
    );
    #[cfg(not(unix))]
    let cleanup_target = ProcessCleanupTarget;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ScadError::Output(std::io::Error::other("stdout pipe unavailable")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ScadError::Output(std::io::Error::other("stderr pipe unavailable")))?;
    let mut output_task = tokio::spawn(async move {
        tokio::try_join!(capture(stdout, log_bytes), capture(stderr, log_bytes))
    });

    let lifecycle = tokio::time::timeout(budget, async {
        match child.wait().await {
            Ok(status) => LifecycleResult::Finished {
                status,
                output: (&mut output_task).await,
            },
            Err(error) => LifecycleResult::WaitFailed(error),
        }
    })
    .await;
    let (status, output) = match lifecycle {
        Ok(LifecycleResult::Finished { status, output }) => (status, output),
        Ok(LifecycleResult::WaitFailed(error)) => {
            terminate_and_reap(cleanup_target, &mut child, &mut output_task).await?;
            return Err(ScadError::Wait(error));
        }
        Err(_) => {
            let output = terminate_and_reap(cleanup_target, &mut child, &mut output_task).await?;
            return Err(ScadError::Timeout { output });
        }
    };
    let (stdout, stderr) = match output {
        Ok(Ok(captured)) => captured,
        Ok(Err(error)) => {
            #[cfg(unix)]
            tolerate_missing_process(kill_process_group(cleanup_target.0, Signal::KILL))?;
            return Err(ScadError::Output(error));
        }
        Err(error) => {
            #[cfg(unix)]
            tolerate_missing_process(kill_process_group(cleanup_target.0, Signal::KILL))?;
            return Err(ScadError::Task(error.to_string()));
        }
    };

    if !status.success() {
        return Err(ScadError::Failed {
            status: status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            diagnostic: captured_text(&stdout, &stderr),
        });
    }

    Ok(RunOutput {
        stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    })
}

enum LifecycleResult {
    Finished {
        status: std::process::ExitStatus,
        output: Result<Result<(Captured, Captured), std::io::Error>, tokio::task::JoinError>,
    },
    WaitFailed(std::io::Error),
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct ProcessCleanupTarget(Pid);

#[cfg(not(unix))]
#[derive(Clone, Copy)]
struct ProcessCleanupTarget;

/// Stop the process and return what it had written, to append to the error.
async fn terminate_and_reap(
    cleanup_target: ProcessCleanupTarget,
    child: &mut Child,
    output_task: &mut JoinHandle<Result<(Captured, Captured), std::io::Error>>,
) -> Result<String, ScadError> {
    #[cfg(unix)]
    tolerate_missing_process(kill_process_group(cleanup_target.0, Signal::KILL))?;
    #[cfg(not(unix))]
    if child.id().is_some() {
        child.kill().await.map_err(ScadError::Cleanup)?;
    }

    if child.id().is_some() {
        child.wait().await.map_err(ScadError::Wait)?;
    }
    // The pipes close with the process group; do not wait for one that stays
    // open all the same.
    let output = tokio::time::timeout(Duration::from_secs(5), &mut *output_task).await;
    Ok(match output {
        Ok(Ok(Ok((stdout, stderr)))) => match captured_text(&stdout, &stderr) {
            text if text.is_empty() => text,
            text => format!("; its output was: {text}"),
        },
        Ok(Ok(Err(error))) => format!("; its output could not be read: {error}"),
        Ok(Err(error)) => format!("; its output could not be read: {error}"),
        Err(_) => {
            output_task.abort();
            let _ = output_task.await;
            "; its output could not be read: a process kept it open".into()
        }
    })
}

fn captured_text(stdout: &Captured, stderr: &Captured) -> String {
    both_streams(
        &String::from_utf8_lossy(&stdout.bytes),
        &String::from_utf8_lossy(&stderr.bytes),
    )
}

/// Everything the tool wrote; the streams are named when both have text.
fn both_streams(stdout: &str, stderr: &str) -> String {
    if stdout.is_empty() || stderr.is_empty() {
        format!("{stderr}{stdout}")
    } else {
        format!("stderr:\n{stderr}\nstdout:\n{stdout}")
    }
}

#[cfg(unix)]
fn tolerate_missing_process(result: rustix::io::Result<()>) -> Result<(), ScadError> {
    match result {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(ScadError::Cleanup(error.into())),
    }
}

struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn capture(
    reader: impl AsyncRead + Unpin,
    log_bytes: u64,
) -> Result<Captured, std::io::Error> {
    let mut bytes = Vec::new();
    let truncated = read_log(reader, &mut bytes, log_bytes).await?;
    Ok(Captured { bytes, truncated })
}

/// Read a tool's output to its end and keep the first `limit` bytes, so that a
/// runaway tool cannot use up the memory. Returns whether the log is longer
/// than that, which the kept text then says too, also when the reading is
/// stopped before the end.
pub async fn read_log(
    mut reader: impl AsyncRead + Unpin,
    output: &mut Vec<u8>,
    limit: u64,
) -> Result<bool, std::io::Error> {
    (&mut reader).take(limit).read_to_end(output).await?;
    let mut next = [0];
    if reader.read(&mut next).await? == 0 {
        return Ok(false);
    }
    let kept = output.len();
    output.extend_from_slice(
        format!("\n[more bytes were not kept anywhere; {LOG_SETTING} sets how much is]\n")
            .as_bytes(),
    );
    let rest = 1 + tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
    output.truncate(kept);
    output.extend_from_slice(
        format!("\n[{rest} more bytes were not kept anywhere; {LOG_SETTING} sets how much is]\n")
            .as_bytes(),
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_OUTPUT_LIMIT: u64 = 1024 * 1024;

    /// Time allowed for runs that are expected to finish. These tests do not
    /// test the timeout, so it is long enough for a heavily loaded machine.
    const RUN_TIMEOUT: Duration = Duration::from_secs(30);

    fn script(body: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("fake-openscad");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).expect("write script");
        (directory, path)
    }

    fn shell_runner() -> Arc<ScadRunner> {
        Arc::new(ScadRunner::discover(Some(PathBuf::from("/bin/sh")), 1))
    }

    #[tokio::test]
    async fn a_log_cut_while_the_tool_still_runs_says_so() {
        let (mut tool, log) = tokio::io::duplex(64);
        tokio::io::AsyncWriteExt::write_all(&mut tool, b"0123456789")
            .await
            .expect("write");
        let mut kept = Vec::new();
        let read = tokio::time::timeout(Duration::from_millis(50), read_log(log, &mut kept, 4));
        assert!(read.await.is_err(), "the tool has not closed its output");
        let kept = String::from_utf8(kept).expect("text");
        assert!(
            kept.starts_with("0123\n[more bytes were not kept"),
            "{kept}"
        );
    }

    #[tokio::test]
    async fn a_failure_and_a_timeout_return_both_streams() {
        for (body, budget) in [
            ("echo one; echo two >&2; exit 3", RUN_TIMEOUT),
            ("echo one; echo two >&2; sleep 60", Duration::from_secs(2)),
        ] {
            let (_directory, script_path) = script(body);
            let permit = shell_runner().acquire().await.expect("permit");
            let args = vec![script_path.display().to_string()];
            let error = permit.run(args, budget, 1024).await.expect_err("must fail");
            let message = error.to_string();
            assert!(
                message.contains("stderr:\ntwo") && message.contains("stdout:\none"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn every_invocation_is_prepared_before_it_starts() {
        let (_directory, script_path) = script("printf '%s' \"$PREPARED\"");
        let permit = shell_runner()
            .acquire()
            .await
            .expect("permit")
            .prepare_each(|command| {
                command.env("PREPARED", "yes");
                Ok(())
            });
        let args = vec![script_path.display().to_string()];
        let (permit, first) = permit
            .run(args.clone(), RUN_TIMEOUT, TEST_OUTPUT_LIMIT)
            .await
            .expect("first run");
        let (_, second) = permit
            .run(args, RUN_TIMEOUT, TEST_OUTPUT_LIMIT)
            .await
            .expect("second run");
        assert_eq!(
            (first.stdout.as_str(), second.stdout.as_str()),
            ("yes", "yes")
        );
    }

    #[test]
    fn configured_binary_is_reported() {
        let (_directory, binary) = script("exit 0");
        let mut permissions = std::fs::metadata(&binary)
            .expect("binary metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
        std::fs::set_permissions(&binary, permissions).expect("make binary executable");
        let runner = ScadRunner::discover(Some(binary.clone()), 1);
        assert_eq!(runner.binary(), Some(binary.as_path()));
    }

    #[tokio::test]
    async fn readiness_requires_the_openscad_version_contract() {
        let (_directory, binary) = script("printf '%s\\n' 'OpenSCAD version 2021.01'");
        let mut permissions = std::fs::metadata(&binary)
            .expect("binary metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
        std::fs::set_permissions(&binary, permissions).expect("make binary executable");
        let runner = ScadRunner::discover(Some(binary), 1);
        runner.ready().await.unwrap();

        let (_directory, wrong_binary) = script("printf '%s\\n' 'different program'");
        let mut permissions = std::fs::metadata(&wrong_binary)
            .expect("wrong binary metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
        std::fs::set_permissions(&wrong_binary, permissions).expect("make wrong binary executable");
        let runner = ScadRunner::discover(Some(wrong_binary), 1);
        assert!(
            runner
                .ready()
                .await
                .unwrap_err()
                .contains("different program")
        );
    }

    #[tokio::test]
    async fn argv_is_not_reinterpreted_by_a_shell() {
        let (directory, script_path) = script("printf '%s' \"$1\"");
        let marker = directory.path().join("injected");
        let argument = format!("$(touch {})", marker.display());
        let runner = shell_runner();
        let permit = runner.acquire().await.expect("permit");
        let (_, output) = permit
            .run(
                vec![script_path.display().to_string(), argument.clone()],
                RUN_TIMEOUT,
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect("run");
        assert_eq!(output.stdout, argument);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn detached_process_retains_inputs_after_its_waiter_is_aborted() {
        let (directory, script_path) = script(
            "touch \"$1\"\nwhile [ ! -f \"$2\" ]; do sleep 0.01; done\ntest -f \"$3\" || exit 9\ntouch \"$4\"",
        );
        let inputs = tempfile::tempdir().unwrap();
        let input_root = inputs.path().to_owned();
        let input = input_root.join("model.stl");
        std::fs::write(&input, b"input").unwrap();
        let started = directory.path().join("started");
        let release = directory.path().join("release");
        let done = directory.path().join("done");
        let runner = shell_runner();
        let permit = runner.acquire().await.unwrap().retain(inputs);
        let args = [&script_path, &started, &release, &input, &done]
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let waiter = tokio::spawn(async move {
            permit
                .run(args, Duration::from_secs(3), TEST_OUTPUT_LIMIT)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(input.exists());
        std::fs::write(&release, b"go").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while input_root.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(done.exists());
    }

    #[tokio::test]
    async fn timeout_terminates_the_process() {
        let (_directory, script_path) = script("sleep 5");
        let runner = shell_runner();
        let error = runner
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![script_path.display().to_string()],
                Duration::from_millis(20),
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect_err("timeout");
        assert_eq!(error.code(), "openscad_timeout");
    }

    #[tokio::test]
    async fn timeout_terminates_descendants_in_the_process_group() {
        let (directory, script_path) =
            script("marker=$1\ntrap '' HUP\n(sleep 0.2; touch \"$marker\") &\nwait");
        let marker = directory.path().join("orphan-ran");
        let runner = Arc::new(ScadRunner::discover(Some(PathBuf::from("/bin/sh")), 1));
        let error = runner
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![
                    script_path.display().to_string(),
                    marker.display().to_string(),
                ],
                Duration::from_millis(20),
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect_err("timeout");
        assert_eq!(error.code(), "openscad_timeout", "{error}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists(), "timed-out descendant was left running");
    }

    #[tokio::test]
    async fn timeout_terminates_descendants_holding_output_pipes_after_leader_exit() {
        let (directory, script_path) =
            script("marker=$1\ntrap '' HUP\n(sleep 0.2; touch \"$marker\") &\nexit 0");
        let marker = directory.path().join("pipe-holder-ran");
        let error = shell_runner()
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![
                    script_path.display().to_string(),
                    marker.display().to_string(),
                ],
                Duration::from_millis(20),
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect_err("pipe drain must share the lifecycle budget");
        assert_eq!(error.code(), "openscad_timeout", "{error}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists(), "timed-out pipe holder was left running");
    }

    #[tokio::test]
    async fn concurrency_permit_serializes_processes() {
        let (_directory, script_path) =
            script("lock=$1\nmkdir \"$lock\" || exit 9\nsleep 0.05\nrmdir \"$lock\"");
        let lock_parent = tempfile::tempdir().expect("lock parent");
        let lock = lock_parent.path().join("held");
        let runner = shell_runner();
        let script_arg = script_path.display().to_string();
        let first_runner = Arc::clone(&runner);
        let first_lock = lock.display().to_string();
        let first_script = script_arg.clone();
        let first = async move {
            let result = first_runner
                .acquire()
                .await
                .expect("first permit")
                .run(
                    vec![first_script, first_lock],
                    RUN_TIMEOUT,
                    TEST_OUTPUT_LIMIT,
                )
                .await;
            result.map(|(_, output)| output)
        };
        let second_runner = Arc::clone(&runner);
        let second_lock = lock.display().to_string();
        let second_script = script_arg;
        let second = async move {
            let result = second_runner
                .acquire()
                .await
                .expect("second permit")
                .run(
                    vec![second_script, second_lock],
                    RUN_TIMEOUT,
                    TEST_OUTPUT_LIMIT,
                )
                .await;
            result.map(|(_, output)| output)
        };
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_ok(), "{:?}", first.as_ref().err());
        assert!(second.is_ok(), "{:?}", second.as_ref().err());
    }

    #[tokio::test]
    async fn a_log_over_the_set_size_says_what_is_missing() {
        let (_directory, script_path) = script("yes x | head -c 70000");
        let runner = Arc::new(
            ScadRunner::discover(Some(PathBuf::from("/bin/sh")), 1).with_log_bytes(65_536),
        );
        let (_, output) = runner
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![script_path.display().to_string()],
                RUN_TIMEOUT,
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect("run");
        assert!(
            output.stdout.contains("[4464 more bytes were not kept"),
            "{}",
            &output.stdout[65_000..]
        );
        assert!(output.stdout_truncated);
    }

    #[tokio::test]
    async fn diagnostics_below_the_cap_are_not_marked_truncated() {
        let (_directory, script_path) = script("printf hello\nprintf warning >&2");
        let runner = shell_runner();
        let (_, output) = runner
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![script_path.display().to_string()],
                RUN_TIMEOUT,
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect("run");
        assert_eq!(output.stdout, "hello");
        assert_eq!(output.stderr, "warning");
        assert!(!output.stdout_truncated);
        assert!(!output.stderr_truncated);
    }

    #[tokio::test]
    async fn generated_regular_files_cannot_exceed_the_process_limit() {
        // Exercise the file-size error without waiting for a host crash handler
        // to process SIGXFSZ. The inherited limit must still bound the output.
        let (directory, script_path) = script("trap '' XFSZ\nhead -c 2048 /dev/zero > \"$1\"");
        let output_path = directory.path().join("oversized.stl");
        let error = shell_runner()
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![
                    script_path.display().to_string(),
                    output_path.display().to_string(),
                ],
                RUN_TIMEOUT,
                1024,
            )
            .await
            .expect_err("file-size limit must terminate the writer");
        assert_eq!(error.code(), "openscad_failed", "{error}");
        assert!(
            std::fs::metadata(output_path)
                .expect("partial output")
                .len()
                <= 1024
        );
    }

    #[test]
    fn cleanup_ignores_only_an_already_missing_process_group() {
        assert!(tolerate_missing_process(Ok(())).is_ok());
        assert!(tolerate_missing_process(Err(rustix::io::Errno::SRCH)).is_ok());
        let error = tolerate_missing_process(Err(rustix::io::Errno::PERM))
            .expect_err("permission failure is visible");
        assert_eq!(error.code(), "openscad_io");
    }

    #[tokio::test]
    async fn nonzero_exit_has_a_bounded_diagnostic() {
        let (_directory, script_path) = script("echo bad-input >&2\nexit 7");
        let runner = shell_runner();
        let error = runner
            .acquire()
            .await
            .expect("permit")
            .run(
                vec![script_path.display().to_string()],
                RUN_TIMEOUT,
                TEST_OUTPUT_LIMIT,
            )
            .await
            .expect_err("failure");
        assert_eq!(error.code(), "openscad_failed");
        assert!(error.to_string().contains("bad-input"));
    }
}
