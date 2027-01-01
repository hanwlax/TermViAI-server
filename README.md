# termviai-server

Linux 持久化终端服务，协议 v1。参见[设计与恢复边界](https://github.com/hanwlax/TermViAI/blob/main/docs/termviai/PERSISTENT_SSH.md)和[实测结果](https://github.com/hanwlax/TermViAI/blob/main/docs/termviai/PERSISTENT_SSH_TESTS.md)。本包独立构建，不依赖 GPUI、tmux 或远端图形环境。

[TermViAI](https://github.com/hanwlax/TermViAI) Windows 客户端从 v0.1.0-beta.13 起在最终 SSH 主机认证后先检查 `$HOME/.termviai/bin/termviai-server`，否则使用非交互 Shell 的 PATH。将与 Linux 主机架构匹配的可执行文件放在其中一处即可。客户端不会自动安装服务。缺失或不兼容时新连接继续走普通 SSH，已绑定窗格保留原会话标识。安装后最多等待 10 秒再新建连接，避免命中之前的探测缓存。

## 安装发布包

运行 `uname -m` 查看 Linux 主机架构。下载[预发布包](https://github.com/hanwlax/TermViAI-server/releases)中对应的 `x86_64` 或 `aarch64` 压缩包及其同名 `.sha256` 文件。在下载目录中执行以下命令。仅安装到计划使用此功能的 SSH 账号下。

```sh
pkg="TermViAI-server-v0.1.0-beta.1-linux-$(uname -m)"
sha256sum -c "$pkg.tar.gz.sha256" &&
  tar -xzf "$pkg.tar.gz" &&
  install -Dm755 "$pkg/termviai-server" "$HOME/.termviai/bin/termviai-server" &&
  "$HOME/.termviai/bin/termviai-server" --version
```

新建 SSH 终端后，标题中出现 `Persistent` 即表示启用成功。退出整个客户端可以保留会话。确认 `End session(s)` 会关闭相应 PTY。卸载或升级前先与共享账号的其他使用者确认，旧守护进程不会随文件替换自动重启。

## 运行方式

在仓库根目录使用支持 Rust 2024 和 let chains 的工具链构建（Rust 1.88+，需要 C 编译器）。

```sh
cargo build --release --locked
target/release/termviai-server --version
```

- `termviai-server bridge` 供 SSH exec 调用，不分配外层 PTY。标准输入和输出是二进制协议，不能直接当交互 Shell 使用。输出不得混入登录横幅或其他文本。
- `termviai-server serve` 在前台运行守护进程。首次执行 bridge 时若未运行，会启动一个脱离控制终端的实例。先启动的实例决定配置，后续连接不会自动重启或升级它。
- Linux 抽象 Unix 套接字 `termviai-server.<euid>` 的原子绑定保证同一网络命名空间、同一有效 UID 默认只有一个实例。通信双方检查对端 UID。没有 TCP 监听、套接字文件、PID 文件或日志文件。测试使用随机 `TERMVIAI_SERVER_INSTANCE` 后缀隔离，生产环境应保持未设置。
- 用户 Shell 在守护进程的 HOME 下启动，使用 SHELL 指定的交互式程序（缺省 /bin/sh），仅继承 HOME、USER、LOGNAME、语言环境、PATH 等基本变量。不转发 SSH agent 或客户端凭据。Shell 自身的历史记录策略独立于服务。
- 关闭 bridge 会分离终端。退出 Shell 或显式结束会话会关闭相应 PTY。服务不遍历、管理或强杀后台业务。结束或重启守护进程会丢失它托管的全部终端。部署前应验证目标机器允许进程在 SSH 登出后存活。

## Linux x86_64 静态构建

```sh
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=clang cargo build --release --locked --target x86_64-unknown-linux-musl
```

## Linux ARM64（AArch64）

在 x86_64 Linux 构建机上安装 Clang 和 GNU ar，使用 Rust 自带的链接器和 musl 标准库交叉编译。只需将生成的静态可执行文件用于 ARM64 主机，运行时不需要 Rust、Clang、QEMU 或系统 glibc。

```sh
rustup target add aarch64-unknown-linux-musl
./build-arm64.sh
file target/aarch64-unknown-linux-musl/release/termviai-server
```

如果编译器只有版本化名称，在构建命令前设置 `CC_aarch64_unknown_linux_musl=clang-18`。在 ARM64 主机上运行 `./termviai-server --version` 可检查是否能启动，不会拉起守护进程。

在 x86_64 上验证协议时可显式指定 QEMU。单独的用户态模拟器无法代替内核启动 ARM64 子进程，故跳过自启动测试并在 SSH 回环测试前预启动服务。CPU、内存和磁盘基准仅支持原生执行。

```sh
export TERMVIAI_TEST_SERVER="$PWD/target/aarch64-unknown-linux-musl/release/termviai-server"
export TERMVIAI_TEST_RUNNER="$(command -v qemu-aarch64)"
python3 tests/integration.py
python3 tests/ssh_loopback.py
unset TERMVIAI_TEST_RUNNER TERMVIAI_TEST_SERVER
```

## 服务端配置

| 环境变量 | 默认值 | 含义 |
| --- | ---: | --- |
| `TERMVIAI_SERVER_SESSIONS` | 32 | 1～32，已分离会话同样占用名额 |
| `TERMVIAI_SERVER_BUDGET_MIB` | 64 | 15～64，按预留量缩减会话容量 |
| `TERMVIAI_SERVER_IDLE_SECONDS` | 60 | 1～86400，最后一个会话和连接都关闭后开始计时 |

取满足 `8 + N + 0.6 × (N + 8) ≤ 预算 MiB` 的最大会话数 N，再应用会话数上限。8 MiB 预留给守护进程，每会话 1 MiB，每条连接及其桥接预留 0.6 MiB。并发桥接最多 N+8 条，额外名额供查询、认证和接回。此公式控制准入，不能代替实际内存测量。没有给 Shell 及其子进程施加资源限制。

每个会话保留最近 256 KiB 输出和最多 32 KiB 待写输入。每连接接收一帧，用户态待发队列最多 128 KiB。桥接每个方向另有 16 KiB 缓冲。单线程 poll 等待事件，PTY 每轮最多读取 64 KiB。慢读端错过数据时发送缺口通知，不能拖住其他终端。超出协议限制或持续积压的连接可能断开，关联会话仍可接回。

## 接入协议 v1

每帧包含 4 字节大端长度和帧体。长度仅计算帧体，取值 1～16384。帧体首字节为下面的 ASCII 类型，剩余为载荷。整数均为无符号大端，UUID 使用原始 16 字节。每条连接先认证，再管理或绑定一个会话。未绑定时，从建立连接起 10 秒超时。

| 方向 | 类型 | 载荷和行为 |
| --- | --- | --- |
| 服务 → 客户 | H | 版本 u8（1）和 32 字节随机挑战。版本不匹配时关闭连接 |
| 客户 → 服务 | A | Device ID、32 字节 Ed25519 公钥、64 字节签名。签名内容依次为 ASCII `TermViAI/device/v1`、单字节零、挑战、Device ID |
| 客户 → 服务 | L | 无载荷。查询此设备公钥拥有的会话 |
| 服务 → 客户 | L | 零个或多个 25 字节记录，每条包含会话 UUID、是否已连接 u8、输出结束位置 u64 |
| 客户 → 服务 | C | 新会话 UUID、行数 u16、列数 u16。创建后直接接入，重复 UUID 返回 EXISTS，不再新建 |
| 客户 → 服务 | J | 原会话 UUID、下一个所需字节位置 u64、显式接管 u8（0/1）。本地解析状态已丢失时使用 u64 最大值 |
| 服务 → 客户 | J | 连接编号、环起始位置、结束位置，均 u64。接管时旧连接被撤销 |
| 服务 → 客户 | O | 起始位置 u64 和原始 PTY 输出字节。按字节续传，不能按字符数计数 |
| 服务 → 客户 | G | 新位置 u64。输出已被覆盖或客户端位置无效，跳到实时位置。客户端须提示缺口并重新同步显示状态，不能保证全屏画面完整 |
| 客户 → 服务 | I | 非空输入字节。确认代表已接收，不能据此判断命令是否执行。连接中断后禁止自动重发 |
| 客户 → 服务 | R | 行数 u16、列数 u16，均大于零 |
| 客户 → 服务 | D / T | 无载荷。分离 / 结束当前会话，确认后关闭连接 |
| 服务 → 客户 | K | 已接受的操作码 A、I、R、D 或 T |
| 服务 → 客户 | E | ASCII 错误码，如 AUTH、INVALID、NOT_FOUND、BUSY、EXISTS、LIMIT、INPUT_FULL、SIZE、RESIZE、PTY |
| 服务 → 客户 | X | Shell 退出，附最终输出位置 u64，尾部输出尽力交付 |

每次建立连接重新签名，不复用认证响应。设备公钥决定会话归属。服务器仅在内存中保存活动会话所需信息。同一 root 下此机制只能防止通过正常客户端误操作，不能防御有权替换守护进程的系统管理员。遇到 NOT_FOUND 不自动创建替代 Shell。INPUT_FULL 或断开应明确告知用户，不重放输入。

## 验证

先构建 Release，再从仓库根目录运行。测试依赖 Linux、Python 3.10+、cryptography 40+。回环测试另需非 root 用户和 OpenSSH 客户端及服务端，只绑定 127.0.0.1 并使用临时密钥。

```sh
cargo test --locked
python3 tests/integration.py
python3 tests/ssh_loopback.py
python3 tests/bench.py --matrix --cycles 10000 --soak 120
```

基准向标准输出写 JSON 行，不在服务端创建测试日志。长稳验收可单独运行 `--soak 259200`，会持续 72 小时产生四路内存中的 PTY 输出，建议使用专用测试机。
