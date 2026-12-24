# Olobase server image.
#
#   docker build -t olobase .
#
# Migrations are compiled into the binary; the image needs nothing else.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY migrations migrations
RUN cargo build --release --locked -p olobase-server \
 && cp target/release/olobase /olobase

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home olobase
COPY --from=build /olobase /usr/local/bin/olobase
USER olobase
ENV OLOBASE_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["olobase"]
