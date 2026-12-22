//! Lets a caller follow the network fetches of an evaluation.
//!
//! CppNix reports most fetches only through human-readable notices. The
//! native system commands need to know when a source fetch starts, ends and
//! fails, so every HTTP request and Git transfer passes through [`observed`].
//! Without an observer it only runs the fetch.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use noxi_flakeref::error::Result;

/// Receives the start and the end of every network fetch.
pub trait FetchObserver: Send + Sync {
	/// `url` has no user information.
	fn started(&self, id: u64, url: &str);
	/// `bytes` is the size of the response when it is known.
	fn finished(&self, id: u64, bytes: Option<u64>, error: Option<&str>);
}

static OBSERVER: RwLock<Option<Arc<dyn FetchObserver>>> = RwLock::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Report this process's fetches to `observer`, or to nobody.
pub fn set_fetch_observer(observer: Option<Arc<dyn FetchObserver>>) {
	*OBSERVER.write().unwrap_or_else(|e| e.into_inner()) = observer;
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
	let id = NEXT.fetch_add(1, Ordering::Relaxed);
	observer.started(id, &without_credentials(url));
	let result = fetch();
	match &result {
		Ok(value) => match outcome(value) {
			Ok(bytes) => observer.finished(id, bytes, None),
			Err(error) => observer.finished(id, None, Some(&error)),
		},
		Err(error) => observer.finished(id, None, Some(&error.to_string())),
	}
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
