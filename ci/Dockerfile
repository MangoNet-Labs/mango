FROM docker.io/library/rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    cmake clang pkg-config libssl-dev protobuf-compiler libclang-dev libpq-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_TOOLCHAIN=1.100.1
RUN rustup component add --toolchain 1.100.1 rustfmt \
    && rustc --version --verbose && cargo --version && rustfmt --version
