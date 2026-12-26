use std::time::Duration;

use kairos_core::http;
use reqwest::blocking::Client;

/// reqwest reads the system proxy once, when a client is built. After a connect failure or a timeout (a proxy that went
/// away or came up since) the client is built again, so the next attempt reads the setting afresh.
pub struct Fresh {
    client: http::Client,
    build: Box<dyn Fn() -> reqwest::Result<Client> + Send>,
    stale: bool,
}

impl Fresh {
    pub fn new(build: impl Fn() -> reqwest::Result<Client> + Send + 'static) -> reqwest::Result<Fresh> {
        Ok(Fresh { client: build()?.into(), build: Box::new(build), stale: false })
    }

    pub fn mark(&mut self) {
        self.stale = true;
    }

    pub fn get(&mut self) -> &Client {
        if self.stale && !http::crowded() {
            self.stale = false;
            if let Ok(client) = (self.build)() {
                self.client = client.into();
            }
        }
        &self.client
    }
}

pub fn client() -> reqwest::Result<Client> {
    Client::builder().timeout(Duration::from_secs(30)).user_agent(concat!("kairosd/", env!("CARGO_PKG_VERSION"))).build()
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::{Arc, Mutex};

    use reqwest::dns::{Name, Resolve, Resolving};

    use super::*;

    fn dead_port() -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        format!("http://{addr}")
    }

    #[test]
    fn dead_proxies_and_refused_connections_are_connect_failures() {
        let direct = client().unwrap().get(dead_port()).send().unwrap_err();
        assert!(direct.is_connect());
        let proxy = reqwest::Proxy::all(dead_port()).unwrap();
        let proxied = Client::builder().proxy(proxy).build().unwrap().get("http://kairos.invalid/").send().unwrap_err();
        assert!(proxied.is_connect());
        let other = Client::new().get("not a url").send().unwrap_err();
        assert!(!other.is_connect());
    }

    #[test]
    fn a_client_stuck_in_a_lookup_is_replaced_without_waiting_for_it() {
        struct Stuck(Mutex<Receiver<()>>);
        impl Resolve for Stuck {
            fn resolve(&self, _: Name) -> Resolving {
                let _ = self.0.lock().unwrap().recv();
                Box::pin(ready(Err("the test is over".into())))
            }
        }
        let (_until, over) = channel();
        let resolver = Arc::new(Stuck(Mutex::new(over)));
        let mut fresh = Fresh::new(move || {
            Client::builder().no_proxy().dns_resolver(resolver.clone()).timeout(Duration::from_millis(100)).build()
        })
        .unwrap();
        let (tx, tries) = channel();
        std::thread::spawn(move || {
            for _ in 0..3 {
                let _ = tx.send(fresh.get().get("http://kairos.invalid/").send().unwrap_err().is_timeout());
                fresh.mark();
            }
        });
        for _ in 0..3 {
            assert_eq!(tries.recv_timeout(Duration::from_secs(5)), Ok(true));
        }
    }

    #[test]
    fn a_marked_client_is_built_again_once() {
        let builds = Arc::new(AtomicUsize::new(0));
        let n = builds.clone();
        let mut fresh = Fresh::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
            Client::builder().build()
        })
        .unwrap();
        fresh.get();
        fresh.get();
        assert_eq!(builds.load(Ordering::Relaxed), 1);
        fresh.mark();
        fresh.get();
        fresh.get();
        assert_eq!(builds.load(Ordering::Relaxed), 2);
    }
}
