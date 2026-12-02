# syntax=docker/dockerfile:1.7
# The dashboard first, since the binary embeds apps/app/dist.
FROM ghcr.io/voidzero-dev/vite-plus:1.8.0 AS app
# The image runs as `vp` in /app, so the workspace is that user's.
WORKDIR /app
COPY --chown=vp:vp package.json pnpm-lock.yaml pnpm-workspace.yaml tsconfig.json vite.config.ts ./
COPY --chown=vp:vp apps/app/package.json apps/app/
COPY --chown=vp:vp apps/web/package.json apps/web/
COPY --chown=vp:vp packages/config/package.json packages/config/
COPY --chown=vp:vp packages/ui/package.json packages/ui/
COPY --chown=vp:vp tests/e2e/package.json tests/e2e/
COPY --chown=vp:vp tests/mcp/package.json tests/mcp/
COPY --chown=vp:vp tests/sdk/package.json tests/sdk/
RUN vp install --frozen-lockfile --filter "@oxtrail/app..."
COPY --chown=vp:vp packages/ packages/
COPY --chown=vp:vp apps/app/ apps/app/
RUN vp run --filter @oxtrail/app build

# cargo-chef builds the Rust dependencies in their own layer, which changes only with Cargo.toml or Cargo.lock.
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.97.1-alpine3.23 AS chef
RUN apk add --no-cache musl-dev
WORKDIR /src

FROM chef AS planner
COPY Cargo.toml Cargo.lock rust-toolchain.toml build.rs ./
COPY src/ src/
RUN cargo chef prepare --recipe-path recipe.json

# The license texts of the crates the binary links for this platform, regenerated only when the dependencies change.
FROM chef AS notices
ARG CARGO_ABOUT_VERSION=0.9.3
RUN case "$(uname -m)" in \
      x86_64) sha256=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 ;; \
      aarch64) sha256=eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e ;; \
    esac \
    && name=cargo-about-$CARGO_ABOUT_VERSION-$(uname -m)-unknown-linux-musl \
    && wget -q https://github.com/EmbarkStudios/cargo-about/releases/download/$CARGO_ABOUT_VERSION/$name.tar.gz \
    && echo "$sha256  $name.tar.gz" | sha256sum -c - \
    && tar -xzf $name.tar.gz && mv $name/cargo-about /usr/local/bin/ && rm -r $name $name.tar.gz
COPY Cargo.toml Cargo.lock about.toml about.md.tmpl ./
# cargo needs a target to read the manifest; --fail stops at a crate without a license, the grep at one without its text.
RUN mkdir src && touch src/main.rs \
    && cargo about generate --locked --fail --threshold 0.9 --target "$(rustc -vV | sed -n 's/^host: //p')" \
      --output-file RUST_LICENSES.md about.md.tmpl \
    && ! grep '^error:' RUST_LICENSES.md \
    && rm -rf "$CARGO_HOME/registry" "$CARGO_HOME/git"

FROM chef AS server
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --locked --release --recipe-path recipe.json
COPY Cargo.toml Cargo.lock rust-toolchain.toml build.rs Toasty.toml ./
COPY src/ src/
COPY toasty/ toasty/
COPY --from=app /app/apps/app/dist/ apps/app/dist/
# Embedded beside the dashboard, so the binary serves it at /rust-licenses.md.
COPY --from=notices /src/RUST_LICENSES.md apps/app/dist/rust-licenses.md
RUN cargo build --locked --release && cp target/release/oxtrail /oxtrail

FROM alpine:3.23.8
RUN mkdir -p /var/lib/oxtrail && chown 65532:65532 /var/lib/oxtrail
COPY --from=server /oxtrail /oxtrail
COPY LICENSE THIRD_PARTY_NOTICES.md /usr/share/doc/oxtrail/
COPY --from=notices /src/RUST_LICENSES.md /usr/share/doc/oxtrail/
ENV OXTRAIL_LISTEN=0.0.0.0:8000 \
    OXTRAIL_DATA_DIR=/var/lib/oxtrail
USER 65532:65532
VOLUME ["/var/lib/oxtrail"]
EXPOSE 8000
HEALTHCHECK --interval=5s --timeout=3s --start-period=5s --retries=10 CMD ["/oxtrail", "healthcheck"]
ENTRYPOINT ["/oxtrail"]
CMD ["serve"]
