//! Exercise the standalone gateway's durable store with a real game host.
//! Adapted from d2-server d6a271dd, tests/gateway_host.rs.

use std::{
    net::SocketAddr,
    thread,
    time::{Duration, Instant},
};

use d2_bnet::{
    bncs_server::logon,
    mcp_client::{char_flags, class},
    mcp_server::result,
    session::{BncsSession, CharacterAct, Config, McpSession, NewGame, RealmError, random_u32},
};
use d2_gs::{
    belt_commands::BeltCommand,
    d2gs::{Command, GameLogon, Session, SkillHand, WorldEvent},
    d2gs_messages::{ClientMessage, ServerMessage, c2s},
    d2r::Profile,
    item_commands::{GridCell, ItemCommand, ItemGuid, StoragePage},
    movement::{MoveCommand, ServerMotion},
};
use d2_items::items::{
    InvPage, ItemAction, ItemBase, ItemCode, ItemLocation, ItemMode, ItemPacket,
};
use d2_save::save_header::{HEADER_LEN, SaveHeader};

#[path = "support/realm.rs"]
mod support;
use support::{Hosts, NativePostgres, REALM, TIMEOUT, get, native_save};

fn authenticate(
    hosts: &Hosts,
    account: &str,
    register: bool,
    timeout: Duration,
) -> Result<BncsSession, RealmError> {
    let mut config = Config::new(hosts.bncs);
    config.game_port = hosts.game.port();
    config.timeout = timeout;
    let mut bncs = BncsSession::connect(config).unwrap();
    assert_eq!(bncs.logon_type(), 0);
    let password = format!("fixture-{account}");
    if register {
        bncs.create_account(account, &password).unwrap();
    }
    bncs.logon(account, &password)?;
    Ok(bncs)
}

fn logon(hosts: &Hosts, account: &str, register: bool) -> (BncsSession, McpSession) {
    let bncs = authenticate(hosts, account, register, TIMEOUT).unwrap();
    open_lobby(hosts, account, bncs)
}

fn open_lobby(hosts: &Hosts, account: &str, mut bncs: BncsSession) -> (BncsSession, McpSession) {
    let realms = bncs.query_realms().unwrap();
    assert_eq!(realms.len(), 1);
    assert_eq!(realms[0].title, REALM);
    let ticket = bncs.logon_realm(&realms[0].title).unwrap();
    assert_eq!(ticket.address, hosts.mcp);
    assert_eq!(ticket.unique_name, account);
    let mcp = McpSession::connect(&ticket, bncs.config()).unwrap();
    (bncs, mcp)
}

fn assert_busy(error: RealmError) {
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

fn assert_direct_login_blocked(hosts: &Hosts, account: &str) {
    match authenticate(hosts, account, false, TIMEOUT) {
        Err(error) => assert_busy(error),
        Ok(_) => panic!("login succeeded during direct play"),
    }
}

fn wait_for_logon(hosts: &Hosts, account: &str) -> BncsSession {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "account still busy after disconnect");
        match authenticate(hosts, account, false, remaining) {
            Ok(bncs) => return bncs,
            Err(error) => {
                assert_busy(error);
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn select_character(mcp: &mut McpSession, name: &str) {
    select_class(mcp, name, class::PALADIN);
}

fn select_class(mcp: &mut McpSession, name: &str, expected_class: u32) {
    assert_roster_and_act(mcp, name, expected_class);
    mcp.char_logon(name).unwrap();
}

fn assert_roster_and_act(mcp: &mut McpSession, name: &str, expected_class: u32) {
    let roster = mcp.char_list2(8).unwrap();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].name, name);
    let summary = roster[0].summary.as_ref().expect("character statstring");
    assert_eq!(u32::from(summary.class), expected_class);
    assert_eq!(summary.level, 1);
    assert!(summary.expansion());
    // The extension confirms the saved act independently of the statstring.
    assert_eq!(
        mcp.character_acts().unwrap(),
        [CharacterAct {
            name: name.into(),
            act: Some(0)
        }]
    );
}

fn enter(hosts: &Hosts, mcp: &mut McpSession, name: &str, game_name: &str) -> (u16, Session) {
    enter_as(hosts, mcp, name, game_name, class::PALADIN, None)
}

fn enter_as(
    hosts: &Hosts,
    mcp: &mut McpSession,
    name: &str,
    game_name: &str,
    expected_class: u32,
    profile: Option<Profile>,
) -> (u16, Session) {
    let mut game = NewGame::normal(game_name, "");
    game.max_players = 2;
    let created = mcp.create_game(&game).unwrap();
    let ticket = mcp.join_game(&game.name, &game.password).unwrap();
    assert_eq!(ticket.game_token, created.game_token);
    let address = SocketAddr::from((ticket.address, ticket.port));
    assert_eq!(address, hosts.game);
    let (character, class) = ticket.character.expect("selected character");
    assert_eq!(character, name);
    assert_eq!(u32::from(class), expected_class);
    let logon = GameLogon {
        game_hash: ticket.game_hash,
        game_token: ticket.game_token,
        character_class: class,
        character_name: &character,
        locale: 0,
    };
    let session = match profile {
        // Negotiate before the greeting. Only the realm host loads the save.
        Some(profile) => Session::connect_realm_d2r(address, &logon, TIMEOUT, profile).unwrap(),
        None => Session::connect(address, &logon, TIMEOUT).unwrap(),
    };
    assert_eq!(session.d2r_profile(), profile);
    assert!(session.flags.expansion);
    assert_eq!(session.flags.difficulty, 0);
    (created.game_token, session)
}

/// Bound the wait even when unrelated world updates keep the socket readable.
fn until(game: &mut Session, what: &str, mut seen: impl FnMut(WorldEvent) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {what}");
        game.set_read_timeout(remaining).unwrap();
        let event = game
            .next_world_event()
            .unwrap_or_else(|error| panic!("waiting for {what}: {error}"))
            .unwrap_or_else(|| panic!("connection closed before {what}"));
        assert!(
            !matches!(event, WorldEvent::Message(ServerMessage::SavePart(_))),
            "realm host sent a character save while waiting for {what}"
        );
        if seen(event) {
            return;
        }
    }
}

fn in_backpack(packet: &ItemPacket) -> bool {
    packet.item.mode == Some(ItemMode::Stored)
        && matches!(
            packet.item.location,
            Some(ItemLocation::Stored {
                x: 4,
                y: 2,
                page: Some(InvPage::Inventory),
                ..
            })
        )
}

fn load_character(
    game: &mut Session,
    name: &str,
    expected_class: u32,
    mut observe: impl FnMut(WorldEvent),
) {
    let mut assigned = false;
    let mut town = false;
    until(game, "load complete", |event| {
        match event {
            WorldEvent::PlayerAssigned {
                name: player,
                class,
                ..
            } => {
                assert_eq!(player, name.as_bytes());
                assert_eq!(u32::from(class), expected_class);
                assigned = true;
            }
            WorldEvent::ActLoaded { act, area, .. } => {
                assert_eq!((act, area), (0, 1));
                town = true;
            }
            WorldEvent::LoadComplete => return true,
            other => observe(other),
        }
        false
    });
    assert!(assigned, "missing owner assignment");
    assert!(town, "missing Rogue Encampment load");
}

fn load_inventory(game: &mut Session, name: &str) -> (Option<ItemGuid>, bool) {
    let mut belt = None;
    let mut backpack = false;
    load_character(game, name, class::PALADIN, |event| {
        if let WorldEvent::Item(packet) = event
            && packet.item.base == Some(ItemBase::Code(ItemCode(*b"hp1 ")))
        {
            if packet.item.mode == Some(ItemMode::InBelt)
                && matches!(
                    packet.item.location,
                    Some(ItemLocation::Stored { x: 0, .. })
                )
            {
                belt = Some(ItemGuid(packet.item_id));
            }
            backpack |= in_backpack(&packet);
        }
    });
    (belt, backpack)
}

fn finish_visit(game: &mut Session, (belt, backpack): (Option<ItemGuid>, bool), first_visit: bool) {
    if first_visit {
        assert!(!backpack);
        let item = belt.expect("starter healing potion in the first belt slot");
        game.send_belt(&BeltCommand::PickUp { item }).unwrap();
        until(game, "potion on cursor", |event| {
            matches!(event, WorldEvent::Item(p) if p.item_id == item.0
                && p.action == ItemAction::RemoveFromBelt && p.item.mode == Some(ItemMode::OnCursor))
        });
        game.send_item(&ItemCommand::PlaceCursorItem {
            item,
            cell: GridCell { x: 4, y: 2 },
            page: StoragePage::Inventory,
        })
        .unwrap();
        until(game, "potion placed in backpack", |event| {
            matches!(event, WorldEvent::Item(p) if p.item_id == item.0
                && p.action == ItemAction::PutInContainer && in_backpack(&p))
        });
    } else {
        // Live item IDs can change between games. Compare the saved locations.
        assert!(belt.is_none(), "first belt slot refilled after restart");
        assert!(backpack, "missing saved potion in backpack after restart");
    }
    leave(game);
}

fn leave(game: &mut Session) {
    game.send(Command::Leave).unwrap();
    until(game, "termination", |event| {
        matches!(event, WorldEvent::Motion(ServerMotion::Terminated))
    });
    until(game, "unload", |event| event == WorldEvent::UnloadComplete);
    until(game, "successful exit", |event| {
        matches!(
            event,
            WorldEvent::Message(ServerMessage::GameExitSuccessful(_))
        )
    });
}

const WARLOCK_NAME: &str = "RealmWarlock";
const WARLOCK: u32 = 7;
const NATIVE34: Profile = Profile {
    build: 95032,
    save_version: 105,
    layout: 2,
    capabilities: 0x1f,
};

fn revision(store: SocketAddr, key: &str) -> u64 {
    String::from_utf8(get(store, key)).unwrap().parse().unwrap()
}

fn enter_warlock(
    hosts: &Hosts,
    mcp: &mut McpSession,
    game_name: &str,
    game_id: u16,
    expect_hotkey: bool,
) -> Session {
    let (token, mut game) = enter_as(hosts, mcp, WARLOCK_NAME, game_name, WARLOCK, Some(NATIVE34));
    assert_eq!(token, game_id);
    let mut restored = false;
    load_character(&mut game, WARLOCK_NAME, WARLOCK, |event| {
        if let WorldEvent::SkillHotkey(key) = event
            && key.slot == 3
        {
            assert_eq!(
                (key.skill, key.hand(), key.owner()),
                (0, Some(SkillHand::Left), None)
            );
            restored = true;
        }
    });
    assert_eq!(restored, expect_hotkey, "unexpected saved Attack hotkey");
    game
}

fn bind_attack(game: &mut Session) {
    // A native starter is already a full save. Change one binding so an
    // unchanged starter cannot pass the persistence check.
    game.send_message(&ClientMessage::BindHotkey(c2s::BindHotkey {
        skill: 0,
        left: true,
        hotkey: 3,
        item_id: u32::MAX,
    }))
    .unwrap();
    game.send_move(&MoveCommand::Ping {
        tick: 100,
        delay: 0,
    })
    .unwrap();
    until(game, "pong after binding", |event| {
        matches!(event, WorldEvent::Motion(ServerMotion::Pong { .. }))
    });
}

#[test]
#[ignore = "requires D2_SERVER_34_BIN and installed build 95032 data in D2_SERVER_34_TEST_DATA"]
fn gateway_native34_warlock_save_and_rejoin_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("native34.redb");
    let nonce = random_u32();
    let account = format!("owner{nonce:08x}");
    let first_gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
    let save_key = format!("realmd:char:{account}:{WARLOCK_NAME}");
    let revision_key = format!("realmd:charver:{account}/{WARLOCK_NAME}");
    let mut committed = None;
    for visit in 0..2u16 {
        let first = visit == 0;
        let game_id = 46_000 + visit;
        let mut hosts = Hosts::start_native34(&database, first_gsid + u32::from(visit), game_id);
        if let Some((version, bytes)) = committed.take() {
            assert_eq!(revision(hosts.store, &revision_key), version);
            assert!(
                native_save(hosts.store, &save_key) == bytes,
                "save changed on restart"
            );
        }
        let (bncs, mut mcp) = logon(&hosts, &account, first);
        if first {
            assert!(mcp.char_list2(8).unwrap().is_empty());
            assert!(mcp.character_acts().unwrap().is_empty());
            mcp.char_create(WARLOCK, char_flags::EXPANSION, WARLOCK_NAME)
                .unwrap();
        }
        select_class(&mut mcp, WARLOCK_NAME, WARLOCK);
        let before = revision(hosts.store, &revision_key);
        let mut game = enter_warlock(&hosts, &mut mcp, "NativeRealm", game_id, !first);
        if first {
            bind_attack(&mut game);
        }
        leave(&mut game);
        drop((game, mcp, bncs));
        hosts.stop_realm();
        if first {
            let version = revision(hosts.store, &revision_key);
            assert!(
                version > before,
                "host did not commit the changed character"
            );
            committed = Some((version, native_save(hosts.store, &save_key)));
        }
        hosts.stop_gateway();
    }
}

#[test]
#[ignore = "requires D2_SERVER_BIN and installed Legacy Diablo II data in D2_SERVER_TEST_DATA"]
fn gateway_preserves_owned_character_and_inventory_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("realm.redb");
    let mut committed = None;
    let nonce = random_u32();
    let account = format!("owner{nonce:08x}");
    let name = format!("Hero{nonce:08x}");
    let save_key = format!("realmd:char:{account}:{name}");
    let owner_key = format!("realmd:charowner:{}", name.to_ascii_lowercase());
    let member = format!("{account}/{name}");
    let first_gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
    for visit in 0..2u16 {
        let first = visit == 0;
        let game_id = 42_000 + visit;
        let mut hosts = Hosts::start(&database, first_gsid + u32::from(visit), game_id, 1);
        let store = hosts.store;
        if let Some(previous) = committed.take() {
            // Check recovery before either account can cause any new writes.
            assert_eq!(get(store, &owner_key), member.as_bytes());
            assert_eq!(get(store, &save_key), previous);
            let (_bncs, mut other) = logon(&hosts, &format!("guest{nonce:08x}"), true);
            assert!(other.char_list2(8).unwrap().is_empty());
            assert!(other.character_acts().unwrap().is_empty());
            assert!(matches!(
                other.char_logon(&name),
                Err(RealmError::Refused {
                    code: result::CHAR_NOT_FOUND,
                    ..
                })
            ));
        }
        let (bncs, mut mcp) = logon(&hosts, &account, first);
        if first {
            assert!(mcp.char_list2(8).unwrap().is_empty());
            mcp.char_create(class::PALADIN, char_flags::EXPANSION, &name)
                .unwrap();
            let starter = get(store, &save_key);
            assert_eq!(starter.len(), HEADER_LEN);
            assert_eq!(SaveHeader::parse(&starter).unwrap().name, name.as_bytes());
        }
        select_character(&mut mcp, &name);
        let (token, mut game) = enter(&hosts, &mut mcp, &name, "Loopback");
        assert_eq!(token, game_id);
        let inventory = load_inventory(&mut game, &name);
        finish_visit(&mut game, inventory, first);
        drop((game, mcp, bncs));
        // Drain terminal saves while the gateway still serves GET.
        hosts.stop_realm();

        assert_eq!(get(store, &owner_key), member.as_bytes());
        let saved = get(store, &save_key);
        assert!(saved.len() > HEADER_LEN, "starter never became a full save");
        let header = SaveHeader::parse(&saved).unwrap();
        assert_eq!(header.name, name.as_bytes());
        assert_eq!(u32::from(header.class_id), class::PALADIN);
        assert_eq!(header.saved_acts, [0x80, 0, 0]);
        committed = Some(saved);
        // Reap the gateway and release the database before the next visit.
        drop(hosts);
    }
}

#[test]
#[ignore = "requires D2_SERVER_BIN and installed Legacy Diablo II data in D2_SERVER_TEST_DATA"]
fn gateway_blocks_cross_game_join_and_relogin_until_direct_leave() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("realm.redb");
    let nonce = random_u32();
    let gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
    let mut hosts = Hosts::start(&database, gsid, 43_000, 2);
    let start = |account: &str, name: &str, game_name: &str| {
        let (bncs, mut mcp) = logon(&hosts, account, true);
        mcp.char_create(class::PALADIN, char_flags::EXPANSION, name)
            .unwrap();
        select_character(&mut mcp, name);
        let (token, mut game) = enter(&hosts, &mut mcp, name, game_name);
        load_inventory(&mut game, name);
        (bncs, mcp, token, game)
    };

    let account = format!("owner{nonce:08x}");
    let (bncs, mut mcp, first_id, mut first) =
        start(&account, &format!("Hero{nonce:08x}"), "First");
    let (other_bncs, other_mcp, second_id, mut second) = start(
        &format!("guest{nonce:08x}"),
        &format!("Ally{nonce:08x}"),
        "Second",
    );
    assert_ne!(first_id, second_id);

    // Both games are public, with one of two seats occupied in each.
    // Reset only the client's lobby state. The first game connection stays
    // open, so the gateway must refuse the second join on the wire.
    mcp.left_game();
    assert!(matches!(
        mcp.join_game("Second", ""),
        Err(RealmError::Refused {
            code: result::LOGON_FAILED,
            ..
        })
    ));
    drop((mcp, bncs));
    // An immediate refusal alone could race the lobby threads processing EOF.
    for delay in [Duration::ZERO, Duration::from_millis(500)] {
        thread::sleep(delay);
        assert_direct_login_blocked(&hosts, &account);
    }

    leave(&mut first);
    drop(first);
    // The gateway can observe LEAVE after the direct exit acknowledgement.
    // Keep the other game live so host shutdown cannot clear the grant for us.
    drop(wait_for_logon(&hosts, &account));
    leave(&mut second);
    drop((second, other_mcp, other_bncs));
    hosts.stop_realm();
}

fn assert_independent(first: &Hosts, second: &Hosts) {
    assert_ne!(first.bncs, second.bncs);
    assert_ne!(first.mcp, second.mcp);
    assert_ne!(first.store, second.store);
    assert_ne!(first.game, second.game);
}

fn check_direct_claim(
    first: &Hosts,
    second: &Hosts,
    account: &str,
    guest: &str,
) -> (BncsSession, McpSession) {
    assert_direct_login_blocked(second, account);

    // Observe a real reconciliation pass after dropping the lobby sockets.
    // An idle account can move to the peer while the direct player cannot.
    drop(logon(first, guest, true));
    let guest_bncs = wait_for_logon(second, guest);
    let (guest_bncs, mut guest_mcp) = open_lobby(second, guest, guest_bncs);
    assert!(guest_mcp.char_list2(8).unwrap().is_empty());
    assert!(guest_mcp.character_acts().unwrap().is_empty());
    thread::sleep(Duration::from_secs(2));
    assert_direct_login_blocked(second, account);
    (guest_bncs, guest_mcp)
}

#[test]
#[ignore = "requires D2_SERVER_BIN, D2_SERVER_TEST_DATA and a disposable D2_GATEWAY_TEST_PG_PORT"]
fn postgres_gateways_hold_account_until_direct_leave_and_recover_save() {
    let nonce = random_u32();
    let gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
    let account = format!("owner{nonce:08x}");
    let guest = format!("guest{nonce:08x}");
    let name = format!("Hero{nonce:08x}");
    let save_key = format!("realmd:char:{account}:{name}");

    // Leave an unused game ID so the first host stays up after the player leaves.
    let mut first = Hosts::start_postgres(gsid, 44_000, 2);
    let mut second = Hosts::start_postgres(gsid + 1, 45_000, 1);
    assert_independent(&first, &second);

    let (bncs, mut mcp) = logon(&first, &account, true);
    mcp.char_create(class::PALADIN, char_flags::EXPANSION, &name)
        .unwrap();
    select_character(&mut mcp, &name);
    assert_eq!(get(second.store, &save_key).len(), HEADER_LEN);
    let (token, mut game) = enter(&first, &mut mcp, &name, "First");
    assert_eq!(token, 44_000);
    let inventory = load_inventory(&mut game, &name);
    drop((mcp, bncs));
    let (guest_bncs, guest_mcp) = check_direct_claim(&first, &second, &account, &guest);

    // Move the starter potion over the still-live direct socket, then leave cleanly.
    finish_visit(&mut game, inventory, true);
    drop(game);
    let bncs = wait_for_logon(&second, &account);
    let saved = get(second.store, &save_key);
    assert!(saved.len() > HEADER_LEN, "starter never became a full save");
    assert!(
        saved == get(first.store, &save_key),
        "gateways disagree on the committed save"
    );
    let header = SaveHeader::parse(&saved).unwrap();
    assert_eq!(header.name, name.as_bytes());
    assert_eq!(header.saved_acts, [0x80, 0, 0]);
    let (bncs, mut mcp) = open_lobby(&second, &account, bncs);
    select_character(&mut mcp, &name);
    let (token, mut game) = enter(&second, &mut mcp, &name, "Second");
    assert_eq!(token, 45_000);
    let inventory = load_inventory(&mut game, &name);
    finish_visit(&mut game, inventory, false);
    drop((game, mcp, bncs, guest_mcp, guest_bncs));
    second.stop_realm();
    first.stop_realm();
}

#[test]
#[ignore = "requires D2_SERVER_34_BIN, disposable 95032 CASC in D2_SERVER_34_TEST_DATA and D2_GATEWAY_TEST_PG_PORT with CREATEDB"]
fn postgres_native34_gateways_hold_account_until_direct_leave_and_recover_hotkey() {
    let nonce = random_u32();
    let gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
    let account = format!("owner{nonce:08x}");
    let guest = format!("guest{nonce:08x}");
    let save_key = format!("realmd:char:{account}:{WARLOCK_NAME}");
    let revision_key = format!("realmd:charver:{account}/{WARLOCK_NAME}");

    // Keep the first host running through the handoff with a spare game ID.
    let database = NativePostgres::new();
    let mut first = database.start(gsid, 47_000, 2);
    let mut second = database.start(gsid + 1, 48_000, 1);
    assert_independent(&first, &second);

    let (bncs, mut mcp) = logon(&first, &account, true);
    mcp.char_create(WARLOCK, char_flags::EXPANSION, WARLOCK_NAME)
        .unwrap();
    select_class(&mut mcp, WARLOCK_NAME, WARLOCK);
    let before = revision(first.store, &revision_key);
    let starter = native_save(first.store, &save_key);
    assert!(
        starter == native_save(second.store, &save_key),
        "starter not shared"
    );
    let mut game = enter_warlock(&first, &mut mcp, "First", 47_000, false);
    drop((mcp, bncs));
    let guest_sessions = check_direct_claim(&first, &second, &account, &guest);

    bind_attack(&mut game);
    assert_direct_login_blocked(&second, &account);
    leave(&mut game);
    drop(game);

    // Rejoin before stopping either host. Only the direct leave can free the claim.
    let bncs = wait_for_logon(&second, &account);
    first.assert_realm_running();
    let after = revision(second.store, &revision_key);
    assert!(
        after > before,
        "missing character commit after direct leave"
    );
    assert_eq!(after, revision(first.store, &revision_key));
    let saved = native_save(second.store, &save_key);
    assert!(saved != starter, "unchanged native starter");
    assert!(
        saved == native_save(first.store, &save_key),
        "gateways disagree on the committed save"
    );
    let (bncs, mut mcp) = open_lobby(&second, &account, bncs);
    select_class(&mut mcp, WARLOCK_NAME, WARLOCK);
    let mut game = enter_warlock(&second, &mut mcp, "Second", 48_000, true);
    leave(&mut game);
    drop((game, mcp, bncs, guest_sessions));
    second.stop_realm();
    first.stop_realm();
    second.stop_gateway();
    first.stop_gateway();
}

#[cfg(target_os = "linux")]
mod native34_choice {
    use super::*;
    use d2_gs::d2r::{Event, TERROR_ZONE};
    use d2_save::{layout::d2r_head::D2rHead, save_header::checksum};
    use std::{
        io::{Read, Write},
        net::TcpStream,
        time::{SystemTime, UNIX_EPOCH},
    };

    // After serve-realm exits, use its fenced save operation on the test database.
    fn unlock_normal(store: SocketAddr, account: &str) {
        assert!(store.ip().is_loopback());
        let member = format!("{account}/{WARLOCK_NAME}");
        let blob = format!("realmd:char:{account}:{WARLOCK_NAME}");
        let version = format!("realmd:charver:{member}");
        let index = format!("realmd:chars:{account}");
        let before = revision(store, &version);
        let original = native_save(store, &blob);
        let mut head = D2rHead::decode(&original).unwrap();
        assert_eq!(head.header.version, 105);
        assert_eq!(head.header.checksum, checksum(&original));
        assert!(head.encode() == original, "starter did not round-trip");
        assert_eq!(head.header.progression, 0);
        assert_eq!(head.quests.records[0].words[40] & 0x8001, 0);
        head.header.progression = 5;
        head.quests.records[0].words[40] |= 1;
        head.header.checksum = 0;
        head.header.checksum = checksum(&head.encode());
        let updated = head.encode();
        assert_eq!(updated.len(), original.len());
        assert_eq!(checksum(&updated), head.header.checksum);

        let expected = before.to_string();
        let args: [&[u8]; 12] = [
            b"EVAL",
            include_bytes!("../src/realm/scripts/save_character.lua"),
            b"4",
            blob.as_bytes(),
            version.as_bytes(),
            index.as_bytes(),
            b"realmd:dirty",
            expected.as_bytes(),
            WARLOCK_NAME.as_bytes(),
            member.as_bytes(),
            &updated,
            &original,
        ];
        let mut stream = TcpStream::connect_timeout(&store, TIMEOUT).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        write!(stream, "*{}\r\n", args.len()).unwrap();
        for arg in args {
            write!(stream, "${}\r\n", arg.len()).unwrap();
            stream.write_all(arg).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        let next = (before + 1).to_string();
        let reply = format!("${}\r\n{next}\r\n", next.len());
        let mut received = vec![0; reply.len()];
        stream.read_exact(&mut received).unwrap();
        assert_eq!(received, reply.as_bytes());
        assert_eq!(revision(store, &version), before + 1);
        assert!(native_save(store, &blob) == updated);
    }

    fn assert_mask(mcp: &mut McpSession, mask: Option<u8>) {
        let nonce = mcp.begin_terror_eligibility().unwrap();
        let rows = mcp
            .poll_terror_eligibility(nonce, TIMEOUT)
            .unwrap()
            .expect("missing eligibility reply");
        if let Some(mask) = mask {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].name, WARLOCK_NAME);
            assert_eq!(rows[0].mask, mask);
        } else {
            assert!(rows.is_empty());
        }
    }

    // E0 may arrive on either side of LoadComplete. Check the actual host frame.
    fn assert_admission(game: &mut Session, enabled: bool) {
        let deadline = Instant::now() + TIMEOUT;
        let (mut owner, mut town, mut loaded, mut zone) = (false, false, false, false);
        let mut raw = Vec::new();
        while !(owner && town && loaded && zone) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "missing native admission or E0");
            game.set_read_timeout(remaining).unwrap();
            raw.clear();
            match game.next_world_frame(&mut raw).unwrap().expect("early EOF") {
                WorldEvent::PlayerAssigned { name, class, .. } => {
                    assert_eq!(name, WARLOCK_NAME.as_bytes());
                    assert_eq!(u32::from(class), WARLOCK);
                    owner = true;
                }
                WorldEvent::ActLoaded { act, area, .. } => {
                    assert_eq!((act, area), (0, 1));
                    town = true;
                }
                WorldEvent::LoadComplete => loaded = true,
                WorldEvent::Message(ServerMessage::SavePart(_)) => panic!("realm sent a save"),
                _ => {}
            }
            if raw.first() == Some(&TERROR_ZONE) {
                assert!(!zone, "duplicate admission E0");
                let Event::TerrorZone(state) = Event::decode(&raw).unwrap() else {
                    panic!("expected E0")
                };
                eprintln!("Native34 founder choice {enabled}, host E0 {state:?}");
                assert_eq!(state.enabled, enabled);
                if enabled {
                    assert_ne!(state.zone_id, 0);
                    assert_eq!(state.zone_id, u32::from(state.levels[0].level_id));
                    assert!(
                        state
                            .levels
                            .iter()
                            .all(|l| l.level_id > 0 && l.terror_level > 0)
                    );
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                    assert!(state.expires_at > now.as_secs());
                } else {
                    assert_eq!(&raw[1..], &[0; 14]);
                }
                zone = true;
            }
        }
    }

    #[test]
    #[ignore = "requires D2_SERVER_34_BIN, build 95032 D2_SERVER_34_TEST_DATA and an active zone"]
    fn gateway_native34_terror_choice() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("choice.redb");
        let nonce = random_u32();
        let account = format!("owner{nonce:08x}");
        let first_gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
        for (visit, enabled) in [(0u16, false), (1, false), (2, true)] {
            let fresh = visit == 0;
            let game_id = 49_000 + visit;
            let mut hosts =
                Hosts::start_native34(&database, first_gsid + u32::from(visit), game_id);
            let (mut bncs, mut mcp) = logon(&hosts, &account, fresh);
            if fresh {
                assert!(mcp.char_list2(8).unwrap().is_empty());
                assert_mask(&mut mcp, None);
                mcp.char_create(WARLOCK, char_flags::EXPANSION, WARLOCK_NAME)
                    .unwrap();
            }
            select_class(&mut mcp, WARLOCK_NAME, WARLOCK);
            assert_mask(&mut mcp, Some(u8::from(!fresh)));
            let mut request = NewGame::normal("ZoneChoice", "");
            request.max_players = 2;
            if fresh {
                let nonce = mcp
                    .begin_create_game_with_terror_zones(&request, true)
                    .unwrap();
                let refusal = mcp
                    .poll_create_game_with_terror_zones(nonce, TIMEOUT)
                    .unwrap_err();
                assert!(
                    matches!(
                        &refusal,
                        RealmError::Refused {
                            step: "game creation",
                            code: result::LOGON_FAILED,
                            ..
                        }
                    ),
                    "unexpected rejection: {refusal:?}"
                );
            }
            // Reuse the same name and sole game slot after the refusal.
            let nonce = mcp
                .begin_create_game_with_terror_zones(&request, enabled)
                .unwrap();
            let created = mcp
                .poll_create_game_with_terror_zones(nonce, TIMEOUT)
                .unwrap()
                .expect("missing zone create reply");
            assert_eq!(created.game_token, game_id);
            // Before JOIN there is no seat reservation to obscure a duplicate name.
            let nonce = mcp
                .begin_create_game_with_terror_zones(&request, enabled)
                .unwrap();
            let refusal = mcp
                .poll_create_game_with_terror_zones(nonce, TIMEOUT)
                .unwrap_err();
            assert!(
                matches!(
                    &refusal,
                    RealmError::Refused {
                        step: "game creation",
                        code: result::GAME_EXISTS,
                        ..
                    }
                ),
                "unexpected duplicate response: {refusal:?}"
            );
            let ticket = mcp.join_game(&request.name, &request.password).unwrap();
            assert_eq!(ticket.game_token, created.game_token);
            let address = SocketAddr::from((ticket.address, ticket.port));
            assert_eq!(address, hosts.game);
            let (character, class) = ticket.character.expect("selected character");
            assert_eq!(character, WARLOCK_NAME);
            assert_eq!(u32::from(class), WARLOCK);
            let login = GameLogon {
                game_hash: ticket.game_hash,
                game_token: ticket.game_token,
                character_class: class,
                character_name: &character,
                locale: 0,
            };
            let mut game = Session::connect_realm_d2r(address, &login, TIMEOUT, NATIVE34).unwrap();
            assert_eq!(game.d2r_profile(), Some(NATIVE34));
            assert!(game.flags.expansion);
            assert_eq!(game.flags.difficulty, 0);
            assert_admission(&mut game, enabled);
            leave(&mut game);
            drop(game);
            // Return on the original lobby connections, without reconnecting or retrying.
            mcp.left_game();
            bncs.leave_game().unwrap();
            assert_roster_and_act(&mut mcp, &character, u32::from(class));
            assert_mask(&mut mcp, Some(u8::from(!fresh)));
            mcp.char_logon(&character).unwrap();
            drop((mcp, bncs));
            hosts.stop_realm();
            if fresh {
                unlock_normal(hosts.store, &account);
            }
            hosts.stop_gateway();
        }
    }
}

#[cfg(target_os = "linux")]
mod native34_stash {
    use super::*;
    use d2_gs::{
        d2gs::Position,
        monsters::MonsterPacket,
        stash::{Action, Inbox, Request, Tab, Update},
        stash_commands::{StashCommand, UNIT_OBJECT, UPDATEUI_OPENSTASH},
        ui_commands::ServerUiPacket,
        world_objects::StashTracker,
    };
    use d2_save::{layout::d2r_stash::D2rStash, stash::sections};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpStream,
    };

    const PROFILE: Profile = Profile::new(95032, 0x5f);
    const GAME: &str = "StashRealm";

    fn bulk(reader: &mut impl BufRead) -> Option<Vec<u8>> {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "$-1\r\n" {
            return None;
        }
        let len: usize = line
            .strip_prefix('$')
            .unwrap()
            .strip_suffix("\r\n")
            .unwrap()
            .parse()
            .unwrap();
        assert!(len < 1_048_576);
        let mut data = vec![0; len];
        reader.read_exact(&mut data).unwrap();
        let mut end = [0; 2];
        reader.read_exact(&mut end).unwrap();
        assert_eq!(&end, b"\r\n");
        Some(data)
    }

    fn command(store: SocketAddr, args: &[&[u8]], expected: &[u8; 4]) -> BufReader<TcpStream> {
        assert!(store.ip().is_loopback());
        let mut stream = TcpStream::connect_timeout(&store, TIMEOUT).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        write!(stream, "*{}\r\n", args.len()).unwrap();
        for arg in args {
            write!(stream, "${}\r\n", arg.len()).unwrap();
            stream.write_all(arg).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        let mut reader = BufReader::new(stream);
        let mut header = [0; 4];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(&header, expected);
        reader
    }

    struct Pair {
        revision: u64,
        character: Vec<u8>,
        stash: Option<(u64, Vec<u8>)>,
    }

    fn version(bytes: &[u8]) -> u64 {
        std::str::from_utf8(bytes).unwrap().parse().unwrap()
    }

    // Read the actual character/stash pair atomically. A missing character also
    // returns nil stash fields, so require a live starter even on the first read.
    fn load(store: SocketAddr, account: &str, hero: &str) -> Pair {
        let scope = format!("{}:sc", account.to_ascii_lowercase());
        let mut reader = command(
            store,
            &[
                b"D2PAIR.LOAD1",
                format!("realmd:charver:{account}/{hero}").as_bytes(),
                format!("realmd:char:{account}:{hero}").as_bytes(),
                format!("realmd:stashver:{scope}").as_bytes(),
                format!("realmd:stash:{scope}").as_bytes(),
            ],
            b"*4\r\n",
        );
        let revision = bulk(&mut reader).as_deref().map_or(0, version);
        let character = bulk(&mut reader).unwrap();
        assert!(!character.is_empty());
        let stash = match (bulk(&mut reader), bulk(&mut reader)) {
            (None, None) => None,
            (Some(stamp), Some(data)) => {
                let stamp = version(&stamp);
                assert!(stamp > 0 && !data.is_empty());
                Some((stamp, data))
            }
            _ => panic!("incomplete stash pair"),
        };
        Pair {
            revision,
            character,
            stash,
        }
    }

    fn pair(store: SocketAddr, account: &str, hero: &str) -> Option<(u64, Vec<u8>)> {
        load(store, account, hero).stash
    }

    // Change only the first regular page of the host's own fresh image.
    fn with_gold(initial: &[u8], gold: u32) -> Vec<u8> {
        let mut parts = sections(initial).unwrap();
        let page = parts
            .iter_mut()
            .find(|part| D2rStash::decode(part).unwrap().header.kind == 0)
            .unwrap();
        let mut tab = D2rStash::decode(page).unwrap();
        assert_eq!(tab.header.gold, 0);
        assert_eq!(tab.items.as_ref().unwrap().count, 0);
        tab.header.gold = gold;
        let encoded = tab.encode();
        *page = &encoded;
        let image = parts.concat();
        sections(&image).unwrap();
        image
    }

    // Only while the realm is stopped. Compare both prior images and revisions,
    // leaving the synthetic character untouched.
    fn seed(store: SocketAddr, account: &str, hero: &str, saved: &(u64, Vec<u8>)) -> Vec<u8> {
        let prior = load(store, account, hero);
        assert!(prior.stash.as_ref() == Some(saved));
        let scope = format!("{}:sc", account.to_ascii_lowercase());
        let image = with_gold(&saved.1, 37);
        let mut reply = command(
            store,
            &[
                b"D2PAIR.SAVE1",
                format!("realmd:char:{account}:{hero}").as_bytes(),
                format!("realmd:charver:{account}/{hero}").as_bytes(),
                format!("realmd:chars:{account}").as_bytes(),
                b"realmd:dirty",
                format!("realmd:stash:{scope}").as_bytes(),
                format!("realmd:stashver:{scope}").as_bytes(),
                prior.revision.to_string().as_bytes(),
                hero.as_bytes(),
                format!("{account}/{hero}").as_bytes(),
                saved.0.to_string().as_bytes(),
                &prior.character,
                &prior.character,
                &image,
                &saved.1,
            ],
            b"*2\r\n",
        );
        assert_eq!(version(&bulk(&mut reply).unwrap()), prior.revision + 1);
        assert_eq!(version(&bulk(&mut reply).unwrap()), saved.0 + 1);
        let seeded = load(store, account, hero);
        assert_eq!(seeded.revision, prior.revision + 1);
        assert!(seeded.character == prior.character);
        let (stamp, bytes) = seeded.stash.unwrap();
        assert_eq!(stamp, saved.0 + 1);
        assert!(bytes == image);
        image
    }

    #[derive(Default)]
    struct Town {
        camp: bool,
        player: Option<(u32, Position)>,
        objects: StashTracker,
    }

    impl Town {
        fn observe(&mut self, event: &WorldEvent, hero: &str) {
            match event {
                WorldEvent::ActLoaded { act, area, .. } => {
                    assert_eq!((*act, *area), (0, 1));
                    self.camp = true;
                    self.objects.reset_act();
                }
                WorldEvent::Object(object) => {
                    self.objects.on_assign(object);
                }
                WorldEvent::Monster(MonsterPacket::Removed { unit }) => {
                    self.objects.on_removed(unit.unit_type, unit.id.0);
                }
                WorldEvent::PlayerAssigned {
                    id, name, position, ..
                } if name.as_slice() == hero.as_bytes() => {
                    self.player = Some((*id, *position));
                }
                WorldEvent::Position {
                    unit_type: 0,
                    id,
                    position,
                }
                | WorldEvent::Movement {
                    unit_type: 0,
                    id,
                    origin: position,
                    ..
                } if self.player.is_some_and(|(me, _)| me == *id) => {
                    self.player = Some((*id, *position));
                }
                WorldEvent::WalkVerified { position, .. } | WorldEvent::Vitals { position, .. } => {
                    if let Some((_, current)) = &mut self.player {
                        *current = *position;
                    }
                }
                WorldEvent::Motion(ServerMotion::UnitUpdates(units)) => {
                    if let Some((me, current)) = &mut self.player {
                        for unit in units {
                            if unit.unit_type == 0 && unit.unit_id == *me {
                                *current = unit.position;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Run to the live Bank GUID so the server handles collision. The two-subtile
    // margin only schedules the click. Only the matching UI response proves reach.
    fn open_bank(
        game: &mut Session,
        hero: &str,
        mut town: Town,
        inbox: &mut Inbox,
        mut generation: u64,
        admitted: &[u8],
    ) -> u64 {
        let deadline = Instant::now() + TIMEOUT;
        let mut frame = Vec::new();
        let mut target = None;
        let mut clicked = false;
        let mut opened = false;
        let mut partial = false;
        let mut probe = Instant::now();
        loop {
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            assert!(
                !remaining.is_zero(),
                "Bank timeout: {:?}, {target:?}, clicked={clicked}",
                town.player
            );
            let (me, here) = town.player.unwrap();
            let bank = town.objects.stash().copied();
            if target.is_some() {
                assert_eq!(bank, target, "Bank changed during approach");
            }
            if let Some(bank) = bank.filter(|_| town.camp) {
                assert_eq!(bank.spawn_mode, 0);
                let near = here
                    .x
                    .abs_diff(bank.position.x)
                    .max(here.y.abs_diff(bank.position.y))
                    <= 2;
                if !clicked && near {
                    game.send_stash(&StashCommand::Open { object: bank.guid })
                        .unwrap();
                    target = Some(bank);
                    clicked = true;
                } else if target.is_none() {
                    game.send_move(&MoveCommand::RunToUnit {
                        unit_type: UNIT_OBJECT,
                        unit_id: bank.guid,
                    })
                    .unwrap();
                    target = Some(bank);
                    probe = now + Duration::from_millis(500);
                } else if !clicked && now >= probe {
                    // A quiet movement stream must not turn a requested destination
                    // into an assumed player position.
                    game.send_move(&MoveCommand::RequestReassign {
                        unit_type: 0,
                        unit_id: me,
                    })
                    .unwrap();
                    probe = now + Duration::from_millis(500);
                }
            }
            game.set_read_timeout(remaining.min(Duration::from_millis(500)))
                .unwrap();
            frame.clear();
            let event = match game.next_world_frame(&mut frame) {
                Ok(Some(event)) => event,
                Ok(None) => panic!("early EOF during Bank approach"),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => panic!("Bank approach: {e}"),
            };
            town.observe(&event, hero);
            match event {
                WorldEvent::Message(ServerMessage::SavePart(_)) => panic!("realm sent a save"),
                WorldEvent::Other(0xe5 | 0xe6) => {
                    partial = true;
                    if let Some(update) = inbox.push(&frame).unwrap() {
                        let Update::Snapshot(snapshot) = update else {
                            panic!("unexpected result before withdrawal")
                        };
                        assert!(!snapshot.final_save && snapshot.character.is_empty());
                        assert!(
                            snapshot.stash == admitted,
                            "stash changed before withdrawal"
                        );
                        assert_eq!(snapshot.generation, generation + 1);
                        generation = snapshot.generation;
                        partial = false;
                    }
                }
                WorldEvent::Ui(ServerUiPacket::TradeUi(UPDATEUI_OPENSTASH)) => {
                    assert!(clicked && !opened, "unsolicited or duplicate Bank open");
                    opened = true;
                }
                WorldEvent::InteractionStopped { .. } if clicked => {
                    panic!("Bank interaction stopped")
                }
                WorldEvent::Ui(ServerUiPacket::TradeUi(_)) if opened => panic!("Bank UI changed"),
                _ => {}
            }
            if opened && !partial && !game.world_event_buffered() {
                assert_eq!(town.objects.stash().copied(), target);
                assert_eq!(game.dropped_frames(), 0);
                return generation;
            }
        }
    }

    fn join(
        hosts: &Hosts,
        mcp: &mut McpSession,
        hero: &str,
        founder: bool,
    ) -> (Session, Vec<u8>, Inbox, u64, Town) {
        // The MCP session derives ticket identity from its last roster.
        let roster = mcp.char_list2(8).unwrap();
        let mut selected = roster.iter().filter(|row| row.name == hero);
        let summary = selected.next().unwrap().summary.as_ref().unwrap();
        assert!(selected.next().is_none());
        assert_eq!(u32::from(summary.class), WARLOCK);
        assert!(summary.expansion());
        mcp.char_logon(hero).unwrap();
        if founder {
            let mut request = NewGame::normal(GAME, "");
            request.max_players = 2;
            mcp.create_game(&request).unwrap();
        }
        let ticket = mcp.join_game(GAME, "").unwrap();
        let address = SocketAddr::from((ticket.address, ticket.port));
        assert_eq!(address, hosts.game);
        let (name, class) = ticket.character.unwrap();
        assert_eq!(name, hero);
        assert_eq!(u32::from(class), WARLOCK);
        let logon = GameLogon {
            game_hash: ticket.game_hash,
            game_token: ticket.game_token,
            character_class: class,
            character_name: &name,
            locale: 0,
        };
        let mut game = Session::connect_realm_stash_d2r(address, &logon, TIMEOUT, PROFILE).unwrap();
        assert_eq!(game.d2r_profile(), Some(PROFILE));
        let mut inbox = Inbox::realm();
        let mut frame = Vec::new();
        let mut stash: Option<(Vec<u8>, u64)> = None;
        let mut loaded = false;
        let mut town = Town::default();
        let mut partial = false;
        let deadline = Instant::now() + TIMEOUT;
        while !loaded || town.player.is_none() || stash.is_none() || partial {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "missing admission or stash snapshot");
            game.set_read_timeout(remaining).unwrap();
            frame.clear();
            let event = game.next_world_frame(&mut frame).unwrap().expect("early EOF");
            town.observe(&event, hero);
            match event {
                WorldEvent::LoadComplete => loaded = true,
                WorldEvent::Message(ServerMessage::SavePart(_)) => panic!("realm sent a save"),
                WorldEvent::Other(op @ (0xe5 | 0xe6)) => {
                    assert_eq!(frame.first(), Some(&op));
                    partial = true;
                    if let Some(update) = inbox.push(&frame).unwrap() {
                        let Update::Snapshot(snapshot) = update else {
                            panic!("expected admission snapshot")
                        };
                        assert!(!snapshot.final_save && snapshot.character.is_empty());
                        assert!(!snapshot.stash.is_empty());
                        if let Some((bytes, generation)) = &mut stash {
                            assert!(snapshot.stash == *bytes, "stash changed during admission");
                            assert_eq!(snapshot.generation, *generation + 1);
                            *generation = snapshot.generation;
                        } else {
                            assert!(stash.replace((snapshot.stash, snapshot.generation)).is_none());
                        }
                        partial = false;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(game.dropped_frames(), 0);
        let (bytes, generation) = stash.unwrap();
        (game, bytes, inbox, generation, town)
    }

    fn withdraw(game: &mut Session, mut inbox: Inbox, generation: u64, expected: &[u8]) {
        let request = Request {
            nonce: 1,
            generation,
            action: Action::Gold {
                tab: Tab::Shared(0),
                amount: -11,
            },
        };
        game.send_shared_stash(&request).unwrap();
        let mut accepted = false;
        let mut frame = Vec::new();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "missing withdrawal result or checkpoint");
            game.set_read_timeout(remaining).unwrap();
            frame.clear();
            match game.next_world_frame(&mut frame).unwrap().expect("early EOF") {
                WorldEvent::Message(ServerMessage::SavePart(_)) => panic!("realm sent a save"),
                WorldEvent::Other(0xe5 | 0xe6) => match inbox.push(&frame).unwrap() {
                    None => continue,
                    Some(Update::Result {
                        nonce,
                        generation: stamp,
                        accepted: ok,
                    }) => {
                        assert_eq!((nonce, stamp), (request.nonce, generation));
                        assert!(ok && !accepted, "withdrawal rejected or duplicated");
                        accepted = true;
                    }
                    Some(Update::Snapshot(snapshot)) => {
                        assert!(accepted && !snapshot.final_save && snapshot.character.is_empty());
                        assert_eq!(snapshot.generation, generation + 1);
                        assert!(snapshot.stash == expected, "wrong withdrawal checkpoint");
                        assert_eq!(game.dropped_frames(), 0);
                        break;
                    }
                    Some(Update::Rewards { .. }) => panic!("unexpected stash rewards update"),
                },
                _ => {}
            }
        }
    }

    // A pong fences queued events without assuming a quiet socket or different
    // initial bytes for two empty stashes.
    fn assert_no_peer_snapshot(game: &mut Session) {
        game.send_move(&MoveCommand::Ping {
            tick: 100,
            delay: 0,
        })
        .unwrap();
        until(game, "peer snapshot barrier", |event| {
            assert!(
                !matches!(event, WorldEvent::Other(0xe5 | 0xe6)),
                "foreign stash frame"
            );
            matches!(event, WorldEvent::Motion(ServerMotion::Pong { .. }))
        });
    }

    // Guest departure also checkpoints the remaining owner. Keep the admission
    // inbox through exit so every intervening image is checked, including the
    // final one. A pong alone cannot prove that a checkpoint arrived.
    fn check_owner(
        game: &mut Session,
        inbox: &mut Inbox,
        generation: &mut u64,
        expected: &[u8],
        leaving: bool,
    ) {
        let start = *generation;
        if leaving {
            game.send(Command::Leave).unwrap();
        } else {
            game.send_move(&MoveCommand::Ping {
                tick: 101,
                delay: 0,
            })
            .unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        let mut frame = Vec::new();
        let mut partial = false;
        let mut final_save = false;
        let mut pong = false;
        let mut terminated = false;
        let mut unloaded = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "missing owner checkpoint or barrier");
            game.set_read_timeout(remaining).unwrap();
            frame.clear();
            match game.next_world_frame(&mut frame).unwrap().expect("early EOF") {
                WorldEvent::Message(ServerMessage::SavePart(_)) => panic!("realm sent a save"),
                WorldEvent::Other(0xe5 | 0xe6) => {
                    partial = true;
                    if let Some(update) = inbox.push(&frame).unwrap() {
                        let Update::Snapshot(snapshot) = update else {
                            panic!("unsolicited owner stash result")
                        };
                        assert!(snapshot.character.is_empty());
                        assert!(snapshot.stash == expected, "foreign or stale owner stash");
                        assert_eq!(snapshot.generation, *generation + 1);
                        *generation = snapshot.generation;
                        final_save = snapshot.final_save;
                        assert!(leaving || !final_save, "premature owner final save");
                        partial = false;
                    }
                }
                WorldEvent::Motion(ServerMotion::Pong { .. }) => pong = true,
                WorldEvent::Motion(ServerMotion::Terminated) => {
                    assert!(leaving && !terminated);
                    terminated = true;
                }
                WorldEvent::UnloadComplete => {
                    assert!(terminated && !unloaded);
                    unloaded = true;
                }
                WorldEvent::Message(ServerMessage::GameExitSuccessful(_)) => {
                    assert!(unloaded && final_save && !partial);
                    break;
                }
                _ => {}
            }
            if !leaving && pong && *generation > start && !partial {
                break;
            }
        }
        assert_eq!(game.dropped_frames(), 0);
    }

    #[test]
    #[ignore = "requires matched --shared-stash D2_SERVER_34_BIN and build 95032 D2_SERVER_34_TEST_DATA"]
    fn gateway_native34_shared_stash_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("stash.redb");
        let nonce = random_u32();
        let account = format!("owner{nonce:08x}");
        let other = format!("peer{nonce:08x}");
        let gsid = (nonce & 0x3fff_ffff) | 0x4000_0000;
        let [first, second, peer] = ["Ashvale", "Birchvale", "Cedarvale"];

        let mut hosts = Hosts::start_native34_stash(&database, gsid, 48000);
        let (bncs, mut mcp) = logon(&hosts, &account, true);
        mcp.char_create(WARLOCK, char_flags::EXPANSION, first)
            .unwrap();
        assert!(pair(hosts.store, &account, first).is_none());
        let (mut game, initial, _, _, _) = join(&hosts, &mut mcp, first, true);
        leave(&mut game);
        drop((game, mcp, bncs));
        hosts.stop_realm();
        let saved = pair(hosts.store, &account, first).expect("stash was not initialized");
        assert!(
            saved.1 == initial,
            "initial stash differs from committed image"
        );
        let seeded = seed(hosts.store, &account, first, &saved);
        let seed_version = saved.0 + 1;
        hosts.stop_gateway();

        let mut hosts = Hosts::start_native34_stash(&database, gsid + 1, 48001);
        let (bncs, mut mcp) = logon(&hosts, &account, false);
        let (mut game, admitted, mut inbox, generation, town) = join(&hosts, &mut mcp, first, true);
        assert!(admitted == seeded, "missing seeded gold on admission");
        let expected = with_gold(&initial, 26);
        assert!(expected != initial && expected != seeded);
        let generation = open_bank(&mut game, first, town, &mut inbox, generation, &admitted);
        withdraw(&mut game, inbox, generation, &expected);
        leave(&mut game);
        drop((game, mcp, bncs));
        hosts.stop_realm();
        let saved = pair(hosts.store, &account, first).unwrap();
        assert!(saved.0 > seed_version && saved.1 == expected);
        hosts.stop_gateway();

        let mut hosts = Hosts::start_native34_stash(&database, gsid + 2, 48002);
        let (bncs, mut mcp) = logon(&hosts, &account, false);
        assert!(pair(hosts.store, &account, first).as_ref() == Some(&saved));
        mcp.char_create(WARLOCK, char_flags::EXPANSION, second)
            .unwrap();
        assert!(pair(hosts.store, &account, second).as_ref() == Some(&saved));
        let (mut game, restored, mut inbox, mut generation, _) =
            join(&hosts, &mut mcp, second, true);
        assert!(
            restored == saved.1,
            "second hero did not receive the stored stash"
        );

        let (peer_bncs, mut peer_mcp) = logon(&hosts, &other, true);
        peer_mcp
            .char_create(WARLOCK, char_flags::EXPANSION, peer)
            .unwrap();
        assert!(pair(hosts.store, &other, peer).is_none());
        let before = pair(hosts.store, &account, second).unwrap();
        let (mut guest, separate, _, _, _) = join(&hosts, &mut peer_mcp, peer, false);
        assert_no_peer_snapshot(&mut game);
        assert!(separate == initial && separate != restored && separate != seeded);
        leave(&mut guest);
        drop((guest, peer_mcp, peer_bncs));
        check_owner(&mut game, &mut inbox, &mut generation, &expected, false);
        // The server checkpoints each survivor when a guest leaves. Both
        // revisions advance even if the stash contents were unchanged.
        let after = pair(hosts.store, &account, second).unwrap();
        assert_eq!(after.0, before.0 + 1);
        assert!(after.1 == before.1 && after.1 == expected);
        assert!(pair(hosts.store, &account, first).as_ref() == Some(&after));
        check_owner(&mut game, &mut inbox, &mut generation, &expected, true);
        drop((game, mcp, bncs));
        hosts.stop_realm();
        let current = pair(hosts.store, &account, second).unwrap();
        assert!(current.0 >= after.0 && current.1 == restored);
        assert!(pair(hosts.store, &account, first).as_ref() == Some(&current));
        assert!(pair(hosts.store, &other, peer).unwrap().1 == separate);
        hosts.stop_gateway();
    }
}
