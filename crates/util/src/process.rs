use crate::ResultExt as _;
use anyhow::{Context as _, Result};
use futures::AsyncReadExt as _;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// A wrapper around `smol::process::Child` that attempts to clean up subprocess
/// trees: on Unix by using process groups, and on Windows by using job objects.
///
/// On Windows, if job setup and assignment succeed, dropping this struct
/// closes the job handle and terminates processes in the job. If either step
/// fails, only the direct child is killed, and descendants are not tracked.
/// A descendant spawned before job assignment can also escape the job.
pub struct Child {
    process: smol::process::Child,
    #[cfg(windows)]
    job: Option<windows_job::JobObject>,
}

impl std::ops::Deref for Child {
    type Target = smol::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.process
    }
}

impl std::ops::DerefMut for Child {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.process
    }
}

impl Child {
    #[cfg(not(windows))]
    pub fn spawn(
        mut command: std::process::Command,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<Self> {
        crate::set_pre_exec_to_start_new_session(&mut command);
        let mut command = smol::process::Command::from(command);
        let process = command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn command {}",
                    crate::redact::redact_command(&format!("{command:?}"))
                )
            })?;
        Ok(Self { process })
    }

    #[cfg(windows)]
    pub fn spawn(
        command: std::process::Command,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<Self> {
        let mut command = smol::process::Command::from(command);
        let process = command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn command {}",
                    crate::redact::redact_command(&format!("{command:?}"))
                )
            })?;

        // Assign the child to a job object configured to kill the entire
        // process tree when the last job handle is closed, so descendants
        // (e.g. node workers and MCP servers spawned by agent servers) are
        // reaped even if the direct child doesn't clean them up. Any process
        // the child spawns after this assignment is automatically part of the
        // job.
        //
        // There is a small race: descendants the child spawns between the
        // `spawn()` call returning and the assignment below escape the job.
        // Closing it fully would require creating the process suspended
        // (`CREATE_SUSPENDED`), assigning it, then resuming it, which the
        // std/smol process APIs don't support without reimplementing process
        // creation. The window is normally short, but descendants created in
        // it are not tracked by the job.
        let job = windows_job::JobObject::new()
            .and_then(|job| {
                job.assign_process(process.id())?;
                Ok(job)
            })
            .map_err(|error| {
                log::error!("failed to assign spawned process to a job object: {error:#}");
            })
            .ok();

        Ok(Self { process, job })
    }

    /// Consumes the child, draining its stdout/stderr and waiting for it to
    /// exit, then returns the collected output.
    pub async fn output(self) -> Result<std::process::Output> {
        // NOTE: Keep `self` alive across this await, do not destructure it to
        // pull `process` out first. On Windows that drops the job object early,
        // which triggers `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and kills the
        // child before `output()` finishes collecting its stdout/stderr.
        Ok(self.process.output().await?)
    }

    #[cfg(not(windows))]
    pub fn kill(&mut self) -> Result<()> {
        let pid = self.process.id();
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn kill(&mut self) -> Result<()> {
        if let Some(job) = &self.job {
            job.terminate()
        } else {
            self.process.kill()?;
            Ok(())
        }
    }

    /// Returns job activity, or `None` when descendant cleanup is unavailable.
    ///
    /// The count includes descendants after the direct child exits. `None`
    /// means job setup failed, not that the process tree is empty.
    ///
    /// # Errors
    ///
    /// Returns an error if Windows cannot query the owned job's activity.
    #[cfg(windows)]
    pub fn has_running_processes(&self) -> Result<Option<bool>> {
        self.job
            .as_ref()
            .map(windows_job::JobObject::has_running_processes)
            .transpose()
    }
}

/// How long an ended group has to clean up after itself -- `go` removes its
/// work directory on an interrupt -- before it is killed outright.
const TIME_TO_CLEAN_UP: Duration = Duration::from_secs(2);

/// Ends the process group run by [`output_of_group`] at once, from any thread.
///
/// Dropping that future ends the group too, but a dropped task is only cleaned
/// up when its executor next runs, which on quit may be never.
#[derive(Clone, Default)]
pub struct GroupStop(Arc<Mutex<GroupState>>);

#[derive(Default)]
struct GroupState {
    stopped: bool,
    group: Option<u32>,
}

impl GroupStop {
    /// Interrupts the running group, and refuses to start another one.
    pub fn stop(&self) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        // On Windows the job object ends the group, both when the future is
        // dropped and when this process exits.
        #[cfg(unix)]
        if let Some(group) = state.group {
            signal_group(group, libc::SIGINT);
        }
    }

    fn spawn(&self, command: std::process::Command) -> Result<Child> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        anyhow::ensure!(!state.stopped, "stopped before it started");
        let child = Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
        state.group = Some(child.id());
        Ok(child)
    }

    fn forget_group(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).group = None;
    }
}

#[cfg(unix)]
fn signal_group(group: u32, signal: libc::c_int) {
    // SAFETY: a plain system call. A group that is already gone is `ESRCH`,
    // which is the outcome wanted.
    unsafe {
        libc::killpg(group as libc::pid_t, signal);
    }
}

/// Runs `command` in a process group of its own and collects its output.
///
/// Dropping the future ends the whole group: killing only `cargo` would leave
/// the `rustc`s it started running. `held` is dropped once the process is gone,
/// so a lock passed here is not released to a second run while the first one is
/// still ending.
pub async fn output_of_group<Held: Send + 'static>(
    command: std::process::Command,
    stop: &GroupStop,
    held: Held,
) -> Result<std::process::Output> {
    let child = stop.spawn(command)?;
    let mut group = RunningGroup {
        child: Some(child),
        held: Some(held),
        stop: stop.clone(),
    };
    let child = group.child.as_mut().context("the process has no handle")?;
    let mut stdout_pipe = child.stdout.take().context("the process has no stdout")?;
    let mut stderr_pipe = child.stderr.take().context("the process has no stderr")?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    futures::try_join!(
        stdout_pipe.read_to_end(&mut stdout),
        stderr_pipe.read_to_end(&mut stderr)
    )
    .context("reading the output of a process")?;
    let status = child.status().await?;
    stop.forget_group();
    group.child = None;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

struct RunningGroup<Held: Send + 'static> {
    child: Option<Child>,
    held: Option<Held>,
    stop: GroupStop,
}

impl<Held: Send + 'static> Drop for RunningGroup<Held> {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        self.stop.forget_group();
        let held = self.held.take();
        #[cfg(unix)]
        signal_group(child.id(), libc::SIGINT);
        #[cfg(windows)]
        child.kill().log_err();
        smol::spawn(async move {
            let exited = async {
                child.status().await.log_err();
                true
            };
            let out_of_time = async {
                // A real process takes real time, so no test clock applies.
                #[allow(clippy::disallowed_methods)]
                smol::Timer::after(TIME_TO_CLEAN_UP).await;
                false
            };
            let has_exited = futures_lite::future::or(exited, out_of_time).await;
            // Also after a clean exit: a member of the group may have ignored
            // the interrupt and outlived its leader.
            child.kill().log_err();
            if !has_exited {
                child.status().await.log_err();
            }
            drop(held);
        })
        .detach();
    }
}

#[cfg(windows)]
mod windows_job {
    use crate::ResultExt as _;
    use anyhow::{Context as _, Result};
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
                QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            },
            Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
        },
    };

    /// A Win32 job object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:
    /// all processes assigned to the job (and their descendants) are terminated
    /// when the last handle to the job is closed, which happens when this struct
    /// is dropped, or when the OS closes the owning process's handles after it
    /// exits for any reason.
    pub(crate) struct JobObject(HANDLE);

    // SAFETY: Job object handles can be used from any thread.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub(crate) fn new() -> Result<Self> {
            unsafe {
                let job =
                    Self(CreateJobObjectW(None, None).context("failed to create job object")?);
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
                .context("failed to set job object limits")?;
                Ok(job)
            }
        }

        pub(crate) fn assign_process(&self, pid: u32) -> Result<()> {
            unsafe {
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
                    .context("failed to open process")?;
                let result = AssignProcessToJobObject(self.0, process)
                    .context("failed to assign process to job object");
                CloseHandle(process).log_err();
                result
            }
        }

        pub(crate) fn terminate(&self) -> Result<()> {
            unsafe { TerminateJobObject(self.0, 1).context("failed to terminate job object") }
        }

        pub(crate) fn has_running_processes(&self) -> Result<bool> {
            let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: self owns a valid job handle, and accounting is writable
            // for the exact buffer size passed to this synchronous query.
            unsafe {
                QueryInformationJobObject(
                    Some(self.0),
                    JobObjectBasicAccountingInformation,
                    &mut accounting as *mut _ as *mut _,
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
                .context("failed to query active job processes")?;
            }
            Ok(accounting.ActiveProcesses > 0)
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0).log_err();
            }
        }
    }
}

#[cfg(all(test, unix))]
mod group_tests {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    /// A shell that starts a `sleep` of its own, the way `cargo` starts
    /// `rustc`, and writes down the pid of that `sleep`.
    fn a_tree_that_sleeps(pid_file: &Path) -> std::process::Command {
        a_shell_running(
            r#"sh -c 'echo $$ > "$1"; exec sleep 30' sh "$1"; true"#,
            pid_file,
        )
    }

    /// The same, with a `sleep` that ignores the interrupt: a shell starts its
    /// background jobs that way.
    fn a_tree_that_ignores_the_interrupt(pid_file: &Path) -> std::process::Command {
        a_shell_running(r#"sleep 30 & echo $! > "$1"; wait"#, pid_file)
    }

    fn a_shell_running(script: &str, pid_file: &Path) -> std::process::Command {
        let mut command = crate::command::new_std_command("/bin/sh");
        command.arg("-c").arg(script).arg("sh").arg(pid_file);
        command
    }

    fn is_alive(pid: i32) -> bool {
        // An orphan nobody has reaped yet still answers a signal, and is dead.
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        {
            return false;
        }
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn pid_in(pid_file: &Path) -> Option<i32> {
        std::fs::read_to_string(pid_file).ok()?.trim().parse().ok()
    }

    #[test]
    fn dropping_the_output_ends_what_the_process_started() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pid");
        let stop = GroupStop::default();
        let turn = Arc::new(());
        let running = smol::spawn({
            let command = a_tree_that_ignores_the_interrupt(&pid_file);
            let turn = turn.clone();
            async move { output_of_group(command, &stop, turn).await }
        });
        wait_until("the grandchild runs", || pid_in(&pid_file).is_some());
        let grandchild = pid_in(&pid_file).unwrap();
        assert!(is_alive(grandchild));
        assert_eq!(Arc::strong_count(&turn), 2, "held while the process runs");

        drop(running);

        wait_until("the grandchild is gone", || !is_alive(grandchild));
        wait_until("the turn is given back", || Arc::strong_count(&turn) == 1);
    }

    #[test]
    fn stopping_ends_the_group_before_the_future_is_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pid");
        let stop = GroupStop::default();
        let running = smol::spawn({
            let command = a_tree_that_sleeps(&pid_file);
            let stop = stop.clone();
            async move { output_of_group(command, &stop, ()).await }
        });
        wait_until("the grandchild runs", || pid_in(&pid_file).is_some());
        let grandchild = pid_in(&pid_file).unwrap();

        stop.stop();

        wait_until("the grandchild is gone", || !is_alive(grandchild));
        let output = smol::block_on(running).unwrap();
        assert!(!output.status.success());
        let another = crate::command::new_std_command("true");
        assert!(
            smol::block_on(output_of_group(another, &stop, ())).is_err(),
            "a stopped run must not start its next process"
        );
    }

    #[test]
    fn a_process_that_ends_by_itself_reports_all_it_wrote() {
        let mut command = crate::command::new_std_command("/bin/sh");
        command.args(["-c", "echo out; echo err >&2; exit 3"]);
        let output = smol::block_on(output_of_group(command, &GroupStop::default(), ())).unwrap();
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.status.code(), Some(3));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_unmanaged_child_reports_unavailable_job_activity() {
        let mut command = gpui_util::new_std_command("ping.exe");
        command.args(["-n", "60", "127.0.0.1"]);
        let process = smol::process::Command::from(command)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn unmanaged process");
        let mut child = Child { process, job: None };

        let pid = child.id();
        assert!(
            process_is_alive(pid),
            "direct child should still be running"
        );
        assert_eq!(
            child.has_running_processes().expect("failed to query job"),
            None
        );
        child
            .kill()
            .expect("failed to kill unassigned direct child");
        smol::block_on(child.status()).expect("failed to reap direct child");
        assert_process_exits(pid, "direct child should be terminated");
    }

    #[test]
    fn test_job_tracks_grandchild_after_direct_child_exits() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pid_file = temp_dir.path().join("grandchild_pid");
        let mut command = gpui_util::new_std_command("powershell.exe");
        command.args(["-NoProfile", "-Command"]).arg(format!(
            "$p = Start-Process -FilePath ping.exe -ArgumentList @('-n','60','127.0.0.1') -PassThru -WindowStyle Hidden; \
             Set-Content -LiteralPath '{}' -Value $p.Id",
            pid_file.display()
        ));
        let mut child = Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::null())
            .expect("failed to spawn powershell");
        let status = smol::block_on(child.status()).expect("failed to await powershell");
        assert!(status.success(), "powershell failed: {status}");

        let grandchild_pid = std::fs::read_to_string(&pid_file)
            .expect("powershell did not record grandchild pid")
            .trim()
            .parse::<u32>()
            .expect("invalid grandchild pid");
        assert!(process_is_alive(grandchild_pid));
        assert_eq!(
            child.has_running_processes().expect("failed to query job"),
            Some(true),
            "job should remain active after its direct child exits"
        );

        child.kill().expect("failed to terminate job");
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.has_running_processes().expect("failed to query job") != Some(false) {
            assert!(Instant::now() < deadline, "job did not become inactive");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_process_exits(grandchild_pid, "job grandchild should be terminated");
    }

    /// Spawns a process tree `powershell -> ping` via `Child::spawn` and
    /// returns the `Child` along with the pid of the grandchild (`ping`).
    fn spawn_process_tree(temp_dir: &std::path::Path) -> (Child, u32) {
        let pid_file = temp_dir.join("grandchild_pid");
        let mut command = std::process::Command::new("powershell.exe");
        command.args(["-NoProfile", "-Command"]).arg(format!(
            "$p = Start-Process -FilePath ping.exe -ArgumentList @('-n','60','127.0.0.1') -PassThru -WindowStyle Hidden; \
             Set-Content -LiteralPath '{}' -Value $p.Id; \
             Wait-Process -Id $p.Id",
            pid_file.display()
        ));
        let child = Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::null())
            .expect("failed to spawn powershell");

        let deadline = Instant::now() + Duration::from_secs(5);
        let grandchild_pid = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = contents.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild pid file"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            process_is_alive(grandchild_pid),
            "grandchild should be alive after spawning"
        );
        (child, grandchild_pid)
    }

    fn process_is_alive(pid: u32) -> bool {
        use windows::Win32::{
            Foundation::{CloseHandle, STILL_ACTIVE},
            System::Threading::{
                GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        };

        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut exit_code = 0u32;
            let alive = GetExitCodeProcess(handle, &mut exit_code).is_ok()
                && exit_code == STILL_ACTIVE.0 as u32;
            CloseHandle(handle).expect("failed to close process handle");
            alive
        }
    }

    fn assert_process_exits(pid: u32, message: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while process_is_alive(pid) {
            assert!(Instant::now() < deadline, "{message} (pid {pid})");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn test_kill_terminates_grandchildren() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (mut child, grandchild_pid) = spawn_process_tree(temp_dir.path());

        child.kill().expect("failed to kill child");

        assert_process_exits(
            grandchild_pid,
            "grandchild should be terminated after killing the child",
        );
    }

    #[test]
    fn test_drop_terminates_grandchildren() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (child, grandchild_pid) = spawn_process_tree(temp_dir.path());

        drop(child);

        assert_process_exits(
            grandchild_pid,
            "grandchild should be terminated after dropping the child",
        );
    }
}
