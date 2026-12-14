# Run the gateway with Docker Compose

Use a trusted Docker host with Linux containers and Compose v2 with
`up --wait` support. Run the commands from the repository root in a POSIX
shell. The build uses `cargo build --locked` and needs access to its
dependencies. Keep installed game assets, personal saves and credentials
out of the build context and images.

The supplied Compose configuration runs the default **1.14d** gateway.
The PostgreSQL Compose profile selects a database service. It does not
select the realm profile. Use a separate redb file or PostgreSQL database
for each realm profile.

For **3.4**, follow the [local realm instructions](../README.md#start-a-local-realm).
The gateway needs `--profile 3.4`, `--server-exe` and `--data-dir`. The supplied
gateway image contains neither the character service executable nor the
installed data. The game host needs `--d2r`, plus `--shared-stash` for shared
stash support. Keep `--write-saves` enabled on the host.

## Local realm with redb

```sh
docker compose up -d --build gateway
docker compose logs gateway
```

Wait for `gateway listening`. Connect a client on the Docker host to
`127.0.0.1:6112`. Compose publishes TCP ports 6112 (account), 6113 (realm)
and 4000 (game) on host loopback only. Creating or joining a game requires
a compatible game host. Keep the Compose network private. Other containers
attached to it can reach the game and lobby listeners.

The gateway runs as UID/GID 10001 with a read-only root filesystem.
The `redb` volume holds `/var/lib/d2-gateway/realm.redb`. Use one writer
and keep the same Compose project name across restarts. A replacement bind
mount must be writable by that UID. Switching backends does not migrate data.

## Attach a 1.14d game host

Both backends provide the game host's trusted store at `127.0.0.1:6380`
inside the gateway network namespace. A separate container on the same
bridge has its own loopback. Join the gateway namespace instead. Never
publish port 6380 or grant namespace access to an untrusted container.

Keep installed game data and personal saves outside Docker. For a local
game host that needs an installation, run the gateway and host together
outside Docker as described in the [local realm instructions](../README.md#start-a-local-realm).

The gateway container owns the port mapping. Do not pass `-p` to the host.
For a companion defined in the same Compose project, the equivalent is
`network_mode: "service:gateway"` without its own ports or networks.
After players leave, stop the host and wait for it to finish saving **before** stopping or replacing the gateway.
Recreate the companion when the gateway container changes.

## External PostgreSQL

Use a dedicated database on a trusted private connection. The gateway
uses **no TLS** and needs a persistent session for account locks. Avoid
transaction pooling. Give the login access to the database and permission
to create and use its tables in the `public` schema.

Put a single password line in a file named `db-password` in a dedicated
directory outside the checkout. Compose mounts the whole directory read-only.
Keep its parent private and allow UID 10001 to traverse the mounted directory
and read the file. Never put a password in an argument, environment variable,
Compose file or image.

```sh
export D2_GATEWAY_BACKEND=postgres
export D2_GATEWAY_DB_HOST=db.internal.example
export D2_GATEWAY_DB_PORT=5432
export D2_GATEWAY_DB_USER=gateway
export D2_GATEWAY_DB_NAME=gateway
export D2_GATEWAY_SECRETS_DIR="$HOME/.config/d2-gateway/secrets"
docker compose up -d --build gateway
docker compose logs gateway
```

Replace the example host with a name or IP reachable from the container.
Leave `D2_GATEWAY_SECRETS_DIR` unset only if the database accepts the
connection without a password. Compose then mounts an empty volume and
omits the password option. The game host still uses the loopback store.

## Optional local PostgreSQL

For local development, use a fresh shell and a new private directory.
This example generates the password once.
The private parent protects the file on the host while both container
users can read the mounted directory. Keep the file for subsequent starts.

```sh
export D2_GATEWAY_SECRETS_DIR="$HOME/.config/d2-gateway/secrets"
(
  set -eC
  umask 077
  mkdir -p "$HOME/.config"
  mkdir "$HOME/.config/d2-gateway" "$D2_GATEWAY_SECRETS_DIR"
  openssl rand -hex 32 > "$D2_GATEWAY_SECRETS_DIR/db-password"
  chmod 755 "$D2_GATEWAY_SECRETS_DIR"
  chmod 444 "$D2_GATEWAY_SECRETS_DIR/db-password"
)
```

After provisioning, use these settings and start the database first on
each cold start. The profile only enables the database service. The
backend setting selects it for the gateway.

```sh
export D2_GATEWAY_SECRETS_DIR="$HOME/.config/d2-gateway/secrets"
export D2_GATEWAY_BACKEND=postgres
export D2_GATEWAY_DB_HOST=postgres
docker compose --profile postgres up -d --wait postgres &&
  docker compose up -d --build gateway
docker compose logs gateway
```

PostgreSQL uses the `pgdata` volume and publishes no host port. This
development profile uses the image's initial superuser for the gateway.
Prefer a restricted login on an external database for long-lived realms.
Changing initialization settings or the password file does not update an
existing database. Rotate credentials in PostgreSQL as well.

## Configuration and shutdown

| Compose setting | Default | Purpose |
| --- | --- | --- |
| `D2_GATEWAY_BACKEND` | `redb` | Select `redb` or `postgres`. |
| `D2_GATEWAY_DATABASE` | `/var/lib/d2-gateway/realm.redb` | Keep the file under the mounted directory. |
| `D2_GATEWAY_PUBLISH_IP` | `127.0.0.1` | Host IPv4 address for all three published ports. |
| `D2_GATEWAY_ADVERTISE` | `127.0.0.1` | IPv4 address reachable by clients for realm and game connections. |
| `D2_GATEWAY_PORT`, `D2_GATEWAY_MCP_PORT`, `D2_GATEWAY_GAME_PORT` | `6112`, `6113`, `4000` | Published and container TCP ports. |
| `D2_GATEWAY_REALM` | `Local` | Display name of 1â€“31 printable ASCII characters. |
| `D2_GATEWAY_DB_HOST` | unset | Required for PostgreSQL. |
| `D2_GATEWAY_DB_PORT`, `D2_GATEWAY_DB_USER`, `D2_GATEWAY_DB_NAME` | `5432`, `gateway`, `gateway` | PostgreSQL endpoint and login. |
| `D2_GATEWAY_SECRETS_DIR` | unset | Absolute host directory containing only `db-password`. |

For a trusted LAN, set both publish and advertise addresses to the host's
private IPv4 address. Restrict access to trusted clients. Keep the same
settings for the companion. Use unique test account credentials.

With the image alone, use `D2_GATEWAY_BIND` and `D2_GATEWAY_MCP_BIND` for
the full listener addresses (defaults `0.0.0.0:6112` and `0.0.0.0:6113`).
Set `D2_GATEWAY_DB_PASSWORD_FILE` to the mounted path inside the container.
Compose derives these three values automatically. Explicit CLI arguments
replace all environment-derived arguments, including the backend.

Once the companion exits, run `docker compose stop gateway` and then
`docker compose --profile postgres down`. Named volumes survive this
command. Avoid `down -v`. Protect database backups like credentials and
back up the closed redb file or use PostgreSQL backup tools before upgrades.
