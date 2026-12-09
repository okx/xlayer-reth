<p align="">
  <img src="./xlayer-logo.png" alt="XLayer" width="325" />
</p>

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://opensource.org/licenses/MIT)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Rust](https://img.shields.io/badge/Rust-1.94+-orange.svg)](https://www.rust-lang.org/)
[![GitHub release](https://img.shields.io/github/v/release/okx/xlayer-reth)](https://github.com/okx/xlayer-reth/releases)
[![Reth](https://img.shields.io/badge/reth-v2.3.0-purple.svg)](https://github.com/paradigmxyz/reth/releases/tag/v2.3.0)

# XLayer Reth

XLayer Reth is a customized implementation of [Reth](https://github.com/paradigmxyz/reth) optimized for the XLayer network, an Optimism-based Layer 2 solution.

This project provides a high-performance, production-ready Ethereum execution client tailored for XLayer's specific requirements. It builds upon the upstream Reth codebase with custom optimizations and features for the XLayer network.

**[Run a dev node](#running-a-dev-node)** | **[Build a node](#building-from-source)** | **[Contribute to XLayer Reth](#contributing)**

---

## Table of Contents

- [Getting Started](#getting-started)
  - [Prerequisites](#prerequisites)
  - [Building from Source](#building-from-source)
  - [Docker Build](#docker-build)
- [Initialization](#initialization)
- [Running a Dev Node](#running-a-dev-node)
- [Configuration](#configuration)
- [Development](#development)
- [Testing](#testing)
  - [End-to-end Testing](#end-to-end-testing)
  - [Flashblocks Tests](#flashblocks-tests)
- [Contributing](#contributing)
- [License](#license)

### Why built on top of Reth

XLayer Reth is built on top of [Reth](https://github.com/paradigmxyz/reth), extending it with XLayer-specific functionality:

- **High Performance & Full OP Support**: Leverage Reth's blazing-fast execution engine and complete Optimism feature set out of the box
- **XLayer Customization**: Implement XLayer-specific features and optimizations independently without impacting upstream development
- **Seamless Upstream Sync**: Easily integrate the latest Reth updates, improvements, and security patches
- **Ecosystem Contribution**: Rapidly experiment with new features and bug fixes, contributing valuable improvements back to upstream Reth

## Getting Started

### Prerequisites

- **Rust**: Version 1.94 or higher
- **[just](https://github.com/casey/just)**: Command runner (install with `cargo install just`)
- **Docker** (optional): For containerized builds

### Building from Source

#### Standard Release Build

```bash
# Install just command runner
cargo install just

# List all available commands
just

# Standard release build
just build

# Maximum performance build (recommended for production)
just build-maxperf
```

#### Build Profiles

| Profile | Command | Description |
|---------|---------|-------------|
| `release` | `just build` | Thin LTO, optimized for fast builds |
| `maxperf` | `just build-maxperf` | Fat LTO, single codegen unit, jemalloc - ideal for production |

#### Install to System

```bash
# Install standard release build to ~/.cargo/bin
just install

# Install maximum performance build
just install-maxperf
```

After installation, run the node from anywhere:

```bash
xlayer-reth-node --help
```

### Docker Build

Build a Docker image with the following command:

```bash
# Build Docker image (tagged with git commit hash)
just build-docker

# Build with custom suffix
just build-docker mysuffix

# The image will be tagged as:
# - op-reth:<git-hash>
# - op-reth:latest
```

## Initialization

Before running the node for the first time, you need to initialize the database with the genesis block.

```bash
xlayer-reth-node init --chain /path/to/genesis.json --datadir /data/xlayer
```

> **Note**: The `init` command only needs to be run once before the first start. It creates the database and writes the genesis block.

## Running a Dev Node

For local development and testing, you can run a dev node without requiring an external sequencer or L1 connection. The dev mode automatically mines blocks at a configurable interval.

```bash
OTEL_EXPORTER_OTLP_PROTOCOL=http cargo r -p xlayer-reth-node node \
  --datadir .op-reth-ttt \
  --engine.legacy-state-root \
  --dev \
  --dev.block-time 1s \
  --builder.gaslimit 1500000000 \
  --txpool.pending-max-count 10000000 \
  --txpool.pending-max-size 10000 \
  --txpool.basefee-max-count 10000000 \
  --txpool.basefee-max-size 10000 \
  --txpool.queued-max-count 10000000 \
  --txpool.queued-max-size 10000 \
  --txpool.blobpool-max-count 10000000 \
  --txpool.blobpool-max-size 10000 \
  --txpool.max-account-slots 10000000 \
  --http \
  --http.api eth,debug,net,web3,txpool \
  --log.stdout.filter "info,engine::tree::payload_validator=debug" \
  --ipcpath $(PWD)/reth.ipc
```

Key flags:
- `--dev`: Enables dev mode (auto-mining, no consensus required)
- `--dev.block-time 1s`: Mine a new block every second
- `--engine.legacy-state-root`: Use legacy state root computation
- `--http` / `--http.api`: Enable HTTP RPC with the listed namespaces
- `--datadir`: Directory for node data (created automatically if it doesn't exist)

## Configuration

XLayer Reth inherits all configuration options from [Reth](https://reth.rs/) and [OP Reth](https://github.com/paradigmxyz/reth). Run `xlayer-reth-node --help` for a complete list.

Below are the XLayer-specific configuration options:

```bash
# Legacy RPC Routing
--rpc.legacy-url <URL>               # Legacy RPC endpoint for historical data
--rpc.legacy-timeout <DUR>           # Timeout for legacy RPC requests (default: 30s)
```

When `--rpc.legacy-url` is set, requests whose target block is below the cutoff
(the chain's genesis height) are forwarded to the legacy endpoint; everything at
or after the cutoff is served locally. In addition to the `eth_*` methods, the
following four `debug` trace methods are routed by the cutoff:

- `debug_traceBlockByNumber` — by the block number in `params[0]`
- `debug_traceBlockByHash` — the block hash is resolved to a height locally, then compared
- `debug_traceTransaction` — the transaction's block height is resolved locally, then compared
- `debug_traceCall` — by the block number/tag in `params[1]` (absent ⇒ local)

For these four `debug` methods, all five special block tags —
`latest`, `pending`, `safe`, `finalized`, and `earliest` — are served **locally**.
Note this differs from the `eth_*` methods, where `earliest` is routed to the
legacy endpoint (the local node has no pre-genesis data). A request already
routed to the legacy endpoint returns its error/timeout directly to the client
with no local retry. If `--rpc.legacy-url` is unset, all four methods are served
locally unchanged.

`trace_filter` is routed by the `fromBlock`/`toBlock` range of its filter object,
using the same rules as `eth_getLogs`: a range entirely below the cutoff goes to
the legacy endpoint, a range starting at or after the cutoff is served locally,
and a range spanning the cutoff is split into legacy `[fromBlock, cutoff-1]` and
local `[cutoff, toBlock]`, queried in parallel and merged in ascending
`blockNumber` order. All other filter fields (addresses, `after`, `count`) are
passed unchanged to both sides, so pagination applies per side and the merged
result may exceed `count`. As with `eth_getLogs`, a standard RPC error from one
side of a split query is treated as an empty result for that side.

## Development

### Development Commands

```bash
# Run all checks (sweep-check + format + clippy + tests)
just check

# Run tests
just test

# Run tests including e2e tests
just test true

# Run only flashblocks tests
just e2e ./e2e/flashblocks

# Auto-fix formatting and clippy issues
just fix

# Watch mode - auto-run tests on file changes
just watch-test

# Watch mode - auto-run clippy on file changes
just watch-check
```

## Testing
### End-to-end Testing

The Go E2E harness starts an isolated local devstack and shuts it down after the
tests complete. Build the required artifacts and run the full suite with:

```
just e2e
```

When the artifacts are already built, skip the build step with:

```
just e2e-no-build
```

Arguments after the recipe name are forwarded to `go test`, for example:

```
just e2e-no-build ./e2e/gasless -count=1 -v
```

For compatibility, `just test true` runs the Rust workspace tests followed by
the full Go E2E suite.

### Flashblocks Tests

Run only the flashblocks E2E package with:

```
just e2e ./e2e/flashblocks
```

Or reuse existing build artifacts:

```
just e2e-no-build ./e2e/flashblocks
```

## Contributing

We welcome contributions! Please follow these steps:

1. Fork the repository
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Run checks before committing (`just check`)
4. Commit your changes (`git commit -m 'Add amazing feature'`)
5. Push to the branch (`git push origin feature/amazing-feature`)
6. Open a Pull Request

### Setup Pre-commit Hook

```bash
just xlayer
```

## License

This project is dual-licensed under the MIT License and the Apache License 2.0 - see the [LICENSE](LICENSE) file for details.
