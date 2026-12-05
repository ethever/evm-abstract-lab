# evm-corpus-runner

在 Linux 上用多个常驻 worker 处理冻结的合约清单。输入表包含 `code_hash BLOB` 和 `bytecode BLOB`。调度器校验完整 runtime 的 Keccak-256，相同哈希只提交一次。Rust 和 Lean 反编译器可以读取同一个数据库，各自使用一个结果目录。

## 运行

从仓库根目录构建。Cargo 方式需要 PATH 中有 DuckDB CLI，也可以用 `--duckdb PATH` 指定。Nix 的独立包使用固定的 DuckDB。

```sh
cargo build --locked --release -p evm-corpus-runner -p evm-abstract-cli
export DB="$HOME/revert-census/25048431-rust/worklist.duckdb"
target/release/evm-corpus-runner \
  --database "$DB" --worker-executable "$PWD/target/release/evm-abstract" \
  --output "$HOME/revert-census/rust-worker-v2" --repl
```

`--repl` 从半载开始，运行时输入 `cores N`、`half`、`full`、`status` 或 `quit`。退出前会提交已接受的分组。无人值守时使用 `--jobs N`。默认输入表是 `gigahorse_stake_to_bytecode_worklist`，可通过 `--table` 更换。首次试跑可加 `--limit 128` 并使用单独的输出目录。全量运行和继续未完成的运行都使用相同的参数及目录。

调度器在启动每个 worker 前施加 `--memory-mib` 地址空间上限，并对每份 runtime 单独执行 `--timeout-seconds` 时限。多档内存预算通过 `--memory-ladder tiers.json` 提供，文件例如 `[{"memory_mib":512,"jobs":4},{"memory_mib":2048,"jobs":2}]`。V2 的后续档位只重跑上一档的资源失败；显式 `--retry-from RUN_DIR` 可重跑该次运行的失败输入。

## 结果与兼容性

每个完成分组原子写入 `parts/`。成功回复的计数器汇总在 `metrics`，正值指标的示例哈希保存在 `metric_examples` 中。失败记录包含原始字节码、哈希和原因。`run.json` 标识输入、worker 二进制、选项和预算；同一实验的断点可以复用。`progress.json` 汇总已提交的分组，完成后的 `summary.json` 给出总数。

Rust worker 的 V2 默认使用 Osaka 和 `ethereum_transactions`，可通过 `--worker-options '{"fork":"osaka","execution_domain":"generic"}'` 更改。生成完整文本后，`exact_target_contracts` 和 `unproved_target_contracts` 记录目标证明的质量。旧命令 `evm-abstract decompile-batch` 继续以严格目标证明为通过标准，使用 V1 结果目录。继续既有实验时应指定原先固定的 worker 二进制。

## Worker 接口（V2）

调度器用参数 `batch-worker` 启动指定的可执行文件，双向使用标准输入和输出。日志写标准错误。每个数据帧由四字节小端无符号长度和对应数量的原始字节组成。

1. 第一帧是 UTF-8 JSON，例如 `{"protocol":2,"options":{}}`。worker 验证设置后，直接返回八个 ASCII 字节 `EVMBAT02` 并刷新输出。
2. 此后每个输入帧包含一份原始 runtime。每份输入对应一个 JSON 回复帧。完成的例子是 `{"status":"completed","metrics":{"rendered_contracts":1}}`；失败的例子是 `{"status":"failed","reason":{"kind":"partial"}}`。指标值为无符号 64 位整数。每个回复都要刷新。
3. worker 可持续接收下一帧。帧边界上的 EOF 结束会话。超时、异常退出和损坏的回复由父进程记录，并在下一份任务前替换 worker。
