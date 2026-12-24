//! One shared DSM login for every caller using the same credentials.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::client::without_user_info;
use crate::{ApiError, Client, DEFAULT_TIMEOUT, Error, Session};

/// How long a refused login is not repeated. DSM blocks an address after ten failed logins
/// within five minutes by default, for everything running on this host.
const REFUSED_LOGIN_PAUSE: Duration = Duration::from_secs(60);

/// DSM address and account a session is opened for.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// DSM URL, for example `http://nas:5000`.
    pub url: String,
    /// Account name.
    pub account: String,
    /// Account password.
    pub password: String,
}

impl Credentials {
    /// Credentials for `account` on the DSM at `url`.
    pub fn new(
        url: impl Into<String>,
        account: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            account: account.into(),
            password: password.into(),
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("url", &without_user_info(&self.url))
            .field("account", &self.account)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Hands out one shared, logged-in [`Session`] for a set of [`Credentials`].
///
/// DSM invalidates older sessions when the same account logs in many times concurrently,
/// so every caller shares a single login: concurrent first calls log in once, later calls
/// reuse the session while the credentials stay the same, and changed credentials log the
/// old session out and log in again. A caller that hits a session error
/// ([`Error::is_session_error`]) calls [`SessionProvider::invalidate`] with the failed
/// session and then asks for a fresh one.
///
/// When DSM refuses the credentials, every caller gets that refusal for a minute before they
/// are sent again, as DSM blocks hosts with too many failed logins. Changed credentials are
/// tried at once.
///
/// Cheap to clone; clones share the cached session.
#[derive(Debug, Clone)]
pub struct SessionProvider {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    timeout: Duration,
    current: Mutex<Login>,
}

/// Outcome of the latest login.
#[derive(Debug, Default)]
enum Login {
    /// There is none, or it does not matter any more.
    #[default]
    None,
    Open {
        credentials: Credentials,
        session: Session,
    },
    Refused {
        credentials: Credentials,
        error: ApiError,
        /// From when on the credentials may be sent again.
        until: Instant,
    },
}

impl Login {
    /// Ends an open session on DSM, best-effort, and forgets the login.
    async fn close(&mut self) {
        if let Self::Open { session, .. } = std::mem::take(self) {
            logout_quietly(&session).await;
        }
    }
}

impl Default for SessionProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionProvider {
    /// A provider whose clients use [`DEFAULT_TIMEOUT`].
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// A provider whose clients apply `timeout` to every request.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                timeout,
                current: Mutex::default(),
            }),
        }
    }

    /// The shared session for `credentials`, logging in when there is none yet or when the
    /// credentials changed (the previous session is logged out first, best-effort).
    ///
    /// # Errors
    ///
    /// Any [`Error`] of [`Client::connect_with_timeout`] or [`Client::login`]. A refusal of the
    /// credentials is repeated for a minute without asking DSM; after any other error the next
    /// call tries again.
    pub async fn session(&self, credentials: &Credentials) -> Result<Session, Error> {
        let mut current = self.inner.current.lock().await;
        match &*current {
            Login::Open {
                credentials: used,
                session,
            } if used == credentials => return Ok(session.clone()),
            Login::Refused {
                credentials: used,
                error,
                until,
            } if used == credentials && Instant::now() < *until => {
                return Err(error.clone().into());
            }
            _ => {}
        }
        current.close().await;
        let client = Client::connect_with_timeout(&credentials.url, self.inner.timeout).await?;
        match client
            .login(&credentials.account, &credentials.password)
            .await
        {
            Ok(session) => {
                *current = Login::Open {
                    credentials: credentials.clone(),
                    session: session.clone(),
                };
                Ok(session)
            }
            Err(Error::Api(error)) if error.is_login_refused() => {
                *current = Login::Refused {
                    credentials: credentials.clone(),
                    error: error.clone(),
                    until: Instant::now() + REFUSED_LOGIN_PAUSE,
                };
                Err(error.into())
            }
            Err(error) => Err(error),
        }
    }

    /// Drops the shared session (logging it out, best-effort) so the next
    /// [`SessionProvider::session`] logs in again.
    ///
    /// Pass the session that just failed: when another caller already replaced it, the
    /// current session is kept. `None` drops whatever session is cached, and a remembered
    /// refusal too.
    pub async fn invalidate(&self, failed: Option<&Session>) {
        let mut current = self.inner.current.lock().await;
        let outdated = match (&*current, failed) {
            (_, None) => true,
            (Login::Open { session, .. }, Some(failed)) => session == failed,
            (Login::None | Login::Refused { .. }, Some(_)) => false,
        };
        if outdated {
            current.close().await;
        }
    }
}

/// Logs `session` out, ignoring failures: an expired session cannot be logged out anyway.
async fn logout_quietly(session: &Session) {
    if let Err(error) = session.logout().await {
        tracing::debug!(%error, "ignoring a failed Synology logout");
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionProvider>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::AUTH_API;

    #[tokio::test]
    async fn a_refusal_is_only_remembered_for_a_while() {
        let provider = SessionProvider::new();
        // An invalid URL fails a new login without a request, unlike the remembered refusal.
        let credentials = Credentials::new("not a url", "user", "pass");
        let refused = |until| Login::Refused {
            credentials: credentials.clone(),
            error: ApiError::new(AUTH_API, "login", 6, 400),
            until,
        };

        *provider.inner.current.lock().await = refused(Instant::now() + REFUSED_LOGIN_PAUSE);
        let remembered = provider.session(&credentials).await.unwrap_err();
        *provider.inner.current.lock().await = refused(Instant::now());
        let asked_again = provider.session(&credentials).await.unwrap_err();

        assert_eq!(remembered.api_code(), Some(400));
        assert!(
            matches!(asked_again, Error::InvalidUrl(_)),
            "{asked_again:?}"
        );
    }
}
