macro_rules! return_err {
	($err:expr) => {
		return Box::new(once($err.map_err(Into::into)))
	};
}
pub(crate) use return_err;

/// Get the text of a string value, or fail with a type error.
macro_rules! text_or_err {
	($val:expr, $expected:literal) => {
		match jaq_std::ValT::as_utf8_bytes(&$val).map(std::str::from_utf8) {
			Some(Ok(text)) => text.to_owned(),
			_ => return_err!(Err(jaq_json::Error::str(format!(
				concat!("expected ", $expected, " but got {}"),
				$val
			)))),
		}
	};
}
pub(crate) use text_or_err;
