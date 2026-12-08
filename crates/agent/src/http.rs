use std::time::Duration;

use reqwest::blocking::Client;

/// reqwest reads the system proxy once, when a client is built. After a connect failure or a timeout (a proxy that went
/// away or came up since) the client is built again, so the next attempt reads the setting afresh.
pub struct Fresh {
    client: Client,
    build: Box<dyn Fn() -> reqwest::Result<Client> + Send>,
    stale: bool,
}

impl Fresh {
    pub fn new(build: impl Fn() -> reqwest::Result<Client> + Send + 'static) -> reqwest::Result<Fresh> {
        Ok(Fresh { client: build()?, build: Box::new(build), stale: false })
    }

    pub fn mark(&mut self) {
        self.stale = true;
    }

    pub fn get(&mut self) -> &Client {
        if std::mem::take(&mut self.stale) {
            if let Ok(client) = (self.build)() {
                self.client = client;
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
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
