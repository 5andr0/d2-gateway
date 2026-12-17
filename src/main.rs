mod host;
mod native;
mod realm;

use std::{
    env,
    error::Error,
    ffi::OsString,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    num::{NonZeroU16, NonZeroU64},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    thread,
    time::Duration,
};

use host::StopHandle;
use native::Backend;
use realm::gateway::{self, Config};

const HELP: &str = "\
Usage: d2-gateway [serve-gateway] --database PATH [OPTIONS]
       d2-gateway [serve-gateway] --postgres --db-host HOST --db-user USER --db-name NAME [OPTIONS]

Host the account and realm lobby. Point serve-realm at the loopback store.

  --profile VERSION     Realm profile, 1.14d (default) or 3.4
  3.4 capabilities: realm-terror-zones-v1 shared-stash-v1
  --server-exe PATH     Character service executable (required for 3.4 only)
  --data-dir PATH       Installed server data (required for 3.4 only)
  --no-rotw             Refuse Reign of the Warlock characters and games on a 3.4 realm
  --database PATH       Store accounts and saves in a local redb file
  --postgres            Store accounts and saves in PostgreSQL
  --db-host HOST        PostgreSQL hostname or IP address (required with --postgres)
  --db-port PORT        PostgreSQL port (default 5432)
  --db-user USER        PostgreSQL user (required with --postgres)
  --db-name NAME        PostgreSQL database (required with --postgres)
  --db-password-file PATH
                        Read the optional PostgreSQL password from a file
  --store-bind ADDR     Native store loopback IP:PORT (default 127.0.0.1:6380)
  --bind IPV4:PORT      Account listener (default 127.0.0.1:6112)
  --mcp-bind IPV4:PORT  Realm listener (default 127.0.0.1:6113)
  --realm NAME          Realm name, 1 to 31 printable ASCII characters (default Local)
  --game-port PORT      Advertised game port (default 4000)
  --advertise IPV4      Unicast address required for non-loopback listeners
  --exit-after SECONDS  Stop gracefully after a positive number of seconds
  --exit-on-input-end   Stop gracefully when stdin reaches EOF (default off)
  -h, --help            Print help
  --version             Print the version

Use a dedicated store and matching game hosts for each profile.
Run the loopback store and game hosts on the same trusted machine. Use a private
network for PostgreSQL (no TLS). Never pass passwords on the command line.
Use unique test passwords. The legacy account proof and stored password
verifier require trusted transport and storage.";

enum Command {
    Help,
    Version,
    Serve {
        config: Box<Config>,
        stop: StopHandle,
        backend: Backend,
        exit_on_input_end: bool,
    },
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(format!("duplicate {flag}"));
    }
    Ok(())
}

fn valid_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
        && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<Command, Box<dyn Error>> {
    let mut args = args.peekable();
    args.next_if(|arg| arg == "serve-gateway");

    let mut bind = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6112);
    let mut mcp_bind = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6113);
    let mut profile = None;
    let mut server_exe = None;
    let mut data_dir = None;
    let mut rotw_enabled = true;
    let mut database = None;
    let mut postgres = false;
    let mut host = None;
    let mut port = None;
    let mut user = None;
    let mut db_name = None;
    let mut password_file = None;
    let mut store_bind = None;
    let mut game_port = NonZeroU16::new(4000).unwrap();
    let mut realm = String::from("Local");
    let mut advertise = None;
    let mut stop = StopHandle::default();
    let mut exit_on_input_end = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or("expected a UTF-8 option name")?;
        let mut raw_value = || {
            args.next()
                .filter(|v| !v.is_empty() && v != "-h" && !v.as_encoded_bytes().starts_with(b"--"))
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        let mut value = || {
            raw_value()?
                .into_string()
                .map_err(|_| format!("expected a UTF-8 value for {flag}"))
        };
        match flag {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" => return Ok(Command::Version),
            "--bind" => bind = value()?.parse()?,
            "--mcp-bind" => mcp_bind = value()?.parse()?,
            "--profile" => set_once(&mut profile, value()?, flag)?,
            "--server-exe" => set_once(&mut server_exe, PathBuf::from(raw_value()?), flag)?,
            "--data-dir" => set_once(&mut data_dir, PathBuf::from(raw_value()?), flag)?,
            "--no-rotw" => rotw_enabled = false,
            "--database" => set_once(&mut database, PathBuf::from(raw_value()?), flag)?,
            "--postgres" if postgres => return Err("duplicate --postgres".into()),
            "--postgres" => postgres = true,
            "--db-host" => {
                let name = value()?;
                if !valid_host(&name) {
                    return Err("--db-host requires a hostname or IP address".into());
                }
                set_once(&mut host, name, flag)?;
            }
            "--db-port" => {
                let number = value()?
                    .parse::<NonZeroU16>()
                    .map_err(|_| "--db-port requires a port from 1 to 65535")?;
                set_once(&mut port, number.get(), flag)?;
            }
            "--db-user" | "--db-name" => {
                let name = value()?;
                if name.trim().is_empty() || name.contains(char::is_control) {
                    return Err(format!("invalid value for {flag}").into());
                }
                let slot = if flag == "--db-user" {
                    &mut user
                } else {
                    &mut db_name
                };
                set_once(slot, name, flag)?;
            }
            "--db-password-file" => {
                set_once(&mut password_file, PathBuf::from(raw_value()?), flag)?
            }
            "--store-bind" => {
                let address: SocketAddr = value()?.parse()?;
                if !address.ip().is_loopback() {
                    return Err("--store-bind requires a loopback address".into());
                }
                set_once(&mut store_bind, address, flag)?;
            }
            "--game-port" => game_port = value()?.parse()?,
            "--realm" => realm = value()?,
            "--advertise" => advertise = Some(value()?.parse()?),
            "--exit-after" => {
                let seconds = value()?.parse::<NonZeroU64>()?;
                stop = StopHandle::after(Duration::from_secs(seconds.get()))?;
            }
            "--exit-on-input-end" => exit_on_input_end = true,
            // An unrecognized argument may contain an inline password.
            _ => return Err("invalid d2-gateway option (see --help)".into()),
        }
    }
    let backend = match (database, postgres) {
        (Some(path), false) => {
            if host.is_some()
                || port.is_some()
                || user.is_some()
                || db_name.is_some()
                || password_file.is_some()
            {
                return Err("--db-* options require --postgres".into());
            }
            Backend::Local(path)
        }
        (None, true) => Backend::Postgres(native::pg::Config {
            host: host.ok_or("--postgres requires --db-host")?,
            port: port.unwrap_or(5432),
            user: user.ok_or("--postgres requires --db-user")?,
            database: db_name.ok_or("--postgres requires --db-name")?,
            password_file,
        }),
        _ => return Err("select exactly one of --database PATH or --postgres".into()),
    };
    let characters = match profile.as_deref().unwrap_or("1.14d") {
        "1.14d" if server_exe.is_some() || data_dir.is_some() => {
            return Err("--server-exe and --data-dir require --profile 3.4".into());
        }
        "1.14d" => None,
        "3.4" => Some(Arc::new(gateway::characters::Provider::new(
            server_exe.ok_or("--profile 3.4 requires --server-exe PATH")?,
            data_dir.ok_or("--profile 3.4 requires --data-dir PATH")?,
        ))),
        _ => return Err("--profile must be 1.14d or 3.4".into()),
    };
    let config = Config {
        characters,
        rotw_enabled,
        bind,
        mcp_bind,
        store_addr: store_bind.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 6380))),
        claims: Default::default(),
        game_port,
        realm,
        advertise,
    };
    Ok(Command::Serve {
        config: Box::new(config),
        stop,
        backend,
        exit_on_input_end,
    })
}

fn stop_on_input_end(mut input: impl io::Read, stop: &StopHandle) {
    if let Err(error) = io::copy(&mut input, &mut io::sink()) {
        eprintln!("gateway stdin closed with an error: {error}");
    }
    stop.request_stop();
}

fn run() -> Result<(), Box<dyn Error>> {
    match parse_args(env::args_os().skip(1))? {
        Command::Help => println!("{HELP}"),
        Command::Version => println!("d2-gateway {}", env!("CARGO_PKG_VERSION")),
        Command::Serve {
            mut config,
            stop,
            backend,
            exit_on_input_end,
        } => {
            let interrupted = stop.clone();
            let mut stopping = false;
            ctrlc::set_handler(move || {
                if stopping {
                    std::process::exit(130);
                }
                stopping = true;
                interrupted.request_stop();
            })?;
            let service = native::start(config.store_addr, backend, config.namespace())?;
            config.store_addr = service.address();
            config.claims = service.claims();
            eprintln!("native store listening {}", config.store_addr);
            if exit_on_input_end {
                let on_eof = stop.clone();
                // A signal or deadline must still be able to stop us while stdin is open.
                thread::Builder::new()
                    .name("gateway-stdin".into())
                    .spawn(move || stop_on_input_end(io::stdin().lock(), &on_eof))?;
            }
            gateway::serve(*config, stop)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, Box<dyn Error>> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn help_and_version_need_no_store() {
        for flag in ["--help", "-h"] {
            assert!(matches!(parse(&[flag]), Ok(Command::Help)));
            assert!(matches!(parse(&["serve-gateway", flag]), Ok(Command::Help)));
        }
        assert!(matches!(parse(&["--version"]), Ok(Command::Version)));
    }

    #[test]
    fn standalone_defaults_match_serve_gateway() {
        let Command::Serve {
            config,
            stop,
            backend: Backend::Local(path),
            exit_on_input_end,
        } = parse(&["--database", "realm data.redb"]).unwrap()
        else {
            panic!("expected gateway configuration");
        };
        assert_eq!(path, PathBuf::from("realm data.redb"));
        assert!(config.characters.is_none());
        assert!(matches!(config.namespace(), native::Namespace::Legacy));
        assert_eq!(config.store_addr.to_string(), "127.0.0.1:6380");
        assert_eq!(config.bind.to_string(), "127.0.0.1:6112");
        assert_eq!(config.mcp_bind.to_string(), "127.0.0.1:6113");
        assert_eq!(config.game_port.get(), 4000);
        assert_eq!(config.realm, "Local");
        assert_eq!(config.advertise, None);
        assert!(!stop.is_requested());
        assert!(!exit_on_input_end);
    }

    #[test]
    fn native_profile_selects_its_store_and_requires_both_paths() {
        for store in [&["--database", "realm.redb"][..], POSTGRES] {
            let args = |options: &[&str]| parse(&[store, options].concat());
            let Command::Serve { config, .. } = args(&["--profile", "1.14d"]).unwrap() else {
                panic!("expected legacy gateway");
            };
            assert!(config.characters.is_none());
            assert!(matches!(config.namespace(), native::Namespace::Legacy));

            let native = [
                "--data-dir",
                "server data",
                "--profile",
                "3.4",
                "--server-exe",
                "d2-server",
            ];
            let Command::Serve { config, .. } = args(&native).unwrap() else {
                panic!("expected native gateway");
            };
            assert!(config.characters.is_some());
            assert!(matches!(config.namespace(), native::Namespace::Native34));
            for pair in native.as_chunks::<2>().0 {
                assert!(args(&[&native[..], pair].concat()).is_err());
            }
            for bad in [
                &["--profile", "3.5"][..],
                &["--profile", "3.4"],
                &native[..4],
                &native[2..],
                &["--data-dir", "data", "--server-exe", "d2-server"],
                &["--profile", "1.14d", "--server-exe", "d2-server"],
                &["--profile", "1.14d", "--data-dir", "data"],
                &["--profile", "3.4", "--server-exe", "", "--data-dir", "data"],
                &[
                    "--profile",
                    "3.4",
                    "--server-exe",
                    "d2-server",
                    "--data-dir",
                ],
            ] {
                assert!(args(bad).is_err(), "{bad:?}");
            }
        }
    }

    #[test]
    fn input_end_shutdown_drains_stdin_and_signals_the_gateway() {
        let Command::Serve {
            stop,
            exit_on_input_end,
            ..
        } = parse(&[
            "--database",
            "realm.redb",
            "--exit-on-input-end",
            "--exit-after",
            "60",
        ])
        .unwrap()
        else {
            panic!("expected gateway configuration");
        };
        assert!(exit_on_input_end);
        assert!(!stop.is_requested());
        let mut input = &b"keep running\n\xff\0more input"[..];
        stop_on_input_end(&mut input, &stop.clone());
        assert!(input.is_empty());
        assert!(stop.is_requested());
    }

    #[test]
    fn local_store_accepts_a_loopback_port_override_before_the_database() {
        let Command::Serve {
            config,
            backend: Backend::Local(_),
            ..
        } = parse(&[
            "serve-gateway",
            "--store-bind",
            "127.0.0.1:0",
            "--database",
            "realm.redb",
        ])
        .unwrap()
        else {
            panic!("expected local store");
        };
        assert_eq!(config.store_addr.to_string(), "127.0.0.1:0");
    }

    #[test]
    fn compatibility_command_accepts_all_settings() {
        let Command::Serve {
            config,
            backend: Backend::Postgres(pg),
            ..
        } = parse(&[
            "serve-gateway",
            "--db-host",
            "::1",
            "--postgres",
            "--db-port",
            "6432",
            "--db-user",
            "gateway",
            "--db-name",
            "realm",
            "--db-password-file",
            "private files/pg-password",
            "--store-bind",
            "[::1]:0",
            "--realm",
            "Test Realm",
            "--bind",
            "0.0.0.0:7112",
            "--mcp-bind",
            "0.0.0.0:7113",
            "--game-port",
            "5000",
            "--advertise",
            "192.0.2.1",
            "--exit-after",
            "5",
        ])
        .unwrap()
        else {
            panic!("expected gateway configuration");
        };
        assert_eq!(pg.host, "::1");
        assert_eq!(pg.port, 6432);
        assert_eq!(pg.user, "gateway");
        assert_eq!(pg.database, "realm");
        assert_eq!(
            pg.password_file,
            Some(PathBuf::from("private files/pg-password"))
        );
        assert_eq!(config.store_addr.to_string(), "[::1]:0");
        assert_eq!(config.bind.to_string(), "0.0.0.0:7112");
        assert_eq!(config.mcp_bind.to_string(), "0.0.0.0:7113");
        assert_eq!(config.game_port.get(), 5000);
        assert_eq!(config.realm, "Test Realm");
        assert_eq!(config.advertise, Some(Ipv4Addr::new(192, 0, 2, 1)));
    }

    const POSTGRES: &[&str] = &[
        "--postgres",
        "--db-host",
        "db.example",
        "--db-user",
        "gateway",
        "--db-name",
        "realm",
    ];

    #[test]
    fn postgres_accepts_hostnames_and_ip_addresses_with_defaults() {
        for host in ["localhost", "db-1.example.", "192.0.2.1", "2001:db8::1"] {
            let mut args = POSTGRES.to_vec();
            args[2] = host;
            let Command::Serve {
                config,
                backend: Backend::Postgres(pg),
                ..
            } = parse(&args).unwrap()
            else {
                panic!("expected PostgreSQL store");
            };
            assert_eq!(config.store_addr.to_string(), "127.0.0.1:6380");
            assert_eq!(pg.host, host);
            assert_eq!(pg.port, 5432);
            assert_eq!(pg.password_file, None);
        }
    }

    #[test]
    fn postgres_requires_explicit_mode_and_each_connection_setting() {
        assert!(parse(&POSTGRES[1..]).is_err());
        for index in [1, 3, 5] {
            let mut args = POSTGRES.to_vec();
            args.drain(index..index + 2);
            assert!(parse(&args).is_err(), "{args:?}");
            for value in ["", "  ", "--help", "--db-port"] {
                let mut args = POSTGRES.to_vec();
                args[index + 1] = value;
                assert!(parse(&args).is_err(), "{args:?}");
            }
        }
    }

    #[test]
    fn postgres_rejects_malformed_hosts_ports_and_password_arguments() {
        for host in [
            "db:5432",
            "[::1]:5432",
            "/tmp",
            "user@db",
            "postgres://db",
            "db..example",
            "-db",
            "db-",
            "a b",
            "999.1.1.1",
        ] {
            let mut args = POSTGRES.to_vec();
            args[2] = host;
            assert!(parse(&args).is_err(), "{args:?}");
        }
        for extra in [
            &["--db-port", "0"][..],
            &["--db-port", "65536"],
            &["--db-port", "abc"],
            &["--db-password-file"],
            &["--db-password-file", ""],
            &["--db-password-file", "--help"],
            &["--db-password", "fixture"],
            &["--db-password=fixture"],
            &["--store-bind", "192.0.2.1:6380"],
        ] {
            let args = [POSTGRES, extra].concat();
            let Err(error) = parse(&args) else {
                panic!("unexpectedly accepted {args:?}");
            };
            assert!(!error.to_string().contains("fixture"));
        }
    }

    #[test]
    fn postgres_settings_are_unique_and_incompatible_with_local_storage() {
        for (flag, value) in [
            ("--db-host", "localhost"),
            ("--db-port", "5432"),
            ("--db-user", "gateway"),
            ("--db-name", "realm"),
            ("--db-password-file", "pg-password"),
        ] {
            assert!(
                parse(&["--database", "realm.redb", flag, value]).is_err(),
                "{flag}"
            );
            let mut args = POSTGRES.to_vec();
            if !args.contains(&flag) {
                args.extend([flag, value]);
            }
            args.extend([flag, value]);
            assert!(parse(&args).is_err(), "{args:?}");
        }
        assert!(parse(&[POSTGRES, &["--postgres"]].concat()).is_err());
        assert!(parse(&[POSTGRES, &["--database", "a"]].concat()).is_err());
        assert!(parse(&[&["--database", "a"][..], POSTGRES].concat()).is_err());
    }

    #[test]
    fn rejects_conflicting_or_invalid_store_options() {
        for args in [
            &["--database"][..],
            &["--database", ""],
            &["--database", "--help"],
            &["--memory"],
            &["--redis", "127.0.0.1:6379"],
            &["--database", "a", "--database", "b"],
            &["--memory", "--database", "a"],
            &["--database", "a", "--redis", "127.0.0.1:6379"],
            &["--store-bind", "127.0.0.1:0"],
            &["--database", "a", "--store-bind"],
            &["--database", "a", "--store-bind", "localhost"],
            &["--database", "a", "--store-bind", "0.0.0.0:6380"],
            &["--database", "a", "--store-bind", "[::]:6380"],
            &[
                "--database",
                "a",
                "--store-bind",
                "127.0.0.1:0",
                "--store-bind",
                "[::1]:0",
            ],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn rejects_missing_unknown_and_invalid_arguments() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--database", "a", "--realm"]).is_err());
        for (flag, value) in [
            ("--unknown", "value"),
            ("--bind", "[::1]:6112"),
            ("--mcp-bind", "127.0.0.1:65536"),
            ("--advertise", "127.0.0.1:6112"),
            ("--game-port", "0"),
            ("--game-port", "65536"),
            ("--exit-after", "0"),
            ("--exit-after", "-1"),
            ("--exit-after", "18446744073709551615"),
        ] {
            assert!(
                parse(&["--database", "a", flag, value]).is_err(),
                "{flag} {value}"
            );
        }
    }
}
