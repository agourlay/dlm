use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The file names being downloaded right now, each with the URL it comes from.
///
/// Two downloads writing to the same `.part` file corrupt each other, so a
/// link must claim its name before touching the disk.
#[derive(Default)]
pub struct InFlightNames {
    url_by_name: Mutex<HashMap<String, String>>,
}

impl InFlightNames {
    /// Claim `name`, or get the URL that holds it already.
    fn claim(&self, name: &str, url: &str) -> Result<NameClaim<'_>, String> {
        let key = Self::key(name);
        match self.lock().entry(key.clone()) {
            Entry::Occupied(holder) => Err(holder.get().clone()),
            Entry::Vacant(slot) => {
                slot.insert(url.to_string());
                Ok(NameClaim { names: self, key })
            }
        }
    }

    /// Windows and macOS file systems ignore case by default: `A.zip` and
    /// `a.zip` are one file there.
    fn key(name: &str) -> String {
        if cfg!(any(windows, target_os = "macos")) {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, String>> {
        // the map is never left half updated, so a poisoned lock is still good
        self.url_by_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Frees the name when dropped.
struct NameClaim<'a> {
    names: &'a InFlightNames,
    key: String,
}

impl Drop for NameClaim<'_> {
    fn drop(&mut self) {
        self.names.lock().remove(&self.key);
    }
}

/// What must survive from one attempt at a link to the next: the claim on its
/// file name - kept through the retry backoff, the `.part` being resumed
/// afterwards - and how far the download got.
pub struct LinkSession<'a> {
    names: &'a InFlightNames,
    claim: RefCell<Option<NameClaim<'a>>>,
    furthest: Cell<u64>,
    progressed: Cell<bool>,
}

impl<'a> LinkSession<'a> {
    pub fn new(names: &'a InFlightNames) -> Self {
        Self {
            names,
            claim: RefCell::new(None),
            furthest: Cell::new(0),
            progressed: Cell::new(false),
        }
    }

    /// Claim the file name for this link, or get the URL of the other link
    /// that holds it. Claiming again on a retry succeeds.
    pub fn claim_name(&self, name: &str, url: &str) -> Result<(), String> {
        let mut claim = self.claim.borrow_mut();
        if claim
            .as_ref()
            .is_some_and(|held| held.key == InFlightNames::key(name))
        {
            return Ok(());
        }
        // the server may name the file differently on a retry
        *claim = None;
        *claim = Some(self.names.claim(name, url)?);
        Ok(())
    }

    /// Record that the file on disk reached `size` bytes.
    ///
    /// Only getting further than any earlier attempt is progress: a server
    /// that makes every attempt start over and fail at the same point must
    /// still run out of retries.
    pub fn record_size(&self, size: u64) {
        if size > self.furthest.get() {
            self.furthest.set(size);
            self.progressed.set(true);
        }
    }

    /// Whether the download got further since the last call.
    pub fn take_progress(&self) -> bool {
        self.progressed.replace(false)
    }
}

#[cfg(test)]
mod link_session_tests {
    use super::*;

    const URL_A: &str = "https://a.example/x.bin";
    const URL_B: &str = "https://b.example/x.bin";

    #[test]
    fn a_claimed_name_is_refused_to_other_links() {
        let names = InFlightNames::default();
        let first = LinkSession::new(&names);
        let second = LinkSession::new(&names);
        assert_eq!(first.claim_name("x.bin", URL_A), Ok(()));
        assert_eq!(second.claim_name("x.bin", URL_B), Err(URL_A.to_string()));
        assert_eq!(second.claim_name("y.bin", URL_B), Ok(()));
    }

    #[test]
    fn a_retry_keeps_its_claim() {
        let names = InFlightNames::default();
        let link = LinkSession::new(&names);
        assert_eq!(link.claim_name("x.bin", URL_A), Ok(()));
        assert_eq!(link.claim_name("x.bin", URL_A), Ok(()));
    }

    #[test]
    fn names_are_freed_at_the_end_of_the_link_or_when_it_is_renamed() {
        let names = InFlightNames::default();
        let first = LinkSession::new(&names);
        let second = LinkSession::new(&names);
        first.claim_name("x.bin", URL_A).unwrap();
        first.claim_name("renamed.bin", URL_A).unwrap();
        assert_eq!(second.claim_name("x.bin", URL_B), Ok(()));
        drop(first);
        assert_eq!(second.claim_name("renamed.bin", URL_B), Ok(()));
    }

    #[test]
    fn only_getting_further_is_progress() {
        let names = InFlightNames::default();
        let link = LinkSession::new(&names);
        assert!(!link.take_progress());
        link.record_size(10);
        assert!(link.take_progress());
        assert!(!link.take_progress(), "progress is reported once");
        link.record_size(4);
        link.record_size(10);
        assert!(!link.take_progress(), "the same ground is no progress");
        link.record_size(11);
        assert!(link.take_progress());
    }
}
