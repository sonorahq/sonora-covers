FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/sonora-covers /sonora-covers
ENV PORT=8080
# Covers get memory of their own, which goes back to the system once they are dropped. Otherwise the
# gaps they leave take almost as much as the covers.
ENV MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=65536
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/sonora-covers", "health"]
ENTRYPOINT ["/sonora-covers"]
