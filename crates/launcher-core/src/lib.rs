//! Launcher core for the Archive X desktop app.
//!
//! Responsibilities (all unit/integration tested without a GUI):
//! * generate the per-launch secret and start the backend with the desktop-mode environment,
//! * read the `ARCHIVE_X_READY {json}` line the backend prints once it is serving (this is how the shell learns the
//!   port the backend bound),
//! * build the one-time session URL the window opens,
//! * check health, and stop the backend gracefully (`POST /desktop/shutdown`), falling back to a kill.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

pub const READY_PREFIX: &str = "ARCHIVE_X_READY ";
pub const SECRET_HEADER: &str = "X-Archive-X-Desktop";

#[derive(Debug)]
pub enum LaunchError {
    Spawn(std::io::Error),
    Exited(Option<i32>, Vec<String>),
    Timeout(Duration, Vec<String>),
    BadReadyLine(String),
    Random(String),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LaunchError::Spawn(e) => write!(f, "could not start the Archive X backend: {e}"),
            LaunchError::Exited(code, log) => write!(f, "the Archive X backend exited before it was ready (exit code {:?}). Last output:\n{}", code, log.join("\n")),
            LaunchError::Timeout(d, log) => write!(f, "the Archive X backend did not become ready within {:?}. Last output:\n{}", d, log.join("\n")),
            LaunchError::BadReadyLine(l) => write!(f, "unreadable ready line from the backend: {l}"),
            LaunchError::Random(e) => write!(f, "could not generate the launch secret: {e}"),
        }
    }
}
impl std::error::Error for LaunchError {}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub struct Ready {
    pub port: u16,
    pub pid: u32,
    #[serde(default)]
    pub version: String,
}

/// Parse one backend stdout line; `None` if it is not the ready line.
pub fn parse_ready_line(line: &str) -> Option<Result<Ready, LaunchError>> {
    let rest = line.trim_end().strip_prefix(READY_PREFIX)?;
    Some(serde_json::from_str::<Ready>(rest).map_err(|_| LaunchError::BadReadyLine(line.to_string())))
}

/// 32 random bytes as 64 hex characters.
pub fn generate_secret() -> Result<String, LaunchError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| LaunchError::Random(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub exe: PathBuf,
    pub data_dir: Option<PathBuf>,
    pub tools_dir: Option<PathBuf>,
    pub ready_timeout: Option<Duration>,
    /// Path to open after the session hand-off: "/" (classic UI, default) or "/app-next/" (React UI).
    pub landing: Option<String>,
    /// Extra environment for tests or advanced setups.
    pub extra_env: Vec<(String, String)>,
    /// Opt-in: put the Rust front door (crates/ax-server) in front of the backend. `None` keeps the old behaviour.
    pub front_door: Option<FrontDoorOptions>,
    /// The front door runs the job manager (`ARCHIVE_X_RUST_JOBS=1` for the backend, `--rust-jobs` for the front door). Only with a front
    /// door; without one the backend keeps the jobs. The desktop app sets it from [`rust_jobs_requested`] (on unless turned off).
    pub rust_jobs: bool,
}

/// Whether the Rust job manager is asked for: on by default; `ARCHIVE_X_RUST_JOBS=0` in the launcher's environment turns it off (the
/// backend's own `JobManager` then runs the jobs, as it does when there is no front door).
pub fn rust_jobs_requested() -> bool {
    rust_jobs_from(std::env::var("ARCHIVE_X_RUST_JOBS").ok().as_deref())
}

/// [`rust_jobs_requested`] for the value the variable has, if any.
pub fn rust_jobs_from(value: Option<&str>) -> bool {
    value.map(|v| v.trim() != "0").unwrap_or(true)
}

/// The Rust front door: serves the web app's files itself and forwards everything else to the Python backend.
#[derive(Debug, Clone)]
pub struct FrontDoorOptions {
    pub exe: PathBuf,
    /// The built web app (apps/web/dist).
    pub dist_dir: PathBuf,
}

/// A job object that kills every process in it when the launcher goes away (Windows). The backend starts helpers of its own (FFmpeg,
/// workers); putting the backend and the front door in this job means Exit, a crash, or "End task" leaves nothing running behind.
mod job {
    use std::process::Child;

    #[cfg(windows)]
    mod sys {
        use std::ffi::c_void;
        pub type Handle = *mut c_void;
        #[repr(C)]
        pub struct BasicLimits {
            pub per_process_user_time_limit: i64,
            pub per_job_user_time_limit: i64,
            pub limit_flags: u32,
            pub minimum_working_set_size: usize,
            pub maximum_working_set_size: usize,
            pub active_process_limit: u32,
            pub affinity: usize,
            pub priority_class: u32,
            pub scheduling_class: u32,
        }
        #[repr(C)]
        pub struct IoCounters {
            pub counts: [u64; 6],
        }
        #[repr(C)]
        pub struct ExtendedLimits {
            pub basic: BasicLimits,
            pub io: IoCounters,
            pub process_memory_limit: usize,
            pub job_memory_limit: usize,
            pub peak_process_memory_used: usize,
            pub peak_job_memory_used: usize,
        }
        pub const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        pub const EXTENDED_LIMIT_INFORMATION: i32 = 9;
        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
            pub fn SetInformationJobObject(job: Handle, class: i32, info: *mut c_void, length: u32) -> i32;
            pub fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
            pub fn CloseHandle(handle: Handle) -> i32;
        }
    }

    #[cfg(windows)]
    pub struct Job(sys::Handle);
    #[cfg(windows)]
    unsafe impl Send for Job {}

    #[cfg(windows)]
    impl Job {
        pub fn new() -> Option<Job> {
            unsafe {
                let handle = sys::CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut info: sys::ExtendedLimits = std::mem::zeroed();
                info.basic.limit_flags = sys::KILL_ON_JOB_CLOSE;
                let ok = sys::SetInformationJobObject(
                    handle,
                    sys::EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut _ as *mut std::ffi::c_void,
                    std::mem::size_of::<sys::ExtendedLimits>() as u32,
                );
                if ok == 0 {
                    sys::CloseHandle(handle);
                    return None;
                }
                Some(Job(handle))
            }
        }
        /// Put a process in the job. Best effort: the app still works if Windows refuses.
        pub fn add(&self, child: &Child) {
            use std::os::windows::io::AsRawHandle;
            unsafe {
                sys::AssignProcessToJobObject(self.0, child.as_raw_handle() as sys::Handle);
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                sys::CloseHandle(self.0); // closing the last handle kills everything still in the job
            }
        }
    }

    #[cfg(not(windows))]
    pub struct Job;
    #[cfg(not(windows))]
    impl Job {
        pub fn new() -> Option<Job> {
            None
        }
        pub fn add(&self, _child: &Child) {}
    }
}

struct FrontDoor {
    child: Child,
    port: u16,
}

/// The most a start may take, as a multiple of the idle limit, however often the backend prints.
const HARD_LIMIT_FACTOR: u32 = 10;

pub struct Backend {
    child: Child,
    front: Option<FrontDoor>,
    /// Held for its drop: when it goes, so does every process still in it.
    #[allow(dead_code)]
    job: Option<job::Job>,
    pub ready: Ready,
    secret: String,
    /// Recent backend output, kept for diagnostics.
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Backend {
    pub fn spawn(opts: &LaunchOptions) -> Result<Backend, LaunchError> {
        let secret = generate_secret()?;
        // Shared by the backend and the front door so the backend can trust the client address the front door reports.
        let proxy_key = if opts.front_door.is_some() { Some(generate_secret()?) } else { None };
        let timeout = opts.ready_timeout.unwrap_or(Duration::from_secs(90));
        let mut cmd = Command::new(&opts.exe);
        cmd.env("ARCHIVE_X_DESKTOP", "1")
            .env("ARCHIVE_X_LAUNCH_SECRET", &secret)
            .env("ARCHIVE_X_PARENT_PID", std::process::id().to_string())
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(k) = &proxy_key {
            cmd.env("ARCHIVE_X_PROXY_KEY", k);
        }
        // The backend hands the jobs to the front door only when there is one to take them; an inherited switch is never left on
        // without it (the backend would wait a minute for a claim that cannot come before it ran them itself).
        let rust_jobs = opts.rust_jobs && opts.front_door.is_some();
        if rust_jobs {
            cmd.env("ARCHIVE_X_RUST_JOBS", "1");
        } else {
            cmd.env_remove("ARCHIVE_X_RUST_JOBS");
        }
        // The same binary runs one-shot Rust work for the backend (`ax-server tool ...`, backups first).
        if let Some(fd) = &opts.front_door {
            cmd.env("ARCHIVE_X_RUST_TOOL", &fd.exe);
        }
        if let Some(d) = &opts.data_dir {
            cmd.env("ARCHIVE_X_DATA_DIR", d);
        }
        if let Some(t) = &opts.tools_dir {
            cmd.env("ARCHIVE_X_TOOLS_DIR", t);
        }
        if let Some(l) = &opts.landing {
            cmd.env("ARCHIVE_X_DESKTOP_LANDING", l);
        }
        for (k, v) in &opts.extra_env {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console window next to the app
        }
        let mut child = cmd.spawn().map_err(LaunchError::Spawn)?;
        let job = job::Job::new();
        if let Some(j) = &job {
            j.add(&child);
        }

        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        // When the backend last printed anything. A slow start (a big database checked on a slow disk) is not a hung one as long as the backend keeps
        // saying so: the limit counts from its last line, not from the launch, with an overall cap.
        let last_activity = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));
        let (tx, rx) = mpsc::channel::<Result<Ready, LaunchError>>();
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let log_out = log.clone();
        let activity_out = last_activity.clone();
        let out_reader = thread::spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(mut t) = activity_out.lock() {
                    *t = Instant::now();
                }
                if !sent {
                    if let Some(parsed) = parse_ready_line(&line) {
                        let _ = tx.send(parsed);
                        sent = true;
                        continue;
                    }
                }
                push_log(&log_out, line);
            }
        });
        let log_err = log.clone();
        let activity_err = last_activity.clone();
        let err_reader = thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut t) = activity_err.lock() {
                    *t = Instant::now();
                }
                push_log(&log_err, line);
            }
        });

        let readers = [out_reader, err_reader];
        let hard_deadline = Instant::now() + timeout * HARD_LIMIT_FACTOR;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(ready)) => {
                    let front = match (&opts.front_door, &proxy_key) {
                        (Some(fd), Some(key)) => match start_front_door(fd, key, &secret, ready.port, rust_jobs, &log) {
                            Ok(f) => Some(f),
                            Err(e) => {
                                // The app still works without it: fall back to talking to the backend directly.
                                push_log(&log, format!("front door not started, using the backend directly: {e}"));
                                if rust_jobs {
                                    push_log(&log, "the backend runs the jobs itself once its wait for the front door's claim ends".into());
                                }
                                None
                            }
                        },
                        _ => None,
                    };
                    if let (Some(j), Some(f)) = (&job, &front) {
                        j.add(&f.child);
                    }
                    return Ok(Backend { child, front, job, ready, secret, log });
                }
                Ok(Err(e)) => {
                    let _ = child.kill();
                    return Err(e);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = child.wait().ok().and_then(|s| s.code());
                    drain(&readers);
                    return Err(LaunchError::Exited(status, snapshot(&log)));
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                drain(&readers);
                return Err(LaunchError::Exited(status.code(), snapshot(&log)));
            }
            let idle_since = last_activity.lock().map(|t| *t).unwrap_or_else(|_| Instant::now());
            let now = Instant::now();
            if now >= hard_deadline || now.duration_since(idle_since) >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LaunchError::Timeout(timeout, snapshot(&log)));
            }
        }
    }

    /// The port the window should open: the front door's when it is running, otherwise the backend's.
    pub fn port(&self) -> u16 {
        self.front.as_ref().map(|f| f.port).unwrap_or(self.ready.port)
    }

    /// The one-time URL the window opens: it creates the web session and redirects to the app.
    pub fn session_url(&self) -> String {
        format!("http://127.0.0.1:{}/desktop/session?token={}", self.port(), self.secret)
    }

    pub fn log_tail(&self) -> Vec<String> {
        snapshot(&self.log)
    }

    /// True while the backend (and the front door, if one was started) are both alive.
    pub fn is_running(&mut self) -> bool {
        let backend = matches!(self.child.try_wait(), Ok(None));
        let front = match self.front.as_mut() {
            Some(f) => matches!(f.child.try_wait(), Ok(None)),
            None => true,
        };
        backend && front
    }

    /// How the backend ended: `None` while it is still running, `Some(true)` when it stopped by itself with a success status (for instance after
    /// "Exit app" in the page, which makes it checkpoint its jobs and stop), `Some(false)` when it crashed or was killed.
    pub fn exited_cleanly(&mut self) -> Option<bool> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.success()),
            _ => None,
        }
    }

    /// `GET /health` over plain loopback HTTP.
    pub fn healthy(&self) -> bool {
        http_request(self.port(), "GET", "/health", &[], Duration::from_secs(3)).map(|(status, _)| status == 200).unwrap_or(false)
    }

    /// Ask the backend to stop (jobs are checkpointed); kill it if it does not exit within `grace`.
    /// Returns true if it exited on its own.
    pub fn shutdown(&mut self, grace: Duration) -> bool {
        if !self.is_running() {
            self.stop_front_door();
            return true;
        }
        let asked = http_request(self.ready.port, "POST", "/desktop/shutdown", &[(SECRET_HEADER, self.secret.as_str()), ("Content-Length", "0")], Duration::from_secs(5))
            .map(|(status, _)| status == 202)
            .unwrap_or(false);
        let deadline = Instant::now() + grace;
        while asked && Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                self.stop_front_door();
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.stop_front_door();
        let _ = self.child.kill();
        let _ = self.child.wait();
        false
    }

    fn stop_front_door(&mut self) {
        if let Some(mut f) = self.front.take() {
            let _ = f.child.kill();
            let _ = f.child.wait();
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop_front_door();
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Start the front door in front of the backend and wait for it to say which port it bound.
fn start_front_door(
    opts: &FrontDoorOptions,
    key: &str,
    launch_secret: &str,
    backend_port: u16,
    rust_jobs: bool,
    log: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> Result<FrontDoor, String> {
    let mut cmd = Command::new(&opts.exe);
    cmd.args(["--listen", "127.0.0.1:0", "--upstream", &format!("127.0.0.1:{backend_port}"), "--upstream-plain", "--print-ready", "--native-routes", &native_routes(), "--dist"])
        .arg(&opts.dist_dir);
    if rust_jobs {
        cmd.arg("--rust-jobs");
    }
    cmd.env_remove("ARCHIVE_X_RUST_JOBS") // the flag above decides, not what the launcher inherited
        .env("ARCHIVE_X_PROXY_KEY", key)
        .env("ARCHIVE_X_LAUNCH_SECRET", launch_secret)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", opts.exe.display()))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let (tx, rx) = mpsc::channel::<Result<Ready, LaunchError>>();
    let log_out = log.clone();
    thread::spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if !sent {
                if let Some(parsed) = parse_ready_line(&line) {
                    let _ = tx.send(parsed);
                    sent = true;
                    continue;
                }
            }
            push_log(&log_out, format!("[front door] {line}"));
        }
    });
    let log_err = log.clone();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            push_log(&log_err, format!("[front door] {line}"));
        }
    });
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(ready)) => Ok(FrontDoor { child, port: ready.port }),
        Ok(Err(e)) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e.to_string())
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err("it did not report a port within 15 seconds".into())
        }
    }
}

fn push_log(log: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, line: String) {
    if let Ok(mut v) = log.lock() {
        v.push(line);
        let len = v.len();
        if len > 200 {
            v.drain(0..len - 200);
        }
    }
}

/// After the child has exited, wait until both output readers have stored the last lines (they stop at end of file), so an error
/// message is never empty because the reader was a moment behind. Capped, in case a stray child process keeps a pipe open.
fn drain(readers: &[thread::JoinHandle<()>]) {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end && !readers.iter().all(|h| h.is_finished()) {
        thread::sleep(Duration::from_millis(5));
    }
}

fn snapshot(log: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    log.lock().map(|v| v.iter().rev().take(30).rev().cloned().collect()).unwrap_or_default()
}

/// Minimal blocking HTTP/1.1 request to 127.0.0.1 (no TLS, no extra dependencies).
pub fn http_request(port: u16, method: &str, path: &str, headers: &[(&str, &str)], timeout: Duration) -> std::io::Result<(u16, String)> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad HTTP status line"))?;
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Ok((status, body))
}

/// Where the frozen backend lives relative to the app's resource directory.
pub fn backend_exe_in(resource_dir: &Path) -> PathBuf {
    let name = if cfg!(windows) { "archive-x-backend.exe" } else { "archive-x-backend" };
    resource_dir.join("backend").join(name)
}

pub fn tools_dir_in(resource_dir: &Path) -> PathBuf {
    resource_dir.join("ffmpeg")
}

/// The routes the front door answers itself in the desktop app: the performer name list and face learning, and every route that reads
/// or writes the database (the front door asks the backend where it is). `ARCHIVE_X_NATIVE_ROUTES` replaces the list, so a problem with a
/// route can be switched off without a new build (`none` leaves everything to the backend).
pub fn native_routes() -> String {
    match std::env::var("ARCHIVE_X_NATIVE_ROUTES") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => "name_search,name_list,face_learning,all".to_string(),
    }
}
