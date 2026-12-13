//! `grokclient`'s platform traits on the station's hub: connector, clock, random numbers, and
//! the token / machine records in the settings store.

use alloc::rc::Rc;

use grokclient::computer::{MachineRecord, MachineStore};
use grokclient::http::{Connector, Endpoint as GEndpoint};
use grokclient::session::{StoreError, StoredSession, TokenStore};

use crate::hub::Hub;
use crate::platform::{Endpoint, KvStore, Net, NetError, Platform, Rng, Security};

const KEY_SESSION: &str = "session";
const KEY_MACHINE: &str = "machine";
/// Largest stored record (the session: two tokens and a key).
const RECORD_MAX: usize = crate::platform::KV_MAX_VALUE;

pub(crate) struct NetConnector<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> Connector for NetConnector<P> {
    type Conn = <P::Net as Net>::Conn;
    type Error = NetError;

    async fn connect(&self, to: &GEndpoint<'_>) -> Result<Self::Conn, NetError> {
        // no ALPN: the backend speaks HTTP/1.1 to this client; SNI and the verified name = host
        let security = if to.tls {
            Security::Tls { alpn: &[] }
        } else {
            Security::Plain
        };
        let r = self
            .0
            .net
            .connect(&Endpoint {
                host: to.host,
                port: to.port,
                security,
            })
            .await;
        if let Err(e) = &r {
            log::warn!(
                "cloud: connect {}:{} ({:?}): {e}",
                to.host,
                to.port,
                to.role
            );
        }
        r
    }
}

pub(crate) struct HubClock<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> grokclient::time::Clock for HubClock<P> {
    fn now_unix_ms(&self) -> Option<u64> {
        self.0.now_unix_ms()
    }

    fn server_time(&self, unix_ms: u64) {
        // usable at once; the app task writes it to the RTC, but only when it tells something
        // new (the backend's time comes with every exchange)
        let before = self.0.now_unix_ms();
        self.0.note_unix_ms(unix_ms);
        let news = match before {
            Some(b) => b.abs_diff(unix_ms) >= 2000,
            None => true,
        };
        if news {
            self.0.shared.time_result.signal(unix_ms / 1000);
        }
    }
}

pub(crate) struct HubRng<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> grokclient::session::Rng for HubRng<P> {
    fn fill(&self, buf: &mut [u8]) {
        self.0.rng.borrow_mut().fill(buf);
    }
}

/// Session and machine records in the settings store. A `set` there is atomic and durable
/// when it returns, which is the ordering `grokclient` needs: the rotated refresh token is on
/// flash before the new access token is used.
pub(crate) struct Store<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> Store<P> {
    pub async fn get(&self, key: &str) -> Result<Option<alloc::vec::Vec<u8>>, StoreError> {
        let mut buf = alloc::vec![0u8; RECORD_MAX];
        let r = self.0.kv.lock().await.get(key, &mut buf).await;
        let out = match r {
            Ok(Some(n)) => Ok(Some(buf[..n].to_vec())),
            Ok(None) => Ok(None),
            Err(e) => {
                log::warn!("cloud: store read {key}: {e}");
                Err(StoreError)
            }
        };
        buf.fill(0);
        out
    }

    pub async fn put(&self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.0.kv.lock().await.set(key, value).await.map_err(|e| {
            log::warn!("cloud: store write {key} ({} B): {e}", value.len());
            StoreError
        })
    }

    pub async fn del(&self, key: &str) -> Result<(), StoreError> {
        self.0
            .kv
            .lock()
            .await
            .remove(key)
            .await
            .map_err(|_| StoreError)
    }
}

impl<P: Platform> TokenStore for Store<P> {
    async fn load(&self) -> Result<Option<StoredSession>, StoreError> {
        Ok(self.get(KEY_SESSION).await?.and_then(|mut b| {
            let s = StoredSession::from_bytes(&b);
            b.fill(0);
            s
        }))
    }

    async fn save(&self, session: &StoredSession) -> Result<(), StoreError> {
        let mut bytes = session.to_bytes();
        let r = self.put(KEY_SESSION, &bytes).await;
        bytes.fill(0);
        r
    }

    async fn clear(&self) -> Result<(), StoreError> {
        self.del(KEY_SESSION).await
    }
}

impl<P: Platform> MachineStore for Store<P> {
    async fn load(&self) -> Result<Option<MachineRecord>, StoreError> {
        Ok(self
            .get(KEY_MACHINE)
            .await?
            .and_then(|b| MachineRecord::from_bytes(&b)))
    }

    async fn save(&self, record: &MachineRecord) -> Result<(), StoreError> {
        self.put(KEY_MACHINE, &record.to_bytes()).await
    }
}
