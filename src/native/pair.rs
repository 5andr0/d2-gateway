//! Atomic Native34 character and account stash operations.

use d2_bnet::mcp_client::char_flags;
use d2_save::{
    d2r::game_version,
    layout::d2r_head::{D2rHead, HeaderLadder, Params, Reader},
    save_header::checksum,
};

use super::{Bytes, Db, Namespace, Reply, Result, Value, blob, number, roster, soj};

#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;

const BAD_KEYS: &str = "invalid character/stash keys";
const BAD_IMAGE: &str = "invalid native character image";

fn sized(bytes: &[u8]) -> Result<()> {
    Namespace::Native34
        .save_lengths()
        .contains(&bytes.len())
        .then_some(())
        .ok_or("invalid pair image length")
}

// Use the same fixed head and envelope checks as the gateway starter inspector.
// The server remains responsible for the table-dependent tail.
fn mode(image: &[u8], name: &[u8]) -> Result<&'static [u8]> {
    sized(image)?;
    let mut reader = Reader::new(image);
    let h = D2rHead::read(&mut reader, &Params {})
        .map_err(|_| BAD_IMAGE)?
        .header;
    reader
        .contents(b"gf", "character stats")
        .map_err(|_| BAD_IMAGE)?;
    let HeaderLadder::LadderV104(ladder) = &h.ladder else {
        return Err(BAD_IMAGE);
    };
    let edition = ladder.game_version;
    if h.version != 105
        || !matches!(
            edition,
            game_version::CLASSIC | game_version::EXPANSION | game_version::WARLOCK
        )
        || h.size as usize != image.len()
        || h.checksum != checksum(image)
        || !h
            .preview_name
            .strip_prefix(name)
            .is_some_and(|tail| tail.iter().all(|&b| b == 0))
    {
        return Err(BAD_IMAGE);
    }
    let status = u16::from(h.status);
    Ok(match (
        edition,
        status & char_flags::HARDCORE != 0,
        status & char_flags::LADDER != 0,
    ) {
        (game_version::CLASSIC, false, false) => b"e1:sc",
        (game_version::CLASSIC, true, false) => b"e1:hc",
        (game_version::CLASSIC, false, true) => b"e1:scl",
        (game_version::CLASSIC, true, true) => b"e1:hcl",
        (game_version::EXPANSION, false, false) => b"e2:sc",
        (game_version::EXPANSION, true, false) => b"e2:hc",
        (game_version::EXPANSION, false, true) => b"e2:scl",
        (game_version::EXPANSION, true, true) => b"e2:hcl",
        (game_version::WARLOCK, false, false) => b"sc",
        (game_version::WARLOCK, true, false) => b"hc",
        (game_version::WARLOCK, false, true) => b"scl",
        (game_version::WARLOCK, true, true) => b"hcl",
        _ => return Err(BAD_IMAGE),
    })
}

struct Keys<'a> {
    account: &'a [u8],
    name: &'a [u8],
    member: &'a [u8],
    mode: &'a [u8],
}

fn keys<'a>(cv: &'a [u8], character: &[u8], sv: &[u8], stash: &'a [u8]) -> Result<Keys<'a>> {
    // Match realm::wire::valid_identity, which is private to the realm module.
    let valid = |s: &[u8], max| {
        (1..=max).contains(&s.len())
            && s.iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
    };
    let member = cv.strip_prefix(b"realmd:charver:").ok_or(BAD_KEYS)?;
    let slash = member.iter().position(|&b| b == b'/').ok_or(BAD_KEYS)?;
    let (account, name) = (&member[..slash], &member[slash + 1..]);
    if !valid(account, 31)
        || !valid(name, 15)
        || character != [b"realmd:char:".as_slice(), account, b":", name].concat()
    {
        return Err(BAD_KEYS);
    }
    let suffix = stash.strip_prefix(b"realmd:stash:").ok_or(BAD_KEYS)?;
    let folded = account.to_ascii_lowercase();
    let mode = suffix
        .strip_prefix(folded.as_slice())
        .and_then(|s| s.strip_prefix(b":"))
        .ok_or(BAD_KEYS)?;
    if !matches!(
        mode,
        b"sc"
            | b"hc"
            | b"scl"
            | b"hcl"
            | b"e1:sc"
            | b"e1:hc"
            | b"e1:scl"
            | b"e1:hcl"
            | b"e2:sc"
            | b"e2:hc"
            | b"e2:scl"
            | b"e2:hcl"
    ) || sv.strip_prefix(b"realmd:stashver:") != Some(suffix)
    {
        return Err(BAD_KEYS);
    }
    Ok(Keys {
        account,
        name,
        member,
        mode,
    })
}

fn revision(bytes: &[u8]) -> Result<i64> {
    let n = number(bytes)?;
    if n < 0 {
        return Err("negative pair revision");
    }
    Ok(n)
}

fn successor(bytes: &[u8]) -> Result<Bytes> {
    Ok(revision(bytes)?
        .checked_add(1)
        .ok_or("pair revision overflow")?
        .to_string()
        .into_bytes())
}

fn read_stash<'a>(
    db: &'a Db,
    sv: &[u8],
    stash: &[u8],
) -> Result<(Option<&'a [u8]>, Option<&'a [u8]>)> {
    match (blob(db, sv)?, blob(db, stash)?) {
        (None, None) => Ok((None, None)),
        (Some(v), Some(data)) if revision(v)? > 0 => {
            sized(data)?;
            Ok((Some(v), Some(data)))
        }
        _ => Err("incomplete account stash"),
    }
}

fn load(db: &Db, cv: &[u8], character: &[u8], sv: &[u8], stash: &[u8]) -> Result<Reply> {
    let owner = keys(cv, character, sv, stash)?;
    let Some(image) = blob(db, character)? else {
        // Deleted characters can retain a tombstone revision.
        return Ok(Reply::Array(vec![Reply::Nil; 4]));
    };
    if mode(image, owner.name)? != owner.mode {
        return Err(BAD_KEYS);
    }
    let version = blob(db, cv)?;
    revision(version.unwrap_or(b"0"))?;
    let (stamp, data) = read_stash(db, sv, stash)?;
    Ok(Reply::Array(
        [version, Some(image), stamp, data]
            .map(|v| v.map_or(Reply::Nil, |b| Reply::Bulk(b.to_vec())))
            .into(),
    ))
}

pub(super) fn apply(db: &mut Db, cmd: &[Bytes]) -> Result<Reply> {
    match cmd {
        [op, cv, character, sv, stash] if op == b"D2PAIR.LOAD1" => {
            return load(db, cv, character, sv, stash);
        }
        [op, ..]
            if (op == b"D2PAIR.SAVE1" && cmd.len() == 15)
                || (op == b"D2PAIR.SOJ1" && cmd.len() == 19) => {}
        _ => return Err("invalid pair command"),
    }
    let owner = keys(&cmd[2], &cmd[1], &cmd[6], &cmd[5])?;
    if cmd[3] != [b"realmd:chars:".as_slice(), owner.account].concat()
        || cmd[4] != b"realmd:dirty"
        || cmd[8] != owner.name
        || cmd[9] != owner.member
    {
        return Err(BAD_KEYS);
    }
    let next_char = successor(&cmd[7])?;
    let next_stash = successor(&cmd[10])?;
    sized(&cmd[13])?;
    if cmd[10] == b"0" {
        if !cmd[14].is_empty() {
            return Err("unexpected original stash");
        }
    } else {
        sized(&cmd[14])?;
    }
    for image in &cmd[11..=12] {
        if mode(image, owner.name)? != owner.mode {
            return Err(BAD_KEYS);
        }
    }
    let cv = blob(db, &cmd[2])?.unwrap_or(b"0");
    let character = blob(db, &cmd[1])?;
    let (sv, stash) = read_stash(db, &cmd[6], &cmd[5])?;
    let sv = sv.unwrap_or(b"0");
    let retry = cv == next_char
        && sv == next_stash
        && character == Some(cmd[11].as_slice())
        && stash == Some(cmd[13].as_slice());
    if !retry
        && (cv != cmd[7]
            || sv != cmd[10]
            || character != Some(cmd[12].as_slice())
            || stash.unwrap_or_default() != cmd[14])
    {
        return Ok(Reply::Nil);
    }
    let result = if cmd.len() == 19 {
        let scope = cmd[15].strip_prefix(b"realmd:soj:").ok_or(BAD_KEYS)?;
        u32::try_from(number(scope)?).map_err(|_| BAD_KEYS)?;
        soj::paired_sale(db, cmd, &next_char, retry)?
    } else if retry {
        Reply::Bulk(next_char.clone())
    } else {
        let args = [
            cmd[7].clone(),
            cmd[8].clone(),
            cmd[9].clone(),
            cmd[11].clone(),
            cmd[12].clone(),
        ];
        roster::save(db, &cmd[1..5], &args)?
    };
    if !matches!(result, Reply::Bulk(_)) {
        return Ok(result);
    }
    // No fallible work after the character, indexes and optional ledger commit.
    if !retry {
        db.insert(cmd[5].clone(), Value::Blob(cmd[13].clone()));
        db.insert(cmd[6].clone(), Value::Blob(next_stash.clone()));
    }
    Ok(Reply::Array(vec![
        Reply::Bulk(next_char),
        Reply::Bulk(next_stash),
    ]))
}
