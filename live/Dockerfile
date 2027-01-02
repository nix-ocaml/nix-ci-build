FROM rust:1.100-bookworm AS importer
WORKDIR /app/live/plan-import
COPY live/plan-import/ ./
RUN cargo build --release --locked

FROM node:24-bookworm-slim AS assets
WORKDIR /app/live
COPY live/package*.json ./
RUN npm ci --no-audit --no-fund
COPY live/web/ web/
COPY live/run-links.mjs ./
COPY live/build-web.mjs ./
RUN NODE_ENV=production npm run build:web && npm prune --omit=dev --no-audit --no-fund

FROM node:24-bookworm-slim
WORKDIR /app/live
ENV NODE_ENV=production NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE=/run/github-app.pem
COPY --from=importer /app/live/plan-import/target/release/nix-ci-plan-import plan-import/target/release/nix-ci-plan-import
COPY --from=assets /app/live/node_modules/ node_modules/
COPY --from=assets /app/live/dist/ dist/
COPY proto/nix_ci_build/v1/reporting.proto /app/proto/nix_ci_build/v1/
COPY live/*.mjs live/package.json ./
COPY live/start-container.sh ./
RUN command -v setpriv
EXPOSE 8799 50051
ENTRYPOINT ["/bin/sh", "start-container.sh"]
CMD ["node", "server.mjs"]
