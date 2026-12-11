//! Work folders, where uploads land and where tools write what they make
//! (docs/design/2026-11-27-file-tools.md). They're in the data folder, on the same filesystem
//! as the gcodes folder as a rule, so a file moves into place with a rename, and a tool's input
//! is a hard link. `/tmp` is often in memory on a printer computer.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt as _;

/// The version of the result a program prints.
pub const OUTPUT_VERSION: u64 = 1;

/// Default timeout in seconds for external tools (processors).
pub const DEFAULT_TIMEOUT: f64 = 300.0;

/// Maximum stdout/stderr bytes read from an external tool command.
const MAX_TOOL_OUTPUT: u64 = 16 * 1024 * 1024;

/// Maximum byte length of sanitized tool `stderr` output kept in error messages and logs.
const MAX_STDERR_BYTES: usize = 512;
const STDERR_TRUNCATED_SUFFIX: &str = "... (truncated)";

/// Strips NUL bytes and non-printable control characters (keeping `\n` and `\t`), trims
/// surrounding whitespace, and caps output at [`MAX_STDERR_BYTES`] bytes.
pub fn sanitize_stderr(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut truncated = false;
    let mut started = false;

    let mut push_char = |ch: char| -> bool {
        if ch.is_control() && ch != '\n' && ch != '\t' {
            return true;
        }
        if !started && ch.is_whitespace() {
            return true;
        }
        started = true;
        if out.len() + ch.len_utf8() > MAX_STDERR_BYTES {
            truncated = true;
            return false;
        }
        out.push(ch);
        true
    };

    'outer: for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if !push_char(ch) {
                break 'outer;
            }
        }
        if !chunk.invalid().is_empty() && !push_char('\u{FFFD}') {
            break 'outer;
        }
    }

    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    if truncated {
        let cap = MAX_STDERR_BYTES - STDERR_TRUNCATED_SUFFIX.len();
        let mut cut = out.len().min(cap);
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
        out.push_str(STDERR_TRUNCATED_SUFFIX);
    }
    out
}

/// Global concurrency limit of 1 for heavy file processors (built-in format unpackers via
/// [`low_priority`] and external commands via [`run_command`]) so concurrent uploads or watch
/// events never spawn multiple heavy tools simultaneously.
static TOOL_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// What a processor made. Every field is optional, and paths are in its work folder.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(default)]
    pub gcode: Option<String>,
    #[serde(default)]
    pub thumbnails: Vec<Thumbnail>,
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Thumbnail {
    pub file: String,
    pub width: u32,
    pub height: u32,
}

/// The folder in the data folder that holds every work folder.
const WORK_DIR: &str = ".orrery-work";

/// The nice value tools run at, so they don't take the CPU from Klipper.
pub const TOOL_NICE: i32 = 19;

static COUNT: AtomicU64 = AtomicU64::new(0);

pub fn root(data: &Path) -> PathBuf {
    data.join(WORK_DIR)
}

/// A name in the work root, for a file or folder no one else uses.
pub fn unique(data: &Path, what: &str) -> PathBuf {
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    root(data).join(format!("{what}-{}-{n}", std::process::id()))
}

/// Removes what an earlier run left, such as after a crash. Each name holds the process id
/// that made it, so a second Orrery on the same data folder keeps its own.
pub fn clean(data: &Path) {
    let dir = root(data);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let pid = name.split('-').nth(1).and_then(|p| p.parse::<u32>().ok());
            if pid.is_some_and(|p| Path::new(&format!("/proc/{p}")).exists()) {
                continue;
            }
            let path = entry.path();
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
    let _ = std::fs::create_dir_all(&dir);
}

/// One tool's work folder, removed when it's dropped.
pub struct WorkDir {
    pub dir: PathBuf,
}

impl WorkDir {
    pub fn new(data: &Path) -> std::io::Result<Self> {
        let dir = unique(data, "tool");
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// Puts `file` in the folder as `input<extension>`, such as `input.gcode.3mf`: a hard link
    /// when it can, a copy when it can't, such as across filesystems. The extension is the
    /// reader's, since an upload in a work folder has none of its own.
    pub fn link_input(&self, file: &Path, extension: &str) -> std::io::Result<PathBuf> {
        let input = self.dir.join(format!("input{extension}"));
        if std::fs::hard_link(file, &input).is_err() {
            std::fs::copy(file, &input)?;
        }
        Ok(input)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Sets the calling thread's I/O scheduling class to idle (`IOPRIO_CLASS_IDLE`),
/// best-effort so containers or kernels without an I/O scheduler don't fail.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "arm",
        target_arch = "x86"
    )
))]
fn set_idle_ioprio() {
    #[cfg(target_arch = "x86_64")]
    const SYS_IOPRIO_SET: std::ffi::c_long = 251;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SYS_IOPRIO_SET: std::ffi::c_long = 30;
    #[cfg(target_arch = "arm")]
    const SYS_IOPRIO_SET: std::ffi::c_long = 314;
    #[cfg(target_arch = "x86")]
    const SYS_IOPRIO_SET: std::ffi::c_long = 289;

    const IOPRIO_WHO_PROCESS: std::ffi::c_int = 1;
    const IOPRIO_CLASS_IDLE: std::ffi::c_int = 3;
    const IOPRIO_CLASS_SHIFT: std::ffi::c_int = 13;
    let ioprio = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
    unsafe extern "C" {
        fn syscall(number: std::ffi::c_long, ...) -> std::ffi::c_long;
    }
    // SAFETY: ioprio_set(IOPRIO_WHO_PROCESS, 0, ioprio) sets the I/O priority of the
    // calling thread/process; it is a single syscall and async-signal-safe.
    unsafe {
        syscall(SYS_IOPRIO_SET, IOPRIO_WHO_PROCESS, 0 as std::ffi::c_int, ioprio);
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "arm",
        target_arch = "x86"
    )
)))]
fn set_idle_ioprio() {}

/// Parses a `command` config value (a string or non-empty list of strings) for a tool section.
pub fn parse_command(section: &str, value: Option<Value>) -> anyhow::Result<Option<Vec<String>>> {
    match value {
        None => Ok(None),
        Some(Value::String(p)) if !p.is_empty() => Ok(Some(vec![p])),
        Some(Value::Array(items)) if !items.is_empty() => {
            let words: Option<Vec<String>> = items.iter().map(|i| i.as_str().map(str::to_owned)).collect();
            match words.filter(|w| !w[0].is_empty()) {
                Some(w) => Ok(Some(w)),
                None => anyhow::bail!("[{section}] command: expected a list of strings, starting with the program"),
            }
        }
        Some(other) => {
            anyhow::bail!("[{section}] command: expected the program, or a list of the program and its arguments, got {other}")
        }
    }
}

/// Runs `f` on a thread of its own at a low CPU and I/O priority, serialized by the global
/// heavy-tool semaphore. Klipper's process isn't touched.
pub async fn low_priority<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let _permit = TOOL_SEMAPHORE.acquire().await.ok()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name("orrery-processor".into()).spawn(move || {
        let _ = rustix::process::setpriority_process(Some(rustix::thread::gettid()), TOOL_NICE);
        set_idle_ioprio();
        let _ = tx.send(f());
    });
    if spawned.is_err() {
        return None;
    }
    rx.await.ok()
}

/// If `program` is a bare executable name (no directory separator), look beside the current
/// executable (or one level up from Cargo's `deps/` test directory) before falling back to `PATH`.
fn resolve_sibling_program(program: PathBuf) -> PathBuf {
    if program.parent().is_none_or(|p| !p.as_os_str().is_empty()) {
        return program;
    }
    let Some(exe_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) else {
        return program;
    };
    let beside = exe_dir.join(&program);
    if beside.is_file() {
        return beside;
    }
    if exe_dir.file_name().is_some_and(|n| n == "deps")
        && let Some(parent_dir) = exe_dir.parent()
    {
        let in_target = parent_dir.join(&program);
        if in_target.is_file() {
            return in_target;
        }
    }
    program
}

/// Runs an external tool command (`<command...> <input> <work_dir>`) at low CPU and I/O priority,
/// serialized by the global heavy-tool semaphore. `label` is e.g. `"[processor.klipper_estimator]"`.
pub async fn run_command(
    label: &str,
    command: &[String],
    input: &Path,
    dir: &Path,
    cwd: &Path,
    timeout: Duration,
) -> Result<Output, String> {
    let _permit = TOOL_SEMAPHORE.acquire().await.map_err(|_| format!("{label} interrupted"))?;
    let program = crate::expand_home(Path::new(&command[0])).map_err(|e| e.to_string())?;
    let program = resolve_sibling_program(program);
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&command[1..])
        .arg(input)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cwd.is_dir() {
        cmd.current_dir(cwd);
    }
    // SAFETY: the closure runs in the child between fork and exec, and makes only
    // async-signal-safe system calls (setpriority and ioprio_set).
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setpriority_process(None, TOOL_NICE)?;
            set_idle_ioprio();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("can't run {}: {e}", program.display()))?;
    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let read_capped = |pipe: tokio::process::ChildStdout| async move {
        let mut buf = Vec::new();
        pipe.take(MAX_TOOL_OUTPUT + 1).read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    };
    let read_err = |pipe: tokio::process::ChildStderr| async move {
        let mut buf = Vec::new();
        pipe.take(MAX_TOOL_OUTPUT + 1).read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    };
    let run = async {
        let (out_res, err_res, status_res) =
            tokio::join!(read_capped(stdout_pipe), read_err(stderr_pipe), child.wait());
        Ok::<_, std::io::Error>((out_res?, err_res?, status_res?))
    };
    let (stdout, stderr_bytes, status) = match tokio::time::timeout(timeout, run).await {
        Err(_) => return Err(format!("{label} took longer than {}s", timeout.as_secs_f64())),
        Ok(Err(e)) => return Err(format!("can't run {}: {e}", program.display())),
        Ok(Ok(res)) => res,
    };
    if stdout.len() as u64 > MAX_TOOL_OUTPUT {
        return Err(format!("{label} printed too much output"));
    }
    let stderr = sanitize_stderr(&stderr_bytes);
    if !status.success() {
        let status = status.code().map_or_else(|| "a signal".to_owned(), |c| format!("code {c}"));
        return Err(if stderr.is_empty() { format!("{label} failed with {status}") } else { stderr });
    }
    if !stderr.is_empty() {
        tracing::info!("{label}: {stderr}");
    }
    let output: Output = serde_json::from_slice(&stdout)
        .map_err(|e| format!("{label} printed no result Orrery can read: {e}"))?;
    if output.version.is_some_and(|v| v != OUTPUT_VERSION) {
        return Err(format!(
            "{label} gave a result of version {:?}; Orrery reads {OUTPUT_VERSION}",
            output.version
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_folder_links_its_input_and_goes_away() {
        let data = tempfile::tempdir().unwrap();
        let file = data.path().join("cube.ufp");
        std::fs::write(&file, "zip").unwrap();
        let dir;
        {
            let work = WorkDir::new(data.path()).unwrap();
            dir = work.dir.clone();
            let input = work.link_input(&file, ".ufp").unwrap();
            assert_eq!(input.file_name().unwrap(), "input.ufp");
            assert_eq!(std::fs::read(&input).unwrap(), b"zip");
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(std::fs::metadata(&input).unwrap().ino(), std::fs::metadata(&file).unwrap().ino());
        }
        assert!(!dir.exists());
        // What a process that's gone left is removed; a running one's stays.
        std::fs::write(root(data.path()).join("upload-4194999999-0"), "x").unwrap();
        let mine = unique(data.path(), "upload");
        std::fs::write(&mine, "x").unwrap();
        clean(data.path());
        let left: Vec<_> = std::fs::read_dir(root(data.path())).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(left, [mine]);
    }

    #[tokio::test]
    async fn low_priority_work_runs_niced() {
        let nice = low_priority(|| rustix::process::getpriority_process(Some(rustix::thread::gettid())).unwrap()).await;
        assert_eq!(nice, Some(TOOL_NICE));
    }

    #[tokio::test]
    async fn tool_semaphore_serializes_concurrent_runs() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let run_one = || {
            let active = active.clone();
            let max_active = max_active.clone();
            tokio::spawn(async move {
                low_priority(move || {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(60));
                    active.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            })
        };
        let (a, b) = tokio::join!(run_one(), run_one());
        a.unwrap().unwrap();
        b.unwrap().unwrap();
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn sanitize_stderr_strips_nul_and_control_chars() {
        assert_eq!(sanitize_stderr(b""), "");
        assert_eq!(sanitize_stderr(b"\0\0\x01\x02 \n\t\x1f\0"), "");
        assert_eq!(sanitize_stderr(b"\0\0\x07error:\n\tbad\x1b[31m line\0\r\n"), "error:\n\tbad[31m line");
        let mut nul_flood = vec![0u8; 64 * 1024];
        nul_flood.extend_from_slice(b"panic: corrupted gcode\0\0");
        assert_eq!(sanitize_stderr(&nul_flood), "panic: corrupted gcode");
    }

    #[test]
    fn sanitize_stderr_caps_long_output_and_preserves_utf8_boundaries() {
        let exact = vec![b'x'; MAX_STDERR_BYTES];
        assert_eq!(sanitize_stderr(&exact).len(), MAX_STDERR_BYTES);

        let multi_kb = vec![b'a'; 8192];
        let sanitized = sanitize_stderr(&multi_kb);
        assert!(sanitized.len() <= MAX_STDERR_BYTES);
        assert!(sanitized.ends_with(STDERR_TRUNCATED_SUFFIX));

        // Multi-byte UTF-8 characters ('é' is 2 bytes, '🦀' is 4 bytes) must not split mid-char.
        let utf8_flood = "🦀".repeat(200);
        let sanitized_utf8 = sanitize_stderr(utf8_flood.as_bytes());
        assert!(sanitized_utf8.len() <= MAX_STDERR_BYTES);
        assert!(sanitized_utf8.ends_with(STDERR_TRUNCATED_SUFFIX));
    }
}
