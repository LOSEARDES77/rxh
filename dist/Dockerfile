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
# Run:    docker run -p 80:80 -v $PWD/rxh.toml:/etc/rxh/rxh.toml:ro rxh
#
# Every variant runs as UID 65532 with the configuration at /etc/rxh/rxh.toml
# (RXH_CONFIG) and /var/lib/rxh, owned by that user, as working directory.
# Relative listener TLS files and static roots use the working directory.
# ACME storage and users paths use /etc/rxh when relative: set `[acme] storage = "/var/lib/rxh/certificates"` and `[admin]
# users = "/var/lib/rxh/users.toml"`, and mount a volume on /var/lib/rxh to
# keep them. The arguments are an `rxh` command, `run` by default.
#
# The binary is built with profile-guided optimization (dist/pgo.sh): the
# build runs rxh-bench --quick on loopback against an instrumented rxh first.

FROM rust:1-slim-bookworm AS build-gnu
RUN rustup component add llvm-tools
WORKDIR /src
COPY . .
RUN bin=$(dist/pgo.sh) \
    && mkdir -p /out/data \
    && cp "$bin" /out/rxh

FROM rust:1-alpine AS build-musl
RUN apk add --no-cache musl-dev bash \
    && rustup component add llvm-tools
WORKDIR /src
COPY . .
RUN bin=$(dist/pgo.sh) \
    && mkdir -p /out/data \
    && cp "$bin" /out/rxh

FROM scratch AS musl-binary
COPY --from=build-musl /out/rxh /rxh

FROM gcr.io/distroless/cc-debian12:nonroot AS distroless
COPY --from=build-gnu /out/rxh /usr/local/bin/rxh
COPY --from=build-gnu --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_CONFIG=/etc/rxh/rxh.toml
WORKDIR /var/lib/rxh
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]

FROM alpine:3 AS alpine
COPY --from=build-musl /out/rxh /usr/local/bin/rxh
COPY --from=build-musl --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_CONFIG=/etc/rxh/rxh.toml
WORKDIR /var/lib/rxh
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]

# Last stage: what `docker build` without --target produces.
FROM debian:bookworm-slim AS debian
COPY --from=build-gnu /out/rxh /usr/local/bin/rxh
COPY --from=build-gnu --chown=65532:65532 /out/data /var/lib/rxh
ENV RXH_CONFIG=/etc/rxh/rxh.toml
WORKDIR /var/lib/rxh
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/rxh"]
CMD ["run"]
