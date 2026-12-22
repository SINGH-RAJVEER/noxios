//! Lets a caller follow the network fetches of an evaluation.
//!
//! CppNix reports most fetches only through human-readable notices. The
//! native system commands need to know when a source fetch starts, ends and
//! fails, so every HTTP request and Git transfer passes through [`observed`].
//! Without an observer it only runs the fetch.
//!
//! A fetch that fails is not reported at once: the caller may still fall
//! back to a cached copy, and then the fetch did no harm. It is reported as
//! [recovered](recovered) when the caller does, and as failed when another
//! fetch starts on the same thread or [`settle_failed_fetches`] is called.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::ThreadId;

use noxi_flakeref::error::Result;

/// Receives the start and the end of every network fetch.
pub trait FetchObserver: Send + Sync {
	/// `url` has no user information.
	fn started(&self, id: u64, url: &str);
	/// `bytes` is the size of the response when it is known.
	fn finished(&self, id: u64, bytes: Option<u64>, error: Option<&str>);
	/// The fetch failed, but a cached copy was used instead; `warning` says
	/// so in words.
	fn recovered(&self, id: u64, warning: &str) {
		let _ = warning;
		self.finished(id, None, None);
	}
}

static OBSERVER: RwLock<Option<Arc<dyn FetchObserver>>> = RwLock::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// A failed fetch whose caller has not yet decided what to do about it.
struct Pending {
	observer: Arc<dyn FetchObserver>,
	id: u64,
	error: String,
}

static PENDING: Mutex<Option<HashMap<ThreadId, Pending>>> = Mutex::new(None);

fn take_pending(thread: Option<ThreadId>) -> Vec<Pending> {
	let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
	let Some(map) = pending.as_mut() else {
		return Vec::new();
	};
	match thread {
		Some(thread) => map.remove(&thread).into_iter().collect(),
		None => map.drain().map(|(_, pending)| pending).collect(),
	}
}

fn report_failed(pending: Vec<Pending>) {
	for Pending {
		observer,
		id,
		error,
	} in pending
	{
		observer.finished(id, None, Some(&error));
	}
}

/// Report this process's fetches to `observer`, or to nobody.
pub fn set_fetch_observer(observer: Option<Arc<dyn FetchObserver>>) {
	settle_failed_fetches();
	*OBSERVER.write().unwrap_or_else(|e| e.into_inner()) = observer;
}

/// Report the failed fetches that nobody recovered from as failed.
pub fn settle_failed_fetches() {
	report_failed(take_pending(None));
}

/// The fetch that just failed on this thread was replaced by a cached copy.
/// True when an observer was told, with `warning`; otherwise the caller
/// prints the warning itself.
pub(crate) fn recovered(warning: &str) -> bool {
	let pending = take_pending(Some(std::thread::current().id()));
	let told = !pending.is_empty();
	for Pending { observer, id, .. } in pending {
		observer.recovered(id, warning);
	}
	told
}

/// `url` without the user name and password it may carry.
pub fn without_credentials(url: &str) -> String {
	let Some((scheme, rest)) = url.split_once("://") else {
		return url.to_owned();
	};
	let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
	match authority.rsplit_once('@') {
		Some((user, _)) => format!("{scheme}://{}", &rest[user.len() + 1..]),
		None => url.to_owned(),
	}
}

/// Run `fetch`, reporting it to the observer if there is one. `outcome`
/// reads the transferred size, or why a completed exchange still failed.
pub(crate) fn observed<T>(
	url: &str,
	outcome: impl FnOnce(&T) -> std::result::Result<Option<u64>, String>,
	fetch: impl FnOnce() -> Result<T>,
) -> Result<T> {
	let observer = OBSERVER.read().unwrap_or_else(|e| e.into_inner()).clone();
	let Some(observer) = observer else {
		return fetch();
	};
	let thread = std::thread::current().id();
	// The last failure on this thread was not recovered from.
	report_failed(take_pending(Some(thread)));
	let id = NEXT.fetch_add(1, Ordering::Relaxed);
	observer.started(id, &without_credentials(url));
	let result = fetch();
	let error = match &result {
		Ok(value) => match outcome(value) {
			Ok(bytes) => {
				observer.finished(id, bytes, None);
				return result;
			}
			Err(error) => error,
		},
		Err(error) => error.to_string(),
	};
	PENDING
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get_or_insert_with(HashMap::new)
		.insert(
			thread,
			Pending {
				observer,
				id,
				error,
			},
		);
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn credentials_are_not_reported() {
		assert_eq!(
			without_credentials("https://user:secret@example.org/a@b"),
			"https://example.org/a@b"
		);
		assert_eq!(
			without_credentials("https://example.org/a@b"),
			"https://example.org/a@b"
		);
		assert_eq!(without_credentials("/srv/repo"), "/srv/repo");
	}
}
