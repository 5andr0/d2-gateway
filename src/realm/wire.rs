//! Realm identity validation and game-host control messages for gateway tests.

pub(super) fn valid_identity(account: &[u8], character: &[u8]) -> bool {
    // Keep the spelling used by realmd's save and version keys.
    key_name(account, 31) && key_name(character, 15)
}

fn key_name(bytes: &[u8], max_bytes: usize) -> bool {
    (1..=max_bytes).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
}

#[cfg(test)]
pub(super) use host::{
    DecodedRequest, Membership, RequestKind, decode_request, encode_close_game, encode_game_info,
    encode_population_update,
};

#[cfg(test)]
mod host {
    use super::valid_identity;
    use std::io;

    use d2_realm::control::{
        ControlPacket, Dialect, GsControl, GsRecord, HEADER_LEN, Strings, decode_gs_control,
        encode_gs_control, encode_gs_record,
    };

    const CREATE_GAME: u16 = 0x20;
    const JOIN_GAME: u16 = 0x21;
    const UPDATE_GAME_INFO: u16 = 0x22;
    const CLOSE_GAME: u16 = 0x23;
    const FAILED: u32 = 1;
    pub(super) const REQUEST_BYTES: usize = 1024;
    const CREATE_BYTES: usize = 512;
    const JOIN_BYTES: usize = 160;
    const LABEL_BYTES: usize = 96;

    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::realm) enum DecodedRequest {
        Request(Request),
        Refused { seqno: u32, reply: Vec<u8> },
        Ignored,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::realm) struct Request {
        pub seqno: u32,
        pub kind: RequestKind,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::realm) enum RequestKind {
        Create(Create),
        Join(Join),
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::realm) struct Create {
        pub ladder: bool,
        pub expansion: bool,
        pub difficulty: u8,
        pub hardcore: bool,
        pub game_name: String,
        pub password: Vec<u8>,
        pub description: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::realm) struct Join {
        pub game_id: u16,
        pub token: u16,
        pub character: String,
        pub account: String,
        pub guild_tag: Vec<u8>,
    }

    impl Request {
        /// Create success carries the assigned ID. Join always echoes the requested ID.
        pub(in crate::realm) fn reply(&self, result: u32, game_id: u16) -> Vec<u8> {
            let (packet_type, game_id) = match &self.kind {
                RequestKind::Create(_) => (CREATE_GAME, if result == 0 { game_id } else { 0 }),
                RequestKind::Join(join) => (JOIN_GAME, join.game_id),
            };
            game_reply(packet_type, self.seqno, result, u32::from(game_id))
        }
    }

    /// A framing error has no reply. A known request with an invalid body gets a refusal
    /// carrying the request sequence, so the realm does not need to wait for its timeout.
    pub(in crate::realm) fn decode_request(frame: &[u8]) -> io::Result<DecodedRequest> {
        if frame.len() > REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "realm control request exceeds the store reader limit",
            ));
        }
        let packet = decode_gs_control(frame, true, Dialect::Realmd)?;
        let kind = match (packet.packet_type, packet.body) {
            (
                CREATE_GAME,
                GsControl::CreateGameReq {
                    ladder,
                    expansion,
                    difficulty,
                    hardcore,
                    tail,
                },
            ) if frame.len() <= CREATE_BYTES => {
                create(ladder, expansion, difficulty, hardcore, tail)
            }
            (
                JOIN_GAME,
                GsControl::JoinGameReq {
                    gameid,
                    token,
                    tail,
                },
            ) if frame.len() <= JOIN_BYTES => join(gameid, token, tail),
            (CREATE_GAME | JOIN_GAME, _) => None,
            _ => return Ok(DecodedRequest::Ignored),
        };

        Ok(match kind {
            Some(kind) => DecodedRequest::Request(Request {
                seqno: packet.seqno,
                kind,
            }),
            None => {
                let game_id = if packet.packet_type == JOIN_GAME {
                    frame
                        .get(HEADER_LEN..HEADER_LEN + 4)
                        .and_then(|bytes| bytes.try_into().ok())
                        .map_or(0, u32::from_le_bytes)
                } else {
                    0
                };
                DecodedRequest::Refused {
                    seqno: packet.seqno,
                    reply: game_reply(packet.packet_type, packet.seqno, FAILED, game_id),
                }
            }
        })
    }

    fn create(
        ladder: u8,
        expansion: u8,
        difficulty: u8,
        hardcore: u8,
        tail: Strings,
    ) -> Option<RequestKind> {
        if !tail.terminated || ladder > 1 || expansion > 1 || difficulty > 2 || hardcore > 1 {
            return None;
        }
        let [game_name, password, description]: [Vec<u8>; 3] = tail.items.try_into().ok()?;
        // Match the realm's printable game key and the widths in its game record.
        if !(1..=15).contains(&game_name.len())
            || !game_name.iter().all(|b| (0x20..=0x7e).contains(b))
            || password.len() > 16
            || description.len() > 32
        {
            return None;
        }
        Some(RequestKind::Create(Create {
            ladder: ladder == 1,
            expansion: expansion == 1,
            difficulty,
            hardcore: hardcore == 1,
            game_name: String::from_utf8(game_name).ok()?,
            password,
            description,
        }))
    }

    fn join(game_id: u32, token: u32, tail: Strings) -> Option<RequestKind> {
        if !tail.terminated || game_id == 0 || token == 0 {
            return None;
        }
        // The third string in the realmd request is the optional guild tag.
        let [character, account, guild_tag]: [Vec<u8>; 3] = tail.items.try_into().ok()?;
        if !valid_identity(&account, &character)
            || guild_tag.len() > 3
            || !guild_tag.iter().all(u8::is_ascii_alphabetic)
        {
            return None;
        }
        Some(RequestKind::Join(Join {
            game_id: game_id.try_into().ok()?,
            token: token.try_into().ok()?,
            character: String::from_utf8(character).ok()?,
            account: String::from_utf8(account).ok()?,
            guild_tag,
        }))
    }

    fn game_reply(packet_type: u16, seqno: u32, result: u32, gameid: u32) -> Vec<u8> {
        encode_gs_control(&ControlPacket {
            packet_type,
            seqno,
            body: GsControl::GameReply { result, gameid },
        })
    }

    /// Heartbeat data stored as a store value, with no D2CS control header.
    pub(super) fn encode_heartbeat(record: &GsRecord) -> io::Result<Vec<u8>> {
        if record.game_port == 0
            || record.maxgame == 0
            || record.live > record.maxgame
            || record.full > 1
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid realm heartbeat fields",
            ));
        }
        Ok(encode_gs_record(&GsRecord {
            ip: record.ip,
            game_port: record.game_port,
            maxgame: record.maxgame,
            live: record.live,
            full: record.full,
            labels: record.labels[..record.labels.len().min(LABEL_BYTES)].to_vec(),
        }))
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::realm) enum Membership {
        Enter,
        Leave,
        Present,
    }

    /// Report the game's absolute player count and an admitted member's identity.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches the host membership packet fields"
    )]
    pub(in crate::realm) fn encode_game_info(
        seqno: u32,
        game_id: u16,
        event: Membership,
        players: u32,
        character: &str,
        account: &str,
        level: u32,
        class: u32,
    ) -> Vec<u8> {
        let flag = match event {
            Membership::Enter => 1,
            Membership::Leave => 2,
            Membership::Present => 3,
        };
        encode_game_update(
            seqno,
            game_id,
            flag,
            players,
            level,
            class,
            vec![character.as_bytes().to_vec(), account.as_bytes().to_vec()],
        )
    }

    /// Report an absolute population change without identifying a member.
    pub(in crate::realm) fn encode_population_update(
        seqno: u32,
        game_id: u16,
        players: u32,
    ) -> Vec<u8> {
        encode_game_update(seqno, game_id, 0, players, 0, 0, vec![Vec::new()])
    }

    fn encode_game_update(
        seqno: u32,
        game_id: u16,
        flag: u32,
        players: u32,
        level: u32,
        class: u32,
        names: Vec<Vec<u8>>,
    ) -> Vec<u8> {
        encode_gs_control(&ControlPacket {
            packet_type: UPDATE_GAME_INFO,
            seqno,
            body: GsControl::UpdateGameInfo {
                flag,
                gameid: u32::from(game_id),
                players: Some(players),
                charlevel: level,
                charclass: class,
                tail: Strings {
                    items: names,
                    terminated: true,
                },
            },
        })
    }

    pub(in crate::realm) fn encode_close_game(seqno: u32, game_id: u16) -> Vec<u8> {
        encode_gs_control(&ControlPacket {
            packet_type: CLOSE_GAME,
            seqno,
            body: GsControl::CloseGame {
                reserved: Some(0),
                gameid: u32::from(game_id),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::host::*;
    use d2_realm::control::GsRecord;

    // Fixed request bytes keep the decoder checks independent of the encoder.
    const CREATE: &[u8] = b"\x1a\x00\x20\x00\x78\x56\x34\x12\x01\x01\x02\x01Offline\0\0Wire\0";
    const JOIN: &[u8] =
        b"\x25\x00\x21\x00\x79\x56\x34\x12\x41\x9c\0\0\x41\x9c\0\0Tester\0Account_7\0ABC\0";

    #[test]
    fn decodes_vr1_requests_and_echoes_reply_sequences() {
        let DecodedRequest::Request(create) = decode_request(CREATE).unwrap() else {
            panic!("expected create request");
        };
        assert_eq!(
            create,
            Request {
                seqno: 0x1234_5678,
                kind: RequestKind::Create(Create {
                    ladder: true,
                    expansion: true,
                    difficulty: 2,
                    hardcore: true,
                    game_name: "Offline".into(),
                    password: Vec::new(),
                    description: b"Wire".to_vec(),
                }),
            }
        );
        assert_eq!(
            create.reply(0, 40001).as_slice(),
            b"\x10\x00\x20\x00\x78\x56\x34\x12\0\0\0\0\x41\x9c\0\0"
        );
        assert_eq!(
            create.reply(3, 40001).as_slice(),
            b"\x10\x00\x20\x00\x78\x56\x34\x12\x03\0\0\0\0\0\0\0"
        );
        let DecodedRequest::Request(join) = decode_request(JOIN).unwrap() else {
            panic!("expected join request");
        };
        assert_eq!(
            join,
            Request {
                seqno: 0x1234_5679,
                kind: RequestKind::Join(Join {
                    game_id: 40001,
                    token: 40001,
                    character: "Tester".into(),
                    account: "Account_7".into(),
                    guild_tag: b"ABC".to_vec(),
                }),
            }
        );
        assert_eq!(
            join.reply(0, 0).as_slice(),
            b"\x10\x00\x21\x00\x79\x56\x34\x12\0\0\0\0\x41\x9c\0\0"
        );
        assert_eq!(
            encode_close_game(0x1234_567a, 40001).as_slice(),
            b"\x10\x00\x23\x00\x7a\x56\x34\x12\0\0\0\0\x41\x9c\0\0"
        );
    }

    #[test]
    fn rejects_invalid_framing_and_refuses_invalid_known_requests() {
        assert!(decode_request(&CREATE[..CREATE.len() - 1]).is_err());
        assert!(decode_request(&[0; REQUEST_BYTES + 1]).is_err());
        assert_eq!(
            decode_request(b"\x08\x00\x13\x00\x01\0\0\0").unwrap(),
            DecodedRequest::Ignored
        );
        assert_eq!(
            decode_request(b"\x08\x00\x20\x00\x78\x56\x34\x12").unwrap(),
            DecodedRequest::Refused {
                seqno: 0x1234_5678,
                reply: b"\x10\x00\x20\x00\x78\x56\x34\x12\x01\0\0\0\0\0\0\0".to_vec(),
            }
        );
        let mut join = JOIN.to_vec();
        // Store keys accept only the realm's account/character identifier alphabet.
        join[23] = b' ';
        assert_eq!(
            decode_request(&join).unwrap(),
            DecodedRequest::Refused {
                seqno: 0x1234_5679,
                reply: b"\x10\x00\x21\x00\x79\x56\x34\x12\x01\0\0\0\x41\x9c\0\0".to_vec(),
            }
        );
    }

    #[test]
    fn encodes_bounded_vr1_heartbeat_without_a_control_header() {
        let mut record = GsRecord {
            ip: [127, 0, 0, 1],
            game_port: 4001,
            maxgame: 1,
            live: 0,
            full: 1,
            labels: b"v=offline".to_vec(),
        };
        assert_eq!(
            encode_heartbeat(&record).unwrap().as_slice(),
            b"\x7f\0\0\x01\xa1\x0f\x01\0\0\0\0\0\0\0\x01v=offline"
        );
        record.labels.resize(97, b'a');
        assert_eq!(encode_heartbeat(&record).unwrap().len(), 111);
        record.full = 2;
        assert!(encode_heartbeat(&record).is_err());
    }

    #[test]
    fn encodes_named_membership_notices_with_absolute_counts() {
        // D2CS header, five little-endian words, then character and account C strings.
        let cases: [(Membership, u32, u32, &[u8]); 3] = [
            (
                Membership::Enter,
                0x1234_567a,
                1,
                b"\x2d\0\x22\0\x7a\x56\x34\x12\x01\0\0\0\x41\x9c\0\0\x01\0\0\0\x2a\0\0\0\x01\0\0\0Tester\0Account_7\0",
            ),
            (
                Membership::Leave,
                0x1234_567b,
                0,
                b"\x2d\0\x22\0\x7b\x56\x34\x12\x02\0\0\0\x41\x9c\0\0\0\0\0\0\x2a\0\0\0\x01\0\0\0Tester\0Account_7\0",
            ),
            (
                Membership::Present,
                0x1234_567c,
                1,
                b"\x2d\0\x22\0\x7c\x56\x34\x12\x03\0\0\0\x41\x9c\0\0\x01\0\0\0\x2a\0\0\0\x01\0\0\0Tester\0Account_7\0",
            ),
        ];
        for (event, seqno, players, expected) in cases {
            let packet =
                encode_game_info(seqno, 40001, event, players, "Tester", "Account_7", 42, 1);
            assert_eq!(packet.as_slice(), expected, "{event:?}");
        }
    }

    #[test]
    fn encodes_population_update_with_only_an_empty_character() {
        assert_eq!(
            encode_population_update(0x1234_5679, 40001, 1).as_slice(),
            b"\x1d\0\x22\0\x79\x56\x34\x12\0\0\0\0\x41\x9c\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0"
        );
    }
}
