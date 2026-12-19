//! Event source for keyboard input and related events
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_priority_channel as priority;
use tokio::{
	spawn,
	sync::{mpsc, oneshot},
};
use tracing::trace;
use watchexec_events::{Event, KeyCode, Keyboard, Modifiers, Priority, Source, Tag};

use crate::{
	error::{CriticalError, RuntimeError},
	Config,
};

/// Launch the keyboard event worker.
///
/// While you can run several, you should only have one.
///
/// Sends keyboard events via to the provided 'events' channel
pub async fn worker(
	config: Arc<Config>,
	errors: mpsc::Sender<RuntimeError>,
	events: priority::Sender<Event, Priority>,
) -> Result<(), CriticalError> {
	// The close channel ends a watcher; the done channel is sent once that watcher
	// has restored the terminal, so the next watcher starts from cooked mode.
	let mut current: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)> = None;
	let mut config_watch = config.watch();
	loop {
		config_watch.next().await;
		let want_keyboard = config.keyboard_events.get();
		if want_keyboard {
			// if we want to watch stdin and we're not already watching it then spawn a task to
			// watch it
			if current.is_none() {
				let (close_s, close_r) = oneshot::channel::<()>();
				let (done_s, done_r) = oneshot::channel::<()>();

				spawn(watch_stdin(errors.clone(), events.clone(), close_r, done_s));
				current = Some((close_s, done_r));
			}
		} else if let Some((close_s, done_r)) = current.take() {
			// if we don't want to watch stdin but we are already watching it then send a close
			// signal to end the watching, and wait for the terminal to be restored before
			// another watcher may be spawned
			// ignore send error as if channel is closed watch is already gone
			close_s.send(()).ok();
			// ignore done error (watcher panicked): the terminal state is unknown either way
			let _ = done_r.await;
		}
	}
}

#[cfg(unix)]
mod raw_mode {
	use std::os::fd::AsRawFd;
	use std::sync::Arc;

	/// Original termios, restored when the last clone is dropped.
	struct RawMode {
		fd: i32,
		original: libc::termios,
	}

	impl Drop for RawMode {
		fn drop(&mut self) {
			// SAFETY: tcsetattr takes an arbitrary integer fd and a valid pointer to
			// a termios, and reports failure by return value. The fd and the
			// tcgetattr-written original it restores are those stored by enter().
			unsafe {
				libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
			}
		}
	}

	/// Shared raw-mode guard.
	///
	/// Clones share one restore. The stdin reader holds a clone until it leaves
	/// `read`, so cooked mode is not restored underneath a blocked read.
	pub struct RawModeGuard {
		mode: Arc<RawMode>,
	}

	impl Clone for RawModeGuard {
		fn clone(&self) -> Self {
			Self {
				mode: Arc::clone(&self.mode),
			}
		}
	}

	impl RawModeGuard {
		/// Switch stdin to raw mode. Returns None if stdin is not a TTY.
		pub fn enter() -> Option<Self> {
			let fd = std::io::stdin().as_raw_fd();
			// SAFETY: isatty, tcgetattr, cfmakeraw, and tcsetattr take an arbitrary
			// integer fd and a valid pointer to a termios, and report failure by
			// return value, which is checked before proceeding. The zeroed termios
			// is a valid value because all its fields are integer types. Every
			// constructed guard stores the tcgetattr-written original termios,
			// which the last clone's Drop restores.
			unsafe {
				if libc::isatty(fd) == 0 {
					return None;
				}
				let mut original: libc::termios = std::mem::zeroed();
				if libc::tcgetattr(fd, &mut original) != 0 {
					return None;
				}
				let mut raw = original;
				libc::cfmakeraw(&mut raw);
				// Re-enable output post-processing so \n still maps to \r\n
				raw.c_oflag |= libc::OPOST;
				// Non-blocking reads: return after 100ms if no input available.
				// This ensures the tokio blocking thread doesn't park forever,
				// allowing graceful shutdown when the close signal is received.
				raw.c_cc[libc::VMIN] = 0;
				raw.c_cc[libc::VTIME] = 1;
				if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
					return None;
				}
				Some(Self {
					mode: Arc::new(RawMode { fd, original }),
				})
			}
		}
	}
}

#[cfg(windows)]
mod raw_mode {
	use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
	use windows_sys::Win32::System::Console::{
		GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
		ENABLE_PROCESSED_INPUT, STD_INPUT_HANDLE,
	};

	/// Stored original console mode to restore on drop.
	pub struct RawModeGuard {
		handle: HANDLE,
		original_mode: u32,
	}

	// SAFETY: the stored HANDLE is the process-wide stdin console handle, and
	// Win32 console handles are not thread-affine, so the guard moves with its
	// future between executor threads and the GetConsoleMode/SetConsoleMode
	// calls in Drop stay valid. The worker serialises watchers, so at most one
	// guard exists at a time and console modes are not mutated concurrently.
	unsafe impl Send for RawModeGuard {}

	impl RawModeGuard {
		/// Switch stdin to raw-like mode. Returns None if stdin is not a console.
		pub fn enter() -> Option<Self> {
			// SAFETY: GetConsoleMode and SetConsoleMode take the process-wide
			// console handle and a valid pointer to a u32 mode, and report failure
			// by return value, which is checked before proceeding. GetStdHandle's
			// result is checked for both invalid values before use. Every
			// constructed guard stores the GetConsoleMode-written original mode,
			// which Drop restores.
			unsafe {
				let handle = GetStdHandle(STD_INPUT_HANDLE);
				if handle == INVALID_HANDLE_VALUE || handle.is_null() {
					return None;
				}
				let mut original_mode: u32 = 0;
				if GetConsoleMode(handle, &mut original_mode) == 0 {
					return None;
				}
				// Disable line input, echo, and Ctrl+C signal processing
				let raw_mode = original_mode
					& !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
				if SetConsoleMode(handle, raw_mode) == 0 {
					return None;
				}
				Some(Self {
					handle,
					original_mode,
				})
			}
		}
	}

	impl Drop for RawModeGuard {
		fn drop(&mut self) {
			// SAFETY: SetConsoleMode takes the process-wide console handle and the
			// GetConsoleMode-written original mode stored by enter(), and reports
			// failure by return value.
			unsafe {
				SetConsoleMode(self.handle, self.original_mode);
			}
		}
	}
}

/// Sets the reader cancel flag when the watcher task is dropped.
struct CancelReader(Arc<AtomicBool>);

impl Drop for CancelReader {
	fn drop(&mut self) {
		self.0.store(true, Ordering::Release);
	}
}

fn read_stdin(stdin: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
	#[cfg(all(test, unix))]
	if let Some(result) = read_hook::poll() {
		return result;
	}
	stdin.read(buffer)
}

fn byte_to_keyboard(byte: u8) -> Option<Keyboard> {
	match byte {
		// Ctrl-C / Ctrl-D
		3 | 4 => Some(Keyboard::Eof),
		// Enter (byte 13, before Ctrl range to avoid overlap)
		13 => Some(Keyboard::Key {
			key: KeyCode::Enter,
			modifiers: Modifiers::default(),
		}),
		// Ctrl+letter (1-26 excluding 3,4,13 handled above)
		b @ 1..=26 => Some(Keyboard::Key {
			key: KeyCode::Char((b + b'a' - 1) as char),
			modifiers: Modifiers {
				ctrl: true,
				..Default::default()
			},
		}),
		27 => Some(Keyboard::Key {
			key: KeyCode::Escape,
			modifiers: Modifiers::default(),
		}),
		b if char::from(b).is_ascii_graphic() || b == b' ' => Some(Keyboard::Key {
			key: KeyCode::Char(char::from(b)),
			modifiers: Modifiers::default(),
		}),
		_ => None,
	}
}

async fn watch_stdin(
	errors: mpsc::Sender<RuntimeError>,
	events: priority::Sender<Event, Priority>,
	close_r: oneshot::Receiver<()>,
	done: oneshot::Sender<()>,
) -> Result<(), CriticalError> {
	// Use an AtomicBool to signal the blocking reader to stop.
	// This avoids tokio::io::stdin() which uses blocking threads that can't be
	// interrupted, causing the process to hang on shutdown (issue #1017).
	let cancel = Arc::new(AtomicBool::new(false));
	let cancel_clone = Arc::clone(&cancel);
	// Dropping the watcher (runtime shutdown aborts it) must still stop the
	// reader. The explicit store below covers the close path; this covers the
	// task being dropped before that store runs.
	let _cancel_on_drop = CancelReader(Arc::clone(&cancel));

	// Raw mode is entered out here so the terminal can be restored before
	// `done` is sent. On Unix the reader holds a clone of the guard until it
	// leaves `read`: restoring cooked mode under a blocked read makes macOS
	// wait for a newline, so the reader never observes cancellation and
	// shutdown hangs (#1152). That read times out (VTIME) within 100ms.
	// Windows reads do not time out, so the guard stays on this task and is
	// dropped without waiting; waiting there would stall restarts until the
	// next key (#1133).
	#[cfg(any(unix, windows))]
	let raw_guard = raw_mode::RawModeGuard::enter();
	#[cfg(any(unix, windows))]
	let is_raw = raw_guard.is_some();
	#[cfg(not(any(unix, windows)))]
	let is_raw = false;
	#[cfg(unix)]
	let raw_for_reader = raw_guard.clone();

	let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>, ()>>(16);

	// Spawn a blocking task that reads stdin directly
	let reader = tokio::task::spawn_blocking(move || {
		#[cfg(unix)]
		let _raw_hold = raw_for_reader;

		let mut stdin = std::io::stdin().lock();
		let mut buffer = [0u8; 10];

		while !cancel_clone.load(Ordering::Acquire) {
			match read_stdin(&mut stdin, &mut buffer) {
				Ok(0) => {
					// EOF or VTIME timeout with no data
					// With VMIN=0/VTIME=1, this is a timeout - just loop and check cancel
					if is_raw {
						continue;
					}

					// Real EOF in non-raw mode
					let _ = tx.blocking_send(Ok(vec![]));
					break;
				}
				Ok(n) => {
					if tx.blocking_send(Ok(buffer[..n].to_vec())).is_err() {
						break;
					}
				}
				Err(_) => {
					let _ = tx.blocking_send(Err(()));
					break;
				}
			}
		}
	});

	// Wait for either data from stdin or the close signal
	tokio::select! {
		_ = async {
			'read: while let Some(result) = rx.recv().await {
				match result {
					Ok(bytes) if bytes.is_empty() => {
						// EOF
						let _ = send_event(errors.clone(), events.clone(), Keyboard::Eof).await;
						break;
					}
					Ok(bytes) => {
						for &byte in &bytes {
							if let Some(key) = byte_to_keyboard(byte) {
								let is_eof = matches!(key, Keyboard::Eof);
								let _ = send_event(errors.clone(), events.clone(), key).await;
								if is_eof {
									break 'read;
								}
							}
						}
					}
					Err(()) => break,
				}
			}
		} => {}
		_ = close_r => {}
	}

	// Always signal the blocking thread to stop when we exit.
	cancel.store(true, Ordering::Release);
	// Unblock a reader stuck sending into a full channel. A reader blocked in
	// `read` is not woken by this; the Unix raw-mode read returns via VTIME.
	drop(rx);

	#[cfg(unix)]
	{
		// Release this task's clone. The reader holds the other until `read`
		// returns, and the last drop restores cooked mode. Joining when raw
		// mode is active waits for that restore before `done` is sent, so the
		// next watcher still starts from cooked mode. If this task is aborted
		// during the join, the reader keeps raw mode until it leaves `read`.
		drop(raw_guard);
		if is_raw {
			reader.await.ok();
		}
	}
	#[cfg(not(unix))]
	{
		drop(reader);
		// Windows: restore without waiting. See the comment where the guard is
		// entered.
		#[cfg(windows)]
		drop(raw_guard);
	}

	// Ignore send error: if the worker is gone, nobody waits for completion.
	done.send(()).ok();

	Ok(())
}

async fn send_event(
	errors: mpsc::Sender<RuntimeError>,
	events: priority::Sender<Event, Priority>,
	msg: Keyboard,
) -> Result<(), CriticalError> {
	let tags = vec![Tag::Source(Source::Keyboard), Tag::Keyboard(msg)];

	let event = Event {
		tags,
		metadata: Default::default(),
	};

	trace!(?event, "processed keyboard input into event");
	if let Err(err) = events.send(event, Priority::Normal).await {
		errors
			.send(RuntimeError::EventChannelSend {
				ctx: "keyboard",
				err,
			})
			.await?;
	}

	Ok(())
}

/// Test double for the blocking stdin read.
///
/// The real macOS failure is a `read` that does not return once cooked mode is
/// restored underneath it. This gate holds the reader inside `read` so a test
/// can observe that ordering on any Unix host.
#[cfg(all(test, unix))]
mod read_hook {
	use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
	use std::sync::Arc;

	pub struct Gate {
		pub in_read: AtomicBool,
		pub release: AtomicBool,
	}

	impl Gate {
		pub fn new() -> Arc<Self> {
			Arc::new(Self {
				in_read: AtomicBool::new(false),
				release: AtomicBool::new(false),
			})
		}

		fn block(&self) -> usize {
			self.in_read.store(true, Ordering::SeqCst);
			while !self.release.load(Ordering::SeqCst) {
				std::thread::sleep(std::time::Duration::from_millis(5));
			}
			self.in_read.store(false, Ordering::SeqCst);
			0
		}
	}

	static GATE: AtomicPtr<Gate> = AtomicPtr::new(std::ptr::null_mut());

	pub fn install(gate: &Arc<Gate>) {
		let raw = Arc::into_raw(Arc::clone(gate)) as *mut Gate;
		let prev = GATE.swap(raw, Ordering::SeqCst);
		if !prev.is_null() {
			// SAFETY: `prev` was produced by `Arc::into_raw` in an earlier `install`.
			drop(unsafe { Arc::from_raw(prev) });
		}
	}

	pub fn clear() {
		let prev = GATE.swap(std::ptr::null_mut(), Ordering::SeqCst);
		if !prev.is_null() {
			// SAFETY: `prev` was produced by `Arc::into_raw` in `install`.
			drop(unsafe { Arc::from_raw(prev) });
		}
	}

	pub fn poll() -> Option<std::io::Result<usize>> {
		let ptr = GATE.load(Ordering::SeqCst);
		if ptr.is_null() {
			return None;
		}
		// SAFETY: `ptr` was produced by `Arc::into_raw`. The installing test
		// keeps another `Arc` alive for the whole read, and this increment
		// holds a clone until `block` returns.
		let gate = unsafe {
			Arc::increment_strong_count(ptr);
			Arc::from_raw(ptr)
		};
		Some(Ok(gate.block()))
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::sync::atomic::Ordering;
	use std::time::Duration;

	use async_priority_channel as priority;
	use tokio::sync::{mpsc, oneshot};
	use tokio::time::{sleep, timeout};
	use watchexec_events::{Event, Priority};

	use super::read_hook::Gate;
	use super::watch_stdin;

	/// stdin swapped for a pty slave, restored when the test ends.
	struct PtyStdin {
		saved: i32,
		master: i32,
		slave: i32,
		gate: std::sync::Arc<Gate>,
	}

	impl Drop for PtyStdin {
		fn drop(&mut self) {
			self.gate.release.store(true, Ordering::SeqCst);
			super::read_hook::clear();
			// SAFETY: the descriptors were obtained from `dup` and `openpty`
			// below, and `dup2` restores the saved stdin onto fd 0.
			unsafe {
				libc::dup2(self.saved, libc::STDIN_FILENO);
				libc::close(self.saved);
				libc::close(self.master);
				libc::close(self.slave);
			}
		}
	}

	fn stdin_is_canonical() -> bool {
		// SAFETY: `tcgetattr` writes a termios through a valid pointer and
		// reports failure by return value. A zeroed termios is valid to
		// overwrite because every field is an integer.
		unsafe {
			let mut termios = std::mem::zeroed();
			if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) != 0 {
				return false;
			}
			termios.c_lflag & libc::ICANON != 0
		}
	}

	fn attach_pty(gate: std::sync::Arc<Gate>) -> PtyStdin {
		let mut master: i32 = 0;
		let mut slave: i32 = 0;
		// SAFETY: `openpty` writes two new descriptors through these pointers.
		// Null termios and winsize select the implementation defaults.
		let rc = unsafe {
			libc::openpty(
				&mut master,
				&mut slave,
				std::ptr::null_mut(),
				std::ptr::null_mut(),
				std::ptr::null_mut(),
			)
		};
		assert_eq!(rc, 0, "openpty failed");
		// SAFETY: `dup` duplicates stdin. `dup2` makes the pty slave fd 0 for
		// the keyboard reader, which always reads process stdin.
		let saved = unsafe { libc::dup(libc::STDIN_FILENO) };
		assert!(saved >= 0, "dup stdin failed");
		let rc = unsafe { libc::dup2(slave, libc::STDIN_FILENO) };
		assert_eq!(rc, libc::STDIN_FILENO, "dup2 stdin failed");
		PtyStdin {
			saved,
			master,
			slave,
			gate,
		}
	}

	#[tokio::test]
	async fn raw_mode_lasts_until_the_stdin_read_returns() {
		let gate = Gate::new();
		super::read_hook::install(&gate);
		let _pty = attach_pty(std::sync::Arc::clone(&gate));
		assert!(
			stdin_is_canonical(),
			"pty slave was not in cooked mode before the watcher started"
		);

		let (events, _event_rx) = priority::bounded::<Event, Priority>(8);
		let (errors, _error_rx) = mpsc::channel(8);
		let (close_s, close_r) = oneshot::channel();
		let (done_s, mut done_r) = oneshot::channel();
		let task = tokio::spawn(watch_stdin(errors, events, close_r, done_s));

		let mut started = false;
		for _ in 0..200 {
			if gate.in_read.load(Ordering::SeqCst) {
				started = true;
				break;
			}
			sleep(Duration::from_millis(10)).await;
		}
		assert!(started, "stdin reader did not enter read");
		assert!(!stdin_is_canonical(), "stdin was not switched to raw mode");

		close_s
			.send(())
			.expect("keyboard watcher dropped its close signal");

		let mut finished_while_reading = false;
		for _ in 0..50 {
			sleep(Duration::from_millis(10)).await;
			match done_r.try_recv() {
				Ok(()) => {
					finished_while_reading = true;
					break;
				}
				Err(oneshot::error::TryRecvError::Empty) => {}
				Err(oneshot::error::TryRecvError::Closed) => {
					panic!("keyboard watcher dropped the completion signal");
				}
			}
		}
		let canonical_while_reading = stdin_is_canonical();
		assert!(
			!finished_while_reading && !canonical_while_reading,
			"keyboard watcher ended the raw-mode read early: finished={finished_while_reading}, canonical={canonical_while_reading}"
		);

		gate.release.store(true, Ordering::SeqCst);
		timeout(Duration::from_secs(5), done_r)
			.await
			.expect("timed out waiting for the keyboard watcher to finish")
			.expect("keyboard watcher dropped the completion signal");
		timeout(Duration::from_secs(5), task)
			.await
			.expect("timed out waiting for the keyboard task")
			.expect("keyboard task panicked")
			.expect("keyboard watcher failed");
		assert!(
			stdin_is_canonical(),
			"terminal was not restored to cooked mode"
		);
	}
}
