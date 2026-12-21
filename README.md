# Codey

Codey 是 Codex 桌面客户端的增强启动器，集中管理模型线路、账号、会话和扩展，并提供用量分析与任务通知。

## 主要功能

- 线路与模型：管理官方和第三方线路、代理及模型顺序，按模型调整思考强度、速度和上下文预算。
- 远程压缩：支持上游压缩和网关摘要，跨线路时可在完整恢复历史且目标容量足够的情况下使用新账号生成摘要。
- 官方账号：管理多个 ChatGPT 账号，查看套餐到期、可用额度和重置次数；支持自定义网关、官方直连授权和并发限制。
- 请求与用量：按会话、请求 ID 或协议查询请求，查看上传正文大小、重试、成功率、输出速度和 Token 用量。
- 会话管理：用标签切换会话，支持导入、批量导出侧栏已加载的本机会话、删除指定轮次和恢复备份。
- 扩展管理：批量启停 MCP 和 Skill、查看依赖、使用配置模板，并管理可信 Codey 插件及其日志。
- 插件线路：支持手动填写或按配置轮换密钥、绑定已保存账号，以及在官方请求前通过另一个账号取得请求状态；停用时仅保留已填写密钥的普通线路。
- 任务数量：通过授权接口查询正在运行和失败的任务数量。
- 页面增强：支持恢复阅读位置、查看会话统计和离线恢复精选插件。
- ChatGPT 窗口：沿用客户端当前登录打开独立的官方 ChatGPT 页面，访问与手机同步的云端聊天。
- 桌面操作：通过可选的 Codey Computer Use 插件读取应用状态并执行点击、输入和滚动。
- 提示词优化：一键优化输入内容，结果可继续编辑。
- 防御性编程控制：可选为新会话、压缩后的会话和子代理加入防护尺度规则，减少不必要的兼容层、兜底代码和重复检查，已有会话在下次压缩后生效。
- 模型分工：子代理可并行修改不同文件，角色启停、模型和思考深度可实时调整。
- 代码工具：FastCtx 用于文件读写与搜索，Olem 用于符号检索、影响分析和受保护的编辑，两者可独立启用。
- 任务通知：通过飞书、企业微信、Telegram、ntfy 或微信 ClawBot 接收完成、失败和等待介入通知。
- 诊断与更新：检查代理、修复配置、预览本地存储占用，支持网络恢复后续接任务、Windows 崩溃恢复、客户端精简及更新检查。
- 发布管理：系统设置可查看设备号，独立控制台支持指定版本打包、AI 更新日志、正式版与实验版发布、定向推送及历史正式版回滚。

## 使用与注意事项

打开 Codey 会自动识别并启动 Codex，系统设置可查看检测到的安装目录；点击左侧图标栏底部的 Codey 按钮进入控制台，多数模型和插件设置保存后可直接生效，需重启时以界面提示为准。

- 仅支持可明确识别的 Codex 桌面客户端；启动可能重启所选客户端，请先结束正在运行的任务，多版本共存时需明确选择。
- 官方线路需添加官方账号；默认账号决定客户端登录身份，关闭推理线路不退出登录，恢复历史会话时优先匹配可用的原账号。
- 启用本地路由后可设置模型上下文预算，但不能扩大服务商容量；网络恢复续接需保持客户端页面打开，可随时停止等待；跨线路兼容性取决于服务商和 Codex 版本，无法完整恢复可读历史时仍需源账号完成交接，历史来源不明时需先回原线路。
- 安装包及原生插件仅使用可信来源；原生插件拥有与 Codey 相同的系统权限，Codey 不修改客户端安全开关，集成失败时会在确认清理后尝试原生启动。
- Olem 和自动验证默认关闭；验证会执行项目命令，Windows 下无法完全隔离写入，仅在信任项目时开启。
- 桌面工具支持 macOS 14 及以上和 Windows，需在 Codey 插件市场设置中手动准备，再到 Codex 安装启用；macOS 需授予辅助功能和屏幕录制权限，升级后可能需要重新授权。
- 不检查仅关闭自动检查，仍可手动检查稳定版；实验版可能存在功能或数据兼容问题，启用前请备份重要数据。

## 第三方声明

受支持的平台随附独立的 [Olem](https://github.com/SuperGness/olem)，遵循 AGPL-3.0-only 许可。

    This product includes FastCtx
    (https://github.com/yc-duan/fastctx), Copyright (c) 2026 yc-duan,
    used under the Apache License 2.0.

    FastCtx is redistributed and/or modified here by the maintainer of
    this distribution. Any such change is that maintainer's own work
    and their sole responsibility. It is not endorsed by, not
    supported by, and not attributable to the author of FastCtx, who
    accepts no liability of any kind arising from this distribution or
    from anything built on top of it.

## 联系方式

Codey 由 [SuperGness](https://github.com/SuperGness) 创建和维护。集成、再分发、合作或其他事宜，欢迎联系：kimzane9991@gmail.com。

## 致谢

感谢 [linuxdo](https://linux.do/) 社区的讨论、分享与反馈。
