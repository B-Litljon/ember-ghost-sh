#!/usr/bin/env bash
set -euo pipefail

export HOME="${HOME:-/home/ember}"
export USER="${USER:-ember}"
export SHELL="/bin/bash"
export TERM="${TERM:-xterm-256color}"
export EMBER_SKIP_USER_BASHRC="1"

UID_NUM="$(id -u)"
export XDG_STATE_HOME="${XDG_STATE_HOME:-/ember-state/uid-${UID_NUM}}"
export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-/ember-config/uid-${UID_NUM}}"

mkdir -p "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"
chmod 700 "$XDG_STATE_HOME" "$XDG_CONFIG_HOME" 2>/dev/null || true

if [[ $# -eq 0 ]]; then
    exec ember-ghost-sh
fi

case "$1" in
    -*)
        exec ember-ghost-sh "$@"
        ;;
    stage|demo)
        shift
        exec ember-demo --reset "$@"
        ;;
    *)
        exec "$@"
        ;;
esac
