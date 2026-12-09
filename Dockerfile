# RezaletLink on Linux in a container.
#
#   docker build -t rezaletlink .
#   docker run -d -p 2334:2334 -v /path/to/config:/config rezaletlink
#
# /config/rezaletlink.toml must set `listen = "0.0.0.0:2334"` (inside the container) and a
# `password`; see crates/rezaletlink/src/config.rs for all keys.

FROM rust:1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --profile dist -p rezaletlink --features packet-gain

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 rezaletlink
COPY --from=build /src/target/dist/rezaletlink /usr/local/bin/rezaletlink
COPY --from=build /src/LICENSE /src/NOTICE /usr/share/doc/rezaletlink/
USER rezaletlink
WORKDIR /config
EXPOSE 2334
ENTRYPOINT ["rezaletlink"]
CMD ["/config/rezaletlink.toml"]
