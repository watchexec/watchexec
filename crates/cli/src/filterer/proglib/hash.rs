use std::{fs::File, io::Read, iter::once};

use jaq_core::{native::v, Native};
use jaq_json::Val;
use tracing::{debug, error};

use super::{
	macros::{return_err, text_or_err},
	Fun,
};

pub fn funs() -> [Fun; 2] {
	[
		(
			"hash",
			v(0),
			Native::new(|(_, val)| {
				let string = text_or_err!(val, "string");

				Box::new(once(Ok(Val::from(
					blake3::hash(string.as_bytes()).to_hex().to_string(),
				))))
			}),
		),
		(
			"file_hash",
			v(0),
			Native::new(|(_, val)| {
				let path = text_or_err!(val, "string");

				Box::new(once(Ok(match File::open(&path) {
					Ok(mut file) => {
						const BUFFER_SIZE: usize = 1024 * 1024;
						let mut hasher = blake3::Hasher::new();
						let mut buf = vec![0; BUFFER_SIZE];
						while let Ok(bytes) = file.read(&mut buf) {
							debug!("jaq: read {bytes} bytes from {path:?}");
							if bytes == 0 {
								break;
							}
							hasher.update(&buf[..bytes]);
							buf = vec![0; BUFFER_SIZE];
						}

						Val::from(hasher.finalize().to_hex().to_string())
					}
					Err(err) => {
						error!("jaq: failed to open file {path:?}: {err:?}");
						Val::Null
					}
				})))
			}),
		),
	]
}
