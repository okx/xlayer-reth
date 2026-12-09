# Core Flow: Legacy RPC Routing

## Overview

X Layer chains were migrated from a legacy chain at a specific block height (the genesis block). Historical data before this block lives on a separate legacy RPC endpoint. The `LegacyRpcRouterService` transparently routes requests to the correct backend.

## Request Flow

```
User RPC Request
       │
       ▼
RpcMonitorLayer (intercepts eth_sendRawTransaction)
       │
       ▼
LegacyRpcRouterService
       │
       ├── Is method legacy-routable? ──No──▶ Forward to local Reth
       │       │
       │      Yes
       │       │
       │       ▼
       ├── Method type?
       │       │
       │       ├── need_try_local_then_legacy (eth_getTransactionByHash, etc.)
       │       │       ├── Try local first
       │       │       ├── If result non-empty → return
       │       │       └── If empty → forward to legacy
       │       │
       │       ├── need_parse_block (eth_getBlockByNumber, eth_getBalance, etc.)
       │       │       ├── Parse block parameter
       │       │       ├── If block < cutoff → forward to legacy
       │       │       ├── If block hash → resolve via eth_getBlockByHash
       │       │       │       ├── If resolved < cutoff → forward to legacy
       │       │       │       └── Otherwise → forward to local
       │       │       └── If latest/pending/safe/finalized → forward to local
       │       │
       │       ├── eth_getLogs (special handling)
       │       │       ├── Parse filter params (block range or block hash)
       │       │       ├── Pure legacy (entire range < cutoff)
       │       │       ├── Pure local (entire range >= cutoff)
       │       │       └── Hybrid (split at cutoff, merge results)
       │       │
       │       └── trace_filter (same range rules as eth_getLogs, no block hash)
       │               ├── Pure legacy (toBlock < cutoff) → original request
       │               ├── Pure local (fromBlock >= cutoff) → original request
       │               └── Hybrid (split at cutoff, merge by numeric blockNumber)
       │
       ▼
Response returned to user
```

## Routing Rules

For `eth_*` methods:

| Block Parameter | Routing |
|-----------------|---------|
| `"latest"`, `"pending"`, `"safe"`, `"finalized"` | Local |
| `"earliest"` | Legacy (always — local has no pre-genesis data) |
| Hex number < cutoff | Legacy |
| Hex number >= cutoff | Local |
| Block hash | Resolve to number first via `eth_getBlockByHash`, then route by number |

### Debug Trace Methods (`debug_traceBlockByNumber` / `debug_traceBlockByHash` / `debug_traceTransaction` / `debug_traceCall`)

Routed deterministically by the target block's height vs. the cutoff, with one
intentional divergence from the `eth_*` rules above — for these four methods the
`earliest` tag routes to **Local** (XLOP-1206):

| Block Parameter | Routing |
|-----------------|---------|
| `"latest"`, `"pending"`, `"safe"`, `"finalized"`, `"earliest"` (all five tags) | Local (debug `is_special_block_tag` pre-check, before height comparison) |
| Hex number < cutoff | Legacy |
| Hex number >= cutoff | Local |
| `debug_traceBlockByHash` block hash | Resolve to height via `eth_getBlockByHash`; < cutoff → Legacy, >= cutoff → Local, not found → Legacy, invalid/error → Local |
| `debug_traceTransaction` tx hash | Resolve tx's block height via `eth_getTransactionByHash` → `blockNumber`; < cutoff → Legacy (directly, no local trace), >= cutoff → Local, tx not found → Legacy, invalid/error → Local |
| `debug_traceCall` block param absent | Local |

The debug path does NOT modify `parse_block_param`; the eth_* `earliest`→Legacy
semantics are preserved.

## Hybrid eth_getLogs

When a log filter spans the cutoff boundary:

```
[fromBlock=100, toBlock=500] with cutoff=300

Split into:
  Legacy request:  [fromBlock=100, toBlock=299]
  Local request:   [fromBlock=300, toBlock=500]

Results merged: sorted by (blockNumber, logIndex), deduplicated
```

## Hybrid trace_filter (XLOP-1350)

Same split as `eth_getLogs`, applied to the first filter object:

```
[fromBlock=100, toBlock=500] with cutoff=300

Split into:
  Legacy request:  [fromBlock=0x64, toBlock=0x12b]   (block 299)
  Local request:   [fromBlock=0x12c, toBlock=<caller's toBlock>]

Results merged: concatenated, stably sorted by numeric blockNumber; no global
after/count and no dedup. A side returning a standard RPC error is treated as [].
```

- Non-range filter fields (`fromAddress`, `toAddress`, `mode`, `after`, `count`) are sent unchanged to both sides.
- A block-tag `toBlock` (`latest`/`pending`/`safe`/`finalized`) is dropped from the local half so the local node bounds the range at its head.
- Single-side legacy failures (connection, timeout, unparseable body) return `-32603` with the caller's id; no local fallback.

## Configuration

- `--rpc.legacy-url`: Legacy endpoint URL (enables routing when set)
- `--rpc.legacy-timeout`: HTTP timeout (default: 30s, requires legacy URL)
- Cutoff block: Automatically set to the chain's genesis block number

## Key Points

1. Routing is completely transparent to the user — same endpoint serves both historical and current data.
2. The routable methods (incl. `trace_filter`) are listed (see `module-legacy-rpc.md` for full list).
3. Methods not in the routable list are always served locally.
4. Input validation prevents JSON injection via `is_valid_32_bytes_string()`.
