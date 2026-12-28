//! The sign-in that is saved on this machine, and the one that is in use.
//!
//! The system keychain can be locked, be gone, or wait for a person who is not
//! there. None of that says that somebody signed out. So what cannot be read
//! has not changed as far as is known, and nothing that somebody waits for is
//! held up by the keychain for long.

use super::{ACCOUNT, SERVICE, StoredCredentials};
use crate::config::credential_fallback_path;
use anyhow::{Result, anyhow};
use keyring::Entry;
use std::{
    io::ErrorKind,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

/// How long the keychain may take when there is a sign-in to go on with.
const PATIENCE: Duration = Duration::from_secs(2);

/// A keychain that could not be read may have asked a person, who said no and
/// does not want to be asked at every look and every try to connect.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(30);

/// Where a sign-in is saved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Kept {
    Keychain,
    File,
}

enum Saved {
    Here(StoredCredentials, Kept),
    Nowhere,
    /// Not in the file, and the keychain does not say.
    Unreadable,
}

pub(super) trait Keychain: Send + Sync {
    fn read(&self) -> keyring::Result<String>;
    fn delete(&self);
}

struct SystemKeychain;

impl Keychain for SystemKeychain {
    fn read(&self) -> keyring::Result<String> {
        Entry::new(SERVICE, ACCOUNT)?.get_password()
    }

    fn delete(&self) {
        if let Ok(entry) = Entry::new(SERVICE, ACCOUNT) {
            let _ = entry.delete_credential();
        }
    }
}

struct Places {
    keychain: Box<dyn Keychain>,
    /// None for the one of this machine.
    file: Option<PathBuf>,
    ask_again_after: Duration,
    /// When the keychain could not be read, if that was so the last time.
    unreadable: Mutex<Option<Instant>>,
}

impl Places {
    fn of_this_machine() -> Self {
        Self {
            keychain: Box::new(SystemKeychain),
            file: None,
            ask_again_after: ASK_AGAIN_AFTER,
            unreadable: Mutex::default(),
        }
    }

    fn file(&self) -> Result<PathBuf> {
        match &self.file {
            Some(file) => Ok(file.clone()),
            None => credential_fallback_path(),
        }
    }

    fn read_keychain(&self) -> keyring::Result<String> {
        let asked = self.unreadable.lock().ok().and_then(|at| *at);
        if asked.is_some_and(|at| at.elapsed() < self.ask_again_after) {
            return Err(keyring::Error::NoStorageAccess("asked a moment ago".into()));
        }
        let read = self.keychain.read();
        if let Ok(mut unreadable) = self.unreadable.lock() {
            let answered = matches!(read, Ok(_) | Err(keyring::Error::NoEntry));
            *unreadable = (!answered).then(Instant::now);
        }
        read
    }

    fn look_up(&self) -> Result<Saved> {
        let in_keychain = self.read_keychain();
        if let Ok(value) = &in_keychain
            && !value.is_empty()
        {
            return Ok(Saved::Here(serde_json::from_str(value)?, Kept::Keychain));
        }
        match crate::private::read(&self.file()?, 16 * 1024) {
            Ok(bytes) => Ok(Saved::Here(serde_json::from_slice(&bytes)?, Kept::File)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(match in_keychain {
                Ok(_) | Err(keyring::Error::NoEntry) => Saved::Nowhere,
                Err(_) => Saved::Unreadable,
            }),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether this sign-in is still where it was. None when that place cannot
    /// be read.
    fn holds(&self, used: &StoredCredentials, kept: Kept) -> Option<bool> {
        let saved: StoredCredentials = match kept {
            Kept::Keychain => match self.read_keychain() {
                Ok(value) => serde_json::from_str(&value).ok()?,
                Err(keyring::Error::NoEntry) => return Some(false),
                Err(_) => return self.is_another_in_file(used).then_some(false),
            },
            Kept::File => match crate::private::read(&self.file().ok()?, 16 * 1024) {
                Ok(bytes) => serde_json::from_slice(&bytes).ok()?,
                Err(error) if error.kind() == ErrorKind::NotFound => return Some(false),
                Err(_) => return None,
            },
        };
        Some(saved == *used)
    }

    /// Whoever signs in while the keychain does not take it is saved in the
    /// file, which is not there as long as the keychain does.
    fn is_another_in_file(&self, used: &StoredCredentials) -> bool {
        self.holds(used, Kept::File) == Some(false) && self.file().is_ok_and(|file| file.exists())
    }

    /// Deletes this sign-in, and not one that was saved since.
    fn delete(&self, used: &StoredCredentials, kept: Kept) {
        if self.holds(used, kept) != Some(true) {
            return;
        }
        match kept {
            Kept::Keychain => self.keychain.delete(),
            Kept::File => {
                if let Ok(file) = self.file() {
                    let _ = crate::private::remove(&file);
                }
            }
        }
    }
}

pub(super) struct SignIn {
    places: Arc<Places>,
    /// The one that the token in memory came from.
    used: Mutex<Option<(StoredCredentials, Kept)>>,
    /// Held while a place is being looked at. One that waits for a person is
    /// not asked again and again.
    turn: Arc<AsyncMutex<()>>,
    /// The one who has the turn was too slow for somebody already.
    stuck: AtomicBool,
}

impl SignIn {
    pub(super) fn of_this_machine() -> Self {
        Self::kept_in(Places::of_this_machine())
    }

    fn kept_in(places: Places) -> Self {
        Self {
            places: Arc::new(places),
            used: Mutex::default(),
            turn: Arc::default(),
            stuck: AtomicBool::new(false),
        }
    }

    pub(super) fn remember(&self, credentials: StoredCredentials, kept: Kept) {
        self.set(Some((credentials, kept)));
    }

    pub(super) fn forget(&self) {
        self.set(None);
    }

    fn set(&self, value: Option<(StoredCredentials, Kept)>) {
        if let Ok(mut used) = self.used.lock() {
            *used = value;
        }
    }

    fn used(&self) -> Option<(StoredCredentials, Kept)> {
        self.used.lock().ok().and_then(|used| used.clone())
    }

    /// The sign-in to get a token with: the saved one, or the one in use when
    /// what is saved cannot be read. None when nobody is signed in.
    pub(super) async fn current(&self) -> Result<Option<(StoredCredentials, Kept)>> {
        let used = self.used();
        let saved = match &used {
            Some(_) => self.ask_for_a_while(Places::look_up).await,
            None => Some(
                self.ask(Places::look_up)
                    .await
                    .ok_or_else(|| anyhow!("Could not read the saved sign-in."))?,
            ),
        };
        match saved.transpose()? {
            Some(Saved::Here(credentials, kept)) => Ok(Some((credentials, kept))),
            Some(Saved::Nowhere) => Ok(None),
            Some(Saved::Unreadable) | None => Ok(used),
        }
    }

    /// Whether the one in use is still the saved one, if that can be known now.
    pub(super) async fn is_unchanged(&self) -> Option<bool> {
        let Some((used, kept)) = self.used() else {
            return Some(true);
        };
        if kept == Kept::File {
            // Does not have to wait until a keychain that hangs is done.
            return self.places.holds(&used, kept);
        }
        let asked = used.clone();
        let holds = self.ask_for_a_while(move |places| places.holds(&asked, kept));
        match holds.await {
            Some(holds) => holds,
            // The keychain hangs, and somebody may have signed in without it.
            None => self.places.is_another_in_file(&used).then_some(false),
        }
    }

    /// The gateway does not take this one any more.
    pub(super) async fn refused(&self, credentials: StoredCredentials, kept: Kept) {
        self.forget();
        self.ask_for_a_while(move |places| places.delete(&credentials, kept))
            .await;
    }

    /// None when there is no answer in time. One that hangs costs that time
    /// once, and not again at every try to connect.
    async fn ask_for_a_while<T: Send + 'static>(
        &self,
        what: impl FnOnce(&Places) -> T + Send + 'static,
    ) -> Option<T> {
        if self.stuck.load(Ordering::SeqCst) && self.turn.try_lock().is_err() {
            return None;
        }
        let answer = tokio::time::timeout(PATIENCE, self.ask(what)).await;
        if answer.is_err() {
            self.stuck.store(true, Ordering::SeqCst);
        }
        answer.ok().flatten()
    }

    /// Runs something that may wait for a person, on a thread that nothing
    /// waits for when the process ends. It goes on when nobody waits any more.
    async fn ask<T: Send + 'static>(
        &self,
        what: impl FnOnce(&Places) -> T + Send + 'static,
    ) -> Option<T> {
        let turn = self.turn.clone().lock_owned().await;
        self.stuck.store(false, Ordering::SeqCst);
        let places = self.places.clone();
        let (tell, told) = oneshot::channel();
        std::thread::Builder::new()
            .name("saved-sign-in".to_owned())
            .spawn(move || {
                let answer = what(&places);
                drop(turn);
                let _ = tell.send(answer);
            })
            .ok()?;
        told.await.ok()
    }
}

pub(super) fn load() -> Result<Option<StoredCredentials>> {
    Ok(match Places::of_this_machine().look_up()? {
        Saved::Here(credentials, _) => Some(credentials),
        Saved::Nowhere | Saved::Unreadable => None,
    })
}

#[cfg(test)]
pub(crate) mod stand_in {
    #[cfg(unix)]
    use super::{Kept, StoredCredentials};
    use super::{Keychain, Places, SignIn};
    #[cfg(unix)]
    use crate::auth::AuthManager;
    use std::{
        path::Path,
        sync::{Arc, Condvar, Mutex},
        time::Duration,
    };

    /// Shorter than the real one, so that no test waits for that.
    const ASK_AGAIN_AFTER: Duration = Duration::from_secs(5);

    #[derive(Clone, PartialEq)]
    pub(crate) enum Mode {
        Holds(String),
        Empty,
        /// It is locked and does not ask, or it is not there.
        Unreadable,
        /// It asks a person, who does not answer.
        Waits,
    }

    pub(crate) struct State {
        pub(crate) mode: Mode,
        pub(crate) reads: usize,
    }

    /// A keychain that does what a test says.
    #[derive(Clone)]
    pub(crate) struct Ring(Arc<(Mutex<State>, Condvar)>);

    impl Ring {
        pub(crate) fn new(mode: Mode) -> Self {
            Self(Arc::new((
                Mutex::new(State { mode, reads: 0 }),
                Condvar::new(),
            )))
        }

        pub(crate) fn set(&self, mode: Mode) {
            self.0.0.lock().unwrap().mode = mode;
            self.0.1.notify_all();
        }

        pub(crate) fn mode(&self) -> Mode {
            self.0.0.lock().unwrap().mode.clone()
        }

        pub(crate) fn reads(&self) -> usize {
            self.0.0.lock().unwrap().reads
        }

        /// Somebody who is signed in through this keychain, with no gateway.
        #[cfg(unix)]
        pub(crate) fn signed_in(folder: &Path) -> (Self, AuthManager) {
            let issuer = "http://127.0.0.1:9".to_owned();
            let used = StoredCredentials {
                refresh_token: "one".to_owned(),
                issuer: issuer.clone(),
            };
            let ring = Self::new(Mode::Holds(serde_json::to_string(&used).unwrap()));
            let mut auth = AuthManager::new(issuer, reqwest::Client::new());
            auth.sign_in = ring.sign_in(folder);
            auth.sign_in.remember(used, Kept::Keychain);
            (ring, auth)
        }

        pub(in crate::auth) fn sign_in(&self, folder: &Path) -> SignIn {
            SignIn::kept_in(Places {
                keychain: Box::new(self.clone()),
                file: Some(folder.join("credentials.json")),
                ask_again_after: ASK_AGAIN_AFTER,
                unreadable: Mutex::default(),
            })
        }
    }

    impl Keychain for Ring {
        fn read(&self) -> keyring::Result<String> {
            let mut state = self.0.0.lock().unwrap();
            state.reads += 1;
            while state.mode == Mode::Waits {
                state = self.0.1.wait(state).unwrap();
            }
            match &state.mode {
                Mode::Holds(value) => Ok(value.clone()),
                Mode::Empty => Err(keyring::Error::NoEntry),
                _ => Err(keyring::Error::NoStorageAccess("locked".into())),
            }
        }

        fn delete(&self) {
            self.set(Mode::Empty);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::{Mode, Ring};
    use crate::auth::{AuthManager, NotSignedIn};
    use axum::{Json, Router, http::StatusCode, routing};
    use serde_json::json;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };
    use tempfile::TempDir;

    /// Longer than the patience with the keychain, and far from for ever.
    const SOON: Duration = Duration::from_secs(20);

    struct Fixture {
        auth: AuthManager,
        ring: Ring,
        other: Mode,
        refuse: Arc<AtomicBool>,
        refreshed: Arc<AtomicUsize>,
        home: TempDir,
    }

    impl Fixture {
        /// Signed in through the keychain, with a token that is good for so
        /// many seconds.
        async fn signed_in(token_for: u64) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let gateway = format!("http://{}", listener.local_addr().unwrap());
            let refuse = Arc::new(AtomicBool::new(false));
            let refreshed = Arc::new(AtomicUsize::new(0));
            let client = json!({
                "clientId": "cli", "scopes": [],
                "authorizationEndpoint": format!("{gateway}/oauth/authorize"),
                "tokenEndpoint": format!("{gateway}/oauth/token"),
            });
            let (refusing, count) = (refuse.clone(), refreshed.clone());
            let token = move || async move {
                if refusing.load(Ordering::SeqCst) {
                    return (StatusCode::BAD_REQUEST, Json(json!({})));
                }
                let number = count.fetch_add(1, Ordering::SeqCst);
                let token = format!("token {number}");
                let body = json!({ "access_token": token, "expires_in": token_for });
                (StatusCode::OK, Json(body))
            };
            let app = Router::new()
                .route(
                    "/oauth/cli-client",
                    routing::get(|| async move { Json(client) }),
                )
                .route("/oauth/token", routing::post(token));
            tokio::spawn(async move { axum::serve(listener, app).await });

            let of = |token: &str| {
                Mode::Holds(json!({ "refreshToken": token, "issuer": gateway }).to_string())
            };
            let other = of("two");
            let ring = Ring::new(of("one"));
            let home = tempfile::tempdir().unwrap();
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut auth = AuthManager::new(gateway, http);
            auth.sign_in = ring.sign_in(home.path());
            auth.access_token().await.unwrap();
            Self {
                auth,
                ring,
                other,
                refuse,
                refreshed,
                home,
            }
        }

        fn refreshed(&self) -> usize {
            self.refreshed.load(Ordering::SeqCst)
        }

        /// The keychain does not take it, so it is in the file.
        fn sign_in_as_another(&self) {
            let Mode::Holds(other) = &self.other else {
                unreachable!()
            };
            let file = self.home.path().join("credentials.json");
            crate::private::write(&file, other.as_bytes(), 0o600).unwrap();
        }

        async fn is_not_signed_in(&self) -> bool {
            let token = tokio::time::timeout(SOON, self.auth.access_token()).await;
            let error = token.expect("an answer in time").unwrap_err();
            error.is::<NotSignedIn>()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Lets go of a thread that still waits.
            self.ring.set(Mode::Unreadable);
        }
    }

    #[tokio::test]
    async fn a_keychain_that_cannot_be_read_does_not_sign_out() {
        // With a token that is still good, and with one that is not.
        for token_for in [3600, 1] {
            let fixture = Fixture::signed_in(token_for).await;
            fixture.ring.set(Mode::Unreadable);
            assert_eq!(fixture.auth.is_same_sign_in().await, None);
            fixture.auth.access_token().await.unwrap();
            let refreshed = if token_for == 1 { 2 } else { 1 };
            assert_eq!(fixture.refreshed(), refreshed);
        }
    }

    #[tokio::test]
    async fn somebody_who_does_not_unlock_the_keychain_is_not_asked_at_every_try() {
        // Every token needs the saved sign-in here.
        let fixture = Fixture::signed_in(1).await;
        let before = fixture.ring.reads();
        fixture.ring.set(Mode::Unreadable);
        for _ in 0..5 {
            assert_eq!(fixture.auth.is_same_sign_in().await, None);
            fixture.auth.access_token().await.unwrap();
        }
        assert_eq!(fixture.ring.reads() - before, 1);
        // After a while what the keychain says counts again.
        fixture.ring.set(Mode::Empty);
        let since = Instant::now();
        while fixture.auth.is_same_sign_in().await != Some(false) {
            assert!(since.elapsed() < SOON);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_keychain_that_waits_for_a_person_holds_nothing_up() {
        let fixture = Fixture::signed_in(1).await;
        let before = fixture.ring.reads();
        fixture.ring.set(Mode::Waits);
        let work = async {
            let since = Instant::now();
            for _ in 0..4 {
                assert_eq!(fixture.auth.is_same_sign_in().await, None);
            }
            fixture.auth.access_token().await.unwrap();
            // The wait is paid once.
            assert!(since.elapsed() < Duration::from_millis(3500));
        };
        // Everything else goes on beside it, on the same thread.
        let beside = async {
            let mut longest = Duration::ZERO;
            loop {
                let since = Instant::now();
                tokio::time::sleep(Duration::from_millis(20)).await;
                longest = longest.max(since.elapsed());
                if fixture.refreshed() == 2 {
                    return longest;
                }
            }
        };
        let both = async { tokio::join!(work, beside).1 };
        let longest = tokio::time::timeout(SOON, both).await.expect("in time");
        assert!(longest < Duration::from_secs(1), "{longest:?}");
        // The person was asked once.
        assert_eq!(fixture.ring.reads() - before, 1);

        // And when the person answers, what is saved counts again.
        // It takes a moment until the thread that waited has heard it.
        fixture.ring.set(Mode::Empty);
        let since = Instant::now();
        while fixture.auth.is_same_sign_in().await != Some(false) {
            assert!(since.elapsed() < SOON);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn signing_out_is_noticed_and_not_undone_by_the_keychain() {
        let fixture = Fixture::signed_in(3600).await;
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(true));
        fixture.ring.set(fixture.other.clone());
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(false));
        fixture.ring.set(Mode::Empty);
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(false));
        fixture.auth.forget_access_token().await;
        assert!(fixture.is_not_signed_in().await);
        fixture.ring.set(Mode::Unreadable);
        assert!(fixture.is_not_signed_in().await);
    }

    #[tokio::test]
    async fn another_sign_in_is_noticed_though_the_keychain_cannot_be_read() {
        // Also while it waits for a person.
        for mode in [Mode::Unreadable, Mode::Waits] {
            let fixture = Fixture::signed_in(3600).await;
            fixture.ring.set(mode);
            assert_eq!(fixture.auth.is_same_sign_in().await, None);
            fixture.sign_in_as_another();
            assert_eq!(fixture.auth.is_same_sign_in().await, Some(false));
        }

        let fixture = Fixture::signed_in(3600).await;
        fixture.ring.set(Mode::Unreadable);
        assert_eq!(fixture.auth.is_same_sign_in().await, None);
        fixture.sign_in_as_another();
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(false));
        fixture.auth.forget_access_token().await;
        fixture.auth.access_token().await.unwrap();
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(true));
    }

    #[tokio::test]
    async fn a_sign_in_that_is_kept_in_the_file_does_not_need_the_keychain() {
        let fixture = Fixture::signed_in(1).await;
        fixture.ring.set(Mode::Empty);
        fixture.auth.forget_access_token().await;
        fixture.sign_in_as_another();
        fixture.auth.access_token().await.unwrap();
        // From here on a look at the keychain hangs.
        fixture.ring.set(Mode::Waits);
        fixture.auth.access_token().await.unwrap();
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(true));
        std::fs::remove_file(fixture.home.path().join("credentials.json")).unwrap();
        assert_eq!(fixture.auth.is_same_sign_in().await, Some(false));
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_deleted_and_a_newer_one_is_not() {
        let fixture = Fixture::signed_in(1).await;
        fixture.refuse.store(true, Ordering::SeqCst);
        assert!(fixture.is_not_signed_in().await);
        assert!(fixture.ring.mode() == Mode::Empty);

        // Somebody signs in again between the look and the refusal.
        let fixture = Fixture::signed_in(1).await;
        let sign_in = &fixture.auth.sign_in;
        let (credentials, kept) = sign_in.current().await.unwrap().unwrap();
        fixture.ring.set(fixture.other.clone());
        sign_in.refused(credentials, kept).await;
        assert!(fixture.ring.mode() == fixture.other);
        fixture.auth.access_token().await.unwrap();

        // The one in use is refused while the keychain waits.
        fixture.refuse.store(true, Ordering::SeqCst);
        fixture.ring.set(Mode::Waits);
        assert!(fixture.is_not_signed_in().await);
    }
}
