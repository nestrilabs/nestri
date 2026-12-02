//! Finding neslet agents on this network, and asking them for a game.
//!
//! The client half of `neslan`. An agent started with `--lan` announces itself
//! as an ordinary DNS-SD service; [`Lan::hosts`] browses for it, asks each
//! agent it finds what it is called, and reports hosts as they come and go.
//! Every request is then one call that returns the agent's answer or its
//! refusal.
//!
//! Nothing here draws anything: the desktop client and the mobile app each put
//! their own screens in front of it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};
pub use neslan::{Game, Hello, Played, Resumed, Session, User};
use neslan::{Request, Response};
use serde::de::DeserializeOwned;
use tokio::sync::{Mutex, mpsc};

/// A host is named by its endpoint id. Re-exported so an app can hold one
/// without depending on iroh itself.
pub use iroh::EndpointId;

/// A host appearing on the network, or leaving it.
#[derive(Clone, Debug)]
pub enum HostEvent {
    /// An agent answered. Sent again if it is heard from again later.
    Found { id: EndpointId, hello: Hello },
    /// An agent stopped announcing itself.
    Lost { id: EndpointId },
}

/// The mDNS daemon, shut down when the last [`Lan`] holding it goes.
struct Daemon(mdns_sd::ServiceDaemon);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

/// This client's view of the LAN.
#[derive(Clone)]
pub struct Lan {
    endpoint: Endpoint,
    mdns: Arc<Daemon>,
    /// Where each host was found, for iroh to dial; see [`Lan::remember`].
    known: iroh::address_lookup::MemoryLookup,
    /// One connection per agent, opened on first use and replaced when it
    /// fails. Requests share it, each on a stream of its own.
    connections: Arc<Mutex<HashMap<EndpointId, iroh::endpoint::Connection>>>,
}

impl Lan {
    /// Start a LAN client. Nothing is browsed until [`Lan::hosts`].
    pub async fn bind() -> Result<Self> {
        // N0, as on the agent: DNS-SD finds the host, and the endpoint is an
        // ordinary one.
        let endpoint = Endpoint::builder(presets::N0)
            .bind()
            .await
            .context("could not bind a LAN endpoint")?;
        let known = iroh::address_lookup::MemoryLookup::new();
        endpoint
            .address_lookup()
            .context("the LAN endpoint has no address lookup")?
            .add(known.clone());
        let mdns = mdns_sd::ServiceDaemon::new().context("could not start mDNS on this device")?;
        Ok(Self {
            endpoint,
            mdns: Arc::new(Daemon(mdns)),
            known,
            connections: Arc::default(),
        })
    }

    /// Hosts as they are found and lost, for as long as the receiver is kept.
    ///
    /// Each one found is asked [`Request::Hello`] before it is reported, so
    /// every [`HostEvent::Found`] carries a name to show, and only hosts this
    /// client can actually reach are listed. One that does not answer is left
    /// out: an entry that cannot be talked to is no use in a list.
    pub async fn hosts(&self) -> Result<mpsc::Receiver<HostEvent>> {
        let browse = self
            .mdns
            .0
            .browse(neslan::MDNS_SERVICE)
            .context("could not browse for hosts")?;
        let (tx, rx) = mpsc::channel(32);
        let lan = self.clone();
        tokio::spawn(async move {
            // DNS-SD names an instance by its full name; removals say only that.
            let mut found: HashMap<String, EndpointId> = HashMap::new();
            while let Ok(event) = browse.recv_async().await {
                match event {
                    mdns_sd::ServiceEvent::ServiceResolved(service) => {
                        let Some(addr) = endpoint_addr(&service) else {
                            tracing::debug!(
                                instance = service.fullname,
                                "a host announced itself without an endpoint id"
                            );
                            continue;
                        };
                        let id = addr.id;
                        found.insert(service.fullname.clone(), id);
                        lan.remember(addr);
                        let lan = lan.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            match lan.hello(id).await {
                                Ok(hello) => {
                                    let _ = tx.send(HostEvent::Found { id, hello }).await;
                                }
                                Err(e) => tracing::debug!(
                                    host = %id.fmt_short(),
                                    "a host was found but did not answer: {e:#}"
                                ),
                            }
                        });
                    }
                    mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                        if let Some(id) = found.remove(&fullname) {
                            lan.connections.lock().await.remove(&id);
                            if tx.send(HostEvent::Lost { id }).await.is_err() {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
                if tx.is_closed() {
                    break;
                }
            }
            let _ = lan.mdns.0.stop_browse(neslan::MDNS_SERVICE);
        });
        Ok(rx)
    }

    pub async fn hello(&self, host: EndpointId) -> Result<Hello> {
        self.ask(host, &Request::Hello).await
    }

    pub async fn users(&self, host: EndpointId) -> Result<Vec<User>> {
        self.ask(host, &Request::Users).await
    }

    pub async fn games(&self, host: EndpointId) -> Result<Vec<Game>> {
        self.ask(host, &Request::Games).await
    }

    /// Start a game. Returns once the box has an address, which is after a
    /// boot: expect it to take a minute.
    pub async fn play(
        &self,
        host: EndpointId,
        game: &str,
        user_id: &str,
        pin: &str,
    ) -> Result<Played> {
        self.ask(
            host,
            &Request::Play {
                game: game.into(),
                user_id: user_id.into(),
                pin: pin.into(),
            },
        )
        .await
    }

    pub async fn sessions(&self, host: EndpointId) -> Result<Vec<Session>> {
        self.ask(host, &Request::Sessions).await
    }

    pub async fn resume(
        &self,
        host: EndpointId,
        session: &str,
        user_id: &str,
        pin: &str,
    ) -> Result<Resumed> {
        self.ask(
            host,
            &Request::Resume {
                session: session.into(),
                user_id: user_id.into(),
                pin: pin.into(),
            },
        )
        .await
    }

    pub async fn stop(
        &self,
        host: EndpointId,
        session: &str,
        user_id: &str,
        pin: &str,
    ) -> Result<()> {
        let _: serde_json::Value = self
            .ask(
                host,
                &Request::Stop {
                    session: session.into(),
                    user_id: user_id.into(),
                    pin: pin.into(),
                },
            )
            .await?;
        Ok(())
    }

    /// Send one request and read its answer, retrying once on a fresh
    /// connection if the cached one has gone stale.
    async fn ask<T: DeserializeOwned>(&self, host: EndpointId, request: &Request) -> Result<T> {
        let body = serde_json::to_vec(request)?;
        let reply = match self.exchange(host, &body, false).await {
            Ok(reply) => reply,
            Err(_) => self.exchange(host, &body, true).await?,
        };
        match serde_json::from_slice::<Response>(&reply)
            .context("the host's answer is unreadable")?
        {
            Response::Ok(value) => serde_json::from_value(value)
                .context("the host answered in a shape this client does not know"),
            Response::Error { message } => Err(anyhow!(message)),
        }
    }

    async fn exchange(&self, host: EndpointId, body: &[u8], fresh: bool) -> Result<Vec<u8>> {
        let connection = self.connection(host, fresh).await?;
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(body).await?;
        send.finish()?;
        Ok(recv.read_to_end(neslan::MAX_MESSAGE).await?)
    }

    async fn connection(
        &self,
        host: EndpointId,
        fresh: bool,
    ) -> Result<iroh::endpoint::Connection> {
        let mut connections = self.connections.lock().await;
        if !fresh
            && let Some(c) = connections.get(&host)
            && c.close_reason().is_none()
        {
            return Ok(c.clone());
        }
        let c = self
            .endpoint
            .connect(host, neslan::ALPN)
            .await
            .with_context(|| format!("could not reach host {}", host.fmt_short()))?;
        connections.insert(host, c.clone());
        Ok(c)
    }

    /// Reach a host at an address learned some other way than mDNS: one
    /// remembered from last time, or typed in where multicast does not cross.
    pub fn remember(&self, addr: iroh::EndpointAddr) {
        self.known.add_endpoint_info(addr);
    }
}

/// Where to dial a host that announced itself: its endpoint id from the TXT
/// record, at each of its addresses on the SRV record's port. `None` for an
/// announcement without a readable id.
fn endpoint_addr(service: &mdns_sd::ResolvedService) -> Option<EndpointAddr> {
    let id: EndpointId = service.get_property_val_str(neslan::TXT_ID)?.parse().ok()?;
    let port = service.get_port();
    let addrs = service
        .get_addresses()
        .iter()
        .map(|ip| SocketAddr::new(ip.to_ip_addr(), port));
    Some(addrs.fold(EndpointAddr::new(id), |addr, at| addr.with_ip_addr(at)))
}
