//! Child processes in their own process groups, with timeouts and signal-safe cleanup.
//!
//! On Unix a group is a process group; on Windows it is a kill-on-close job object, which
//! holds the child and every process it starts. titer kills only the groups it started. On
//! SIGINT, SIGTERM, or SIGHUP, or on Ctrl-C, Ctrl-Break, or console close on Windows, it
//! kills every live group, removes every registered temp dir, and exits.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use anyhow::Context;

use sys::Group;

#[derive(Default)]
struct State {
    groups: BTreeSet<Group>,
    dirs: Vec<PathBuf>,
    shutting_down: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    groups: BTreeSet::new(),
    dirs: Vec::new(),
    shutting_down: false,
});
static INSTALL: Once = Once::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Installs the handler that runs `shutdown` and exits: SIGINT, SIGTERM, and SIGHUP on
/// Unix; Ctrl-C, Ctrl-Break, and console close on Windows. Safe to call more than once.
pub fn install_signal_handlers() -> anyhow::Result<()> {
    let mut result = Ok(());
    INSTALL.call_once(|| result = sys::install_signal_handlers());
    result
}

/// Kills every live group and removes every registered dir. New spawns fail afterwards.
pub fn shutdown() {
    let (groups, dirs) = {
        let mut state = state();
        state.shutting_down = true;
        (
            std::mem::take(&mut state.groups)
                .into_iter()
                .collect::<Vec<_>>(),
            std::mem::take(&mut state.dirs),
        )
    };
    sys::terminate_all(&groups);
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Registers a dir that shutdown removes.
pub fn register_dir(path: &Path) {
    state().dirs.push(path.to_path_buf());
}

pub fn unregister_dir(path: &Path) {
    state().dirs.retain(|d| d != path);
}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub exit_code: Option<i32>,
    /// The signal that killed the process. Always `None` on Windows.
    pub signal: Option<i32>,
    pub timed_out: bool,
    /// The timeout was the check deadline. Set by the runner, which knows the deadline.
    pub past_deadline: bool,
    pub duration: Duration,
    /// Peak resident set size of the process or its largest waited-for descendant. On
    /// Windows, the peak working set of the process.
    pub max_rss_bytes: u64,
    pub stdout: String,
    pub stderr: String,
}

impl RunOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

struct Exit {
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    max_rss_bytes: u64,
}

fn spawn_tracked(cmd: &mut Command) -> std::io::Result<(std::process::Child, Group)> {
    let mut state = state();
    if state.shutting_down {
        return Err(std::io::Error::other("titer is shutting down"));
    }
    let (child, group) = sys::spawn(cmd)?;
    state.groups.insert(group);
    Ok((child, group))
}

/// Kills what the leader left behind and forgets the group. Never returns once shutdown
/// has started: the shutdown thread will exit the process with its own code, and
/// returning would let the caller exit first with the child's code.
fn finish(group: Group) {
    // Children the leader left behind, such as runner workers, die with the group.
    sys::kill(group);
    let mut state = state();
    if state.shutting_down {
        drop(state);
        loop {
            std::thread::park();
        }
    }
    state.groups.remove(&group);
    drop(state);
    sys::release(group);
}

/// Runs `cmd` in a new process group with stdin closed, capturing output into files under
/// `out_dir`. On timeout, or once the leader exits, the whole group is killed.
pub fn run(
    mut cmd: Command,
    timeout: Option<Duration>,
    out_dir: &Path,
) -> anyhow::Result<RunOutput> {
    std::fs::create_dir_all(out_dir)?;
    let stamp = unique_stamp();
    let stdout_path = out_dir.join(format!("{stamp}.out"));
    let stderr_path = out_dir.join(format!("{stamp}.err"));
    cmd.stdin(Stdio::null())
        .stdout(File::create(&stdout_path)?)
        .stderr(File::create(&stderr_path)?);
    let shown = format!("{:?}", cmd.get_program());
    let started = Instant::now();
    let (mut child, group) =
        spawn_tracked(&mut cmd).with_context(|| format!("cannot start {shown}"))?;
    let deadline = timeout.map(|t| started + t);
    let exit = sys::wait(&mut child, group, deadline)?;
    finish(group);
    let duration = started.elapsed();
    let stdout = read_lossy(&stdout_path);
    let stderr = read_lossy(&stderr_path);
    let _ = std::fs::remove_file(&stdout_path);
    let _ = std::fs::remove_file(&stderr_path);
    Ok(RunOutput {
        exit_code: exit.exit_code,
        signal: exit.signal,
        timed_out: exit.timed_out,
        past_deadline: false,
        duration,
        max_rss_bytes: exit.max_rss_bytes,
        stdout,
        stderr,
    })
}

fn read_lossy(path: &Path) -> String {
    std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn unique_stamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("run{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Runs `cmd` to completion in its own process group with piped output, like
/// `Command::output`, so a signal kills it too. Used for git, whose filters and hooks can
/// start their own children. Once the leader exits the group is killed, so a descendant
/// that holds the pipes open cannot keep the call waiting.
pub fn output(mut cmd: Command) -> std::io::Result<std::process::Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, group) = spawn_tracked(&mut cmd)?;
    let stdout = child.stdout.take().map(read_in_background);
    let stderr = child.stderr.take().map(read_in_background);
    let status = child.wait();
    finish(group);
    Ok(std::process::Output {
        status: status?,
        stdout: join_reader(stdout)?,
        stderr: join_reader(stderr)?,
    })
}

type Reader = std::thread::JoinHandle<std::io::Result<Vec<u8>>>;

fn read_in_background(mut pipe: impl std::io::Read + Send + 'static) -> Reader {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn join_reader(reader: Option<Reader>) -> std::io::Result<Vec<u8>> {
    match reader {
        Some(reader) => reader
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("pipe reader panicked"))),
        None => Ok(Vec::new()),
    }
}

/// A long-lived child in its own process group that takes request lines on stdin and
/// answers with lines on stdout. Its stderr goes to a file under `out_dir`. Dropping it
/// kills the whole group.
pub struct Server {
    group: Group,
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
    stderr_path: PathBuf,
}

/// What a [`Server`] gave back within a wait.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Line(String),
    TimedOut,
    /// The server closed its stdout, usually because it exited.
    Closed,
}

impl Server {
    pub fn start(mut cmd: Command, out_dir: &Path) -> anyhow::Result<Server> {
        std::fs::create_dir_all(out_dir)?;
        let stderr_path = out_dir.join(format!("{}.server.err", unique_stamp()));
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(&stderr_path)?);
        let shown = format!("{:?}", cmd.get_program());
        let (mut child, group) =
            spawn_tracked(&mut cmd).with_context(|| format!("cannot start {shown}"))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        Ok(Server {
            group,
            child,
            stdin,
            lines,
            stderr_path,
        })
    }

    pub fn send(&mut self, line: &str) -> std::io::Result<()> {
        use std::io::Write;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()
    }

    /// The next stdout line, waiting at most `timeout`, or forever when it is None.
    pub fn recv(&self, timeout: Option<Duration>) -> Reply {
        use std::sync::mpsc::RecvTimeoutError;
        let line = match timeout {
            Some(t) => self.lines.recv_timeout(t),
            None => self
                .lines
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
        };
        match line {
            Ok(line) => Reply::Line(line),
            Err(RecvTimeoutError::Timeout) => Reply::TimedOut,
            Err(RecvTimeoutError::Disconnected) => Reply::Closed,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        finish(self.group);
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

/// True while a process with this pid exists.
pub fn pid_alive(pid: i32) -> bool {
    sys::pid_alive(pid)
}

#[cfg(unix)]
mod sys {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use anyhow::Context;

    use super::Exit;

    /// A process group id, which is the leader's pid.
    pub type Group = i32;

    pub fn install_signal_handlers() -> anyhow::Result<()> {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
            .context("cannot install signal handlers")?;
        std::thread::spawn(move || {
            if let Some(signal) = signals.forever().next() {
                super::shutdown();
                std::process::exit(128 + signal);
            }
        });
        Ok(())
    }

    pub fn spawn(cmd: &mut Command) -> std::io::Result<(Child, Group)> {
        let child = cmd.process_group(0).spawn()?;
        let pid = child.id() as i32;
        Ok((child, pid))
    }

    pub fn terminate_all(groups: &[Group]) {
        for &group in groups {
            kill_group(group, libc::SIGTERM);
        }
        if !groups.is_empty() {
            std::thread::sleep(Duration::from_millis(300));
        }
        for &group in groups {
            kill_group(group, libc::SIGKILL);
        }
    }

    pub fn kill(group: Group) {
        kill_group(group, libc::SIGKILL);
    }

    pub fn release(_group: Group) {}

    fn kill_group(group: i32, signal: i32) {
        // SAFETY: kill has no memory-safety preconditions; a negative pid targets the group.
        unsafe {
            libc::kill(-group, signal);
        }
    }

    pub fn wait(_child: &mut Child, pid: Group, deadline: Option<Instant>) -> anyhow::Result<Exit> {
        let mut timed_out = false;
        let mut sleep = Duration::from_millis(2);
        let (status, rusage) = loop {
            if let Some((status, rusage)) = wait4(pid, libc::WNOHANG)? {
                break (status, rusage);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                kill_group(pid, libc::SIGKILL);
                let waited = wait4(pid, 0)?.expect("blocking wait4 returns a status");
                break waited;
            }
            std::thread::sleep(sleep);
            sleep = (sleep * 2).min(Duration::from_millis(25));
        };
        let (exit_code, signal) = if libc::WIFEXITED(status) {
            (Some(libc::WEXITSTATUS(status)), None)
        } else if libc::WIFSIGNALED(status) {
            (None, Some(libc::WTERMSIG(status)))
        } else {
            (None, None)
        };
        Ok(Exit {
            exit_code,
            signal,
            timed_out,
            max_rss_bytes: max_rss_bytes(&rusage),
        })
    }

    fn wait4(pid: i32, flags: i32) -> anyhow::Result<Option<(i32, libc::rusage)>> {
        let mut status = 0;
        // SAFETY: rusage is plain old data, so a zeroed value is valid; wait4 writes to the
        // pointers we pass, which live for the whole call.
        let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe { libc::wait4(pid, &mut status, flags, &mut rusage) };
            if rc == pid {
                return Ok(Some((status, rusage)));
            }
            if rc == 0 {
                return Ok(None);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("wait4 failed");
            }
        }
    }

    fn max_rss_bytes(rusage: &libc::rusage) -> u64 {
        let raw = rusage.ru_maxrss.max(0) as u64;
        if cfg!(target_os = "macos") {
            raw
        } else {
            raw * 1024
        }
    }

    pub fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence and permission.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::Instant;

    use anyhow::Context;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, INFINITE, OpenProcess, OpenThread,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResumeThread,
        THREAD_SUSPEND_RESUME, WaitForSingleObject,
    };

    use super::Exit;

    /// A kill-on-close job object that holds a child and all of its descendants. The
    /// `run` or `output` call that created it closes it; shutdown only terminates it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Group(HANDLE);

    // SAFETY: a job handle is a process-wide kernel handle that any thread may use.
    unsafe impl Send for Group {}

    /// The exit code of a process killed by Ctrl-C, matching 128 + SIGINT on Unix.
    const INTERRUPTED: i32 = 130;

    /// Exit code given to processes that titer terminates.
    const KILLED: u32 = 1;

    pub fn install_signal_handlers() -> anyhow::Result<()> {
        // SAFETY: the handler is a plain function that lives for the whole process.
        if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
            return Err(io::Error::last_os_error()).context("cannot install signal handlers");
        }
        Ok(())
    }

    unsafe extern "system" fn on_ctrl(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
                super::shutdown();
                std::process::exit(INTERRUPTED);
            }
            _ => 0,
        }
    }

    /// Starts the child suspended and resumes it only once it is in its job, so nothing
    /// it starts can escape the job. Its own console process group keeps console Ctrl-C
    /// away from it, as a process group does on Unix; titer kills the job instead.
    pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Group)> {
        let job = create_job()?;
        let mut child = match cmd
            .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                release(job);
                return Err(e);
            }
        };
        // SAFETY: both handles are open; the child's handle lives as long as `child`.
        let assigned =
            unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) } != 0;
        let started = if assigned {
            resume(child.id())
        } else {
            Err(io::Error::last_os_error())
        };
        if let Err(e) = started {
            let _ = child.kill();
            let _ = child.wait();
            release(job);
            return Err(e);
        }
        Ok((child, job))
    }

    fn create_job() -> io::Result<Group> {
        // SAFETY: null attributes and name create an unnamed job with default security.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Group(handle);
        // SAFETY: the struct is plain old data, so a zeroed value is valid.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and size describe `info`, which outlives the call.
        let set = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of_val(&info) as u32,
            )
        };
        if set == 0 {
            let err = io::Error::last_os_error();
            release(job);
            return Err(err);
        }
        Ok(job)
    }

    /// Resumes the threads of a process created suspended, which has only its main thread.
    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: the snapshot handle is checked and closed below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the struct is plain old data; dwSize is set as Thread32First requires.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        let mut result = Ok(());
        // SAFETY: `entry` outlives every call that writes to it.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread handle is checked and closed right after use.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() || unsafe { ResumeThread(thread) } == u32::MAX {
                    result = Err(io::Error::last_os_error());
                } else {
                    resumed = true;
                }
                if !thread.is_null() {
                    unsafe { CloseHandle(thread) };
                }
            }
            more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        result?;
        if !resumed {
            return Err(io::Error::other(format!(
                "no thread found for process {pid}"
            )));
        }
        Ok(())
    }

    pub fn terminate_all(groups: &[Group]) {
        for &group in groups {
            kill(group);
        }
    }

    pub fn kill(group: Group) {
        // SAFETY: only the creating call closes the handle, after its own last kill; shutdown
        // kills only groups still in STATE, and the creating call never closes those.
        unsafe { TerminateJobObject(group.0, KILLED) };
    }

    pub fn release(group: Group) {
        // SAFETY: each job handle is closed exactly once, by the call that created it.
        unsafe { CloseHandle(group.0) };
    }

    pub fn wait(child: &mut Child, job: Group, deadline: Option<Instant>) -> anyhow::Result<Exit> {
        let process = child.as_raw_handle() as HANDLE;
        let millis = deadline.map_or(INFINITE, |d| {
            let left = d.saturating_duration_since(Instant::now()).as_millis();
            left.min(u128::from(INFINITE - 1)) as u32
        });
        // SAFETY: the process handle is open for as long as `child` lives.
        let waited = unsafe { WaitForSingleObject(process, millis) };
        if waited == WAIT_FAILED {
            return Err(io::Error::last_os_error()).context("WaitForSingleObject failed");
        }
        let timed_out = waited == WAIT_TIMEOUT;
        if timed_out {
            kill(job);
        }
        let status = child.wait().context("cannot wait for the child")?;
        Ok(Exit {
            exit_code: status.code(),
            signal: None,
            timed_out,
            max_rss_bytes: peak_working_set(process),
        })
    }

    fn peak_working_set(process: HANDLE) -> u64 {
        // SAFETY: the struct is plain old data; cb is set as GetProcessMemoryInfo requires.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: the process handle is open and `counters` outlives the call.
        if unsafe { GetProcessMemoryInfo(process, &mut counters, counters.cb) } == 0 {
            return 0;
        }
        counters.PeakWorkingSetSize as u64
    }

    pub fn pid_alive(pid: i32) -> bool {
        // SAFETY: the handle is checked and closed right after use.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid as u32,
            )
        };
        if process.is_null() {
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        // An exit code cannot tell liveness: a process may exit with STILL_ACTIVE (259).
        let waited = unsafe { WaitForSingleObject(process, 0) };
        unsafe { CloseHandle(process) };
        waited == WAIT_TIMEOUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::RunDir;

    /// A shell command: `sh` on Unix, PowerShell on Windows.
    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(windows)]
    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        cmd
    }

    #[cfg(unix)]
    const EOL: &str = "\n";
    #[cfg(windows)]
    const EOL: &str = "\r\n";

    /// Long enough for `sleeper` to write its pidfile.
    #[cfg(unix)]
    const STARTUP: Duration = Duration::from_millis(500);
    #[cfg(windows)]
    const STARTUP: Duration = Duration::from_secs(5);

    /// A script that starts a 300-second sleeper, writes its pid to `pidfile`, and then
    /// waits for it when `wait` is set or exits at once.
    #[cfg(unix)]
    fn sleeper(pidfile: &Path, wait: bool) -> Command {
        let tail = if wait { "; wait" } else { "" };
        shell(&format!(
            "sleep 300 & echo $! > {}{tail}",
            pidfile.display()
        ))
    }

    #[cfg(windows)]
    fn sleeper(pidfile: &Path, wait: bool) -> Command {
        let tail = if wait { "; $p.WaitForExit()" } else { "" };
        shell(&format!(
            "$p = Start-Process -PassThru -NoNewWindow -FilePath powershell \
             -ArgumentList '-NoProfile','-Command','Start-Sleep 300'; \
             [IO.File]::WriteAllText('{}', [string]$p.Id){tail}",
            pidfile.display()
        ))
    }

    fn read_pid(pidfile: &Path) -> i32 {
        std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn assert_dies(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "process {pid} survived");
    }

    #[test]
    fn captures_output_and_exit_code() {
        let dir = RunDir::create().unwrap();
        let script = if cfg!(windows) {
            "Write-Output hi; [Console]::Error.WriteLine('err'); exit 3"
        } else {
            "echo hi; echo err >&2; exit 3"
        };
        let out = run(shell(script), None, dir.path()).unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.signal, None);
        assert_eq!(out.stdout, format!("hi{EOL}"));
        assert_eq!(out.stderr, format!("err{EOL}"));
        assert!(!out.timed_out);
        assert!(out.max_rss_bytes > 0);
    }

    #[test]
    fn timeout_kills_the_whole_group() {
        let dir = RunDir::create().unwrap();
        let pidfile = dir.path().join("pids");
        let out = run(sleeper(&pidfile, true), Some(STARTUP), dir.path()).unwrap();
        assert!(out.timed_out);
        assert!(out.duration < STARTUP + Duration::from_millis(4500));
        assert_dies(read_pid(&pidfile));
    }

    // The script is POSIX sh.
    #[cfg(unix)]
    #[test]
    fn a_server_answers_lines_and_its_group_dies_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pids");
        let script = format!(
            "sleep 300 & echo $! > {}; while read line; do echo \"got $line\"; done",
            pidfile.display()
        );
        let mut server = Server::start(shell(&script), dir.path()).unwrap();
        server.send("one").unwrap();
        assert_eq!(
            server.recv(Some(Duration::from_secs(5))),
            Reply::Line("got one".into())
        );
        assert_eq!(
            server.recv(Some(Duration::from_millis(50))),
            Reply::TimedOut
        );
        let child: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(child) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(child), "child {child} survived");
    }

    #[test]
    fn a_server_that_exits_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(shell("echo bye"), dir.path()).unwrap();
        assert_eq!(server.recv(None), Reply::Line("bye".into()));
        assert_eq!(server.recv(Some(Duration::from_secs(5))), Reply::Closed);
    }

    #[test]
    fn leftover_children_die_when_the_leader_exits() {
        let dir = RunDir::create().unwrap();
        let pidfile = dir.path().join("pids");
        let out = run(sleeper(&pidfile, false), None, dir.path()).unwrap();
        assert!(out.success());
        assert_dies(read_pid(&pidfile));
    }

    #[test]
    fn pid_alive_tracks_a_process() {
        assert!(pid_alive(std::process::id() as i32));
        let dir = RunDir::create().unwrap();
        let script = if cfg!(windows) { "$PID" } else { "echo $$" };
        let out = run(shell(script), None, dir.path()).unwrap();
        assert_dies(out.stdout.trim().parse().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn a_process_that_exits_with_still_active_is_not_alive() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        let dir = RunDir::create().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!(
            "[IO.File]::WriteAllText('{}', [string]$PID); Start-Sleep 2; exit 259",
            pidfile.display()
        );
        let logs = dir.path().join("logs");
        let leader = std::thread::spawn(move || run(shell(&script), None, &logs).unwrap());
        let pid = wait_for_pid(&pidfile, &leader);
        // SAFETY: the handle is checked and closed at the end of the test.
        let retained = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid as u32) };
        assert!(!retained.is_null(), "{}", std::io::Error::last_os_error());
        assert!(pid_alive(pid));
        let out = leader.join().unwrap();
        assert_eq!(out.exit_code, Some(259));
        assert!(
            !pid_alive(pid),
            "process {pid} reported alive after exiting with 259"
        );
        unsafe { CloseHandle(retained) };
    }

    #[test]
    fn output_returns_once_the_leader_exits_and_kills_its_descendants() {
        let dir = RunDir::create().unwrap();
        let pidfile = dir.path().join("pids");
        let started = Instant::now();
        // The sleeper inherits the stdout and stderr pipes, so it would hold them open.
        let out = output(sleeper(&pidfile, false)).unwrap();
        assert!(out.status.success());
        assert!(started.elapsed() < Duration::from_secs(60));
        assert_dies(read_pid(&pidfile));
    }

    const HELPER_DIR: &str = "TITER_PROCESS_SIGNAL_HELPER_DIR";

    /// Runs inside the child process that `an_interrupt_kills_groups_removes_dirs_and_exits`
    /// starts, and does nothing in a normal test run.
    #[test]
    fn signal_helper() {
        let Some(root) = std::env::var_os(HELPER_DIR) else {
            return;
        };
        let root = PathBuf::from(root);
        let registered = root.join("registered");
        std::fs::create_dir_all(&registered).unwrap();
        install_signal_handlers().unwrap();
        register_dir(&registered);
        std::fs::write(root.join("helper"), std::process::id().to_string()).unwrap();
        let _ = run(sleeper(&root.join("pids"), true), None, &registered);
        unreachable!("the interrupt handler exits the process");
    }

    #[cfg(unix)]
    fn interrupt(helper: i32) {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe { libc::kill(helper, libc::SIGINT) };
    }

    /// `run` starts the helper in its own console process group, so only it receives the
    /// event, and its sleeper, in a group of its own, can die only through its job.
    #[cfg(windows)]
    fn interrupt(helper: i32) {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        // SAFETY: GenerateConsoleCtrlEvent takes only integers.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, helper as u32) };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }

    fn wait_for_pid(pidfile: &Path, helper: &std::thread::JoinHandle<RunOutput>) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(pid) = std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline && !helper.is_finished(),
                "the helper never wrote {}",
                pidfile.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_interrupt_kills_groups_removes_dirs_and_exits() {
        let dir = RunDir::create().unwrap();
        let root = dir.path().to_path_buf();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "process::tests::signal_helper",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_DIR, &root);
        let logs = root.join("logs");
        let helper =
            std::thread::spawn(move || run(cmd, Some(Duration::from_secs(120)), &logs).unwrap());
        let sleeper = wait_for_pid(&root.join("pids"), &helper);
        let helper_pid = wait_for_pid(&root.join("helper"), &helper);
        assert!(root.join("registered").exists());
        interrupt(helper_pid);
        let out = helper.join().unwrap();
        assert!(
            !out.timed_out,
            "the helper did not exit after the interrupt"
        );
        assert_eq!(out.exit_code, Some(130), "{}{}", out.stdout, out.stderr);
        assert!(!root.join("registered").exists());
        assert_dies(sleeper);
    }
}
