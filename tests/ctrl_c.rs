//! Ctrl+C must stop aigosd however it was launched.
//!
//! A parent can hand its child a disabled Ctrl+C: on Windows a new process
//! group, or a parent that ignores Ctrl+C itself; on Unix an ignored SIGINT,
//! which survives exec. A background job in a shell does exactly that. These
//! tests start the real aigosd binary that way, with the ten Core layers
//! replaced by a helper that sleeps, send the interrupt, and require a clean
//! stop: exit code 0, the shutdown logged, the endpoint registry emptied and
//! no layer process left.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long aigosd may take to start its ten layers, and to stop them.
const STARTUP_LIMIT: Duration = Duration::from_secs(30);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(30);

/// These tests change how the test process itself treats Ctrl+C for a
/// moment, so they run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Runtime {
    dir: PathBuf,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn executable(name: &str) -> String {
    if cfg!(windows) {
        format!("{}.exe", name)
    } else {
        name.to_string()
    }
}

fn compile(dir: &Path, name: &str, source: &str) -> PathBuf {
    let source_path = dir.join(format!("{}.rs", name));
    let output = dir.join(executable(name));
    fs::write(&source_path, source).expect("write helper source");
    let status = Command::new("rustc")
        .arg(&source_path)
        .arg("-O")
        .arg("-o")
        .arg(&output)
        .status()
        .expect("run rustc for the helper");
    assert!(status.success(), "helper {} should compile", name);
    output
}

/// A working directory with a configuration and a sleeping stand-in for
/// every Core layer.
fn runtime(name: &str) -> Runtime {
    let dir = std::env::temp_dir().join(format!("aigosd-ctrl-c-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create the runtime directory");
    fs::write(
        dir.join("config.yaml"),
        "version: \"1.0.0\"\n\nmeshes:\n  mesh1: {}\n\noptions:\n  logging: structured\n  restart: on-failure\n",
    )
    .expect("write config.yaml");
    let layer = compile(
        &dir,
        "sleeping_layer",
        "fn main() {\n    loop {\n        std::thread::sleep(std::time::Duration::from_secs(60));\n    }\n}\n",
    );
    for core in aigos::CANONICAL_CORE_LAYERS {
        fs::copy(&layer, dir.join(executable(core))).expect("copy the stand-in layer");
    }
    Runtime { dir }
}

fn capture(stream: impl Read + Send + 'static, lines: Arc<Mutex<Vec<String>>>) {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            lines.lock().unwrap().push(line);
        }
    });
}

fn aigosd(runtime: &Runtime) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aigosd"));
    command
        .current_dir(&runtime.dir)
        .env_remove("AIGOSD_CONFIG")
        .env_remove("AGIOS_GATE_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn wait_for<T>(limit: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The PIDs of the layers aigosd reports as started.
fn started_pids(lines: &[String]) -> Vec<u32> {
    lines
        .iter()
        .filter(|line| line.contains("Started aigosd-"))
        .filter_map(|line| {
            let at = line.find("[PID ")? + 5;
            let digits: String = line[at..].chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Starts aigosd from `command` and waits until all ten layers run.
fn start(mut command: Command) -> (Child, Arc<Mutex<Vec<String>>>, Vec<u32>) {
    let mut child = command.spawn().expect("start aigosd");
    let lines = Arc::new(Mutex::new(Vec::new()));
    capture(child.stdout.take().expect("stdout"), Arc::clone(&lines));
    capture(child.stderr.take().expect("stderr"), Arc::clone(&lines));
    let wanted = aigos::CANONICAL_CORE_LAYERS.len();
    let pids = wait_for(STARTUP_LIMIT, || {
        let pids = started_pids(&lines.lock().unwrap());
        (pids.len() >= wanted).then_some(pids)
    });
    let Some(pids) = pids else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("aigosd did not start its layers:\n{}", lines.lock().unwrap().join("\n"));
    };
    assert!(pids.iter().all(|pid| process_is_running(*pid)), "a layer is not running: {:?}", pids);
    (child, lines, pids)
}

/// After the interrupt: aigosd exits with code 0, logs its shutdown, leaves
/// an empty endpoint registry and no layer process.
fn assert_clean_stop(mut child: Child, lines: &Arc<Mutex<Vec<String>>>, pids: &[u32], runtime: &Runtime) {
    let status = wait_for(SHUTDOWN_LIMIT, || child.try_wait().expect("poll aigosd"));
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        for pid in pids {
            kill_leftover(*pid);
        }
        panic!("the interrupt did not stop aigosd:\n{}", lines.lock().unwrap().join("\n"));
    };
    let log = lines.lock().unwrap().join("\n");
    assert_eq!(status.code(), Some(0), "aigosd exit status {:?}\n{}", status, log);
    assert!(log.contains("Supervisor shutting down"), "no shutdown in the log:\n{}", log);
    let registry = fs::read_to_string(runtime.dir.join("agios-endpoints.json")).expect("endpoint registry");
    let registry: serde_json::Value = serde_json::from_str(&registry).expect("endpoint registry JSON");
    assert_eq!(registry.get("endpoints"), Some(&serde_json::json!({})), "{}", registry);
    let left = wait_for(Duration::from_secs(5), || {
        let left: Vec<u32> = pids.iter().copied().filter(|pid| process_is_running(*pid)).collect();
        left.is_empty().then_some(())
    });
    assert!(left.is_some(), "layer processes outlived aigosd: {:?}", pids);
}

#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, 0) == 0 }
}

#[cfg(unix)]
fn kill_leftover(pid: u32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid as i32, 9);
    }
}

#[cfg(windows)]
fn process_is_running(pid: u32) -> bool {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let wait_result = unsafe { WaitForSingleObject(handle, 0) };
    unsafe {
        CloseHandle(handle);
    }
    wait_result == WAIT_TIMEOUT
}

#[cfg(windows)]
fn kill_leftover(pid: u32) {
    let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output();
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::process::CommandExt;

    /// aigosd gets its own hidden console, so the Ctrl+C sent there reaches
    /// only aigosd and its layers, as when an operator presses Ctrl+C.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// A new process group starts with Ctrl+C disabled.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    /// Sends Ctrl+C to every process on the console of `pid`, from a helper
    /// process: it leaves its own console, attaches to that one, ignores the
    /// event itself and generates it.
    fn send_ctrl_c(runtime: &Runtime, pid: u32) {
        let sender = compile(
            &runtime.dir,
            "send_ctrl_c",
            r#"
#[link(name = "kernel32")]
extern "system" {
    fn FreeConsole() -> i32;
    fn AttachConsole(process_id: u32) -> i32;
    fn SetConsoleCtrlHandler(handler: usize, add: i32) -> i32;
    fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
}

fn main() {
    let pid: u32 = std::env::args().nth(1).expect("pid").parse().expect("pid number");
    unsafe {
        FreeConsole();
        if AttachConsole(pid) == 0 {
            std::process::exit(2);
        }
        SetConsoleCtrlHandler(0, 1);
        if GenerateConsoleCtrlEvent(0, 0) == 0 {
            std::process::exit(3);
        }
        FreeConsole();
    }
}
"#,
        );
        let status = Command::new(sender)
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run the Ctrl+C sender");
        assert!(status.success(), "the Ctrl+C sender failed: {:?}", status);
    }

    #[test]
    fn ctrl_c_stops_aigosd_started_by_a_parent_that_ignores_ctrl_c() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = runtime("ignoring-parent");
        let mut command = aigosd(&runtime);
        command.creation_flags(CREATE_NO_WINDOW);
        // The child inherits the parent's disabled Ctrl+C.
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 1) }, 0);
        let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| start(command)));
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
        let (child, lines, pids) = match started {
            Ok(started) => started,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        send_ctrl_c(&runtime, child.id());
        assert_clean_stop(child, &lines, &pids, &runtime);
    }

    #[test]
    fn ctrl_c_stops_aigosd_started_in_a_new_process_group() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = runtime("new-process-group");
        let mut command = aigosd(&runtime);
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        let (child, lines, pids) = start(command);
        send_ctrl_c(&runtime, child.id());
        assert_clean_stop(child, &lines, &pids, &runtime);
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::process::CommandExt;

    const SIGINT: i32 = 2;
    const SIG_IGN: usize = 1;

    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    #[test]
    fn sigint_stops_aigosd_started_with_sigint_ignored() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let runtime = runtime("sigint-ignored");
        let mut command = aigosd(&runtime);
        // An ignored signal stays ignored across exec, as for a background
        // job of a shell.
        unsafe {
            command.pre_exec(|| {
                signal(SIGINT, SIG_IGN);
                Ok(())
            });
        }
        let (child, lines, pids) = start(command);
        assert_eq!(unsafe { kill(child.id() as i32, SIGINT) }, 0, "send SIGINT");
        assert_clean_stop(child, &lines, &pids, &runtime);
    }
}
