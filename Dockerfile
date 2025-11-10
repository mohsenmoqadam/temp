FROM rust:1.82

RUN apt-get update \
    && apt-get install -y --no-install-recommends iproute2 iputils-ping curl \
    && rm -rf /var/lib/apt/lists/*

ENV PATH="/usr/local/cargo/bin:${PATH}"

WORKDIR /workspace

