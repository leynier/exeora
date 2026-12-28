//! A stand-in for the system keychain of Linux, with nothing in it. It answers
//! like one, until it is told to wait for a person.

use std::{
    collections::HashMap,
    future::pending,
    os::unix::net::UnixListener,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use zbus::{
    Guid, blocking::connection::Builder, interface, zvariant::OwnedObjectPath, zvariant::Value,
};

#[derive(Clone, Default)]
pub struct Keychain {
    waits: Arc<AtomicBool>,
    asked: Arc<AtomicUsize>,
}

impl Keychain {
    /// Listens as a session bus of its own, with only the keychain on it.
    pub fn listen(bus: &Path) -> Self {
        let keychain = Self::default();
        let listener = UnixListener::bind(bus).unwrap();
        let answering = keychain.clone();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming().map_while(Result::ok) {
                let peer = Builder::async_io_unix_stream(stream)
                    .server(Guid::generate())
                    .unwrap()
                    .p2p()
                    .serve_at("/org/freedesktop/DBus", Bus)
                    .unwrap()
                    .serve_at("/org/freedesktop/secrets", answering.clone())
                    .unwrap()
                    .build();
                open.extend(peer);
            }
        });
        keychain
    }

    pub fn wait_for_a_person(&self) {
        self.waits.store(true, Ordering::SeqCst);
    }

    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

struct Bus;

#[interface(name = "org.freedesktop.DBus")]
impl Bus {
    fn hello(&self) -> &str {
        ":1.1"
    }

    fn add_match(&self, _rule: &str) {}

    fn remove_match(&self, _rule: &str) {}

    fn get_name_owner(&self, _name: &str) -> &str {
        ":1.2"
    }

    fn start_service_by_name(&self, _name: &str, _flags: u32) -> u32 {
        2
    }
}

#[interface(name = "org.freedesktop.Secret.Service")]
impl Keychain {
    /// Any key will do, because no secret is ever sent.
    fn open_session(
        &self,
        _algorithm: &str,
        _input: Value<'_>,
    ) -> (Value<'static>, OwnedObjectPath) {
        let session = "/org/freedesktop/secrets/session/1";
        (Value::from(vec![7_u8; 128]), session.try_into().unwrap())
    }

    async fn search_items(
        &self,
        _attributes: HashMap<String, String>,
    ) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.waits.load(Ordering::SeqCst) {
            pending::<()>().await;
        }
        (Vec::new(), Vec::new())
    }
}
