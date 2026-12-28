//! Starting and stopping app processes together with everything they spawn.
//!
//! Commands run through the system shell so that quoting, `&&` and pipes work
//! as users expect. That means the direct child is a shell, so stopping an app
//! must take down the whole process tree: a process group on Unix and a Job
//! Object on Windows.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};

/// Environment variables that belong to the agent and must not leak into apps.
const AGENT_ONLY_ENV: &[&str] = &["MERKEB_AGENT_KEY", "MERKEB_SERVER", "MERKEB_AGENT_DATA"];

/// A running command and its process tree. Dropping it kills the tree, so a
/// cancelled build or a panicking supervisor never leaves orphans behind.
pub struct ProcessTree {
    child: Child,
    pid: u32,
    #[cfg(windows)]
    job: Option<job::Job>,
    finished: bool,
}

/// Build the shell invocation for `command`.
pub fn shell_command(command: &str) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        // Own process group, so signals reach every descendant.
        cmd.process_group(0);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        // /S with the whole command quoted makes cmd treat it literally.
        cmd.raw_arg(format!("/S /C \"{command}\""));
        cmd
    }
}

impl ProcessTree {
    /// Start `command` in `dir` with `env` added to the agent's environment.
    pub fn spawn(
        command: &str,
        dir: &Path,
        env: &BTreeMap<String, String>,
    ) -> std::io::Result<Self> {
        let mut cmd = shell_command(command);
        cmd.current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in AGENT_ONLY_ENV {
            cmd.env_remove(name);
        }
        cmd.envs(env);
        Self::run(cmd)
    }

    /// Start an already prepared command, keeping hold of its process tree.
    pub fn run(mut cmd: Command) -> std::io::Result<Self> {
        cmd.kill_on_drop(true);
        let child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);

        #[cfg(windows)]
        let job = job::Job::for_child(&child);

        Ok(Self {
            child,
            pid,
            #[cfg(windows)]
            job,
            finished: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Wait for the command itself to exit.
    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.finished = true;
        Ok(status)
    }

    /// Ask the tree to exit, then kill whatever is left after `grace`.
    ///
    /// On Unix this sends SIGTERM first. Windows has no equivalent for
    /// console programs, so the tree is terminated immediately.
    pub async fn stop(mut self, grace: Duration) {
        if self.finished {
            self.kill_tree();
            return;
        }

        #[cfg(unix)]
        {
            self.signal(libc::SIGTERM);
            // The shell that wraps the command usually dies at once, while
            // the app itself is still finishing its work. Wait for the whole
            // group, not just the shell.
            let deadline = tokio::time::Instant::now() + grace;
            let step = Duration::from_millis(50);
            loop {
                if self.finished {
                    tokio::time::sleep(step).await;
                } else if let Ok(Ok(_)) = tokio::time::timeout(step, self.child.wait()).await {
                    self.finished = true;
                }
                if (self.finished && !self.group_alive()) || tokio::time::Instant::now() >= deadline
                {
                    break;
                }
            }
        }
        #[cfg(windows)]
        let _ = grace;

        self.kill_tree();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
        self.finished = true;
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) {
        if self.pid > 0 {
            // A negative pid addresses the whole process group.
            unsafe {
                libc::kill(-(self.pid as libc::pid_t), signal);
            }
        }
    }

    /// Whether any process of the group still exists.
    #[cfg(unix)]
    fn group_alive(&self) -> bool {
        // Signal 0 checks for existence without delivering anything.
        self.pid > 0 && unsafe { libc::kill(-(self.pid as libc::pid_t), 0) } == 0
    }

    /// Forcefully end every process in the tree.
    fn kill_tree(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);

        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
        }

        let _ = self.child.start_kill();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

/// Describe how a process ended, for log lines and status messages.
pub fn describe_exit(status: &ExitStatus) -> String {
    match status.code() {
        // What a shell returns when it cannot find the program to run.
        Some(code @ (127 | 9009)) => format!(
            "exit code {code}: a command was not found. Install what the app needs on the server"
        ),
        Some(code) => format!("exit code {code}"),
        None => "killed by a signal".to_string(),
    }
}

#[cfg(windows)]
mod job {
    use tokio::process::Child;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object holding one app's process tree. Closing the handle kills
    /// every process in it, which also covers the agent itself dying.
    pub struct Job(HANDLE);

    // The handle is only used through the thread-safe Win32 calls below.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn for_child(child: &Child) -> Option<Self> {
            let process = child.raw_handle()?;
            unsafe {
                let job = CreateJobObjectW(None, None).ok()?;

                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let assigned = AssignProcessToJobObject(job, HANDLE(process as _));

                if configured.is_err() || assigned.is_err() {
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(Job(job))
            }
        }

        pub fn terminate(self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    /// A directory that belongs to one test alone, so it is safe to delete.
    #[cfg(unix)]
    fn own_dir() -> std::path::PathBuf {
        let dir = temp_dir().join(format!("merkeb-agent-process-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn runs_through_the_shell_with_extra_env() {
        let env = BTreeMap::from([("MERKEB_TEST_VALUE".to_string(), "hello world".to_string())]);
        #[cfg(unix)]
        let command = "echo \"$MERKEB_TEST_VALUE\" && echo second";
        #[cfg(windows)]
        let command = "echo %MERKEB_TEST_VALUE% && echo second";

        let mut tree = ProcessTree::spawn(command, &temp_dir(), &env).unwrap();
        let mut stdout = tree.take_stdout().unwrap();
        let status = tree.wait().await.unwrap();
        let mut output = String::new();
        stdout.read_to_string(&mut output).await.unwrap();

        assert!(status.success());
        assert!(output.contains("hello world"), "output was: {output}");
        assert!(output.contains("second"), "output was: {output}");
    }

    #[tokio::test]
    async fn reports_failing_exit_codes() {
        let mut tree = ProcessTree::spawn("exit 3", &temp_dir(), &BTreeMap::new()).unwrap();
        let status = tree.wait().await.unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(describe_exit(&status), "exit code 3");
    }

    #[tokio::test]
    async fn stop_ends_a_long_running_command() {
        #[cfg(unix)]
        let command = "sleep 300";
        #[cfg(windows)]
        let command = "ping -n 300 127.0.0.1 > NUL";

        let tree = ProcessTree::spawn(command, &temp_dir(), &BTreeMap::new()).unwrap();
        assert!(tree.pid() > 0);

        let started = std::time::Instant::now();
        tree.stop(Duration::from_secs(2)).await;
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// The app is a grandchild of the shell. It must get the grace period
    /// to finish even though the shell exits the moment it is signalled.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_lets_the_app_behind_the_shell_finish() {
        let dir = own_dir();
        let marker = dir.join("finished");
        // The inner shell traps TERM, takes a moment, then records that it
        // was allowed to finish. The trailing `true` keeps the outer shell
        // from replacing itself with the inner one.
        let command = format!(
            "sh -c 'trap \"sleep 0.4; echo done > {}; exit 0\" TERM; while :; do sleep 0.05; done'; true",
            marker.display()
        );
        let tree = ProcessTree::spawn(&command, &dir, &BTreeMap::new()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        tree.stop(Duration::from_secs(5)).await;

        assert!(marker.exists(), "the app was killed before it could finish");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "stop waited for the full timeout"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_kills_an_app_that_ignores_the_request() {
        let dir = own_dir();
        let tree = ProcessTree::spawn(
            "sh -c 'trap \"\" TERM; while :; do sleep 0.05; done'; true",
            &dir,
            &BTreeMap::new(),
        )
        .unwrap();
        let pid = tree.pid() as libc::pid_t;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        tree.stop(Duration::from_millis(500)).await;
        assert!(started.elapsed() >= Duration::from_millis(450));
        assert!(started.elapsed() < Duration::from_secs(4));

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_ne!(unsafe { libc::kill(-pid, 0) }, 0, "the group survived");
        std::fs::remove_dir_all(&dir).ok();
    }
}
