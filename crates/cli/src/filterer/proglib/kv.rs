use std::{
	iter::once,
	sync::{Arc, OnceLock},
};

use dashmap::DashMap;
use jaq_core::{native::v, Native};
use jaq_json::Val;

use super::Fun;

// jaq values are only Send + Sync with jaq-json's `sync` feature, which this relies on.
type KvStore = Arc<DashMap<String, Val>>;
fn kv_store() -> KvStore {
	static KV_STORE: OnceLock<KvStore> = OnceLock::new();
	KV_STORE.get_or_init(KvStore::default).clone()
}

pub fn funs() -> [Fun; 3] {
	[
		(
			"kv_clear",
			v(0),
			Native::new(|(_, val)| {
				let kv = kv_store();
				kv.clear();
				Box::new(once(Ok(val)))
			}),
		),
		(
			"kv_store",
			v(1),
			Native::new(|(mut ctx, val)| {
				let kv = kv_store();

				let key = ctx.pop_var().to_string();
				kv.insert(key, val.clone());
				Box::new(once(Ok(val)))
			}),
		),
		(
			"kv_fetch",
			v(1),
			Native::new(|(mut ctx, _)| {
				let kv = kv_store();
				let key = ctx.pop_var().to_string();

				Box::new(once(Ok(kv
					.get(&key)
					.map_or(Val::Null, |val| val.value().clone()))))
			}),
		),
	]
}
