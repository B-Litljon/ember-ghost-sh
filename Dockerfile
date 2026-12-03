# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder
WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        curl \
        fd-find \
        file \
        findutils \
        gawk \
        git \
        grep \
        iproute2 \
        iputils-ping \
        jq \
        less \
        lsof \
        man-db \
        ncurses-term \
        openssh-client \
        procps \
        ripgrep \
        rsync \
        sed \
        tar \
        tmux \
        tree \
        unzip \
        util-linux \
        vim-tiny \
        wget \
        xz-utils \
        zstd \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf /usr/bin/fdfind /usr/local/bin/fd \
    && useradd -m -u 1000 -s /bin/bash ember \
    && mkdir -p /ember-state /ember-config \
    && chmod 1777 /ember-state /ember-config

COPY --from=builder --chmod=0755 /build/target/release/ember-ghost-sh /usr/local/bin/ember-ghost-sh
COPY --chmod=0755 scripts/ember-demo /usr/local/bin/ember-demo
COPY --chmod=0644 docker/ember.bashrc /etc/ember.bashrc
COPY --chmod=0755 docker/entrypoint.sh /usr/local/bin/ember-entrypoint

ENV HOME=/home/ember \
    SHELL=/bin/bash \
    TERM=xterm-256color \
    EMBER_SKIP_USER_BASHRC=1

USER ember
WORKDIR /home/ember

ENTRYPOINT ["/usr/local/bin/ember-entrypoint"]
