# Container-safe bashrc for ember-ghost-sh Docker sessions.
# Avoids sourcing host-OS ~/.bashrc files that may reference macOS/distro-only binaries.

if [[ -f /etc/bash.bashrc ]]; then
    source /etc/bash.bashrc
fi

export PS1='\[\e[1;32m\]ember-docker\[\e[0m\]:\[\e[1;34m\]\w\[\e[0m\]$ '

if [[ "${EMBER_WRAP_ACTIVE:-0}" != "1" ]] && command -v ember-ghost-sh >/dev/null 2>&1; then
    if [[ "${EMBER_LOCAL:-0}" == "1" ]]; then
        eval "$(ember-ghost-sh --local --init bash)"
    else
        eval "$(ember-ghost-sh --init bash)"
    fi
fi
