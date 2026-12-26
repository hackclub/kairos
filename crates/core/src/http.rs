//! Dropping reqwest's blocking client waits, without a limit, for its runtime thread, and that one for every DNS lookup
//! still running. A lookup that never returns took the thread that let the client go with it.

use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use reqwest::blocking;

const MAX_LEAVING: usize = 16;

static LEAVING: AtomicUsize = AtomicUsize::new(0);

/// A blocking client that is let go on a thread of its own. Responses keep it alive too, so finish them first.
pub struct Client(Option<blocking::Client>);

impl From<blocking::Client> for Client {
    fn from(client: blocking::Client) -> Client {
        Client(Some(client))
    }
}

impl Deref for Client {
    type Target = blocking::Client;

    fn deref(&self) -> &blocking::Client {
        self.0.as_ref().expect("only taken by drop")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Leaked when the thread can't start, as dropping it here could hang.
        let Some(client) = self.0.take().map(ManuallyDrop::new) else { return };
        LEAVING.fetch_add(1, Ordering::Relaxed);
        let _ = thread::Builder::new().name("http-drop".into()).spawn(move || {
            drop(ManuallyDrop::into_inner(client));
            LEAVING.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// So many clients are stuck on their way out that another one would only add to the threads they hold.
pub fn crowded() -> bool {
    LEAVING.load(Ordering::Relaxed) >= MAX_LEAVING
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use reqwest::dns::{Name, Resolve, Resolving};

    use super::*;

    struct Stuck(Mutex<Receiver<()>>);

    impl Resolve for Stuck {
        fn resolve(&self, _: Name) -> Resolving {
            let _ = self.0.lock().unwrap().recv();
            Box::pin(ready(Err("the test is over".into())))
        }
    }

    #[test]
    fn a_lookup_that_never_returns_does_not_hold_the_thread_that_drops_the_client() {
        let (_until, over) = channel();
        let resolver = Arc::new(Stuck(Mutex::new(over)));
        let client = blocking::Client::builder().no_proxy().dns_resolver(resolver).timeout(Duration::from_millis(100)).build().unwrap();
        let client = Client::from(client);
        assert!(client.get("http://kairos.invalid/").send().unwrap_err().is_timeout());
        let (tx, dropped) = channel();
        thread::spawn(move || {
            drop(client);
            let _ = tx.send(());
        });
        assert!(dropped.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
