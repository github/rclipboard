# The Linux image for ci/linux-live.sh: Rust, Xvfb, and headless sway.
# SWAY_SUITE=sid gives a sway that offers ext-data-control; trixie's offers only wlr.
FROM rust:trixie
ARG SWAY_SUITE=trixie
RUN if [ "$SWAY_SUITE" != trixie ]; then \
        echo "deb http://deb.debian.org/debian $SWAY_SUITE main" >/etc/apt/sources.list.d/sway.list; \
    fi \
    && apt-get update \
    && apt-get install -y --no-install-recommends -t "$SWAY_SUITE" xvfb sway \
    && rm -rf /var/lib/apt/lists/*
