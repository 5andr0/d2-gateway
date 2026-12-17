//! One d2-server process per request. Saves only cross anonymous pipes.
//! The server owns table-dependent validation. Account ownership and the
//! comparison with the stored character name remain the roster's responsibility.

use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use d2_bnet::mcp_client::{CharCreate, char_flags};
use d2_save::{
    d2r::game_version,
    layout::d2r_head::{D2rHead, Header, HeaderLadder, Params, Reader},
    save_header::checksum,
};
use serde_json::{Map, Value, from_value, json};

use super::roster::Inspected;
use crate::native::Namespace;

const SAVE_LIMIT: usize = Namespace::Native34.save_lengths().end;
const JSON_LIMIT: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ACTIVE: usize = 4;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
const MODES: u16 = char_flags::HARDCORE | char_flags::LADDER | char_flags::EXPANSION;

pub(crate) struct Provider {
    server: PathBuf,
    data_dir: PathBuf,
}

impl Provider {
    pub(crate) fn new(server: PathBuf, data_dir: PathBuf) -> Self {
        Self { server, data_dir }
    }

    pub(in crate::realm) fn inspect(&self, bytes: &[u8]) -> Option<Inspected> {
        native_header(bytes)?;
        let reply = self.run("inspect-realm-character", bytes, JSON_LIMIT)?;
        decode_inspection(&reply)
    }

    pub(crate) fn starter(&self, create: &CharCreate, edition: u8, _unix: u32) -> Option<Vec<u8>> {
        // The helper assigns the creation time. Never patch its sealed image.
        let request = create_request(create, edition)?;
        let bytes = self.run("create-realm-character", &request, SAVE_LIMIT - 1)?;
        starter_image(create, edition, bytes)
    }

    fn command(&self, operation: &str) -> Option<Command> {
        let mut command = Command::new(&self.server);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Windows can implicitly dispatch batch files through cmd.exe.
            if self
                .server
                .extension()
                .is_some_and(|ext| !ext.as_encoded_bytes().eq_ignore_ascii_case(b"exe"))
            {
                return None;
            }
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
            .args([operation, "--d2r", "--data-dir"])
            .arg(&self.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Some(command)
    }

    fn run(&self, operation: &str, input: &[u8], limit: usize) -> Option<Vec<u8>> {
        let permit = Permit::acquire(&ACTIVE)?;
        let deadline = Instant::now() + TIMEOUT;
        let mut child = self.command(operation)?.spawn().ok()?;
        let result = exchange(&mut child, input, limit, deadline, &permit);
        if result.is_none() {
            // Also covers failure to start either I/O thread. A successful
            // try_wait has already reaped the process and wait is idempotent.
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
}

fn valid_edition(edition: u8) -> bool {
    matches!(
        edition,
        game_version::CLASSIC | game_version::EXPANSION | game_version::WARLOCK
    )
}

fn max_class_for_edition(edition: u8) -> Option<u8> {
    match edition {
        game_version::CLASSIC => Some(4),
        game_version::EXPANSION => Some(6),
        game_version::WARLOCK => Some(7),
        _ => None,
    }
}

fn native_header(bytes: &[u8]) -> Option<Header> {
    if !Namespace::Native34.save_lengths().contains(&bytes.len()) {
        return None;
    }
    let mut reader = Reader::new(bytes);
    let header = D2rHead::read(&mut reader, &Params {}).ok()?.header;
    reader.contents(b"gf", "character stats").ok()?;
    let HeaderLadder::LadderV104(ladder) = &header.ladder else {
        return None;
    };
    (header.version == 105
        && valid_edition(ladder.game_version)
        && header.size as usize == bytes.len()
        && header.checksum == checksum(bytes))
    .then_some(header)
}

fn starter_image(create: &CharCreate, edition: u8, bytes: Vec<u8>) -> Option<Vec<u8>> {
    let header = native_header(&bytes)?;
    let HeaderLadder::LadderV104(ladder) = &header.ladder else {
        return None;
    };
    let padding = header.preview_name.strip_prefix(create.name.as_bytes())?;
    let mask = char_flags::HARDCORE | char_flags::LADDER | char_flags::DEAD;
    (ladder.game_version == edition
        && padding.iter().all(|&b| b == 0)
        && u32::from(header.class) == create.character_class
        && header.level == 1
        && header.progression == 0
        && u16::from(header.status) & mask == create.flags & mask)
        .then_some(bytes)
}

fn create_request(create: &CharCreate, edition: u8) -> Option<Vec<u8>> {
    let max_class = max_class_for_edition(edition)?;
    let expansion = edition != game_version::CLASSIC;
    if !(1..=15).contains(&create.name.len())
        || create.character_class > u32::from(max_class)
        || create.flags & !MODES != 0
        || (create.flags & char_flags::EXPANSION != 0) != expansion
    {
        return None;
    }
    serde_json::to_vec(&json!({
        "name": create.name,
        "class": create.character_class,
        "hardcore": create.flags & char_flags::HARDCORE != 0,
        "ladder": create.flags & char_flags::LADDER != 0,
        "edition": edition,
    }))
    .ok()
}

fn decode_inspection(bytes: &[u8]) -> Option<Inspected> {
    let mut fields: Map<String, Value> = serde_json::from_slice(bytes).ok()?;
    let inspected = Inspected {
        version: from_value(fields.remove("version")?).ok()?,
        edition: from_value(fields.remove("edition")?).ok()?,
        name: from_value(fields.remove("name")?).ok()?,
        class: from_value(fields.remove("class")?).ok()?,
        level: from_value(fields.remove("level")?).ok()?,
        flags: from_value(fields.remove("flags")?).ok()?,
        progression: from_value(fields.remove("progression")?).ok()?,
        max_difficulty: from_value(fields.remove("max_difficulty")?).ok()?,
        act: from_value(fields.remove("act")?).ok()?,
        appearance: from_value(fields.remove("appearance")?).ok()?,
        colors: from_value(fields.remove("colors")?).ok()?,
    };
    let max_class = max_class_for_edition(inspected.edition)?;
    let expansion = inspected.edition != game_version::CLASSIC;
    (inspected.version == 105
        && (1..=15).contains(&inspected.name.len())
        && inspected.class <= max_class
        && (1..=99).contains(&inspected.level)
        && inspected.flags & !(MODES | char_flags::DEAD) == 0
        && (inspected.flags & char_flags::EXPANSION != 0) == expansion
        && inspected.max_difficulty <= 2
        && inspected.act.is_none_or(|act| act <= 4))
    .then_some(inspected)
}

// Fail fast at capacity. The pipe threads share the permit so a descendant
// holding a pipe open after a timeout cannot cause unbounded thread creation.
struct Permit(&'static AtomicUsize);

impl Permit {
    fn acquire(active: &'static AtomicUsize) -> Option<Arc<Self>> {
        let mut current = active.load(Ordering::Relaxed);
        loop {
            if current >= MAX_ACTIVE {
                return None;
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        Some(Arc::new(Self(active)))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn read_reply(reader: impl Read, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (1..=limit).contains(&bytes.len()).then_some(bytes)
}

fn exchange(
    child: &mut Child,
    input: &[u8],
    limit: usize,
    deadline: Instant,
    permit: &Arc<Permit>,
) -> Option<Vec<u8>> {
    // Both pipes can block, even before the helper has read all its input.
    // Keep the supervising thread free to enforce a single deadline through EOF.
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let request = input.to_owned();
    let writing = Arc::clone(permit);
    let writer = thread::Builder::new()
        .spawn(move || {
            let _permit = writing;
            stdin.write_all(&request)
        })
        .ok()?;
    let reading = Arc::clone(permit);
    let reader = thread::Builder::new()
        .spawn(move || {
            let _permit = reading;
            read_reply(stdout, limit)
        })
        .ok()?;

    let mut writer = Some(writer);
    let mut reader = Some(reader);
    let mut output = None;
    while Instant::now() < deadline {
        // Detect an overlong reply even if the helper keeps running.
        if reader.as_ref().is_some_and(thread::JoinHandle::is_finished) {
            output = Some(reader.take()?.join().ok()??);
        }
        if writer.as_ref().is_some_and(thread::JoinHandle::is_finished) {
            writer.take()?.join().ok()?.ok()?;
        }
        if let Some(status) = child.try_wait().ok()? {
            if !status.success() {
                return None;
            }
            if writer.is_none() && reader.is_none() {
                return output;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn command_keeps_paths_as_single_arguments_and_character_data_off_argv() {
        let provider = Provider::new("realm bin/server.exe".into(), "data & tables".into());
        for operation in ["inspect-realm-character", "create-realm-character"] {
            let command = provider.command(operation).unwrap();
            assert_eq!(command.get_program(), OsStr::new("realm bin/server.exe"));
            assert!(
                command
                    .get_args()
                    .eq([operation, "--d2r", "--data-dir", "data & tables"].map(OsStr::new))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_batch_dispatch() {
        let provider = Provider::new("server.CmD".into(), "data".into());
        assert!(provider.command("inspect-realm-character").is_none());
    }

    #[test]
    fn request_contains_only_server_creation_fields() {
        let mut create = CharCreate {
            name: "River".into(),
            character_class: 7,
            flags: char_flags::EXPANSION,
        };
        for hardcore in [false, true] {
            for ladder in [false, true] {
                create.flags = char_flags::EXPANSION
                    | if hardcore { char_flags::HARDCORE } else { 0 }
                    | if ladder { char_flags::LADDER } else { 0 };
                let bytes = create_request(&create, game_version::WARLOCK).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap(),
                    json!({"name":"River","class":7,"hardcore":hardcore,"ladder":ladder,"edition":3})
                );
            }
        }
        // Classic (1) and Expansion (2) requests validate their edition and class ceilings.
        let classic = CharCreate {
            name: "Classic".into(),
            character_class: 4,
            flags: 0,
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&create_request(&classic, game_version::CLASSIC).unwrap()).unwrap(),
            json!({"name":"Classic","class":4,"hardcore":false,"ladder":false,"edition":1})
        );
        assert!(create_request(&classic, game_version::EXPANSION).is_none());
        let exp = CharCreate {
            name: "ExpHero".into(),
            character_class: 6,
            flags: char_flags::EXPANSION,
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&create_request(&exp, game_version::EXPANSION).unwrap()).unwrap(),
            json!({"name":"ExpHero","class":6,"hardcore":false,"ladder":false,"edition":2})
        );
        // Warlock (class 7) cannot be created in Expansion (edition 2).
        assert!(create_request(&create, game_version::EXPANSION).is_none());
        create.flags |= char_flags::DEAD;
        assert!(create_request(&create, game_version::WARLOCK).is_none());
        create.flags = char_flags::EXPANSION;
        create.character_class = 8;
        assert!(create_request(&create, game_version::WARLOCK).is_none());
    }

    fn inspection() -> Value {
        json!({
            "version":105, "edition":3, "name":"River", "class":7,
            "level":81, "flags":100, "progression":10, "max_difficulty":2,
            "act":4, "appearance":[1,2,3,4,5,6,7,8,9,10,11],
            "colors":[0,1,2,3,4,5,6,7,8,9,255]
        })
    }

    #[test]
    fn starter_checks_sealed_header_and_identity_without_rewriting() {
        // Only the envelope and fixed head are under test. The server and
        // roster inspector validate the table-dependent tail before storage.
        use d2_save::save_header::MAGIC;
        let mut blank = vec![0; 403 + 298 + 80 + 52];
        blank[..4].copy_from_slice(&MAGIC);
        blank[4..8].copy_from_slice(&105u32.to_le_bytes());
        blank[403..407].copy_from_slice(b"Woo!");
        blank[701..703].copy_from_slice(b"WS");
        blank[781..783].copy_from_slice(&[1, 119]);
        let mut head = D2rHead::read(&mut Reader::new(&blank), &Params {}).unwrap();
        let HeaderLadder::LadderV104(ladder) = &mut head.header.ladder else {
            panic!("expected v105 ladder");
        };
        ladder.game_version = game_version::WARLOCK;
        head.header.preview_name[..5].copy_from_slice(b"River");
        head.header.class = 7;
        head.header.status = char_flags::HARDCORE as u8;
        head.header.level = 1;
        head.trailing = b"gf\0".to_vec();
        head.header.size = head.encode().len() as u32;
        head.header.checksum = checksum(&head.encode());
        let mut image = head.encode();
        let mut create = CharCreate {
            name: "River".into(),
            character_class: 7,
            flags: char_flags::EXPANSION | char_flags::HARDCORE,
        };
        assert_eq!(
            starter_image(&create, game_version::WARLOCK, image.clone()).as_ref(),
            Some(&image)
        );
        assert!(starter_image(&create, game_version::EXPANSION, image.clone()).is_none());
        create.name.pop();
        assert!(starter_image(&create, game_version::WARLOCK, image.clone()).is_none());
        create.name.push('r');
        create.flags |= char_flags::LADDER;
        assert!(starter_image(&create, game_version::WARLOCK, image.clone()).is_none());
        image[12] ^= 1;
        assert!(native_header(&image).is_none());
        assert!(native_header(&blank[..403]).is_none());
        // Keep a valid envelope on both sides of the byte limit.
        for len in [1_048_575usize, 1_048_576] {
            image.resize(len, 0);
            image[8..12].copy_from_slice(&(len as u32).to_le_bytes());
            let sum = checksum(&image);
            image[12..16].copy_from_slice(&sum.to_le_bytes());
            assert_eq!(native_header(&image).is_some(), len == 1_048_575);
        }
    }

    #[test]
    fn inspection_preserves_mode_bits_and_unknown_act() {
        let mut reply = inspection();
        let parsed = decode_inspection(format!("{reply}\n").as_bytes()).unwrap();
        assert_eq!((parsed.version, parsed.edition, parsed.class), (105, 3, 7));
        assert_eq!(parsed.name, "River");
        assert_eq!(
            (parsed.level, parsed.flags, parsed.progression),
            (81, 100, 10)
        );
        assert_eq!((parsed.max_difficulty, parsed.act), (2, Some(4)));
        assert_eq!(parsed.appearance, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(parsed.colors, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 255]);
        reply["act"] = Value::Null;
        assert_eq!(
            decode_inspection(reply.to_string().as_bytes()).unwrap().act,
            None
        );
        reply.as_object_mut().unwrap().remove("act");
        assert!(decode_inspection(reply.to_string().as_bytes()).is_none());
    }

    #[test]
    fn rejects_mixed_stdout_wrong_profiles_and_invalid_field_widths() {
        let good = inspection();
        for text in [
            format!("{good}{good}"),
            format!("diagnostic\n{good}"),
            format!("{good} log"),
        ] {
            assert!(decode_inspection(text.as_bytes()).is_none());
        }
        for (field, invalid) in [
            ("version", json!(104)),
            ("edition", json!(4)),
            ("edition", json!(2)), // class 7 (Warlock) is invalid in edition 2
            ("class", json!(256)),
            ("level", json!(-1)),
            ("flags", json!(0x120)),
            ("act", json!(5)),
            ("max_difficulty", json!(3)),
            ("progression", json!("1")),
            ("appearance", json!([0, 1])),
            ("colors", json!([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 256])),
        ] {
            let mut reply = good.clone();
            reply[field] = invalid;
            assert!(
                decode_inspection(reply.to_string().as_bytes()).is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn bounded_raw_output_keeps_binary_bytes_and_checks_eof() {
        let bytes = [0, 0xff, b'\n', 0];
        assert_eq!(read_reply(&bytes[..], bytes.len()), Some(bytes.to_vec()));
        assert!(read_reply(std::io::empty(), JSON_LIMIT).is_none());
        let largest = std::io::repeat(0xff).take((SAVE_LIMIT - 1) as u64);
        assert_eq!(
            read_reply(largest, SAVE_LIMIT - 1).unwrap().len(),
            SAVE_LIMIT - 1
        );
        let mut oversized = std::io::repeat(0).take(SAVE_LIMIT as u64 + 1);
        assert!(read_reply(&mut oversized, SAVE_LIMIT - 1).is_none());
        assert_eq!(oversized.limit(), 1);
    }

    #[test]
    fn process_slot_remains_occupied_until_pipes_close() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let mut slots: Vec<_> = (0..MAX_ACTIVE)
            .map(|_| Permit::acquire(&COUNT).unwrap())
            .collect();
        let pipe = Arc::clone(&slots[0]);
        slots.remove(0);
        assert!(Permit::acquire(&COUNT).is_none());
        drop(pipe);
        assert!(Permit::acquire(&COUNT).is_some());
        drop(slots);
        assert_eq!(COUNT.load(Ordering::Relaxed), 0);
    }
}
