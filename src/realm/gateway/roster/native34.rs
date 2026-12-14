//! Native rosters require the realm server's table-aware inspection of the full
//! image. Check the envelope and identity here too, before accepting its reply.

use super::*;
use crate::native::Namespace;
use d2_bnet::statstring::parse_character;
use d2_save::{
    d2r::game_version,
    layout::d2r_head::{D2rHead, HeaderLadder, Params, Reader},
};

const VERSION_34: u32 = 105;
pub(super) const WARLOCK: u8 = 7;

pub(super) fn character(
    name: &str,
    save: &LoadedCharacter,
    inspect: &Inspector<'_>,
    encode_d2r: Option<Encoder>,
) -> Option<Character> {
    let bytes = &save.bytes;
    // The store's character length upper bound is exclusive. Apply it to
    // factory output before handing that output to the inspector as well.
    if !Namespace::Native34.save_lengths().contains(&bytes.len()) {
        return None;
    }
    let head = D2rHead::read(&mut Reader::new(bytes), &Params {}).ok()?;
    let h = &head.header;
    let HeaderLadder::LadderV104(ladder) = &h.ladder else {
        return None;
    };
    let (saved_name, padding) = h.preview_name.split_at_checked(name.len())?;
    if h.version != VERSION_34
        || h.size as usize != bytes.len()
        || h.checksum != checksum(bytes)
        || ladder.game_version != game_version::WARLOCK
        || h.class > WARLOCK
        || (h.class == WARLOCK && encode_d2r.is_none())
        || !(1..=99).contains(&h.level)
        || !saved_name.eq_ignore_ascii_case(name.as_bytes())
        || padding.iter().any(|&byte| byte != 0)
    {
        return None;
    }

    // From version 104 the edition determines expansion, independent of status bit 5.
    let flags = char_flags::EXPANSION | (u16::from(h.status) & (MODES | char_flags::DEAD));
    let row = inspect(bytes)?;
    if row.version != h.version
        || row.edition != ladder.game_version
        || !row.name.eq_ignore_ascii_case(name)
        || row.class != h.class
        || row.level != h.level
        || row.flags != flags
        || row.progression != (h.progression & 0x1f)
        || row.max_difficulty > 2
        || row.act.is_some_and(|act| act > 4)
    {
        return None;
    }
    let summary = CharacterSummary {
        class: row.class,
        level: row.level,
        flags: row.flags | (u16::from(row.progression) << 8),
        appearance: row.appearance,
        colors: row.colors,
        ..CharacterSummary::default()
    };
    // A missing or incompatible encoder must never leave a newly created
    // character unlistable or allow a hidden class to log on by name.
    statstring(&summary, 1, encode_d2r).ok()?;
    // A5Q6 completed or finished previously, independently in each bank.
    // The head reader consumes exactly three records of 48 words each.
    let native_baal = std::array::from_fn(|i| head.quests.records[i].words[40] & 0x8001 != 0);
    Some(Character {
        name: name.into(),
        level: row.level,
        flags: row.flags,
        max_difficulty: row.max_difficulty,
        act: row.act,
        revision: save.version,
        native_baal: Some(native_baal),
        summary,
    })
}

pub(super) fn statstring(
    summary: &CharacterSummary,
    total: u16,
    encode_d2r: Option<Encoder>,
) -> io::Result<CBytes> {
    let encode = encode_d2r.unwrap_or(encode_character);
    let blob = encode(summary, total).map_err(io::Error::other)?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "incompatible D2R statstring");
    let parsed = parse_character(blob.as_slice()).ok_or_else(invalid)?;
    let nonzero = |byte| if byte == 0 { 0xff } else { byte };
    // The public parser skips the two-byte, high-bit-marked roster count.
    let count = [0x80 | (total as u8 & 0x7f), 0x80 | (total >> 7) as u8];
    if !blob.as_slice().starts_with(&count)
        || blob.as_slice().contains(&0)
        || parsed.class != summary.class
        || parsed.level != summary.level
        || parsed.flags != summary.flags
        || parsed.appearance != summary.appearance.map(nonzero)
        || parsed.colors != summary.colors.map(nonzero)
        || parsed.guild_tag != summary.guild_tag
    {
        return Err(invalid());
    }
    Ok(blob)
}
