//! Exercise the complete native save-sale request, including durable key selection.
//! The store treats these synthetic character images as opaque byte strings.

use crate::native::{Backend, Engine, Namespace, Reply, dispatch::SAVE_SALE, pg};

const IMAGE: &[u8] = b"realmd:char:acct:Seller";
const REV: &[u8] = b"realmd:charver:acct/Seller";
const ROSTER: &[u8] = b"realmd:chars:acct";
const DIRTY: &[u8] = b"realmd:dirty";
const GROUP: &[u8] = b"realmd:soj:4";
const OTHER: &[u8] = b"realmd:soj:6";
const START: u64 = 9_007_199_254_740_992;

fn run(engine: &mut Engine, args: &[&[u8]]) -> Reply {
    let cmd: Vec<_> = args.iter().map(|arg| arg.to_vec()).collect();
    engine.execute(&cmd).unwrap()
}

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(bytes.to_vec())
}

fn revision(n: u64) -> Reply {
    bulk(n.to_string().as_bytes())
}

fn sell(
    engine: &mut Engine,
    group: &[u8],
    id: u8,
    expected: u64,
    before: u8,
    after: u8,
    terms: (u32, u32),
) -> Reply {
    run(
        engine,
        &[
            b"EVAL",
            SAVE_SALE.as_slice(),
            b"5",
            IMAGE,
            REV,
            ROSTER,
            DIRTY,
            group,
            expected.to_string().as_bytes(),
            b"Seller",
            b"acct/Seller",
            &[after; 64],
            &[before; 64],
            (expected + 1).to_string().as_bytes(),
            format!("id:{id:032x}").as_bytes(),
            terms.0.to_string().as_bytes(),
            terms.1.to_string().as_bytes(),
        ],
    )
}

fn check_save(engine: &mut Engine, version: u64, image: u8) {
    assert_eq!(
        run(engine, &[b"MGET", REV, IMAGE]),
        Reply::Array(vec![revision(version), bulk(&[image; 64])])
    );
    for (key, member) in [(ROSTER, b"Seller".as_slice()), (DIRTY, b"acct/Seller")] {
        assert_eq!(run(engine, &[b"SISMEMBER", key, member]), Reply::Int(1));
    }
}

fn first_sale(engine: &mut Engine) {
    assert_eq!(run(engine, &[b"SET", IMAGE, &[0; 64]]), Reply::Ok);
    let version = START.to_string();
    assert_eq!(run(engine, &[b"SET", REV, version.as_bytes()]), Reply::Ok);
    assert_eq!(
        sell(engine, GROUP, 1, START, 0, 1, (2, 3)),
        revision(START + 1)
    );
}

fn check_first(engine: &mut Engine) {
    assert_eq!(
        sell(engine, GROUP, 1, START, 0, 1, (2, 3)),
        revision(START + 1)
    );
    // Same receipt, different terms. Then isolate each half of the save fence.
    assert_eq!(sell(engine, GROUP, 1, START, 0, 1, (2, 4)), Reply::Nil);
    assert_eq!(sell(engine, GROUP, 2, START, 1, 2, (1, 9)), Reply::Nil);
    assert_eq!(sell(engine, GROUP, 2, START + 1, 0, 2, (1, 9)), Reply::Nil);
    check_save(engine, START + 1, 1);
    assert_eq!(
        run(engine, &[b"HMGET", GROUP, b"head", b"cycle", b"1", b"2"]),
        Reply::Array(vec![bulk(b"1:0"), bulk(b"2:3"), bulk(b"0"), Reply::Nil])
    );
    assert_eq!(run(engine, &[b"HGET", OTHER, b"head"]), Reply::Nil);
}

// Both contenders spend the same revision. One unit finishes the existing target
// of three even though each contender proposes nine for the next cycle.
fn contender(engine: &mut Engine, id: u8) -> Reply {
    sell(engine, GROUP, id, START + 1, 1, id, (1, 9))
}

fn check_walk(engine: &mut Engine, winner: u8) {
    let loser: u8 = if winner == 2 { 3 } else { 2 };
    check_save(engine, START + 2, winner);
    assert_eq!(contender(engine, winner), revision(START + 2));
    assert_eq!(contender(engine, loser), Reply::Nil);
    assert_eq!(sell(engine, GROUP, 1, START, 0, 1, (2, 3)), Reply::Nil);
    assert_eq!(
        run(
            engine,
            &[b"HMGET", GROUP, b"head", b"cycle", b"1", b"2", b"3"]
        ),
        Reply::Array(vec![
            bulk(b"2:1"),
            bulk(b"0:0"),
            bulk(b"0"),
            bulk(b"1"),
            Reply::Nil,
        ])
    );
    let receipt = format!("id:{loser:032x}");
    assert_eq!(
        run(engine, &[b"HGET", GROUP, receipt.as_bytes()]),
        Reply::Nil
    );
    assert_eq!(run(engine, &[b"HGET", OTHER, b"head"]), Reply::Nil);
    check_save(engine, START + 2, winner);
}

fn check_reopened(open: impl Fn() -> Engine, winner: u8) {
    let mut engine = open();
    check_walk(&mut engine, winner);

    // The same character can reuse a receipt ID in an independent group.
    let other = |engine: &mut Engine| sell(engine, OTHER, 1, START + 2, winner, 4, (1, 5));
    assert_eq!(other(&mut engine), revision(START + 3));
    drop(engine);
    let mut engine = open();
    assert_eq!(other(&mut engine), revision(START + 3));
    check_save(&mut engine, START + 3, 4);
    assert_eq!(
        run(
            &mut engine,
            &[b"HMGET", OTHER, b"head", b"cycle", b"1", b"2"]
        ),
        Reply::Array(vec![bulk(b"1:0"), bulk(b"1:5"), bulk(b"0"), Reply::Nil])
    );
    assert_eq!(run(&mut engine, &[b"HGET", GROUP, b"head"]), bulk(b"2:1"));
}

#[test]
#[ignore = "requires a disposable loopback D2_GATEWAY_TEST_PG_PORT with CREATEDB"]
fn postgres_shared_sale_fence_and_reopen() {
    let fixture = pg::Fixture::new();
    let open = || Engine::open(Backend::Postgres(fixture.config()), Namespace::Native34).unwrap();
    let mut a = open();
    let mut b = open();
    first_sale(&mut a);
    check_first(&mut b);

    let start = std::sync::Barrier::new(2);
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| {
            start.wait();
            contender(&mut a, 2)
        });
        start.wait();
        let right = contender(&mut b, 3);
        (left.join().unwrap(), right)
    });
    let winner = match (left, right) {
        (saved, Reply::Nil) if saved == revision(START + 2) => 2,
        (Reply::Nil, saved) if saved == revision(START + 2) => 3,
        replies => panic!("expected exactly one committed sale, got {replies:?}"),
    };
    check_walk(&mut a, winner);
    check_walk(&mut b, winner);
    drop((a, b));
    check_reopened(open, winner);
}

#[test]
fn redb_sale_fence_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("realm.redb");
    let open = || Engine::open(Backend::Local(path.clone()), Namespace::Native34).unwrap();
    first_sale(&mut open());
    let mut engine = open();
    check_first(&mut engine);
    assert_eq!(contender(&mut engine, 2), revision(START + 2));
    drop(engine);
    check_reopened(open, 2);
}
