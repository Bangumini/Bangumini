# Bangumini
键盘优先的轻量追番管理软件。

[README_en](docs/README_en.md)

## 功能

**收藏管理** — 按分类浏览你的全部收藏。正在追的条目会按当天的播放日历智能排序。

**每日放送** — 按星期查看当季番剧的播出时间表，一目了然今天有什么更新。

**条目搜索** — 搜索 Bangumi 条目库，支持中文名、日文名、拼音首字母模糊搜索。

**条目详情** — 查看动画的简介、制作人员、角色与声优、评分排名。直接在详情页用左右方向键调整观看进度，Enter 一键提交。

**新番预告** — 浏览下一季的新番列表，按星期分组，标注播出时间。已匹配到 Bangumi 对应条目的可直接跳转。

**全局快捷键** — 默认 `Ctrl+Shift+B` 呼出/隐藏窗口。快捷键可在设置中自定义。

**个人偏置同步** — 设置 → 同步（默认关闭），通过 WebDAV 或 S3 / R2 同步自己的日期偏置，与手机端互通；支持离线编辑和冲突选择，凭证存 Windows 系统凭证库。详见[配置与协议](docs/offset-sync-protocol.md)。


## 键盘操作

整个应用设计为无需鼠标即可完成所有操作：

| 按键 | 功能 |
|------|------|
| `Tab` | 切换左侧边栏 |
| `↑` `↓` | 在列表中移动焦点 |
| `←` `→` | 翻页 / 切换星期 / 调整观看进度 |
| `Enter` | 打开条目 / 确认操作 |
| `Esc` / `Backspace` | 返回上一页 |
| `Ctrl+K` | 条目详情页打开收藏状态菜单 |
| `Ctrl+Enter` | 复制当前条目名称到剪贴板 |
| `Ctrl+O` | 在浏览器中打开当前条目 |
| `Ctrl+R` | 增量同步在看列表（收藏、进度、日历与播出时间） |

## 截图

![screenshot](docs/image.png)

## 安装与升级

Bangumini 2.0 是基于 Rust / GPUI 的 Windows x64 原生应用，无需 WebView2。请从 [GitHub Releases](https://github.com/Bangumini/Bangumini/releases) 下载 NSIS 安装器或便携 ZIP。

从 1.x 升级前，请退出旧版并备份 `%APPDATA%/com.bangumini.app` 和 `%LOCALAPPDATA%/com.bangumini.app`。原生版直接使用原来的 SQLite 数据库，并在首次启动时尝试导入旧设置和凭证。没有可用凭证时，按登录页提示重新登录即可。

- **旧 MSI 版**：在 Windows「已安装的应用」中卸载旧版，卸载时保留用户数据，然后安装原生版。新版安装器不会自动卸载或覆盖仍登记在册的 MSI 安装。
- **旧 NSIS 版**：退出旧版，手动运行新安装器并确认安装目录与旧版一致。首次切换到 2.0 时，不依赖旧版应用内自动更新。
- **便携版**：退出旧版，用新 ZIP 中的 `Bangumini.exe` 和 `Bangumini.portable` 替换原目录中的对应文件。便携标记不会改变用户数据路径。

## 开发

需要 Windows x64、[rustup](https://rustup.rs/) 和 [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/)（「使用 C++ 的桌面开发」及 Windows SDK）。从仓库根目录运行 Cargo，使用 `rust-toolchain.toml` 固定的工具链。不需要 Node.js、npm 或 Tauri CLI。

```sh
cargo run --locked -p bangumini-app
cargo test --locked --workspace -j 1
cargo build --locked --release -j 1 -p bangumini-app
```

Release 程序位于 `target/release/Bangumini.exe`。安装 PowerShell 7 和 NSIS（确保 `makensis` 在 PATH 中）后，从仓库根目录打包：

```powershell
pwsh -NoProfile -File ./packaging/package-release.ps1 -TargetDir ./target
```

本地打包不需要发布密钥，也不会创建 Release。正式更新包必须使用现有更新密钥签名并通过验签；发布标签必须与 Cargo 工作区版本一致。
