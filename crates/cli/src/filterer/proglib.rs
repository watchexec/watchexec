use jaq_core::{data::HasLut, native, Compiler, DataT, Lut};
use jaq_json::Val;
use jaq_std::input::{self, HasInputs, Inputs};

mod file;
mod hash;
mod kv;
mod macros;
mod output;

/// The kind of data filter programs run on: jaq values, with no inputs beyond the event.
pub struct DataKind;

impl DataT for DataKind {
	type V<'a> = Val;
	type Data<'a> = &'a Data<'a>;
}

/// Data available to filters while a program runs.
pub struct Data<'a> {
	pub lut: &'a Lut<DataKind>,
	pub inputs: Inputs<'a, Val>,
}

impl<'a> HasLut<'a, DataKind> for &'a Data<'a> {
	fn lut(&self) -> &'a Lut<DataKind> {
		self.lut
	}
}

impl<'a> HasInputs<'a, Val> for &'a Data<'a> {
	fn inputs(&self) -> Inputs<'a, Val> {
		self.inputs
	}
}

pub type Filter = jaq_core::Filter<DataKind>;
type Fun = native::Fun<DataKind>;

pub fn jaq_lib<'s>() -> Compiler<&'s str, DataKind> {
	let input = input::funs::<DataKind>()
		.into_vec()
		.into_iter()
		.map(native::run::<DataKind>);

	Compiler::default().with_funs(
		jaq_core::funs()
			.chain(jaq_std::funs())
			.chain(jaq_json::funs())
			.chain(input)
			.chain(file::funs())
			.chain(hash::funs())
			.chain(kv::funs())
			.chain(output::funs()),
	)
}
