use std::iter::once;

use jaq_core::{native::v, Native};
use jaq_json::Error;
use tracing::{debug, error, info, trace, warn};

use super::{macros::return_err, Fun};

macro_rules! log_action {
	($level:expr, $val:expr) => {
		let level = match jaq_std::ValT::as_utf8_bytes(&$level).map(std::str::from_utf8) {
			Some(Ok(level)) => level.to_ascii_lowercase(),
			_ => return_err!(Err(Error::str("invalid log level"))),
		};
		match level.as_str() {
			"trace" => trace!("jaq: {}", $val),
			"debug" => debug!("jaq: {}", $val),
			"info" => info!("jaq: {}", $val),
			"warn" => warn!("jaq: {}", $val),
			"error" => error!("jaq: {}", $val),
			_ => return_err!(Err(Error::str("invalid log level"))),
		}
	};
}

pub fn funs() -> [Fun; 3] {
	[
		(
			"log",
			v(1),
			Native::new(|(mut ctx, val)| {
				let level = ctx.pop_var();
				log_action!(level, val);

				// passthrough
				Box::new(once(Ok(val)))
			})
			.with_update(|(mut ctx, val), update| {
				let level = ctx.pop_var();
				log_action!(level, val);
				update(val)
			}),
		),
		(
			"printout",
			v(0),
			Native::new(|(_, val)| {
				println!("{val}");
				Box::new(once(Ok(val)))
			})
			.with_update(|(_, val), update| {
				println!("{val}");
				update(val)
			}),
		),
		(
			"printerr",
			v(0),
			Native::new(|(_, val)| {
				eprintln!("{val}");
				Box::new(once(Ok(val)))
			})
			.with_update(|(_, val), update| {
				eprintln!("{val}");
				update(val)
			}),
		),
	]
}
