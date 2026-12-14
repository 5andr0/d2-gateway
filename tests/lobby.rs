//! Standalone lobby tests with temporary redb files or a disposable PostgreSQL instance.

use std::{
    env,
    io::{BufRead, BufReader},
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    process::{Child, Command, Stdio},
    sync::{Barrier, mpsc},
    thread,
    time::{Duration, Instant},
};

use d2_bnet::{
    bncs_server::{account_create, logon},
    mcp_client::{char_flags, class},
    session::{BncsSession, CharacterAct, Config, McpSession, RealmError, random_u32},
};

const BIND: &str = "127.0.0.1:0";
const REALM: &str = "Local";
const TIMEOUT: Duration = Duration::from_secs(30);

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn gateway_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_d2-gateway"));
    command
        .args(["--bind", BIND, "--mcp-bind", BIND, "--realm", REALM])
        .args(["--store-bind", BIND])
        .stdout(Stdio::piped());
    command
}

fn redb_command(directory: &tempfile::TempDir) -> Command {
    let mut command = gateway_command();
    command
        .arg("--database")
        .arg(directory.path().join("realm.redb"));
    command
}

fn postgres_command() -> Command {
    let port: NonZeroU16 = env::var("D2_GATEWAY_TEST_PG_PORT")
        .expect("set D2_GATEWAY_TEST_PG_PORT to a fresh throwaway PostgreSQL container port")
        .parse()
        .expect("expected a nonzero PostgreSQL port");
    let mut command = gateway_command();
    command
        .args(["--postgres", "--db-host", "127.0.0.1", "--db-port"])
        .arg(port.to_string())
        .args(["--db-user", "postgres", "--db-name", "postgres"]);
    command
}

fn start_gateway(command: &mut Command) -> (Gateway, SocketAddr, SocketAddr) {
    let mut gateway = Gateway(command.spawn().expect("start d2-gateway"));
    // Keep draining stdout after startup so the child cannot block on a full pipe.
    let stdout = gateway.0.stdout.take().unwrap();
    let (ready, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(addresses) = line.strip_prefix("gateway listening ") {
                let _ = ready.send(addresses.to_owned());
            }
        }
    });
    let banner = receiver.recv_timeout(TIMEOUT).unwrap_or_else(|error| {
        panic!(
            "waiting for gateway listeners ({error}), status {:?}",
            gateway.0.try_wait()
        )
    });
    let mut fields = banner.split_whitespace();
    let [bncs, mcp] = std::array::from_fn(|_| {
        let addr: SocketAddr = fields.next().expect("listener address").parse().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0);
        addr
    });
    assert!(fields.next().is_none(), "unexpected listeners {banner}");
    assert_ne!(bncs, mcp);
    (gateway, bncs, mcp)
}

fn lobby_config(addr: SocketAddr) -> Config {
    let mut config = Config::new(addr);
    config.timeout = TIMEOUT;
    config
}

fn login(
    bncs_addr: SocketAddr,
    mcp_addr: SocketAddr,
    nonce: u32,
    register: bool,
) -> (BncsSession, McpSession) {
    let mut bncs = BncsSession::connect(lobby_config(bncs_addr)).unwrap();
    let account = format!("lobby{nonce:08x}");
    let password = format!("fixture-{nonce:08x}");
    if register {
        bncs.create_account(&account, &password).unwrap();
    }
    assert!(matches!(
        bncs.logon(&account, "wrong-password"),
        Err(RealmError::Refused {
            code: logon::WRONG_PASSWORD,
            ..
        })
    ));
    bncs.logon(&account, &password).unwrap();
    let realms = bncs.query_realms().unwrap();
    assert_eq!(realms.len(), 1);
    assert_eq!(realms[0].title, REALM);
    let ticket = bncs.logon_realm(REALM).unwrap();
    assert_eq!(ticket.address, mcp_addr);
    assert_eq!(ticket.unique_name, account);

    let mcp = McpSession::connect(&ticket, bncs.config()).unwrap();
    (bncs, mcp)
}

fn select_character(mcp: &mut McpSession, name: &str) {
    let roster = mcp.char_list2(8).unwrap();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].name, name);
    let summary = roster[0].summary.as_ref().expect("character statstring");
    assert_eq!(u32::from(summary.class), class::PALADIN);
    assert_eq!(summary.level, 1);
    assert!(summary.expansion());
    mcp.char_logon(name).unwrap();

    // The standard lobby flow above must work without the optional extension.
    assert_eq!(
        mcp.character_acts().unwrap(),
        [CharacterAct {
            name: name.into(),
            act: Some(0),
        }]
    );
}

fn create_character(
    command: &mut Command,
    nonce: u32,
    name: &str,
) -> (Gateway, BncsSession, McpSession) {
    let (gateway, bncs_addr, mcp_addr) = start_gateway(command);
    let (bncs, mut mcp) = login(bncs_addr, mcp_addr, nonce, true);
    assert!(mcp.char_list2(8).unwrap().is_empty());
    mcp.char_create(class::PALADIN, char_flags::EXPANSION, name)
        .unwrap();
    select_character(&mut mcp, name);
    (gateway, bncs, mcp)
}

fn delete_character(mcp: &mut McpSession, name: &str) {
    mcp.char_delete(name).unwrap();
    assert!(mcp.char_list2(8).unwrap().is_empty());
    assert!(mcp.character_acts().unwrap().is_empty());
}

#[test]
fn redb_account_lobby() {
    let directory = tempfile::tempdir().unwrap();
    let nonce = random_u32();
    let name = format!("Hero{nonce:08x}");
    let (_gateway, _bncs, mut mcp) = create_character(&mut redb_command(&directory), nonce, &name);
    delete_character(&mut mcp, &name);
}

fn assert_duplicate_logon(error: RealmError) {
    assert!(
        matches!(
            &error,
            RealmError::Refused {
                code: logon::CLOSED,
                info: Some(reason),
                ..
            } if reason == "Account already in use."
        ),
        "expected duplicate login refusal, got {error:?}"
    );
}

#[test]
fn concurrent_case_variant_logons_admit_exactly_one_session() {
    let directory = tempfile::tempdir().unwrap();
    let (_gateway, bncs, _) = start_gateway(&mut redb_command(&directory));
    race_logons(bncs, bncs);
}

#[test]
#[ignore = "requires D2_GATEWAY_TEST_PG_PORT for a fresh throwaway PostgreSQL container"]
fn postgres_gateways_admit_exactly_one_concurrent_case_variant_logon() {
    let mut command = postgres_command();
    let (_first, a, _) = start_gateway(&mut command);
    let (_second, b, _) = start_gateway(&mut command);
    race_logons(a, b);
}

fn race_logons(first_addr: SocketAddr, second_addr: SocketAddr) {
    const PASSWORD: &str = "fixture-race";
    let account = format!("racer{:08x}", random_u32());
    let variant = account.to_ascii_uppercase();
    let mut lower = BncsSession::connect(lobby_config(first_addr)).unwrap();
    lower.create_account(&account, PASSWORD).unwrap();
    let mut upper = BncsSession::connect(lobby_config(second_addr)).unwrap();

    // Both version checks are complete. Keep both sockets alive through both replies.
    let start = Barrier::new(2);
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            lower.logon(&account, PASSWORD)
        });
        start.wait();
        let second = upper.logon(&variant, PASSWORD);
        (first.join().unwrap(), second)
    });
    let (mut winner, loser, error) = match results {
        (Ok(()), Err(error)) => (lower, upper, error),
        (Err(error), Ok(())) => (upper, lower, error),
        other => panic!("expected one login and one duplicate refusal, got {other:?}"),
    };
    assert_duplicate_logon(error);
    drop(loser);
    assert_eq!(winner.query_realms().unwrap()[0].title, REALM);
    let ticket = winner.logon_realm(REALM).unwrap();
    assert_eq!(ticket.unique_name, account);
    let mut mcp = McpSession::connect(&ticket, winner.config()).unwrap();
    assert!(mcp.char_list2(8).unwrap().is_empty());
}

#[test]
fn account_stays_in_use_until_the_surviving_mcp_disconnects() {
    let directory = tempfile::tempdir().unwrap();
    let (_gateway, bncs, mcp) = start_gateway(&mut redb_command(&directory));
    check_session_handoff(bncs, mcp, bncs, mcp);
}

#[test]
#[ignore = "requires D2_GATEWAY_TEST_PG_PORT for a fresh throwaway PostgreSQL container"]
fn postgres_gateways_share_credentials_session_ownership_roster_and_acts() {
    let mut command = postgres_command();
    let (_first, a_bncs, a_mcp) = start_gateway(&mut command);
    let (_second, b_bncs, b_mcp) = start_gateway(&mut command);
    assert_ne!(a_bncs, b_bncs);
    assert_ne!(a_mcp, b_mcp);
    check_session_handoff(a_bncs, a_mcp, b_bncs, b_mcp);
}

fn check_session_handoff(
    first_bncs: SocketAddr,
    first_mcp: SocketAddr,
    second_bncs: SocketAddr,
    second_mcp: SocketAddr,
) {
    const PASSWORD: &str = "fixture-session";
    let nonce = random_u32();
    let account = format!("player{nonce:08x}");
    let variant = account.to_ascii_uppercase();
    let name = format!("Hero{nonce:08x}");
    let mut bncs = BncsSession::connect(lobby_config(first_bncs)).unwrap();
    bncs.create_account(&account, PASSWORD).unwrap();
    bncs.logon(&account, PASSWORD).unwrap();

    // Check the shared verifier and BNCS ownership before any MCP handoff.
    let mut config = lobby_config(second_bncs);
    let mut duplicate = BncsSession::connect(config.clone()).unwrap();
    assert!(matches!(
        duplicate.create_account(&variant, "wrong-password"),
        Err(RealmError::Refused {
            code: account_create::EXISTS,
            ..
        })
    ));
    assert!(matches!(
        duplicate.logon(&variant, "wrong-password"),
        Err(RealmError::Refused {
            code: logon::WRONG_PASSWORD,
            ..
        })
    ));
    assert_duplicate_logon(duplicate.logon(&variant, PASSWORD).unwrap_err());
    drop(duplicate);

    let ticket = bncs.logon_realm(REALM).unwrap();
    assert_eq!(ticket.address, first_mcp);
    let mut mcp = McpSession::connect(&ticket, bncs.config()).unwrap();
    mcp.char_create(class::PALADIN, char_flags::EXPANSION, &name)
        .unwrap();
    drop(bncs);

    // The surviving MCP connection still owns this account, but only this one.
    select_character(&mut mcp, &name);
    let (_other_bncs, mut other_mcp) = login(second_bncs, second_mcp, nonce, true);
    assert!(other_mcp.char_list2(8).unwrap().is_empty());
    let mut duplicate = BncsSession::connect(config.clone()).unwrap();
    assert_duplicate_logon(duplicate.logon(&variant, PASSWORD).unwrap_err());
    drop(duplicate);
    assert_eq!(mcp.char_list2(8).unwrap()[0].name, name);
    drop(mcp);

    // Socket cleanup runs on the gateway's connection threads. Retry only a busy account.
    let deadline = Instant::now() + TIMEOUT;
    let mut fresh = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "account still busy after disconnect");
        config.timeout = remaining;
        let mut fresh = BncsSession::connect(config.clone()).unwrap();
        match fresh.logon(&variant, PASSWORD) {
            Ok(()) => break fresh,
            Err(error) => {
                assert_duplicate_logon(error);
                thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let ticket = fresh.logon_realm(REALM).unwrap();
    assert_eq!(ticket.address, second_mcp);
    assert_eq!(ticket.unique_name, account);
    let mut mcp = McpSession::connect(&ticket, fresh.config()).unwrap();
    select_character(&mut mcp, &name);
    assert!(other_mcp.char_list2(8).unwrap().is_empty());
    delete_character(&mut mcp, &name);
}

#[test]
fn database_preserves_account_roster_and_acts_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let mut command = redb_command(&directory);
    let nonce = random_u32();
    let name = format!("Hero{nonce:08x}");
    {
        // Kill and reap the gateway after the acknowledged writes.
        let (_gateway, _bncs, _mcp) = create_character(&mut command, nonce, &name);
    }

    let (_gateway, bncs_addr, mcp_addr) = start_gateway(&mut command);
    let (_bncs, mut mcp) = login(bncs_addr, mcp_addr, nonce, false);
    select_character(&mut mcp, &name);
    delete_character(&mut mcp, &name);
}
