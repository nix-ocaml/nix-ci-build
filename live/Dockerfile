# syntax=docker/dockerfile:1
FROM rust:1.100-bookworm AS collector
WORKDIR /app/live
COPY live/Cargo.toml live/Cargo.lock ./
COPY proto/ /app/proto/
COPY live/plan-import/ plan-import/
COPY live/collector/ collector/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --locked --release --bin nix-ci-live

FROM node:24-bookworm-slim AS assets
WORKDIR /app/live
COPY live/package*.json ./
RUN npm ci --no-audit --no-fund
COPY live/web/ web/
COPY live/run-links.mjs live/build-web.mjs ./
RUN NODE_ENV=production npm run build:web

FROM debian:bookworm-slim
WORKDIR /app/live
COPY --from=collector /app/live/target/release/nix-ci-live /usr/local/bin/
COPY --from=assets /app/live/dist/ dist/
COPY live/start-container.sh ./
RUN command -v setpriv
EXPOSE 8799 50051
ENTRYPOINT ["/bin/sh", "start-container.sh"]
CMD ["/usr/local/bin/nix-ci-live"]
