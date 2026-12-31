//! Many can open a store that does not exist yet at once.

use std::sync::Barrier;

use noxi_store::{LocalStore, LocalStoreConfig};

#[test]
fn many_can_create_a_store_at_once() {
	const THREADS: usize = 16;
	for _ in 0..100 {
		let dir = noxi_test_support::tempdir().unwrap();
		let start = Barrier::new(THREADS);
		std::thread::scope(|scope| {
			for _ in 0..THREADS {
				scope.spawn(|| {
					start.wait();
					LocalStore::open(LocalStoreConfig::with_root(dir.path())).unwrap()
				});
			}
		});
	}
}
