#!/usr/bin/env bash
set -euo pipefail

SELF_PATH="$(readlink -f -- "${BASH_SOURCE[0]}" 2>/dev/null || realpath "${BASH_SOURCE[0]}" 2>/dev/null || printf '%s' "${BASH_SOURCE[0]}")"
SCRIPT_DIR="$(cd -- "$(dirname -- "$SELF_PATH")" && pwd)"
REPO_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"

DEFAULT_IMAGE="ghcr.io/b-litljon/ember-ghost-sh:latest"
LOCAL_IMAGE="ember-ghost-sh:local"
STATE_VOLUME="ember-ghost-state"

FORCE_BUILD=0
WORKDIR_ONLY=0
CUSTOM_IMAGE=""
PASS_ARGS=()

usage() {
    cat <<'EOF'
ember-docker.sh — run ember-ghost-sh inside Docker (Linux / macOS / Git Bash)

Usage:
  ./scripts/ember-docker.sh [wrapper-options] [ember-ghost-sh args | stage | bash]

Wrapper options:
  --build              Build ember-ghost-sh:local from the local Dockerfile first
  --workdir-only       Mount only $PWD at /home/ember/workspace instead of full $HOME
  --image <ref>        Use a specific Docker image reference
  -h, --help           Show this wrapper help (pass `-- --help` for ember-ghost-sh --help)

Examples:
  META_API_KEY=... ./scripts/ember-docker.sh
  META_API_KEY=... ./scripts/ember-docker.sh --watch
  META_API_KEY=... ./scripts/ember-docker.sh stage
  ./scripts/ember-docker.sh --local --api-url http://host.docker.internal:11434
  ./scripts/ember-docker.sh --workdir-only --watch

Note:
  Files under /home/ember map live to your host Home directory (or $PWD with --workdir-only),
  while OS/process/network/service commands run inside the Debian Linux container userland.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --build)
            FORCE_BUILD=1
            shift
            ;;
        --workdir-only)
            WORKDIR_ONLY=1
            shift
            ;;
        --image)
            if [[ $# -lt 2 ]]; then
                echo "ember-docker.sh: --image requires an argument" >&2
                exit 2
            fi
            CUSTOM_IMAGE="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            PASS_ARGS+=("$@")
            break
            ;;
        *)
            PASS_ARGS+=("$1")
            shift
            ;;
    esac
done

if ! command -v docker >/dev/null 2>&1; then
    echo "ember-docker.sh: 'docker' not found on PATH. Install Docker Engine or Docker Desktop first." >&2
    exit 1
fi

IMAGE=""
if [[ -n "$CUSTOM_IMAGE" ]]; then
    IMAGE="$CUSTOM_IMAGE"
elif [[ "$FORCE_BUILD" -eq 1 ]]; then
    docker build -t "$LOCAL_IMAGE" "$REPO_DIR"
    IMAGE="$LOCAL_IMAGE"
elif docker image inspect "$LOCAL_IMAGE" >/dev/null 2>&1; then
    IMAGE="$LOCAL_IMAGE"
elif docker image inspect "$DEFAULT_IMAGE" >/dev/null 2>&1; then
    IMAGE="$DEFAULT_IMAGE"
else
    if docker pull "$DEFAULT_IMAGE" >/dev/null 2>&1; then
        IMAGE="$DEFAULT_IMAGE"
    elif [[ -f "$REPO_DIR/Dockerfile" ]]; then
        echo "Could not pull $DEFAULT_IMAGE; building $LOCAL_IMAGE locally..." >&2
        docker build -t "$LOCAL_IMAGE" "$REPO_DIR"
        IMAGE="$LOCAL_IMAGE"
    else
        echo "ember-docker.sh: could not pull $DEFAULT_IMAGE and no local Dockerfile found." >&2
        exit 1
    fi
fi

DOCKER_ARGS=(run --rm)
if [[ -t 0 && -t 1 ]]; then
    DOCKER_ARGS+=(-it)
else
    DOCKER_ARGS+=(-i)
fi

if [[ "$(uname -s)" == "Linux" ]]; then
    DOCKER_ARGS+=(--user "$(id -u):$(id -g)")
fi

DOCKER_ARGS+=(
    --add-host=host.docker.internal:host-gateway
    -v "${STATE_VOLUME}:/ember-state"
)

if [[ "$WORKDIR_ONLY" -eq 1 ]]; then
    DOCKER_ARGS+=(
        -v "${PWD}:/home/ember/workspace"
        -w "/home/ember/workspace"
    )
else
    HOST_HOME="$HOME"
    DOCKER_ARGS+=(-v "${HOST_HOME}:/home/ember")
    case "$PWD" in
        "$HOST_HOME")
            DOCKER_ARGS+=(-w "/home/ember")
            ;;
        "$HOST_HOME"/*)
            REL_PATH="${PWD#"$HOST_HOME"/}"
            DOCKER_ARGS+=(-w "/home/ember/${REL_PATH}")
            ;;
        *)
            DOCKER_ARGS+=(-v "${PWD}:/home/ember/workspace" -w "/home/ember/workspace")
            ;;
    esac
fi

FORWARD_VARS=(
    EMBER_API_KEY
    MODEL_API_KEY
    META_API_KEY
    HF_TOKEN
    HUGGINGFACE_HUB_TOKEN
    OPENAI_API_KEY
    EMBER_PROVIDER
    EMBER_MODEL
    EMBER_API_URL
    EMBER_BUDGET_CAP_USD
    EMBER_DEBOUNCE_MS
    EMBER_SCOUT_DEPTH
    EMBER_SCOUT_UP
    EMBER_SCOUT_HOME
    EMBER_ENABLE_THINKING
    EMBER_REASONING_EFFORT
    EMBER_LOCAL
)

HAS_META_KEY_ENV=0
for var in "${FORWARD_VARS[@]}"; do
    if [[ -n "${!var:-}" ]]; then
        DOCKER_ARGS+=(-e "$var")
        if [[ "$var" == "EMBER_API_KEY" || "$var" == "MODEL_API_KEY" || "$var" == "META_API_KEY" ]]; then
            HAS_META_KEY_ENV=1
        fi
    fi
done

KEY_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/ember-ghost-sh/meta_api_key"
if [[ "$HAS_META_KEY_ENV" -eq 0 && -r "$KEY_FILE" ]]; then
    DOCKER_ARGS+=(-e META_API_KEY)
    META_API_KEY="$(tr -d '\r\n' < "$KEY_FILE")" exec docker "${DOCKER_ARGS[@]}" "$IMAGE" "${PASS_ARGS[@]}"
fi

exec docker "${DOCKER_ARGS[@]}" "$IMAGE" "${PASS_ARGS[@]}"
