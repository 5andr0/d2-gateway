use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    num::NonZeroU16,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const BIND: &str = "127.0.0.1:0";
pub const REALM: &str = "Loopback";
pub const TIMEOUT: Duration = Duration::from_secs(30);

struct Host(Child);

impl Host {
    fn start(command: &mut Command) -> Self {
        Self(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|error| panic!("starting {:?}: {error}", command.get_program())),
        )
    }

    fn finish(&mut self) -> std::io::Result<std::process::ExitStatus> {
        // serve-realm drains pending saves on EOF with --exit-on-input-end.
        drop(self.0.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // On assertion failure, also give the game host a chance to drain.
        if self.0.stdin.is_some() && self.finish().is_ok() {
            return;
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn listeners<const N: usize>(
    pipe: impl Read + Send + 'static,
    prefix: &'static str,
) -> [SocketAddr; N] {
    let (ready, rx) = mpsc::channel();
    // Keep draining the pipe even after startup.
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if let Some(addresses) = line.strip_prefix(prefix) {
                let _ = ready.send(addresses.to_owned());
            } else {
                eprintln!("{line}");
            }
        }
    });
    let line = rx
        .recv_timeout(TIMEOUT)
        .unwrap_or_else(|error| panic!("waiting for {prefix:?}: {error}"));
    let mut fields = line.split_whitespace();
    let addresses = std::array::from_fn(|_| {
        let addr: SocketAddr = fields.next().expect("listener address").parse().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0);
        addr
    });
    assert!(fields.next().is_none(), "unexpected listener output {line}");
    addresses
}

fn postgres_port() -> NonZeroU16 {
    env::var("D2_GATEWAY_TEST_PG_PORT")
        .expect("set D2_GATEWAY_TEST_PG_PORT to a fresh throwaway PostgreSQL container port")
        .parse()
        .expect("expected a nonzero PostgreSQL port")
}

fn postgres_gateway(port: NonZeroU16, database: &str) -> Command {
    let mut gateway = Command::new(env!("CARGO_BIN_EXE_d2-gateway"));
    gateway
        .args(["--postgres", "--db-host", "127.0.0.1", "--db-port"])
        .arg(port.to_string())
        .args(["--db-user", "postgres", "--db-name", database]);
    gateway
}

// Profile markers bind the whole database. Keep both native gateways out of
// the legacy database, even when running all ignored tests on one instance.
pub struct NativePostgres {
    admin: postgres::Client,
    port: NonZeroU16,
    name: String,
}

impl NativePostgres {
    pub fn new() -> Self {
        let port = postgres_port();
        let mut admin = postgres::Config::new()
            .host("127.0.0.1")
            .port(port.get())
            .user("postgres")
            .dbname("postgres")
            .connect_timeout(TIMEOUT)
            .connect(postgres::NoTls)
            .unwrap();
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let name = format!("d2gw_native34_{:032x}", u128::from_be_bytes(nonce));
        // Construct the cleanup guard only if we created this database.
        admin
            .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .unwrap();
        Self { admin, port, name }
    }

    pub fn start(&self, gsid: u32, game_id: u16, game_count: u16) -> Hosts {
        let gateway = postgres_gateway(self.port, &self.name);
        Hosts::native34(gateway, gsid, game_id, game_count)
    }
}

impl Drop for NativePostgres {
    fn drop(&mut self) {
        if let Err(error) = self
            .admin
            .batch_execute(&format!("DROP DATABASE {}", self.name))
        {
            if thread::panicking() {
                eprintln!("cleanup of {} failed: {error}", self.name);
            } else {
                panic!("cleanup of {} failed: {error}", self.name);
            }
        }
    }
}

pub struct Hosts {
    // Drop in this order even during unwinding so the store outlives serve-realm.
    realm: Host,
    gateway: Host,
    pub game: SocketAddr,
    pub bncs: SocketAddr,
    pub mcp: SocketAddr,
    pub store: SocketAddr,
}

impl Hosts {
    pub fn start(database: &Path, gsid: u32, game_id: u16, game_count: u16) -> Self {
        let mut gateway = Command::new(env!("CARGO_BIN_EXE_d2-gateway"));
        gateway.arg("--database").arg(database);
        Self::start_with(gateway, Self::legacy_realm(), gsid, game_id, game_count)
    }

    pub fn start_native34(database: &Path, gsid: u32, game_id: u16) -> Self {
        let mut gateway = Command::new(env!("CARGO_BIN_EXE_d2-gateway"));
        gateway.arg("--database").arg(database);
        Self::native34(gateway, gsid, game_id, 1)
    }

    pub fn start_native34_stash(database: &Path, gsid: u32, game_id: u16) -> Self {
        let mut gateway = Command::new(env!("CARGO_BIN_EXE_d2-gateway"));
        gateway.arg("--database").arg(database);
        Self::native34_with(gateway, gsid, game_id, 1, true)
    }

    fn native34(gateway: Command, gsid: u32, game_id: u16, game_count: u16) -> Self {
        Self::native34_with(gateway, gsid, game_id, game_count, false)
    }

    fn native34_with(
        mut gateway: Command,
        gsid: u32,
        game_id: u16,
        game_count: u16,
        shared_stash: bool,
    ) -> Self {
        let binary = env::var_os("D2_SERVER_34_BIN")
            .filter(|path| !path.is_empty())
            .expect("set D2_SERVER_34_BIN to the native d2-server executable");
        let data = env::var_os("D2_SERVER_34_TEST_DATA")
            .filter(|path| !path.is_empty())
            .expect("set D2_SERVER_34_TEST_DATA to installed build 95032 data");
        gateway
            .args(["--profile", "3.4", "--server-exe"])
            .arg(&binary)
            .arg("--data-dir")
            .arg(&data)
            .arg("--exit-on-input-end")
            .stdin(Stdio::piped());
        let mut realm = Command::new(binary);
        realm.args(["serve-realm", "--d2r"]);
        if shared_stash {
            realm.arg("--shared-stash");
        }
        realm.arg("--data-dir").arg(data);
        Self::start_with(gateway, realm, gsid, game_id, game_count)
    }

    pub fn start_postgres(gsid: u32, game_id: u16, game_count: u16) -> Self {
        let gateway = postgres_gateway(postgres_port(), "postgres");
        Self::start_with(gateway, Self::legacy_realm(), gsid, game_id, game_count)
    }

    fn legacy_realm() -> Command {
        let binary =
            env::var_os("D2_SERVER_BIN").expect("set D2_SERVER_BIN to the d2-server executable");
        let data = env::var_os("D2_SERVER_TEST_DATA").expect("set D2_SERVER_TEST_DATA");
        let mut realm = Command::new(binary);
        realm.args(["serve-realm", "--data-dir"]).arg(data);
        realm
    }

    fn start_with(
        mut gateway: Command,
        mut command: Command,
        gsid: u32,
        game_id: u16,
        game_count: u16,
    ) -> Self {
        for key in ["D2R_D2GS_CAPTURE", "D2R_D2GS_CAPTURE_S2C"] {
            assert!(env::var_os(key).is_none(), "unset {key} for this test");
        }
        // The gateway needs the game port before it can expose the store.
        let reservation = TcpListener::bind(BIND).unwrap();
        let game = reservation.local_addr().unwrap();
        let mut gateway = Host::start(
            gateway
                .args(["--store-bind", BIND, "--bind", BIND, "--mcp-bind", BIND])
                .arg("--game-port")
                .arg(game.port().to_string())
                .args(["--realm", REALM, "--exit-after", "120"]),
        );
        let [store] = listeners(gateway.0.stderr.take().unwrap(), "native store listening ");
        let [bncs, mcp] = listeners(gateway.0.stdout.take().unwrap(), "gateway listening ");

        command
            .arg("--listen")
            .arg(game.to_string())
            .arg("--store")
            .arg(store.to_string())
            .arg("--gsid")
            .arg(gsid.to_string())
            .arg("--game-id")
            .arg(game_id.to_string())
            .args(["--seats", "2", "--game-count"])
            .arg(game_count.to_string())
            .args(["--game-seed", "3"])
            .args(["--live-world", "--write-saves", "--exit-on-input-end"])
            .env_remove("D2_SERVER_LOCKSTEP_FRAMES")
            .stdin(Stdio::piped());
        if game_count > 1 {
            command.arg("--game-slots").arg(game_count.to_string());
        }
        drop(reservation);
        let mut realm = Host::start(&mut command);
        let stderr = realm.0.stderr.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !line.starts_with("PKLib MPQ header detected: ") {
                    eprintln!("{line}");
                }
            }
        });
        let [bound] = listeners(realm.0.stdout.take().unwrap(), "listening on ");
        assert_eq!(bound, game);
        Self {
            realm,
            gateway,
            game,
            bncs,
            mcp,
            store,
        }
    }

    pub fn assert_realm_running(&mut self) {
        if let Some(status) = self.realm.0.try_wait().unwrap() {
            panic!("serve-realm exited during the handoff with {status}");
        }
    }

    pub fn stop_realm(&mut self) {
        let status = self
            .realm
            .finish()
            .expect("waiting for serve-realm to save");
        assert!(status.success(), "serve-realm exited with {status}");
    }

    pub fn stop_gateway(mut self) {
        let status = self.gateway.finish().expect("waiting for gateway shutdown");
        assert!(status.success(), "gateway exited with {status}");
    }
}

/// Observe only the test's own keys. All writes go through the two hosts.
pub fn get(store: SocketAddr, key: &str) -> Vec<u8> {
    get_bounded(store, key, 0x4000)
}

pub fn native_save(store: SocketAddr, key: &str) -> Vec<u8> {
    // Match the native profile's exclusive upper bound for character images.
    get_bounded(store, key, 1_048_576)
}

fn get_bounded(store: SocketAddr, key: &str, limit: usize) -> Vec<u8> {
    assert!(store.ip().is_loopback());
    let mut stream = TcpStream::connect_timeout(&store, TIMEOUT).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    write!(stream, "*2\r\n$3\r\nGET\r\n${}\r\n{key}\r\n", key.len()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let length: usize = line
        .trim_end()
        .strip_prefix('$')
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("expected a value for {key}, received {line:?}"));
    assert!(length < limit, "oversized value for {key}");
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).unwrap();
    let mut end = [0; 2];
    reader.read_exact(&mut end).unwrap();
    assert_eq!(&end, b"\r\n");
    bytes
}
