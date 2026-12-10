# XLayer 上游整体 Merge 升级方案

## 1. 目标与原则

本方案只描述“整体 merge 上游”的升级方式，不处理选择性 cherry-pick。

- 每个需要升级的 XLayer 仓库各提交一个 MR，合入固定的 XLayer 目标分支。
- 上游只使用固定的分支、tag 或 commit，不直接跟随上游最新提交。
- 在升级分支中完成 merge 和冲突处理，不直接修改 XLayer `main`。
- 保留 XLayer 定制；冲突解决后必须构建、测试并完成跨仓库联调。
- 每个 MR 记录：XLayer 基线、上游来源、上游 commit、冲突文件、测试结果。

## 2. 固定仓库、分支与版本

| 仓库 | XLayer 目标分支 | 上游来源 | 固定上游版本 | MR 作用 |
|---|---|---|---|---|
| `okx/reth` | `main` | `ethereum-optimism/reth` | `op-v2.8.1-0`（tag 对象 `ada73998fa6b448459643e2eb019ac71dee39b2a`，实际 commit `e3c4d7bd89cc543ace21455bc3e40da9ca17dcee`） | 先完成与 OP 目标版本一致的底层 Reth 适配 |
| `okx/optimism` | `main` | `ethereum-optimism/optimism` | `f3c48c1d` | 合入 OP 全量基线，并更新所有 `reth-*` 依赖 |
| `okx/op-succinct` | `main` | `succinctlabs/op-succinct` | `v4.10.0 @ d0545f8fb531b599bebea545e8378c5c39134169` | 对齐 OP/Kona/SP1 后合入证明系统版本 |
| `okx/infra` | `master` | `ethereum-optimism/infra` | `proxyd/v4.42.0 @ 470a306` | 只合入实际部署的基础设施组件 |
| `okx/xlayer-reth` | `main` | XLayer 集成仓库 | 等待上述仓库 MR 合入后的 commit | 更新 OP 子模块、Reth rev、lock 文件和集成配置 |

infra 目标分支已确认使用 GitLab `master`，当前基线 commit 为 `7c5b18fe89d11a82acdec613b31ac3488d2347b7`。`xlayer-main @ 8f78fe8e17a44522ac54e022a3c5634a3b799e63` 不作为本次目标。

### 2.1 固定升级分支

各仓库升级分支统一使用以下命名，分支名中带上目标版本或 commit，避免把临时分支直接作为发布分支：

```text
xl/upstream-merge/reth-v2.8.1
xl/upstream-merge/optimism-f3c48c1d
xl/upstream-merge/op-succinct-v4.10.0
xl/upstream-merge/infra-proxyd-v4.42.0
xl/upstream-merge/xlayer-reth-op-f3c48c1d-reth-e3c4d7bd
```

版本只有 commit 时使用短 SHA；最终集成仓库可以使用 `integration`，并在 MR 描述中记录完整依赖组合。分支名固定，不再临时增加日期或 Jira 编号；分支名使用 `-`，不使用字面量 `+`。

## 3. MR 合入顺序

```mermaid
flowchart TD
    A[确定兼容版本组合] --> B[okx/reth MR]
    B --> C[okx/optimism MR]
    C --> D[okx/sp1 适配检查]
    D --> E[op-succinct MR]
    A --> F[infra MR]
    B --> G[xlayer-reth 集成 MR]
    C --> G
    E --> H[全链路回归与发布]
    F --> H
    G --> H
```

### 第一步：`okx/reth`

从 `okx/reth main` 创建固定升级分支，merge `ethereum-optimism/reth` 的 `op-v2.8.1-0`。该 tag 的对象 SHA 是 `ada73998fa6b448459643e2eb019ac71dee39b2a`，实际代码 commit 是 `e3c4d7bd89cc543ace21455bc3e40da9ca17dcee`。解决冲突并保留 XLayer 补丁，MR 合入 `okx/reth main`。

这里不能直接选择 `paradigmxyz/reth` 的最新 `main`：OP 目标 commit `f3c48c1d` 的 Rust workspace 明确依赖 OP 维护的 Reth fork 和该 tag。`paradigmxyz/reth` 是更上游的原始来源，但本次集成应以 OP 已验证的 Reth fork 为准。

本次不纳入现有 Merkle checkpoint binding MR `okx/reth!19`；该问题留待后续专项升级处理。当前 Reth 总 MR 只处理已锁定的 `op-v2.8.1-0` 上游同步和现有 XLayer 定制。该 MR 合入后，得到新的 `okx/reth` commit，作为 OP 和 xlayer-reth 的依赖版本。

### 第二步：`okx/optimism`

从 `okx/optimism main` 创建固定升级分支，按当前批准组合 merge 官方 Optimism 的 `f3c48c1d`，解决冲突并更新 Rust workspace 中所有 `reth-*` 依赖到新的 `okx/reth` commit。本次固定使用该 OP 组合，不单独切换到 Reth 的 `op-v2.8.1-1`。

必须保留并重点检查：

- OKB / Custom Gas Token（CGT）逻辑；
- `SystemConfig.gasPayingToken()`；
- `OptimismPortal.depositERC20Transaction()`；
- XLayer 的 gasless、RCS、Force Tx、Conductor 等定制。

同时确认：`op-rbuilder` / `rollup-boost` 是否实际部署，`op-geth` replace 是否仍被 XLayer Go 服务使用；未使用的组件不随意删除，使用中的组件必须单独回归。

L1 合约本次默认保持现有 XLayer CGT/OKB 配置，不因 off-chain merge 自动激活官方合约升级；Jovian、Karst、Lagoon、XLayerPq 等 hard fork 也保持当前激活规则，是否激活另开决策和回归。

### 第三步：`okx/sp1`、`op-succinct` 与 `infra`

SP1 适配先于 op-succinct；infra 在目标分支确认后可以并行准备：

- `okx/sp1`：核对当前 gateway patch 与 SP1 6.10.0 的兼容性，并形成可追踪的固定 commit；不能继续依赖一个未锁定的功能分支。
- `op-succinct`：以官方 `v4.10.0` 为 merge 基线，但先将 Kona/op-alloy/op-revm 与最终 OP 组合对齐；官方 v4.10.0 使用 `kona-client/v1.8.0`、revm 42，而 OP `f3c48c1d` 使用更新的依赖，不能直接把两个版本的 Cargo.lock 拼在一起。
- `infra`：以 `proxyd/v4.42.0` 为 merge 基线，目标分支为已确认的 `master`；保留 XLayer 的路由、Nacos、OpenTelemetry、共识轮询和部署配置。

只构建和发布实际部署的组件，不因上游仓库存在某个组件就默认启用它。

### 第四步：`xlayer-reth`

等待前置仓库 MR 合入后，从 `xlayer-reth main` 创建集成分支，完成：

1. 更新 `deps/optimism` 子模块到新的 `okx/optimism` commit；
2. 更新 `okx/reth` 的 Git rev；
3. 更新 `Cargo.lock` 及相关构建配置；
4. 运行执行节点、OP 服务和证明服务的交叉联调；
5. 将最终集成提交通过 MR 合入 `xlayer-reth main`。

`xlayer-reth` 不再直接 merge 官方 OP 或官方 Reth；它只集成已经完成 XLayer 适配的仓库版本。

除依赖 rev、子模块和 lock 文件外，还要预留 Rust 1.99、cargo-chef/Docker、revm/alloy/reth-codecs 版本以及 builder、RPC、迁移工具 API 变化的适配；这不是只改两个 SHA。

## 4. 每个仓库的固定操作

```text
1. checkout 固定目标分支并同步 XLayer main / xlayer-main
2. 创建固定升级分支
3. fetch 上游固定分支、tag 或 commit
4. 在升级分支执行整体 merge
5. 解决冲突，保留 XLayer 定制
6. 构建和运行本仓库测试
7. 提交 MR 到固定目标分支
8. MR 通过后再进入下一个依赖仓库
```

“同步上游”只表示获取上游对象，不表示直接把上游代码写入 XLayer 目标分支。所有代码变更都通过 MR 进入目标分支。

## 5. 冲突处理原则

| 仓库 | 必须保留的内容 | 重点验证 |
|---|---|---|
| `okx/reth` | XLayer Reth 补丁、Trie / Merkle 相关修复 | state root、同步、数据库兼容、checkpoint 重建 |
| `okx/optimism` | CGT / OKB、gasless、RCS、Force Tx、Conductor 定制 | op-node、op-reth、Engine API、充值和费用路径 |
| `op-succinct` | XLayer guest、Kona、SP1、cluster、gateway 配置 | ELF、验证密钥、证明结果、重组恢复 |
| `infra` | XLayer 路由、Nacos、监控、共识轮询和部署配置 | RPC、限流、HA、交易过滤和配置兼容 |
| `xlayer-reth` | 执行节点定制、OP 子模块和依赖锁定 | 完整构建、节点启动、同步、gasless、RCS、Flashblocks |

## 6. Review 后的执行前置条件

| 级别 | 前置条件 | 未满足时的处理 |
|---|---|---|
| P1 | infra 目标分支固定为 `master`，不要误用旧的 `xlayer-main` | MR 创建前核对目标分支 |
| P1 | OP 与 Reth 固定为 `f3c48c1d + op-v2.8.1-0`，不单独切换 Reth tag | 禁止混用未经验证的版本组合 |
| P1 | 保持 `okx/reth!19` 不纳入本次总 MR，后续单独评估 | 避免扩大本次升级范围 |
| P0 | 固定 `okx/sp1` gateway patch 的 commit，并与 op-succinct v4.10.0、OP 目标组合一起编译验证 | op-succinct MR 不得单独先合入 |
| P1 | 核查 op-rbuilder、rollup-boost、op-geth replace、hard fork 激活和 L1 合约策略 | 未部署/未启用项不扩大本次改动；启用项补专项回归 |

冲突不能简单选择“全部上游”或“全部本地”。每个冲突都要在 MR 描述中说明：采用哪一侧、为什么、如何验证。

## 7. MR 验收标准

- 目标分支正确：不得误合入其他分支。
- 上游来源固定：MR 中包含明确的 tag / commit，不能只写“同步最新”。
- 变更范围符合仓库职责，无无关文件和无关组件升级。
- 构建、单元测试和仓库级回归通过。
- `okx/reth`、`okx/optimism`、`xlayer-reth` 的依赖 commit 彼此一致。
- `okx/sp1`、`op-succinct`、Kona、op-alloy、op-revm 与最终 OP 组合彼此一致。
- 涉及 CGT、充值、证明、数据库或部署配置时，完成专项回归。
- MR 合入后记录最终 commit、镜像 digest、配置版本和联调结果。

## 8. 最终版本组合

最终发布前形成一张固定组合表：

| 仓库 | 最终 commit | 构建产物 / 镜像 | 验证结果 |
|---|---|---|---|
| `okx/reth` | 待 MR 合入后填写 | 待填写 | 待填写 |
| `okx/optimism` | 待 MR 合入后填写 | 待填写 | 待填写 |
| `okx/sp1` | 待 XLOP-1349 固定 | 待填写 | 待填写 |
| `okx/op-succinct` | 待 MR 合入后填写 | 待填写 | 待填写 |
| `okx/infra` | 待 MR 合入后填写 | 待填写 | 待填写 |
| `okx/xlayer-reth` | 待 MR 合入后填写 | 待填写 | 待填写 |

只有这张组合表中的 commit、镜像和配置全部验证通过后，才作为本次 XLayer 升级版本发布。
