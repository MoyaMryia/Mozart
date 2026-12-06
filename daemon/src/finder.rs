//! `mozart-finder` 按需子进程监管（SPEC-14）：
//! - 通过 `DAEMON_FINDER_WAKE`（`0x012F`）按需拉起，绑定 `run_dir/finder.sock`；
//! - 独立常驻监管线程负责 spawn / wait / 回收，确保 Linux `PR_SET_PDEATHSIG` 绑定到
//!   daemon 生命周期而非短生命周期控制连接线程，并自动回收空闲退出子进程避免僵尸；
//! - 暴露 `stop_if_running()` 供模型导入进入停服编译阶段前让出 8 GB 内存；
//! - daemon 关停时按 `SIGTERM` → 宽限 → `SIGKILL` + `wait()` 优雅回收。

use crate::runtime::SharedConfig;
use crate::supervisor::resolve_bin;
use mozart_core::config::ensure_log_dir;
use mozart_core::ctl;
use mozart_core::ctl::schema::DaemonFinderWakeData;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FINDER_LOG_FILE: &str = "finder.log";
const REAP_POLL: Duration = Duration::from_millis(200);
const READY_POLL: Duration = Duration::from_millis(25);
const TERM_GRACE: Duration = Duration::from_secs(2);

enum FinderCommand {
    Wake {
        reply: mpsc::Sender<Result<DaemonFinderWakeData, (String, String)>>,
    },
    Stop {
        reply: mpsc::Sender<()>,
    },
    Shutdown {
        reply: mpsc::Sender<()>,
    },
}

pub struct FinderSupervisor {
    tx: mpsc::Sender<FinderCommand>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl FinderSupervisor {
    pub fn spawn(
        config: SharedConfig,
        config_path: Option<PathBuf>,
        running: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("mozart-finder-sup".to_string())
            .spawn(move || supervise_finder(config, config_path.as_deref(), &running, &rx))?;
        Ok(Self {
            tx,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// `DAEMON_FINDER_WAKE`（`0x012F`）：按需拉起或确认 `mozart-finder` 已就绪。
    pub fn wake(&self) -> Result<DaemonFinderWakeData, (String, String)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(FinderCommand::Wake { reply: reply_tx }).is_err() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "daemon is shutting down".to_string(),
            ));
        }
        reply_rx.recv().unwrap_or_else(|_| {
            Err((
                ctl::CODE_BUSY.to_string(),
                "daemon is shutting down".to_string(),
            ))
        })
    }

    /// 编译期让位：若由 daemon 拉起的 `mozart-finder` 正在运行，立即停止释放内存。
    pub fn stop_if_running(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(FinderCommand::Stop { reply: reply_tx }).is_ok() {
            let _ = reply_rx.recv();
        }
    }

    /// daemon 关停时终止已拉起的 `mozart-finder` 子进程并回收监管线程。
    pub fn shutdown(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(FinderCommand::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn supervise_finder(
    shared: SharedConfig,
    config_path: Option<&Path>,
    running: &AtomicBool,
    rx: &mpsc::Receiver<FinderCommand>,
) {
    let mut child: Option<Child> = None;

    loop {
        reap_if_exited(&mut child);
        match rx.recv_timeout(REAP_POLL) {
            Ok(FinderCommand::Wake { reply }) => {
                let outcome = handle_wake(&shared, config_path, running, &mut child);
                let _ = reply.send(outcome);
            }
            Ok(FinderCommand::Stop { reply }) => {
                stop_child(&mut child, &shared.snapshot().finder_socket());
                let _ = reply.send(());
            }
            Ok(FinderCommand::Shutdown { reply }) => {
                stop_child(&mut child, &shared.snapshot().finder_socket());
                let _ = reply.send(());
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_child(&mut child, &shared.snapshot().finder_socket());
                break;
            }
        }
    }
}

fn reap_if_exited(child: &mut Option<Child>) {
    let exited = match child.as_mut() {
        Some(proc) => !matches!(proc.try_wait(), Ok(None)),
        None => false,
    };
    if exited {
        *child = None;
    }
}

fn is_socket_listening(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

fn handle_wake(
    shared: &SharedConfig,
    config_path: Option<&Path>,
    running: &AtomicBool,
    child: &mut Option<Child>,
) -> Result<DaemonFinderWakeData, (String, String)> {
    let config = shared.snapshot();
    let finder_cfg = config.effective_finder();
    if !finder_cfg.enabled {
        return Err((
            ctl::CODE_NOT_READY.to_string(),
            "finder is disabled by config".to_string(),
        ));
    }
    let socket_path = config.finder_socket();
    let socket_str = socket_path.to_string_lossy().into_owned();

    reap_if_exited(child);
    if child.is_some() {
        if is_socket_listening(&socket_path) {
            return Ok(DaemonFinderWakeData {
                socket_path: socket_str,
                state: "already-running".to_string(),
            });
        }
        // 已拉起的子进程丢失监听 socket：先回收再重建，避免卡在坏状态。
        stop_child(child, &socket_path);
    } else if is_socket_listening(&socket_path) {
        return Ok(DaemonFinderWakeData {
            socket_path: socket_str,
            state: "already-running".to_string(),
        });
    }

    // 清理遗留陈旧 socket，防止误判新进程已就绪或阻碍新进程 bind。
    let _ = fs::remove_file(&socket_path);

    let mut spawned = spawn_finder_child(&config, config_path).map_err(|err| {
        eprintln!("mozart-daemon: spawn finder failed: {err}");
        (
            ctl::CODE_INTERNAL.to_string(),
            format!("failed to start mozart-finder: {err}"),
        )
    })?;

    let start_timeout = Duration::from_millis(config.daemon.start_timeout_ms);
    let deadline = Instant::now() + start_timeout;
    loop {
        if !running.load(Ordering::Acquire) {
            terminate_child(&mut spawned);
            return Err((
                ctl::CODE_BUSY.to_string(),
                "daemon is shutting down".to_string(),
            ));
        }
        if is_socket_listening(&socket_path) {
            *child = Some(spawned);
            return Ok(DaemonFinderWakeData {
                socket_path: socket_str,
                state: "running".to_string(),
            });
        }
        match spawned.try_wait() {
            Ok(Some(status)) => {
                return Err((
                    ctl::CODE_INTERNAL.to_string(),
                    format!("mozart-finder exited during startup ({status})"),
                ));
            }
            Ok(None) => {}
            Err(err) => {
                terminate_child(&mut spawned);
                return Err((
                    ctl::CODE_INTERNAL.to_string(),
                    format!("failed waiting for mozart-finder: {err}"),
                ));
            }
        }
        if Instant::now() >= deadline {
            terminate_child(&mut spawned);
            let _ = fs::remove_file(&socket_path);
            return Err((
                ctl::CODE_INTERNAL.to_string(),
                format!(
                    "mozart-finder did not become ready within {} ms",
                    config.daemon.start_timeout_ms
                ),
            ));
        }
        thread::sleep(READY_POLL);
    }
}

fn spawn_finder_child(
    config: &mozart_core::config::Config,
    config_path: Option<&Path>,
) -> io::Result<Child> {
    let log_dir = config.log_dir();
    ensure_log_dir(&log_dir)?;
    let log_path = log_dir.join(FINDER_LOG_FILE);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let stderr = log.try_clone()?;

    let mut command = Command::new(resolve_bin(&config.process.finder_bin));
    if let Some(path) = config_path {
        command.arg("--config").arg(path);
    }
    for (key, value) in &config.process.env {
        command.env(key, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    // SAFETY: pre_exec 仅调用异步信号安全的 POSIX 接口 prctl/getppid；
    // 本函数只在常驻 `mozart-finder-sup` 线程上调用，不会因短连接线程退出误杀子进程。
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() == 1 {
                return Err(io::Error::other("parent died before PDEATHSIG"));
            }
            Ok(())
        });
    }
    command.spawn()
}

fn stop_child(child: &mut Option<Child>, socket_path: &Path) {
    if let Some(mut proc) = child.take() {
        terminate_child(&mut proc);
        if !is_socket_listening(socket_path) {
            let _ = fs::remove_file(socket_path);
        }
    }
}

fn terminate_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    // SAFETY: kill 仅向已知子进程 pid 发送 SIGTERM。
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + TERM_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(READY_POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}
