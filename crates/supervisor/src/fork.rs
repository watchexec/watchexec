//! Workaround for a crash when forking on macOS.

use std::ffi::c_int;

// SAFETY: this matches the declaration in `notify.h`, `bool notify_is_valid_token(int val)`, available
// since macOS 10.10 and part of libSystem, which is always linked. It is safe to call as it takes any
// integer, from any thread, and returns false for those which aren't registered tokens.
unsafe extern "C" {
	safe fn notify_is_valid_token(token: c_int) -> bool;
}

/// Wait for any initialisation of libnotify under way in another thread.
///
/// Spawning with a `pre_exec` hook, as sessions need, forks instead of using `posix_spawn`. macOS
/// then runs libnotify's fork handler in the child, which initialises the library if needed. If a
/// thread of the parent was part way through doing that, such as when starting `FSEvents`, the child
/// has the state it left behind but not the thread, and macOS kills it before it can run the command.
///
/// Any call which needs the library initialised will do: this one has no other effect.
pub fn prepare() {
	let _ = notify_is_valid_token(0);
}
