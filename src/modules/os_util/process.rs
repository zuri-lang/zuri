//! The `Process` handle behind `os.spawn()`.
//!
//! A `std::process::Child`'s stdout/stderr are plain blocking
//! readers, which is fine for `os.exec()`'s "run it, wait, hand back
//! everything" model but not for a handle a script holds onto and
//! reads from incrementally: a script that writes a large stdin
//! payload while never reading stdout could deadlock against the
//! child's own stdout pipe filling up and blocking IT on a write. So
//! each pipe gets its own background thread draining it into a
//! shared buffer as fast as the child produces output, and
//! `read_stdout`/`read_stderr` just pull from that buffer — the
//! script's own read timing never holds the child back. The exception is
//! `max_buffer`: with it set, the thread stops reading once that much
//! output is waiting, and the child then blocks on its own pipe.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

use super::watch::FollowTarget;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum StdioMode {
  Pipe,
  Inherit,
  Null,
}

impl StdioMode {
  pub fn parse(name: &str) -> Result<StdioMode, String> {
    match name {
      "pipe" => Ok(StdioMode::Pipe),
      "inherit" => Ok(StdioMode::Inherit),
      "null" => Ok(StdioMode::Null),
      other => Err(format!(
        "unknown stdio mode '{}' (expected 'pipe', 'inherit', or 'null')",
        other
      )),
    }
  }

  fn to_stdio(self) -> Stdio {
    match self {
      StdioMode::Pipe => Stdio::piped(),
      StdioMode::Inherit => Stdio::inherit(),
      StdioMode::Null => Stdio::null(),
    }
  }
}

pub struct SpawnOptions {
  pub cwd: Option<String>,
  pub env: Vec<(String, String)>,
  pub env_replace: bool,
  pub stdin_mode: StdioMode,
  pub stdout_mode: StdioMode,
  pub stderr_mode: StdioMode,
  /// Runs the child on a pseudo-terminal instead of pipes.
  pub pty: Option<PtyOptions>,
  /// The most output kept for each stream before the child has to wait
  /// for a read. `None` keeps everything.
  pub max_buffer: Option<usize>,
  /// Gives the process a notifier socket that becomes readable whenever
  /// output arrives or a stream ends.
  pub notify: bool,
}

/// The size of a pseudo-terminal and the terminal modes to start it
/// with, by their POSIX names (`ECHO`, `ICANON`, `VINTR`, ...).
#[cfg_attr(not(unix), allow(dead_code))]
pub struct PtyOptions {
  pub cols: u16,
  pub rows: u16,
  pub modes: Vec<(String, u32)>,
}

impl Default for SpawnOptions {
  fn default() -> Self {
    SpawnOptions {
      cwd: None,
      env: Vec::new(),
      env_replace: false,
      stdin_mode: StdioMode::Inherit,
      stdout_mode: StdioMode::Pipe,
      stderr_mode: StdioMode::Pipe,
      pty: None,
      max_buffer: None,
      notify: false,
    }
  }
}

struct DrainState {
  data: Vec<u8>,
  /// Set once the reader thread hits EOF or an error; distinguishes
  /// "nothing buffered yet, keep waiting" from "nothing buffered and
  /// nothing ever will be again".
  finished: bool,
  /// The most bytes to keep before the reader thread waits for a read.
  limit: Option<usize>,
  /// Set once nothing can read this anymore. The reader thread then keeps
  /// reading the pipe and drops the output, so the child keeps running.
  abandoned: bool,
}

struct Drain {
  state: Arc<(Mutex<DrainState>, Condvar)>,
  // Not read again after spawn; kept only so the JoinHandle's own
  // Drop runs as part of this struct's, rather than being detached.
  #[allow(dead_code)]
  handle: JoinHandle<()>,
}

/// The writing end of a process's notifier. Each wake sends one byte;
/// the reader only needs to see the socket become readable, so a byte
/// that can't be sent because earlier ones are still unread is not lost
/// information.
pub struct Waker {
  writer: Mutex<std::net::TcpStream>,
}

impl Waker {
  fn wake(&self) {
    if let Ok(writer) = self.writer.lock() {
      let _ = (&*writer).write(&[1]);
    }
  }
}

/// A connected pair of loopback sockets: the writing end, set
/// non-blocking, and the reading end. Sockets rather than a pipe, so the
/// reading end can go on a `net.Poller` on every platform.
fn notifier_pair() -> std::io::Result<(std::net::TcpStream, std::net::TcpStream)> {
  let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
  let address = listener.local_addr()?;
  let writer = std::net::TcpStream::connect(address)?;
  let expected = writer.local_addr()?;

  loop {
    let (reader, peer) = listener.accept()?;
    // Anything else on this machine could have connected first.
    if peer == expected {
      writer.set_nonblocking(true)?;
      writer.set_nodelay(true)?;
      return Ok((writer, reader));
    }
  }
}

fn spawn_drain_with(
  mut reader: impl Read + Send + 'static,
  waker: Option<Arc<Waker>>,
  limit: Option<usize>,
) -> Drain {
  let state = Arc::new((
    Mutex::new(DrainState {
      data: Vec::new(),
      finished: false,
      limit,
      abandoned: false,
    }),
    Condvar::new(),
  ));
  let state2 = Arc::clone(&state);

  let handle = std::thread::spawn(move || {
    let mut chunk = [0u8; 8192];
    loop {
      match reader.read(&mut chunk) {
        Ok(0) | Err(_) => break,
        Ok(n) => {
          let (lock, cvar) = &*state2;
          let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
          if guard.abandoned {
            continue;
          }
          guard.data.extend_from_slice(&chunk[..n]);
          cvar.notify_all();
          if let Some(waker) = &waker {
            waker.wake();
          }
          while guard.limit.is_some_and(|most| guard.data.len() >= most) {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
          }
        },
      }
    }
    let (lock, cvar) = &*state2;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.finished = true;
    cvar.notify_all();
    drop(guard);
    if let Some(waker) = &waker {
      waker.wake();
    }
  });

  Drain { state, handle }
}

impl Drop for Drain {
  fn drop(&mut self) {
    let (lock, cvar) = &*self.state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.abandoned = true;
    guard.limit = None;
    guard.data = Vec::new();
    cvar.notify_all();
  }
}

impl Drain {
  /// Stops holding the child back. What an exited child left behind is
  /// no more than its pipe holds, and a read that waits for the end of
  /// the stream needs the reader thread to get there.
  fn lift_limit(&self) {
    let (lock, cvar) = &*self.state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.limit = None;
    cvar.notify_all();
  }

  /// Takes bytes off the front, which lets a waiting reader thread go on.
  fn take(guard: &mut DrainState, cvar: &Condvar, length: Option<usize>) -> Vec<u8> {
    let take = length.unwrap_or(guard.data.len()).min(guard.data.len());
    let taken = guard.data.drain(..take).collect();
    if guard.limit.is_some() {
      cvar.notify_all();
    }
    taken
  }

  /// Takes up to `length` bytes of what is buffered without waiting.
  /// `None` means the stream has ended and nothing is left.
  fn try_read(&self, length: Option<usize>) -> Option<Vec<u8>> {
    let (lock, cvar) = &*self.state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.data.is_empty() && guard.finished {
      return None;
    }
    Some(Self::take(&mut guard, cvar, length))
  }

  /// Blocks until at least one byte is available or the stream has
  /// hit EOF, then drains up to `length` bytes (everything currently
  /// buffered, if `length` is `None`). Returns an empty `Vec` only
  /// once EOF has genuinely been reached with nothing left buffered.
  ///
  /// Once the child has exited, everything it wrote is already in the
  /// pipe, but the reader thread may not have copied all of it out yet.
  /// With `exited` set this waits for the stream to end, or for `length`
  /// bytes, so a read after `wait()` sees the child's whole output.
  fn read(&self, length: Option<usize>, exited: bool) -> Vec<u8> {
    let (lock, cvar) = &*self.state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let enough = |g: &DrainState| match (exited, length) {
      (false, _) => !g.data.is_empty(),
      (true, Some(n)) => g.data.len() >= n,
      (true, None) => false,
    };
    while !guard.finished && !enough(&guard) {
      guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
    }
    Self::take(&mut guard, cvar, length)
  }
}

pub struct Process {
  child: Child,
  stdin: Option<Box<dyn Write + Send>>,
  stdout: Option<Drain>,
  stderr: Option<Drain>,
  /// The controlling side of the child's pseudo-terminal, kept for
  /// `resize()`.
  pty: Option<std::fs::File>,
  /// The reading end of the notifier, until `take_notifier()` hands it
  /// out.
  notifier: Option<std::net::TcpStream>,
  /// Set once `wait()` or `try_wait()` has seen the child exit.
  exited: bool,
}

/// The number to report for a finished child.
///
/// A process killed by a signal has no exit code of its own: on Unix
/// `ExitStatus::code()` is `None` for it, and the convention every
/// shell follows is 128 plus the signal number. Reporting `-1` instead
/// throws that away, and makes a child killed by SIGINT look identical
/// to one that could not be run at all.
///
/// It matters through a shell too, not only for a direct child.
/// `os.exec()` goes through `sh -c`, and the shells disagree: dash
/// translates a signal death into 128 + signum and exits normally,
/// while bash re-raises the signal and dies of it, so the same command
/// yields a code on Linux and nothing on macOS. Reading the signal
/// here makes both report the same thing.
pub fn exit_code_of(status: std::process::ExitStatus) -> i32 {
  if let Some(code) = status.code() {
    return code;
  }

  #[cfg(unix)]
  {
    use std::os::unix::process::ExitStatusExt;

    if let Some(signal) = status.signal() {
      return 128 + signal;
    }
  }

  -1
}

/// What `kill()` sends when the caller doesn't say. `SIGTERM`, which
/// is what the `kill(1)` command defaults to as well.
pub const DEFAULT_SIGNAL: i32 = 15;

/// The two things a signal number can mean on a platform that has no
/// signals.
///
/// Windows can do exactly two of the things `kill(2)` does: report
/// whether a process exists and can be opened, and end it. What it has
/// no counterpart for is the part that makes a signal a signal, namely
/// the target receiving a number and deciding for itself what to do
/// about it. The only delivery mechanism Windows offers,
/// `GenerateConsoleCtrlEvent`, addresses a console process group rather
/// than a process, and refuses to target a specific group with
/// `CTRL_C_EVENT` at all, so there is nothing to build a faithful
/// `kill(pid, SIGINT)` out of.
///
/// So the numbers divide into the ones that can be honoured exactly and
/// the ones that cannot be honoured at all, and the second kind raises
/// rather than quietly terminating instead. Asking to interrupt a
/// process means wanting it to get the chance to clean up; killing it
/// outright is a different outcome, not a near-enough one, and a caller
/// who would rather have the kill can ask for that by number.
#[cfg(windows)]
pub enum WindowsAction {
  /// Signal 0, the "does this exist and may I touch it" probe. Ends
  /// nothing.
  Probe,
  /// `SIGKILL` or `SIGTERM`: end the process, with the exit status a
  /// Unix caller would have seen for it.
  Terminate(u32),
}

/// Maps a Unix signal number onto what Windows can actually do about
/// it, or explains why it can't.
#[cfg(windows)]
pub fn windows_action(signal: i32) -> Result<WindowsAction, String> {
  const SIGKILL: i32 = 9;

  match signal {
    0 => Ok(WindowsAction::Probe),
    // `128 + signal` is the status a Unix shell reports for a process
    // killed by that signal, and a child that really was signalled
    // reports it here too. Using it means a script reading an exit code
    // sees one number rather than one per platform.
    SIGKILL | DEFAULT_SIGNAL => Ok(WindowsAction::Terminate(128 + signal as u32)),
    other => Err(format!(
      "signal {} cannot be delivered on Windows, which has no way to signal a process by id. \
       Only 0 (test that the process exists), 9 and 15 (terminate it) are supported here",
      other
    )),
  }
}

/// Sends `signal` to the process with id `pid`.
///
/// On Windows only two numbers mean anything, and every other one is
/// refused rather than quietly turned into a kill.
pub fn kill_pid(pid: i64, signal: i32) -> Result<(), String> {
  #[cfg(unix)]
  {
    let ret = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if ret != 0 {
      return Err(format!(
        "could not signal process {}: {}",
        pid,
        std::io::Error::last_os_error()
      ));
    }
    Ok(())
  }

  #[cfg(windows)]
  {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
      OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
      TerminateProcess, WaitForSingleObject,
    };

    let action = windows_action(signal)?;

    // Asked for no more rights than the action needs: a probe that
    // demanded `PROCESS_TERMINATE` would report "no such process" for
    // any process this one is merely not allowed to kill.
    let access = match action {
      WindowsAction::Probe => PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
      WindowsAction::Terminate(_) => PROCESS_TERMINATE,
    };

    unsafe {
      let handle = OpenProcess(access, 0, pid as u32);
      if handle.is_null() {
        return Err(format!(
          "could not signal process {}: {}",
          pid,
          std::io::Error::last_os_error()
        ));
      }

      // Formatted before `CloseHandle`, which would otherwise be the
      // last call to set the thread's error code.
      // A process that has exited still opens for as long as anything
      // holds a handle to it, so the probe asks whether it has ended.
      let result = match action {
        WindowsAction::Probe if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 => {
          Err(format!("could not signal process {}: it has exited", pid))
        },
        WindowsAction::Probe => Ok(()),
        WindowsAction::Terminate(status) if TerminateProcess(handle, status) == 0 => Err(format!(
          "could not terminate process {}: {}",
          pid,
          std::io::Error::last_os_error()
        )),
        WindowsAction::Terminate(_) => Ok(()),
      };

      CloseHandle(handle);
      result
    }
  }

  #[cfg(not(any(unix, windows)))]
  {
    let _ = (pid, signal);
    Err("kill() is not supported on this platform".to_string())
  }
}

impl Process {
  pub fn spawn(program: &str, args: &[String], opts: &SpawnOptions) -> Result<Process, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);

    if let Some(cwd) = &opts.cwd {
      cmd.current_dir(cwd);
    }
    if opts.env_replace {
      cmd.env_clear();
    }
    for (k, v) in &opts.env {
      cmd.env(k, v);
    }

    let (waker, notifier) = if opts.notify {
      let (writer, reader) =
        notifier_pair().map_err(|e| format!("could not create a process notifier: {}", e))?;
      (
        Some(Arc::new(Waker {
          writer: Mutex::new(writer),
        })),
        Some(reader),
      )
    } else {
      (None, None)
    };

    if let Some(pty) = &opts.pty {
      return spawn_on_pty(cmd, program, pty, waker, notifier, opts.max_buffer);
    }

    cmd.stdin(opts.stdin_mode.to_stdio());
    cmd.stdout(opts.stdout_mode.to_stdio());
    cmd.stderr(opts.stderr_mode.to_stdio());

    let mut child = cmd
      .spawn()
      .map_err(|e| format!("could not spawn '{}': {}", program, e))?;

    let stdin = child
      .stdin
      .take()
      .map(|w| Box::new(w) as Box<dyn Write + Send>);
    let stdout = child
      .stdout
      .take()
      .map(|r| spawn_drain_with(r, waker.clone(), opts.max_buffer));
    let stderr = child
      .stderr
      .take()
      .map(|r| spawn_drain_with(r, waker.clone(), opts.max_buffer));

    Ok(Process {
      child,
      stdin,
      stdout,
      stderr,
      pty: None,
      notifier,
      exited: false,
    })
  }

  /// Hands out the reading end of the notifier, once.
  pub fn take_notifier(&mut self) -> Option<std::net::TcpStream> {
    self.notifier.take()
  }

  pub fn has_pty(&self) -> bool {
    self.pty.is_some()
  }

  /// Tells the child its terminal has a new size.
  pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
    let Some(master) = &self.pty else {
      return Err("this process does not run on a pseudo-terminal".to_string());
    };
    resize_pty(master, cols, rows)
  }

  pub fn try_read_stdout(&self, length: Option<usize>) -> Result<Option<Vec<u8>>, String> {
    self
      .stdout
      .as_ref()
      .map(|d| d.try_read(length))
      .ok_or_else(|| "this process's stdout was not piped".to_string())
  }

  pub fn try_read_stderr(&self, length: Option<usize>) -> Result<Option<Vec<u8>>, String> {
    self
      .stderr
      .as_ref()
      .map(|d| d.try_read(length))
      .ok_or_else(|| "this process's stderr was not piped".to_string())
  }

  pub fn write_stdin(&mut self, data: &[u8]) -> Result<(), String> {
    match &mut self.stdin {
      Some(w) => w
        .write_all(data)
        .and_then(|_| w.flush())
        .map_err(|e| e.to_string()),
      None => Err("this process's stdin was not piped (or has already been closed)".to_string()),
    }
  }

  /// Drops the write half of stdin so the child sees EOF on it, the
  /// same way it would if the writing end of a real pipe were
  /// closed. Needed for any child that reads its own stdin until
  /// EOF: `Child`'s stdin pipe only actually closes when this
  /// `ChildStdin` value is dropped, and nothing else does that for
  /// the caller automatically.
  pub fn close_stdin(&mut self) {
    self.stdin = None;
  }

  pub fn read_stdout(&self, length: Option<usize>) -> Result<Vec<u8>, String> {
    self
      .stdout
      .as_ref()
      .map(|d| d.read(length, self.exited))
      .ok_or_else(|| "this process's stdout was not piped".to_string())
  }

  pub fn read_stderr(&self, length: Option<usize>) -> Result<Vec<u8>, String> {
    self
      .stderr
      .as_ref()
      .map(|d| d.read(length, self.exited))
      .ok_or_else(|| "this process's stderr was not piped".to_string())
  }

  fn mark_exited(&mut self) {
    self.exited = true;
    for drain in [&self.stdout, &self.stderr].into_iter().flatten() {
      drain.lift_limit();
    }
  }

  pub fn try_wait(&mut self) -> Result<Option<i32>, String> {
    match self.child.try_wait() {
      Ok(Some(status)) => {
        self.mark_exited();
        Ok(Some(exit_code_of(status)))
      },
      Ok(None) => Ok(None),
      Err(e) => Err(e.to_string()),
    }
  }

  /// `timeout_ms == None` waits indefinitely (like `Child::wait`);
  /// otherwise polls `try_wait` at a short interval up to the
  /// deadline. `std::process::Child` has no native timed wait, so a
  /// bounded poll loop is the standard dependency-free way to bolt
  /// one on.
  pub fn wait(&mut self, timeout_ms: Option<u64>) -> Result<Option<i32>, String> {
    let deadline = timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    let Some(deadline) = deadline else {
      let status = self.child.wait().map_err(|e| e.to_string())?;
      self.mark_exited();
      return Ok(Some(exit_code_of(status)));
    };

    loop {
      if let Some(code) = self.try_wait()? {
        return Ok(Some(code));
      }
      if Instant::now() >= deadline {
        return Ok(None);
      }
      std::thread::sleep(Duration::from_millis(5));
    }
  }

  #[cfg(unix)]
  pub fn kill(&mut self, signal: Option<i32>) -> Result<(), String> {
    let sig = signal.unwrap_or(DEFAULT_SIGNAL);
    let ret = unsafe { libc::kill(self.child.id() as libc::pid_t, sig) };
    if ret != 0 {
      return Err(format!(
        "could not signal the process: {}",
        std::io::Error::last_os_error()
      ));
    }
    Ok(())
  }

  #[cfg(windows)]
  pub fn kill(&mut self, signal: Option<i32>) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

    match windows_action(signal.unwrap_or(DEFAULT_SIGNAL))? {
      // Holding a `Child` is itself the answer: its handle keeps the
      // process record alive even after the process exits, so there is
      // nothing to go and ask.
      WindowsAction::Probe => Ok(()),
      WindowsAction::Terminate(status) => {
        // Through the child's own handle rather than its id. A pid can
        // be reused the moment the process behind it goes away; a
        // handle we are holding cannot.
        let handle = self.child.as_raw_handle() as _;
        if unsafe { TerminateProcess(handle, status) } == 0 {
          let error = std::io::Error::last_os_error();

          // Windows refuses to terminate a process that has already
          // exited, with "access denied". It ended, which is what was
          // asked for, as `Child::kill` treats it too.
          if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            return Ok(());
          }

          return Err(format!("could not terminate the process: {}", error));
        }
        Ok(())
      },
    }
  }

  #[cfg(not(any(unix, windows)))]
  pub fn kill(&mut self, signal: Option<i32>) -> Result<(), String> {
    let _ = signal;
    self.child.kill().map_err(|e| e.to_string())
  }

  pub fn pid(&self) -> u32 {
    self.child.id()
  }

  /// What a watcher waits on to learn this child has exited, without
  /// reaping it, so `wait()` still reads the exit status afterwards.
  pub fn follow_target(&self) -> Result<FollowTarget, String> {
    if self.exited {
      return Ok(FollowTarget::Exited);
    }

    #[cfg(unix)]
    return Ok(FollowTarget::Pid(self.child.id()));

    #[cfg(windows)]
    {
      use std::os::windows::io::AsRawHandle;
      use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
      use windows_sys::Win32::System::Threading::GetCurrentProcess;

      // A handle of the follower's own, since the `Child` closes its
      // handle when it is dropped and the follower may still be waiting.
      let mut copy: HANDLE = std::ptr::null_mut();
      let ok = unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(
          me,
          self.child.as_raw_handle() as _,
          me,
          &mut copy,
          0,
          0,
          DUPLICATE_SAME_ACCESS,
        )
      };

      if ok == 0 {
        return Err(format!(
          "could not follow the process: {}",
          std::io::Error::last_os_error()
        ));
      }

      return Ok(FollowTarget::Handle(copy as usize));
    }

    #[cfg(not(any(unix, windows)))]
    Err("following a process is not supported on this platform".to_string())
  }
}

// Pseudo-terminals

#[cfg(target_os = "linux")]
#[link(name = "util")]
unsafe extern "C" {}

#[cfg(unix)]
fn spawn_on_pty(
  mut cmd: Command,
  program: &str,
  options: &PtyOptions,
  waker: Option<Arc<Waker>>,
  notifier: Option<std::net::TcpStream>,
  max_buffer: Option<usize>,
) -> Result<Process, String> {
  use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
  use std::os::unix::process::CommandExt;

  let mut master: libc::c_int = -1;
  let mut slave: libc::c_int = -1;
  let mut size = libc::winsize {
    ws_row: options.rows,
    ws_col: options.cols,
    ws_xpixel: 0,
    ws_ypixel: 0,
  };

  let rc = unsafe {
    libc::openpty(
      &mut master,
      &mut slave,
      std::ptr::null_mut(),
      std::ptr::null_mut(),
      &mut size,
    )
  };
  if rc != 0 {
    return Err(format!(
      "could not open a pseudo-terminal: {}",
      std::io::Error::last_os_error()
    ));
  }

  let master = unsafe { OwnedFd::from_raw_fd(master) };
  let slave = unsafe { OwnedFd::from_raw_fd(slave) };

  // Other children spawned later must not inherit the controlling side.
  unsafe {
    libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
  }

  apply_terminal_modes(slave.as_raw_fd(), &options.modes)?;

  let duplicate = |fd: &OwnedFd| {
    fd.try_clone()
      .map_err(|e| format!("could not set up the pseudo-terminal: {}", e))
  };
  cmd.stdin(Stdio::from(duplicate(&slave)?));
  cmd.stdout(Stdio::from(duplicate(&slave)?));
  cmd.stderr(Stdio::from(duplicate(&slave)?));

  // The child starts a session of its own and takes the terminal as its
  // controlling terminal, which is what makes Ctrl+C on it reach the
  // child's process group.
  unsafe {
    cmd.pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(std::io::Error::last_os_error());
      }
      if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }

  let child = cmd
    .spawn()
    .map_err(|e| format!("could not spawn '{}': {}", program, e))?;
  drop(cmd);
  drop(slave);

  let reader = std::fs::File::from(duplicate(&master)?);
  let writer = std::fs::File::from(duplicate(&master)?);
  let master = std::fs::File::from(master);

  Ok(Process {
    child,
    stdin: Some(Box::new(writer)),
    stdout: Some(spawn_drain_with(reader, waker, max_buffer)),
    stderr: None,
    pty: Some(master),
    notifier,
    exited: false,
  })
}

#[cfg(not(unix))]
fn spawn_on_pty(
  _cmd: Command,
  _program: &str,
  _options: &PtyOptions,
  _waker: Option<Arc<Waker>>,
  _notifier: Option<std::net::TcpStream>,
  _max_buffer: Option<usize>,
) -> Result<Process, String> {
  Err("a pseudo-terminal is not available on this platform".to_string())
}

#[cfg(unix)]
fn resize_pty(master: &std::fs::File, cols: u16, rows: u16) -> Result<(), String> {
  use std::os::fd::AsRawFd;

  let size = libc::winsize {
    ws_row: rows,
    ws_col: cols,
    ws_xpixel: 0,
    ws_ypixel: 0,
  };
  let rc = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
  if rc == -1 {
    return Err(format!(
      "could not resize the terminal: {}",
      std::io::Error::last_os_error()
    ));
  }
  Ok(())
}

#[cfg(not(unix))]
fn resize_pty(_master: &std::fs::File, _cols: u16, _rows: u16) -> Result<(), String> {
  Err("a pseudo-terminal is not available on this platform".to_string())
}

/// Sets the terminal modes an SSH client asks for, by their POSIX names.
/// A name this platform has no equivalent for is skipped, as RFC 4254
/// allows.
#[cfg(unix)]
fn apply_terminal_modes(fd: libc::c_int, modes: &[(String, u32)]) -> Result<(), String> {
  if modes.is_empty() {
    return Ok(());
  }

  let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
  if unsafe { libc::tcgetattr(fd, &mut attrs) } != 0 {
    return Err(format!(
      "could not read the terminal settings: {}",
      std::io::Error::last_os_error()
    ));
  }

  for (name, value) in modes {
    let on = *value != 0;
    let set = |flags: &mut libc::tcflag_t, bit: libc::tcflag_t| {
      if on {
        *flags |= bit;
      } else {
        *flags &= !bit;
      }
    };
    let control = |attrs: &mut libc::termios, index: usize| {
      attrs.c_cc[index] = *value as libc::cc_t;
    };

    match name.as_str() {
      "VINTR" => control(&mut attrs, libc::VINTR),
      "VQUIT" => control(&mut attrs, libc::VQUIT),
      "VERASE" => control(&mut attrs, libc::VERASE),
      "VKILL" => control(&mut attrs, libc::VKILL),
      "VEOF" => control(&mut attrs, libc::VEOF),
      "VEOL" => control(&mut attrs, libc::VEOL),
      "VEOL2" => control(&mut attrs, libc::VEOL2),
      "VSTART" => control(&mut attrs, libc::VSTART),
      "VSTOP" => control(&mut attrs, libc::VSTOP),
      "VSUSP" => control(&mut attrs, libc::VSUSP),
      "VREPRINT" => control(&mut attrs, libc::VREPRINT),
      "VWERASE" => control(&mut attrs, libc::VWERASE),
      "VLNEXT" => control(&mut attrs, libc::VLNEXT),
      "VDISCARD" => control(&mut attrs, libc::VDISCARD),
      "IGNPAR" => set(&mut attrs.c_iflag, libc::IGNPAR),
      "PARMRK" => set(&mut attrs.c_iflag, libc::PARMRK),
      "INPCK" => set(&mut attrs.c_iflag, libc::INPCK),
      "ISTRIP" => set(&mut attrs.c_iflag, libc::ISTRIP),
      "INLCR" => set(&mut attrs.c_iflag, libc::INLCR),
      "IGNCR" => set(&mut attrs.c_iflag, libc::IGNCR),
      "ICRNL" => set(&mut attrs.c_iflag, libc::ICRNL),
      "IXON" => set(&mut attrs.c_iflag, libc::IXON),
      "IXANY" => set(&mut attrs.c_iflag, libc::IXANY),
      "IXOFF" => set(&mut attrs.c_iflag, libc::IXOFF),
      "IMAXBEL" => set(&mut attrs.c_iflag, libc::IMAXBEL),
      #[cfg(any(target_os = "linux", target_os = "macos"))]
      "IUTF8" => set(&mut attrs.c_iflag, libc::IUTF8),
      "ISIG" => set(&mut attrs.c_lflag, libc::ISIG),
      "ICANON" => set(&mut attrs.c_lflag, libc::ICANON),
      "ECHO" => set(&mut attrs.c_lflag, libc::ECHO),
      "ECHOE" => set(&mut attrs.c_lflag, libc::ECHOE),
      "ECHOK" => set(&mut attrs.c_lflag, libc::ECHOK),
      "ECHONL" => set(&mut attrs.c_lflag, libc::ECHONL),
      "NOFLSH" => set(&mut attrs.c_lflag, libc::NOFLSH),
      "TOSTOP" => set(&mut attrs.c_lflag, libc::TOSTOP),
      "IEXTEN" => set(&mut attrs.c_lflag, libc::IEXTEN),
      "ECHOCTL" => set(&mut attrs.c_lflag, libc::ECHOCTL),
      "ECHOKE" => set(&mut attrs.c_lflag, libc::ECHOKE),
      "PENDIN" => set(&mut attrs.c_lflag, libc::PENDIN),
      "OPOST" => set(&mut attrs.c_oflag, libc::OPOST),
      "ONLCR" => set(&mut attrs.c_oflag, libc::ONLCR),
      "OCRNL" => set(&mut attrs.c_oflag, libc::OCRNL),
      "ONOCR" => set(&mut attrs.c_oflag, libc::ONOCR),
      "ONLRET" => set(&mut attrs.c_oflag, libc::ONLRET),
      "CS7" if on => {
        attrs.c_cflag = (attrs.c_cflag & !libc::CSIZE) | libc::CS7;
      },
      "CS8" if on => {
        attrs.c_cflag = (attrs.c_cflag & !libc::CSIZE) | libc::CS8;
      },
      "PARENB" => set(&mut attrs.c_cflag, libc::PARENB),
      "PARODD" => set(&mut attrs.c_cflag, libc::PARODD),
      _ => {},
    }
  }

  if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attrs) } != 0 {
    return Err(format!(
      "could not apply the terminal settings: {}",
      std::io::Error::last_os_error()
    ));
  }
  Ok(())
}
