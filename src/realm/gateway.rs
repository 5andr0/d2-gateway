//! A single realm gateway owns the two lobby listeners and the game event queue.
//! Game traffic connects directly to a registered server after a successful grant.

mod bncs;
pub(crate) mod characters;
mod games;
mod mcp;
mod roster;

use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    num::NonZeroU16,
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::store::Store;
use crate::{host::StopHandle, native::Namespace};
use d2_bnet::{
    bncs_client::BncsClient,
    frame::{PROTOCOL_BNCS, bncs_frame, mcp_frame, split_bncs, split_mcp},
    mcp_client::McpClient,
    wire::WireError,
};

const MAX_CONNECTIONS: usize = 256;
const INCOMPLETE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Config {
    pub(crate) characters: Option<Arc<characters::Provider>>,
    pub rotw_enabled: bool,
    pub bind: SocketAddrV4,
    pub mcp_bind: SocketAddrV4,
    pub store_addr: SocketAddr,
    pub claims: crate::native::Claims,
    pub game_port: NonZeroU16,
    pub realm: String,
    pub advertise: Option<Ipv4Addr>,
}

impl Config {
    pub(crate) fn namespace(&self) -> Namespace {
        if self.characters.is_some() {
            Namespace::Native34
        } else {
            Namespace::Legacy
        }
    }

    fn validate(&self) -> io::Result<()> {
        let local = self.bind.ip().is_loopback() && self.mcp_bind.ip().is_loopback();
        if self.advertise.is_none() && !local {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-loopback gateway listeners require --advertise IPV4",
            ));
        }
        if self
            .advertise
            .is_some_and(|ip| ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a unicast gateway address",
            ));
        }
        if !(1..=31).contains(&self.realm.len())
            || self.realm.trim().is_empty()
            || !self
                .realm
                .bytes()
                .all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "realm name must consist of 1 through 31 printable ASCII characters",
            ));
        }
        Ok(())
    }
}

struct Gateway {
    namespace: Namespace,
    characters: Option<Arc<characters::Provider>>,
    rotw_enabled: bool,
    store_addr: SocketAddr,
    realm: String,
    mcp: SocketAddrV4,
    tickets: bncs::Tickets,
    games: Mutex<games::Games>,
    stop: StopHandle,
}

#[derive(Clone, Copy)]
enum Protocol {
    Bncs,
    Mcp,
}

fn malformed(error: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn lock_games(games: &Mutex<games::Games>) -> io::Result<MutexGuard<'_, games::Games>> {
    games
        .lock()
        .map_err(|_| io::Error::other("gateway games unavailable"))
}

impl Gateway {
    fn session(&self, mut stream: TcpStream, protocol: Protocol) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut store = Store::for_namespace(self.store_addr, self.namespace);
        let mut bncs = bncs::Session::new();
        let (inspect, starter);
        let profile = if let Some(provider) = self.characters.as_deref() {
            inspect = move |bytes: &[u8]| provider.inspect(bytes);
            starter = move |request: &d2_bnet::mcp_client::CharCreate, edition, unix| {
                provider.starter(request, edition, unix)
            };
            roster::Profile::Native34 {
                inspect: &inspect,
                starter: Some(&starter),
                encode_d2r: Some(d2_bnet::statstring::encode_character_d2r),
            }
        } else {
            roster::Profile::Legacy
        };
        let mut mcp = mcp::Session::with_rotw_enabled(profile, self.rotw_enabled);
        let mut pending = Vec::new();
        let mut block = [0; 4096];
        let mut selector = true;
        let mut started = Some(Instant::now());
        while !self.stop.is_requested() {
            if started.is_some_and(|time| time.elapsed() >= INCOMPLETE_TIMEOUT) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "incomplete lobby frame",
                ));
            }
            let size = match stream.read(&mut block) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut input = &block[..size];
            if selector {
                input = input.strip_prefix(&[PROTOCOL_BNCS]).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid lobby protocol")
                })?;
                selector = false;
            }
            started.get_or_insert_with(Instant::now);
            pending.extend_from_slice(input);
            let mut consumed = 0;
            while !self.stop.is_requested() {
                let frame = match protocol {
                    Protocol::Bncs => split_bncs(&pending[consumed..]),
                    Protocol::Mcp => split_mcp(&pending[consumed..]),
                }
                .map_err(malformed)?;
                let Some(frame) = frame else { break };
                consumed += frame.size;
                match protocol {
                    Protocol::Bncs => {
                        let request =
                            BncsClient::decode(frame.id, frame.body).map_err(malformed)?;
                        for reply in bncs.handle(
                            request,
                            &mut store,
                            &self.tickets,
                            &self.games,
                            &self.realm,
                            self.mcp,
                        )? {
                            let body = reply.encode_body().map_err(malformed)?;
                            stream.write_all(&bncs_frame(reply.id(), &body).map_err(malformed)?)?;
                        }
                    }
                    Protocol::Mcp => {
                        let request = McpClient::decode(frame.id, frame.body).map_err(malformed)?;
                        for reply in mcp.handle(request, &mut store, &self.tickets, &self.games)? {
                            let body = reply.encode_body().map_err(malformed)?;
                            stream.write_all(&mcp_frame(reply.id(), &body).map_err(malformed)?)?;
                        }
                    }
                }
            }
            // Both splitters bound a complete frame to u16::MAX. An idle lobby may
            // stay connected while its player is active in a game on another socket.
            if consumed > 0 {
                pending.drain(..consumed);
                started = (!pending.is_empty()).then(Instant::now);
            }
        }
        Ok(())
    }
}

fn accept(
    shared: &Arc<Gateway>,
    listeners: [(TcpListener, Protocol); 2],
    workers: &mut Vec<JoinHandle<()>>,
) -> io::Result<()> {
    while !shared.stop.is_requested() {
        let mut i = 0;
        while i < workers.len() {
            if workers[i].is_finished() {
                if workers.swap_remove(i).join().is_err() {
                    eprintln!("gateway connection worker terminated unexpectedly");
                }
            } else {
                i += 1;
            }
        }
        for (listener, protocol) in &listeners {
            // Give each listener a turn even when the other has an accept backlog.
            for _ in 0..16 {
                let (stream, _) = match listener.accept() {
                    Ok(peer) => peer,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if workers.len() >= MAX_CONNECTIONS {
                    continue;
                }
                let shared = shared.clone();
                let protocol = *protocol;
                workers.push(thread::Builder::new().name("lobby".into()).spawn(move || {
                    // A rejected frame closes only the offending connection. Never log
                    // account names, proofs, ticket contents or other peer input.
                    let _ = shared.session(stream, protocol);
                })?);
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn serve(config: Config, stop: StopHandle) -> io::Result<()> {
    config.validate()?;
    let bncs = TcpListener::bind(config.bind)?;
    let mcp = TcpListener::bind(config.mcp_bind)?;
    bncs.set_nonblocking(true)?;
    mcp.set_nonblocking(true)?;
    let mut address = config.mcp_bind;
    address.set_port(mcp.local_addr()?.port());
    let mut games = games::Games::for_namespace(
        config.store_addr,
        config.game_port.get(),
        config.namespace(),
    );
    if let Some(ip) = config.advertise {
        games.allow_advertised(ip);
        address.set_ip(ip);
    }
    let shared = Arc::new(Gateway {
        namespace: config.namespace(),
        characters: config.characters,
        rotw_enabled: config.rotw_enabled,
        store_addr: config.store_addr,
        realm: config.realm,
        mcp: address,
        tickets: bncs::Tickets::new(config.claims),
        games: Mutex::new(games),
        stop,
    });
    let mut workers = Vec::new();
    let events = shared.clone();
    let ticker = thread::Builder::new()
        .name("realm-events".into())
        .spawn(move || {
            let mut offline = false;
            while !events.stop.is_requested() {
                let Ok(games) = events.games.lock() else {
                    events.stop.request_stop();
                    break;
                };
                let failed = events.tickets.reconcile(games).is_err();
                if failed && !offline {
                    eprintln!(
                        "gateway cannot update its game registry or account claims, retrying"
                    );
                }
                offline = failed;
                thread::park_timeout(Duration::from_secs(1));
            }
        })?;
    let result = (|| {
        writeln!(
            io::stdout(),
            "gateway listening {} {}",
            bncs.local_addr()?,
            mcp.local_addr()?
        )?;
        io::stdout().flush()?;
        accept(
            &shared,
            [(bncs, Protocol::Bncs), (mcp, Protocol::Mcp)],
            &mut workers,
        )
    })();
    shared.stop.request_stop();
    ticker.thread().unpark();
    for worker in workers {
        let _ = worker.join();
    }
    ticker
        .join()
        .map_err(|_| io::Error::other("gateway event worker failed"))?;
    result
}
