//! Character selection uses the same save, revision and dirty keys as the game host.

use std::io;

use super::{
    BulkReply, CharacterReply, LoadedCharacter, Store, character_keys, decimal, invalid_input,
    invalid_response, read_bulk, read_character, read_count, read_line, valid_identity,
};

// The index supplies names, never arbitrary keys. Bound it before SMEMBERS, then
// recheck the complete membership in the script that reads the saves.
const NAMES: &[u8] = include_bytes!("../scripts/names.lua");

const SNAPSHOT: &[u8] = include_bytes!("../scripts/snapshot.lua");

// A deletion is conditional on both the exact image and the revision observed
// during lookup. Retain the counter even with no save, so an identical starter
// created a second time cannot accept a delayed save from the previous game.
const CHANGE: &[u8] = include_bytes!("../scripts/change.lua");

fn roster_keys(account: &str, name: &str) -> io::Result<[Vec<u8>; 3]> {
    let [revision, blob] = character_keys(account.as_bytes(), name.as_bytes())?;
    let owner = format!("realmd:charowner:{}", name.to_ascii_lowercase()).into_bytes();
    Ok([revision, blob, owner])
}

fn array_len(line: &[u8]) -> io::Result<usize> {
    let count = decimal(line.strip_prefix(b"*").ok_or_else(invalid_response)?)?;
    usize::try_from(count).map_err(|_| invalid_response())
}

impl Store {
    pub(in crate::realm) fn roster(
        &mut self,
        account: &str,
        limit: usize,
    ) -> io::Result<Vec<(String, LoadedCharacter)>> {
        if !valid_identity(account.as_bytes(), b"A") {
            return Err(invalid_input("invalid roster account"));
        }
        let index = format!("realmd:chars:{account}");
        for _ in 0..3 {
            let mut names = self.command(
                &[
                    b"EVAL",
                    NAMES,
                    b"1",
                    index.as_bytes(),
                    limit.to_string().as_bytes(),
                ],
                |reader| {
                    let count = array_len(&read_line(reader)?)?;
                    if count > limit {
                        return Err(invalid_response());
                    }
                    let mut names = Vec::with_capacity(count);
                    for _ in 0..count {
                        let BulkReply::Bytes(name) = read_bulk(reader, 15)? else {
                            return Err(invalid_response());
                        };
                        names.push(String::from_utf8(name).map_err(|_| invalid_response())?);
                    }
                    Ok(names)
                },
            )?;
            if names.is_empty() {
                return Ok(Vec::new());
            }
            names.sort_by_cached_key(|name| name.to_ascii_lowercase());
            if names
                .windows(2)
                .any(|pair| pair[0].eq_ignore_ascii_case(&pair[1]))
            {
                return Err(invalid_response());
            }
            let mut keys = vec![index.as_bytes().to_vec()];
            for name in &names {
                keys.extend(roster_keys(account, name)?);
            }
            let count = keys.len().to_string();
            let namespace = self.namespace;
            let max = namespace.save_lengths().end.to_string();
            let mut args: Vec<&[u8]> = vec![b"EVAL", SNAPSHOT, count.as_bytes()];
            args.extend(keys.iter().map(Vec::as_slice));
            args.extend([account.as_bytes(), max.as_bytes()]);
            args.extend(names.iter().map(String::as_bytes));
            let result = self.command(&args, |reader| {
                let line = read_line(reader)?;
                if line == b"$-1" {
                    return Ok(None);
                }
                if array_len(&line)? != names.len() {
                    return Err(invalid_response());
                }
                let mut records = Vec::with_capacity(names.len());
                for name in &names {
                    match read_character(reader, namespace)? {
                        CharacterReply::Found(save) => records.push((name.clone(), save)),
                        CharacterReply::Unusable => {}
                        CharacterReply::Oversized => return Err(invalid_response()),
                    }
                }
                Ok(Some(records))
            })?;
            if let Some(records) = result {
                return Ok(records);
            }
        }
        Err(io::Error::other("character roster changed during lookup"))
    }

    pub(in crate::realm) fn change_roster(
        &mut self,
        account: &str,
        name: &str,
        limit: usize,
        image: &[u8],
        delete_revision: Option<u64>,
    ) -> io::Result<bool> {
        if !self.namespace.save_lengths().contains(&image.len()) {
            return Err(invalid_input("invalid roster save length"));
        }
        let [revision, blob, owner] = roster_keys(account, name)?;
        let index = format!("realmd:chars:{account}");
        let member = format!("{account}/{name}");
        let limit = limit.to_string();
        let mut args: Vec<&[u8]> = vec![
            b"EVAL",
            CHANGE,
            b"5",
            &revision,
            &blob,
            &owner,
            index.as_bytes(),
            b"realmd:dirty",
            member.as_bytes(),
            name.as_bytes(),
            limit.as_bytes(),
            image,
        ];
        let expected = delete_revision.map(|version| version.to_string());
        if let Some(version) = &expected {
            args.push(version.as_bytes());
        }
        self.command(&args, |reader| match read_count(reader)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid_response()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::Namespace;
    use crate::realm::store::{read_flag, read_ok};
    use std::net::SocketAddr;

    #[test]
    fn native_save_lengths_round_trip_through_roster_and_fenced_host_updates() -> io::Result<()> {
        use crate::realm::store::SaveOutcome;
        let service = crate::native::test_service_for(Namespace::Native34);
        let mut store = Store::for_namespace(service.address(), Namespace::Native34);
        let mut host = Store::for_namespace(service.address(), Namespace::Native34);
        let (account, name) = ("Owner", "Hero");
        let (a, n) = (account.as_bytes(), name.as_bytes());
        let mut image = vec![0x55; 1_048_575];
        let mut next = image.clone();
        *next.last_mut().unwrap() ^= 1;
        assert!(store.change_roster(account, name, 1, &image, None)?);
        assert_eq!(host.load_character(a, n)?.unwrap().bytes, image);
        assert_eq!(store.roster(account, 1)?[0].1.bytes, image);
        assert_eq!(
            host.save_character(a, n, 1, &next, &image)?,
            SaveOutcome::Stale
        );
        assert_eq!(
            host.save_character(a, n, 1, &image, &next)?,
            SaveOutcome::Stored(2)
        );
        assert_eq!(
            host.save_character(a, n, 1, &next, &image)?,
            SaveOutcome::Stale
        );
        assert!(!store.change_roster(account, name, 1, &image, Some(2))?);
        image.push(0);
        for invalid in [image.as_slice(), &[]] {
            assert!(
                store
                    .change_roster(account, name, 1, invalid, Some(2))
                    .is_err()
            );
            assert!(host.save_character(a, n, 2, invalid, &next).is_err());
            assert!(host.save_character(a, n, 2, &next, invalid).is_err());
        }
        assert_eq!(host.load_character(a, n)?.unwrap().bytes, next);
        assert!(store.change_roster(account, name, 1, &next, Some(2))?);
        assert!(store.change_roster(account, name, 1, &[1], None)?);
        assert_eq!(store.roster(account, 1)?[0].1.bytes, [1]);
        assert_eq!(
            host.save_character(a, n, 4, &[1], &[2])?,
            SaveOutcome::Stored(5)
        );
        assert_eq!(host.load_character(a, n)?.unwrap().bytes, [2]);
        Ok(())
    }

    #[test]
    fn local_legacy_roster_rechecks_owner_image_and_exact_store_revision() -> io::Result<()> {
        let store = crate::native::test_service();
        check_legacy_roster_rechecks_owner_image_and_exact_store_revision(store.address())
    }

    fn check_legacy_roster_rechecks_owner_image_and_exact_store_revision(
        address: SocketAddr,
    ) -> io::Result<()> {
        let mut store = Store::new(address);
        let account = format!("RosterLegacy{}", std::process::id());
        let name = format!("Legacy{:x}", std::process::id());
        let [version, blob, owner] = roster_keys(&account, &name)?;
        let index = format!("realmd:chars:{account}");
        let member = format!("{account}/{name}");
        let image = [0x55; Namespace::Legacy.save_lengths().start];
        const REVISION: u64 = (1 << 53) + 1;
        store.command(
            &[b"SET", &version, REVISION.to_string().as_bytes()],
            read_ok,
        )?;
        store.command(&[b"SET", &blob, &image], read_ok)?;
        store.command(&[b"SADD", index.as_bytes(), name.as_bytes()], read_flag)?;
        let records = store.roster(&account, 1)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.version, REVISION);
        assert!(!store.change_roster(&account, "Other", 1, &image, None)?);
        assert!(!store.change_roster(&account, &name, 1, &image, Some(REVISION - 1))?);
        let mut different = image;
        different[0] ^= 1;
        assert!(!store.change_roster(&account, &name, 1, &different, Some(REVISION))?);
        store.command(&[b"SET", &owner, b"Another/Record"], read_ok)?;
        assert!(store.roster(&account, 1)?.is_empty());
        assert!(!store.change_roster(&account, &name, 1, &image, Some(REVISION))?);
        store.command(&[b"SET", &owner, member.as_bytes()], read_ok)?;
        assert!(store.change_roster(&account, &name, 1, &image, Some(REVISION))?);
        assert!(store.change_roster(&account, &name, 1, &image, None)?);
        assert_eq!(store.roster(&account, 1)?[0].1.version, REVISION + 2);
        let dirty: &[&[u8]] = &[b"SISMEMBER", b"realmd:dirty", member.as_bytes()];
        assert_eq!(store.command(dirty, read_count)?, 1);
        assert!(store.change_roster(&account, &name, 1, &image, Some(REVISION + 2))?);
        assert_eq!(store.command(dirty, read_count)?, 0);
        Ok(())
    }
}
