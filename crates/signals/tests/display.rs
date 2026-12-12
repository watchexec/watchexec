#![cfg(unix)]

use watchexec_signals::Signal;

#[test]
fn displays_custom_signals_by_name() {
	assert_eq!(Signal::Custom(4).to_string(), "SIGILL");
	assert_eq!(Signal::Custom(0).to_string(), "0");
	assert_eq!(Signal::Custom(9999).to_string(), "9999");
}
