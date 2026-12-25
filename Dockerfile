FROM --platform=$BUILDPLATFORM node:24-slim AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web ./
RUN npm run build

FROM rust:1-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
# Build the dependencies on their own so code changes do not rebuild them.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs && cargo build --release --locked && rm -rf src
COPY src ./src
COPY --from=web /web/dist ./web/dist
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=build /app/target/release/stuntstack /usr/local/bin/stuntstack
COPY LICENSE THIRD_PARTY.md /usr/share/doc/stuntstack/
# Runs as root because controlling Docker, which it needs to start agents, is
# equivalent to root anyway.
VOLUME /data
EXPOSE 4566 2000 2000/udp
# Compose publishes this port on 127.0.0.1 only.
ENTRYPOINT ["stuntstack", "--host", "0.0.0.0", "--data-dir", "/data"]
