//! The key-value store and clock, behind one indirection.
//!
//! Under `cfg(test)` these resolve to an in-process fake instead of the host.
//! Some invariants in `workflow` are about the order two writes land in, and
//! about what a retry reads when the first lands and the second does not.
//! Neither is visible from outside the store, so without a fake store they
//! cannot be tested at all — which is how the approval write order came to be
//! documented by a comment that no longer matched the code.
//!
//! The store, the clock and HTTP are faked. Signing is not: a test that
//! reaches a signature stops there, so the tests this enables drive the
//! state machine up to the point a ceremony would be staged. The HTTP fake
//! answers by request body and logs every request, so a test can show both
//! what a venue reading refused and that a path made no reading at all.

#[cfg(test)]
pub use fake::*;
#[cfg(not(test))]
pub use real::*;

#[cfg(not(test))]
mod real {
    use petal::{HttpRequest, HttpResponse, SdkError};

    pub fn store_get(key: &str, max_bytes: usize) -> Result<Vec<u8>, SdkError> {
        petal::sdk::store_get(key, max_bytes)
    }
    pub fn store_put(key: &str, value: &[u8], secret: bool) -> Result<(), SdkError> {
        petal::sdk::store_put(key, value, secret)
    }
    pub fn store_put_new(key: &str, value: &[u8], secret: bool) -> Result<(), SdkError> {
        petal::sdk::store_put_new(key, value, secret)
    }
    pub fn store_del(key: &str) -> Result<(), SdkError> {
        petal::sdk::store_del(key)
    }
    pub fn store_list(prefix: &str, max_bytes: usize) -> Result<Vec<String>, SdkError> {
        petal::sdk::store_list(prefix, max_bytes)
    }
    pub fn now_ms() -> u64 {
        petal::sdk::now_ms()
    }
    pub fn http_fetch(req: &HttpRequest, max_bytes: usize) -> Result<HttpResponse, SdkError> {
        petal::sdk::http_fetch(req, max_bytes)
    }
}

#[cfg(test)]
mod fake {
    use petal::{HostStatus, HttpRequest, HttpResponse, SdkError};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// A canned HTTP answer: status and body, or a transport failure.
    type FakeHttpAnswer = Result<(u16, Vec<u8>), String>;

    #[derive(Default)]
    pub struct FakeHost {
        values: BTreeMap<String, Vec<u8>>,
        /// Any write whose key contains this fails, standing in for a store
        /// that accepted one write of a pair and not the other.
        fail_writes_matching: Option<String>,
        now_ms: u64,
        /// Canned answers, matched in order by a substring of the request
        /// body; a request nothing matches is a transport error.
        http_responses: Vec<(String, FakeHttpAnswer)>,
        /// Every request made, as (url, body).
        http_requests: Vec<(String, Vec<u8>)>,
    }

    thread_local! {
        static HOST: RefCell<FakeHost> = RefCell::new(FakeHost {
            now_ms: 1_700_000_000_000,
            ..FakeHost::default()
        });
    }

    fn with<T>(f: impl FnOnce(&mut FakeHost) -> T) -> T {
        HOST.with(|host| f(&mut host.borrow_mut()))
    }

    /// Empties the store. Each test starts from here; the fake is
    /// thread-local, so tests do not share it.
    pub fn test_reset() {
        with(|host| {
            host.values.clear();
            host.fail_writes_matching = None;
            host.http_responses.clear();
            host.http_requests.clear();
        });
    }

    /// Answers every request whose body contains `body_contains` with
    /// `status` and `body`. Earlier registrations win.
    pub fn test_http_respond(body_contains: &str, status: u16, body: &[u8]) {
        with(|host| {
            host.http_responses
                .push((body_contains.to_owned(), Ok((status, body.to_vec()))))
        });
    }

    /// Fails every request whose body contains `body_contains` at the
    /// transport, as an unreachable host would.
    pub fn test_http_fail(body_contains: &str, message: &str) {
        with(|host| {
            host.http_responses
                .push((body_contains.to_owned(), Err(message.to_owned())))
        });
    }

    /// The requests made since the last reset, as (url, body).
    pub fn test_http_requests() -> Vec<(String, Vec<u8>)> {
        with(|host| host.http_requests.clone())
    }

    pub fn http_fetch(req: &HttpRequest, _max_bytes: usize) -> Result<HttpResponse, SdkError> {
        with(|host| {
            host.http_requests.push((req.url.clone(), req.body.clone()));
            let body = String::from_utf8_lossy(&req.body);
            let answer = host
                .http_responses
                .iter()
                .find(|(needle, _)| body.contains(needle.as_str()))
                .map(|(_, answer)| answer.clone());
            match answer {
                Some(Ok((status, body))) => Ok(HttpResponse {
                    status,
                    headers: Vec::new(),
                    body,
                }),
                Some(Err(message)) => Err(SdkError::Message(message)),
                None => Err(SdkError::Message(format!(
                    "no fake HTTP response registered for {} {body}",
                    req.url
                ))),
            }
        })
    }

    /// Makes every write whose key contains `needle` fail.
    pub fn test_fail_writes_matching(needle: Option<&str>) {
        with(|host| host.fail_writes_matching = needle.map(str::to_owned));
    }

    fn refuse(host: &FakeHost, key: &str) -> bool {
        host.fail_writes_matching
            .as_ref()
            .is_some_and(|needle| key.contains(needle.as_str()))
    }

    pub fn store_get(key: &str, _max_bytes: usize) -> Result<Vec<u8>, SdkError> {
        with(|host| {
            host.values
                .get(key)
                .cloned()
                .ok_or(SdkError::Host(HostStatus::NotFound))
        })
    }

    pub fn store_put(key: &str, value: &[u8], _secret: bool) -> Result<(), SdkError> {
        with(|host| {
            if refuse(host, key) {
                return Err(SdkError::Message(format!("injected write failure: {key}")));
            }
            host.values.insert(key.to_owned(), value.to_vec());
            Ok(())
        })
    }

    /// Create-only, as the host's is: an existing key is refused. The lost
    /// race in `owner_nonce` depends on this.
    pub fn store_put_new(key: &str, value: &[u8], _secret: bool) -> Result<(), SdkError> {
        with(|host| {
            if host.values.contains_key(key) {
                return Err(SdkError::Host(HostStatus::Invalid));
            }
            if refuse(host, key) {
                return Err(SdkError::Message(format!("injected write failure: {key}")));
            }
            host.values.insert(key.to_owned(), value.to_vec());
            Ok(())
        })
    }

    pub fn store_del(key: &str) -> Result<(), SdkError> {
        with(|host| {
            host.values.remove(key);
            Ok(())
        })
    }

    pub fn store_list(prefix: &str, _max_bytes: usize) -> Result<Vec<String>, SdkError> {
        with(|host| {
            Ok(host
                .values
                .keys()
                .filter(|key| key.starts_with(prefix))
                .cloned()
                .collect())
        })
    }

    pub fn now_ms() -> u64 {
        with(|host| host.now_ms)
    }
}
