# Official images. One target per variant:
#
#   debian      debian:bookworm-slim, glibc (`latest`, `0.x`, `0.x.y`). Default.
#   alpine      alpine, static musl binary (`alpine`, `0.x-alpine`, ...).
#   distroless  gcr.io/distroless/cc-debian12, glibc, no shell (`distroless`, ...).
#
#   musl-binary  only the static musl binary, for the release packages:
#                docker build -f dist/Dockerfile --target musl-binary --output out .
#
# Build:  docker build -f dist/Dockerfile --target alpine -t rxh:alpine .
# Run:    docker run -p 80:80 -p 443:443 -p 81:81 -v rxh-data:/var/lib/rxh rxh
#
# Every variant runs as UID 65532 with /var/lib/rxh, owned by that user, as
# working directory. The binary has the file capability
# cap_net_bind_service, so it binds ports 80, 443 and 81 whatever
# net.ipv4.ip_unprivileged_port_start is (--network host, Kubernetes,
# Podman). With --cap-drop ALL add it back (--cap-add NET_BIND_SERVICE):
# without it in the bounding set the binary does not start at all.
#
# The configuration is /var/lib/rxh/rxh.toml when it exists, else
# /etc/rxh/rxh.toml when mounted there; the start logs the file used, and
# warns when both exist. When neither exists, the first run
# (RXH_INIT_ADMIN) writes /var/lib/rxh/rxh.toml with only the admin API on
# https://0.0.0.0:81 and a self-signed certificate: create the first user
# with the setup code of `docker logs` and add the servers on the dashboard.
# To mount /etc/rxh/rxh.toml later, delete /var/lib/rxh/rxh.toml from the
# volume, or set RXH_CONFIG=/etc/rxh/rxh.toml.
# Mount a volume on /var/lib/rxh to keep the configuration, the users and
# the certificates. Relative listener TLS files and static roots use the
# working directory; ACME storage and users paths use the directory of the
# configuration. The arguments are an `rxh` command, `run` by default.
#
# The binary is built with profile-guided optimization (dist/pgo.sh): the
# build runs rxh-bench --quick on loopback against an instrumented rxh first.

# The dashboard, built from crates/server/ui and embedded by both builds
# below: the Rust images have no bun, and the build script would embed the
# ui/dist of the build context as it is. On the build platform: the output
# is the same for every architecture.
FROM --platform=$BUILDPLATFORM oven/bun:1.4.2 AS ui
WORKDIR /ui
COPY crates/server/ui/package.json crates/server/ui/bun.lock ./
RUN bun install --frozen-lockfile
COPY crates/server/ui/ ./
RUN bun run build

FROM rust:1-slim-bookworm AS build-gnu
RUN apt-get update \
    && apt-get install -y --no-install-recommends libcap2-bin \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add llvm-tools
WORKDIR /src
COPY . .
COPY --from=ui /ui/dist crates/server/ui/dist
ENV RXH_SKIP_UI_BUILD=1
# COPY --from keeps the capability (an extended attribute) in the images.
RUN bin=$(dist/pgo.sh) \
    && mkdir -p /out/data \
    && cp "$bin" /out/rxh \
    && setcap cap_net_bind_service=+ep /out/rxh

FROM rust:1-alpine AS build-musl
RUN apk add --no-cache musl-dev bash libcap-utils \
    && rustup component add llvm-tools
WORKDIR /src
COPY . .
COPY --from=ui /ui/dist crates/server/ui/dist
ENV RXH_SKIP_UI_BUILD=1
# The binary of the packages, /out/rxh, stays without the capability.
RUN bin=$(dist/pgo.sh) \
    && mkdir -p /out/data /out/image \
    && cp "$bin" /out/rxh \
    && cp "$bin" /out/image/rxh \
    && setcap cap_net_bind_service=+ep /out/image/rxh

FROM scratch AS musl-binary
COPY --from=build-musl /out/rxh /rxh

FROM gcr.io/distroless/cc-debian12:nonroot AS distroless
COPY --from=build-gnu /out/rxh /usr/local/bin/rxh
COPY --from=build-gnu --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_INIT_ADMIN=0.0.0.0:81
EXPOSE 80 443 81
WORKDIR /var/lib/rxh
USER 65532:65532
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/rxh", "health"]
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]

FROM alpine:3 AS alpine
COPY --from=build-musl /out/image/rxh /usr/local/bin/rxh
COPY --from=build-musl --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_INIT_ADMIN=0.0.0.0:81
EXPOSE 80 443 81
WORKDIR /var/lib/rxh
USER 65532:65532
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/rxh", "health"]
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]

# Last stage: what `docker build` without --target produces.
FROM debian:bookworm-slim AS debian
# The slim image has no certificate authorities, and `tls = "auto"` needs them.
COPY --from=build-gnu /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build-gnu /out/rxh /usr/local/bin/rxh
COPY --from=build-gnu --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_INIT_ADMIN=0.0.0.0:81
EXPOSE 80 443 81
WORKDIR /var/lib/rxh
USER 65532:65532
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/rxh", "health"]
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]
