# TermViAI-server v0.1.0-beta.1

首个独立 Linux 服务端预发布版，兼容 [TermViAI v0.1.0-beta.13](https://github.com/hanwlax/TermViAI/releases/tag/v0.1.0-beta.13) 的协议 v1。

- 通过现有 SSH 连接按需启动，不额外开放 TCP 端口。每个窗格使用独立 PTY 和会话 UUID。
- 设备签名用于区分共享账号的不同客户端。共享 root 下仍需信任其他管理员。
- 每个 UID 默认最多 32 个会话，每个会话保留最近 256 KiB 输出。默认不记录终端输出日志。Shell 及业务进程的资源由使用者管理。
- SSH 断开后可接回原 Shell。主机或守护进程重启会丢失会话，历史画面可能不完整。

按 `uname -m` 下载 x86_64 或 aarch64 静态包及配套校验文件，参阅[安装说明](https://github.com/hanwlax/TermViAI-server/blob/v0.1.0-beta.1/README.md#安装发布包)。运行 `termviai-server --version` 应显示 `termviai-server 0.1.0-beta.1 protocol 1`。

本版已通过 Linux x86_64 原生及 ARM64 QEMU 回环 SSH 恢复测试。ARM64 模拟测试跳过守护进程自启动，尚未完成 72 小时长稳验证。
