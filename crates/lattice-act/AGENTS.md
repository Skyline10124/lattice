# lattice-act 工作指引

独立二进制 `lattice-act` 通过标准输入与标准输出接收一次命令，生成脚本说明或执行一段 Starlark 脚本。

## 先读

- [脚本进程](../../docs/architecture/cxp/act.md)与[线格式和调用规则](../../docs/architecture/cxp/protocol.md)
- [Crate 职责与依赖边界](../../docs/architecture/crates.md)与[工程规范](../../docs/development/engineering.md)

## 模块

| 模块 | 负责 |
| --- | --- |
| `build.rs` | 复用构建期版本与身份 |
| `src/main.rs` | 参数、管道读写、命令分发与退出码 |
| `src/alloc.rs` | 统计存活分配的请求字节数与超限退出 |
| `src/seccomp.rs` | 设置进程权限与系统调用白名单 |
| `src/globals.rs` | 全局环境、内置扩展与内置说明 |
| `src/text.rs` | 文本视图与行筛选 |
| `src/mounts.rs` | CXP 挂载绑定、类型与方法签名、参数与返回值转换、管道子调用 |
| `src/stub.rs` | 拼接内置说明、CXP 挂载类型存根与技能索引 |
| `src/script.rs` | 脚本包裹、解析、静态检查、求值与诊断映射 |

## 约束与验证

- 只提供二进制目标。管道消息和帧编解码由 `lattice-cxp` 持有。
- 在读取命令前装入过滤器。修改白名单时，用过滤器下的真实脚本核对必要性，并同步[进程约束](../../docs/architecture/cxp/act.md#进程约束)。
- 在仓库根目录运行以下检查。改动依赖时另运行 `cargo xtask crate-boundary`。

```sh
cargo fmt --manifest-path crates/lattice-act/Cargo.toml --all --check
cargo clippy --manifest-path crates/lattice-act/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path crates/lattice-act/Cargo.toml
```
