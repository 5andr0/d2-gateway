#!/bin/sh
set -eu
umask 077

# An explicit CLI invocation replaces the environment configuration.
if [ "$#" -gt 0 ]; then
    exec d2-gateway "$@"
fi

set -- --bind "${D2_GATEWAY_BIND:-0.0.0.0:6112}" \
    --mcp-bind "${D2_GATEWAY_MCP_BIND:-0.0.0.0:6113}" \
    --advertise "${D2_GATEWAY_ADVERTISE:-127.0.0.1}" \
    --game-port "${D2_GATEWAY_GAME_PORT:-4000}" \
    --realm "${D2_GATEWAY_REALM:-Local}" \
    --store-bind 127.0.0.1:6380

case "${D2_GATEWAY_BACKEND:-redb}" in
    redb)
        set -- "$@" --database "${D2_GATEWAY_DATABASE:-/var/lib/d2-gateway/realm.redb}"
        ;;
    postgres)
        set -- "$@" --postgres \
            --db-host "${D2_GATEWAY_DB_HOST:?set D2_GATEWAY_DB_HOST for postgres}" \
            --db-port "${D2_GATEWAY_DB_PORT:-5432}" \
            --db-user "${D2_GATEWAY_DB_USER:-gateway}" \
            --db-name "${D2_GATEWAY_DB_NAME:-gateway}"
        if [ -n "${D2_GATEWAY_DB_PASSWORD_FILE:-}" ]; then
            if [ ! -f "$D2_GATEWAY_DB_PASSWORD_FILE" ] || [ ! -r "$D2_GATEWAY_DB_PASSWORD_FILE" ]; then
                echo 'D2_GATEWAY_DB_PASSWORD_FILE must point to a readable file' >&2
                exit 1
            fi
            set -- "$@" --db-password-file "$D2_GATEWAY_DB_PASSWORD_FILE"
        fi
        ;;
    *)
        echo 'D2_GATEWAY_BACKEND must be redb or postgres' >&2
        exit 1
        ;;
esac

exec d2-gateway "$@"
