# Build from the repository root after running .okone-cicd/compile/build.sh.
FROM office-registry-vpc.cn-hongkong.cr.aliyuncs.com/okbase/ubuntu:24.04-okg1-sec20251110 AS runtime
LABEL org.opencontainers.image.source=https://github.com/xlayer/xlayer-reth
LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"
RUN apt-get update && \
    apt-get install -y ca-certificates libssl-dev pkg-config strace curl && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY build/op-reth /usr/local/bin/op-reth
RUN chmod +x /usr/local/bin/op-reth
COPY build/LICENSE* ./
EXPOSE 30303 30303/udp 9001 8545 8546 7545 8551
