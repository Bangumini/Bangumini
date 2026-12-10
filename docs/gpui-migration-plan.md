# Bangumini GPUI-Kit + GPUI 全面重构与迁移架构方案

**文档状态**: Wave 1 架构与可执行迁移方案  
**适用平台**: Windows (x86_64, `x86_64-pc-windows-msvc`)  
**目标技术栈**: `gpui-kit 0.13.0` (`gpui-component 0.13.0` + `gpui-base 0.13.0` + `gpui-pre 0.3.16`) + 纯 Rust 核心与平台层  
**前置验证依据**: Wave 1 合约审计（`@data-auditor`）与 Windows 可行性 PoC（`@poc-shell`，`gpui-poc/`）

---

## 1. 背景、目标与 PoC 可行性结论

当前 Bangumini 基于 Tauri 2 + React 19 + TypeScript + Vite 8 + TailwindCSS 4（`src/` 约 11.8k 行、`shared/` 约 3.1k 行、`src-tauri/src/` 约 2.2k 行、`scripts/` 共 27 个测试脚本），核心痛点在于 WebView2 进程内存与冷启动开销以及前后端双状态桥接成本。本方案将全部业务逻辑、存储、网络、同步与 UI 迁移至纯 Rust + `longbridge/gpui-kit`（D3D11 + Win32 原生窗口），彻底移除 WebView2、Node/Vite 构建链与 Tauri 运行时。

### 1.1 Wave 1 Windows PoC 实测结论（已验证基线）

`@poc-shell` 在真实 Windows 环境完成了 `gpui-poc/` 验证（`cargo check`、`cargo test` 2/2 通过、`cargo build` 0 警告、`gpui-poc.exe --smoke-exit` 退出码 0）：

1. **工具链强制要求（关键发现）**:
   - 本机默认 `rustc 1.97.0` **无法编译** `gpui-kit 0.13.0`（`gpui-pre-macros 0.3.16` `derive_inspector_reflection.rs:169` 使用了 `str::trim_prefix`，触发 `E0658: trim_prefix_suffix`；且高并发下 `1.97.0` 可能在 `windows-sys` / `find-msvc-tools` 出现 `0xc0000409`）。
   - 安装并锁定 **`rustc 1.100.1-x86_64-pc-windows-msvc`**（通过工作区局部 `rust-toolchain.toml`）后，全量 D3D11 + Win32 编译 0 警告通过。
2. **锁定的核心 UI / 壳层 Crate 版本**:
   - `gpui-kit = "0.13.0"`（传递 `gpui-component 0.13.0`、`gpui-base 0.13.0`、`gpui-kit-assets 0.13.0`、`gpui-pre 0.3.16`、`gpui-pre-windows 0.3.16`、`gpui-pre-d3d11 0.3.16`、`gpui-pre-macros 0.3.16`）
   - `tray-icon = "0.28.0"`（`muda 0.22.2`）
   - `global-hotkey = "0.11.0"`
   - `raw-window-handle = "0.6.2"`、`async-channel = "2.5.0"`、`windows = "0.62"`
3. **Windows 壳层实测行为**:
   - **Acrylic / 无边框**: `WindowOptions { titlebar: None, is_resizable: false, is_minimizable: false, window_background: WindowBackgroundAppearance::Blurred }` 直接调用 `SetWindowCompositionAttribute(..., ACCENT_ENABLE_ACRYLICBLURBEHIND=4)` 并通过 `WM_NCCALCSIZE` 去标题栏；运行时可通过 `window.set_background_appearance(...)` 切换。
   - **任务栏隐藏与 WndProc 子类化**: `WindowKind::Normal` 默认带 `WS_EX_APPWINDOW`，必须通过 `HasWindowHandle::window_handle` 取 `HWND`，清除 `WS_EX_APPWINDOW` 并设置 `WS_EX_TOOLWINDOW` + `SWP_FRAMECHANGED`（PoC 实测 `toolwindow=true appwindow=false client=1440x960` @ 150% DPI）。`GWLP_WNDPROC` 拦截 `WM_SYSCOMMAND` + `SC_KEYMENU`（`wparam.0 & 0xFFF0 == SC_KEYMENU`）禁用 `Alt+Space` 系统菜单，与 GPUI WndProc 兼容。
   - **前台聚焦与失焦隐藏**: `SetWindowPos(HWND_TOPMOST -> 10ms -> HWND_NOTOPMOST)` + `SetForegroundWindow` + `window.activate_window()` + 400ms `show_guard` 与 `cx.observe_window_activation`（失焦自动隐藏）及 `window.on_window_should_close`（阻止关闭改为隐藏）配合正常。
   - **托盘与全局快捷键**: `WindowsPlatform::run` 在主线程运行标准 Win32 消息循环，`tray-icon` 和 `global-hotkey` 可直接运行在主线程并通过 `async_channel` 唤醒 `cx.spawn`。**已知注意点**: 若把 `TrayIcon` 留在 GPUI `App` global 中直到 `cx.quit()` 后才 drop，stderr 会输出 `Error removing system tray icon`；**生产代码必须在 `cx.on_app_quit` 中显式移除/drop `TrayIcon`**。
   - **IME 与列表**: `gpui-pre-windows` 已接入 `WM_IME_STARTCOMPOSITION`/`WM_IME_COMPOSITION` 到 `gpui_component::input::InputState`，中/日文输入法可用；`gpui_component::list::List` 和 `gpui_base::v_virtual_list` 均可用，根容器 `.capture_key_down` 可在不夺取输入框焦点的情况下处理 `Up`/`Down`/`Escape`。
   - **编译命名空间陷阱**: 禁止在测试模块或业务文件中写 `use gpui_kit::*;`，否则 `gpui_kit::test` 会遮蔽标准 `#[test]` 宏；**所有 crate 必须使用显式符号导入**。

---

## 2. 目标 Cargo Workspace 架构与并行迁移共存策略

### 2.1 Coexistence Strategy（Wave 2–4 共存期）

在 Wave 2–4 迁移与验证完成前，**绝不破坏现有 Tauri 应用的构建与 `npm test` 回归基线**：

- **物理隔离目录**: 新 Rust Workspace 建在仓库顶层 `native/` 目录下（`native/Cargo.toml`、`native/rust-toolchain.toml`、`native/crates/...`）。
  - `native/rust-toolchain.toml` 将 `channel = "1.100.1"` 仅作用域限定在 `native/` 内部，不影响仓库根目录或 `src-tauri/` 使用系统默认 Rust 工具链构建。
  - `src/`、`shared/`、`src-tauri/`、`package.json`、`scripts/` 在 Wave 2–4 保持完全只读或可正常执行 `npm test` / `npm run tauri build`。
  - `.gitignore` 追加 `/native/target/`。
- **共享数据目录与向后兼容（同一台机器可切换验证）**:
  - SQLite 数据库保持使用 `%APPDATA%\com.bangumini.app\bangumini.db`，且在 SQLite 层仅执行向后兼容的列检查（`PRAGMA table_info` + `accessed_at`），不破坏 Tauri `tauri-plugin-sql` 的既有表结构。
  - Windows Credential Manager 沿用 `Bangumini.PersonalOffsetSync.v1` 目标名、`"Local"` persistence 与分块格式（`bangumini_offset_sync.<sha256_hex_64(username)>.head` 及 `.0..63`），实现新旧版本与手机端双向互通。
  - 诊断日志目录沿用 `%LOCALAPPDATA%\com.bangumini.app\logs\`，封面图片缓存目录沿用 `%LOCALAPPDATA%\com.bangumini.app\covers\`。
  - WebView2 `EBWebView\` 目录在迁移阶段**只读快照读取，不删除、不修改**，确保回退旧 Tauri 版本时用户配置无损。
- **Wave 5 Cutover（切换与清理）**:
  1. 当 `native/` 全部测试与人工冒烟验收通过后，更新 `.github/workflows/release.yml`：移除 Node/WebView/Tauri 依赖步骤，直接以 `native/` 构建 `Bangumini.exe`，使用 WiX / NSIS 脚本生成 `.msi` / `-setup.exe`（沿用原 `INSTALLDIR` / `/D=` 参数与 `minisign` 签名流程输出 `latest.json`）及 `Bangumini_${version}_portable.zip`（含 `Bangumini.portable` 标记文件）。
  2. 将 `native/` 提升到仓库根目录（或保留 workspace 结构并清理 `src/`、`shared/`、`src-tauri/`、`package.json`、`scripts/`、`vite.config.ts`、`tsconfig*.json`、`eslint.config.js`）。
  3. 同步更新根 `AGENTS.md` 与 `README.md` / `docs/` 中的构建与测试命令。

### 2.2 目标 Cargo Workspace 目录布局

```text
native/
├── rust-toolchain.toml               # channel = "1.100.1" (Windows x86_64 MSVC)
├── Cargo.toml                        # [workspace] resolver = "2", edition = "2024"
└── crates/
    ├── bangumini-core/               # 纯业务领域、数据模型、缓存、网络客户端、同步协议、迁移解析（零 UI 依赖）
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs
    │       ├── models/               # Subject, UserCollection, Episode, CalendarItem, Related*, OffsetSync* 等强类型与 serde 模型
    │       ├── config/               # NativeConfig 模型、读写、WebView2 LevelDB localStorage 迁移器
    │       ├── auth/                 # Token 状态机、refresh_token 单飞续期、authSessionRevision、AuthDiagnostics 事件目录
    │       ├── api/                  # Bangumi REST 客户端 + AniList GraphQL 客户端（重试/超时/401 钩子）
    │       ├── cache/                # rusqlite 连接池与 Schema、两级 airing-cache、episodes-cache、collection-cache、TTL 清理
    │       ├── queue/                # collection_task_queue 持久化、离线同步 worker、乐观状态投影
    │       ├── domain/               # sort_collections、airing_schedule、airing_targets、airing_offset、cross_season、pinyin_keywords、subject_title_copy
    │       ├── offset_sync/          # 纯 3-way merge、文档校验、WebDAV / S3-R2 SigV4 CAS 适配器、SyncManager 状态机
    │       └── updater/              # GitHub latest.json 拉取、semver 比较、minisign 验签、便携版/安装版判别与下载
    ├── bangumini-platform/           # Windows OS 集成层（无 GPUI UI 视图逻辑，面向 trait / channel 暴露服务）
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs
    │       ├── paths.rs              # %APPDATA%\com.bangumini.app / %LOCALAPPDATA%\com.bangumini.app / logs / covers / EBWebView 路径解析
    │       ├── keyring_store.rs      # Windows Credential Manager (Bangumini.PersonalOffsetSync.v1 + Bangumini.Auth.v1)
    │       ├── win32_window.rs       # WS_EX_TOOLWINDOW、GWLP_WNDPROC(Alt+Space)、SetWindowPos 前台唤醒、400ms show_guard、置顶切换
    │       ├── tray.rs               # tray-icon 0.28 + muda 菜单（Show/Hide、Global Shortcut 勾选、Quit）+ 安全 drop
    │       ├── hotkey.rs             # global-hotkey 0.11 注册、全屏抑制 (GetMonitorInfoW ±1px)、GetAsyncKeyState 5ms 释放等待
    │       ├── hotkey_recorder.rs    # WH_KEYBOARD_LL 低级钩子线程 + GENERATION 世代保护 + 异步事件输出
    │       ├── oauth_server.rs       # 127.0.0.1:19840 + [::1]:19840 双栈本地回调服务器 + 浏览器拉起
    │       ├── autostart.rs          # winreg HKCU\...\Run (--autostart) 读写与路径刷新
    │       ├── distribution.rs       # installer vs portable 检测（Bangumini.portable / Uninstall 注册表 / 常见安装目录）
    │       ├── clipboard.rs          # Windows 剪贴板读写（替代 navigator.clipboard）
    │       └── toast.rs              # 原生无焦点 (WS_EX_NOACTIVATE) 悬浮提示弹窗 + FocusHold 延迟隐藏保护
    ├── bangumini-ui/                 # GPUI-Kit UI 层（主题、快捷键分发、组件、7 个页面、全局浮层）
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs
    │       ├── theme.rs              # Raycast 暗色设计 Token + gpui_component::Theme 映射
    │       ├── keymap.rs             # 优先级捕获/冒泡快捷键调度引擎（复刻 1000/30/20/10 语义）
    │       ├── app_state.rs          # 全局状态协调（Auth、SyncQueue、OffsetSyncBootstrap、UpdateCheck、ImageCache）
    │       ├── image_cache.rs        # 封面后台下载 + image crate 解码 + RenderImage 内存缓存
    │       ├── components/           # Layout(侧栏/顶栏/FilterPalette/底栏)、SubjectRow、CachedImage、CustomSelect、ShortcutRecorder、SyncQueueDock、UpdatePrompt、WindowPinToggle、ProxyModal、AiringOffsetControl、AiringOffsetSyncSettings
    │       └── pages/                # LoginPage、CollectionsPage、CalendarPage、NextSeasonPage、SearchPage、SubjectDetailPage、SettingsPage
    └── bangumini-app/                # 薄二进制入口：组装 core + platform + ui，运行 GPUI Application 与 QuitMode::Explicit 循环
        ├── Cargo.toml
        ├── build.rs                  # Windows manifest / icon (.ico) 资源嵌入
        └── src/
            └── main.rs               # --autostart / --smoke-exit CLI、启动顺序、信号桥接、cx.on_app_quit 清理
```

**分层依赖规则（强制约束）**：
- `bangumini-core` **不依赖** `gpui` / `gpui-kit` / `windows` UI API；仅通过 trait（`CredentialStore`、`SecretStorage`、`AuthDiagnosticsSink`、`AppNotifier`）与 `bangumini-platform` 解耦，保证纯逻辑可在 headless `cargo test` 中毫秒级运行。
- `bangumini-platform` **不依赖** `bangumini-ui`；仅向 `bangumini-app` 与 `bangumini-ui` 暴露稳定的 `ShellHandle`、`Win32WindowExt` 和命令通道。
- `bangumini-ui` **不直接调用** `windows` Win32 底层钩子或 `rusqlite` SQL 语句；所有持久化与系统调用通过 `bangumini-core` / `bangumini-platform` 服务句柄执行。

---

## 3. TS / Tauri 能力到纯 Rust Crate 完整替换方案

| 原 TS / Tauri 能力 | 原文件参考 | 目标 Rust Crate 与实现方案 | 关键行为与兼容性约束 |
|---|---|---|---|
| **Bangumi / AniList HTTP + 代理** | `shared/api/client.ts`, `shared/api/anilist.ts`, `src/api/tauri-fetch.ts`, `src-tauri/src/lib.rs` | `reqwest 0.12` (`json`, `rustls-tls`, `socks`) + `tokio` | Bangumi 15s 超时、最多 3 次指数退避(`1s * 2^i`)、401 触发单飞 refresh 后重试 1 次；AniList `getAiringAt` 8s 超时 3 次重试(`429`/`>=500`/GraphQL error, `Retry-After` 或 `750ms * 2^i`)、`getNextSeason` 10s 分页(`perPage=50`)。保留 `ProxyHolder`（自定义 HTTP/HTTPS/SOCKS5 代理，禁用时回退 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`）与 `User-Agent: Bangumini/<version>`。 |
| **OAuth 本地回调与续期** | `src-tauri/src/lib.rs` (`start_oauth`, `wait_oauth_callback`), `src/api/oauth.ts` | `tokio::net::TcpListener` + `open` + `url` + `reqwest` | 双栈绑定 `127.0.0.1:19840` 与 `[::1]:19840`（`tokio::select!`），120s 总超时；忽略 `/favicon.ico` 等无 `code` 连接（回 404 后继续 accept）；校验 `state` 后返回中文成功/失败 HTML；用 `CLIENT_ID`/`CLIENT_SECRET` 换取 token；`get_access_token` 检查过期(`expires_at` 兼容秒/毫秒)并单飞刷新；`auth_session_revision` 防止旧响应覆盖新登录；仅 `missing-refresh-token` / `invalid-grant` (`401`/`403`) 清空会话。 |
| **SQLite 缓存** | `shared/storage/sqlite-cache.ts`, `tauri-plugin-sql` | `rusqlite 0.32` (`bundled` 特性) + 专用写线程 / `spawn_blocking` | 连接 `%APPDATA%\com.bangumini.app\bangumini.db`（WAL 模式 + `busy_timeout=5000`）。**100% 沿用既有 6 张表**（`subjects`、`subject_collections`、`subject_cache_entries`、`cache_entries`、`image_cache`、`collection_task_queue` 及索引）与 `PRAGMA table_info` `accessed_at` 迁移；保留 100 天 TTL 清理与 `subjects` merge 保护（不以空封面/占位图覆盖有效封面，保留已有 `rating`/`rank`/`air_weekday`）。 |
| **离线收藏任务队列** | `src/api/collection-tasks.ts` | `bangumini-core::queue` (`rusqlite` + `tokio` worker + `async-channel`) | 启动时将 `status='running'` 恢复为 `'pending'` (`run_after=now`)；`id` 格式 `${kind}:${username}:${subjectId}`（若同 ID 正处于 `running` 则追加 `:${now_ms}`）；退避 `min(30m, 30s * 2^attempt_count)`；完成时 `DELETE` 行；UI 状态树实时合成乐观投影（`get_optimistic_collection_patch_for_subject`），SQLite 仅保存服务端确认值。 |
| **个人偏置 S3 / WebDAV CAS 同步** | `shared/airing-offset-sync.ts`, `src/api/offset-sync-storage.ts`, `src/api/airing-offset-sync-manager.ts`, `src-tauri/src/offset_sync.rs` | `bangumini-core::offset_sync` + `reqwest` + `aws-sigv4` + `aws-credential-types` + `hmac` + `sha2` + `urlencoding` | **不引入臃肿的 `aws-sdk-s3`**：使用 `aws-sigv4` 对 `reqwest` 请求做 S3 SigV4 签名（默认 `forcePathStyle`、不附带冗余 CRC32 checksum，兼容 Cloudflare R2 `region="auto"`）；WebDAV 直接通过 `reqwest` 发 `GET` / 逐级 `MKCOL`（忽略 `405`）/ `PUT`（Basic Auth）。统一复用 `OffsetSyncHttpGuard`：仅 HTTPS、无 userinfo/fragment、禁用自动重定向、30s 覆盖响应体的总超时、流式 2 MiB 上限、显式 `CancellationToken`。严格强 ETag 正则 `^"[\x21\x23-\x7e\x80-\xff]+"$`（拒绝弱 `W/` 或缺失 ETag），`If-Match` / `If-None-Match: *`，`409`/`412` 重读合并最多 4 次。 |
| **拼音检索** | `shared/pinyin-keywords.ts` (`pinyin-pro`) | `pinyin 0.10` (`ToPinyin`) | 对 `name_cn` 与 `name` 生成全拼（去声调）、首字母串、单字拼音切片集合；构建搜索索引供 `CollectionsPage` / `CalendarPage` / `NextSeasonPage` 毫秒级本地过滤。 |
| **Windows Credential Manager** | `src-tauri/src/offset_sync.rs` (`keyring-core = "=1.0.1"`, `windows-native-keyring-store = "=1.1.0"`) | 原样保留 `keyring-core = "=1.0.1"` + `windows-native-keyring-store = { version = "=1.1.0", default-features = false }` | **偏置同步配置**：沿用 `service = "Bangumini.PersonalOffsetSync.v1"`、`persistence = "Local"`、`sha256(account)` 64 hex 命名、384 Unicode 字符（<= 1536B < 2000B 限制）分块、最后切换 `.head` 清单、`CREDENTIAL_LOCK` + `spawn_blocking` 串行化。**Bangumi OAuth 凭证**：新增 `service = "Bangumini.Auth.v1"`、`persistence = "Local"` 保存 `token`/`refresh_token`/`expires_at`/`username`（不再明文存盘）。 |
| **系统托盘** | `src-tauri/src/lib.rs` (`TrayIconBuilder`) | `tray-icon = "0.28.0"` + `muda = "0.22"` + `image` (加载 `icons/32x32.png`) | 运行在 GPUI 主线程 Win32 消息循环中；菜单包含 `Show/Hide`、`Global Shortcut` (`CheckMenuItem`，进程内态、重启恢复 `true`)、`Quit`；左键单击释放切换窗口显隐。**必须在 `cx.on_app_quit` 中显式 drop `TrayIcon`** 以避免销毁日志报错。 |
| **全局快捷键与全屏抑制** | `src-tauri/src/lib.rs`, `tauri-plugin-global-shortcut` | `global-hotkey = "0.11.0"` + `windows` (`GetForegroundWindow`, `GetMonitorInfoW`, `GetAsyncKeyState`) | 仅在 `HotKeyState::Released` 触发；解析 `CmdOrCtrl+Shift+B` 等字符串；检测 `FULLSCREEN_SUPPRESS_ENABLED` 且前台窗口矩形与显示器 `rcMonitor` 四边误差 `<= ±1px` 时静默忽略；5ms 轮询 `GetAsyncKeyState` 等待所有修饰键松开后再调用 `toggle_window`。 |
| **低级快捷键录制器** | `src-tauri/src/hotkey_recorder.rs` | `windows` (`WH_KEYBOARD_LL`, `SetWindowsHookExW`, `GetMessageW`) + `async_channel` | 直接迁移 `hotkey_recorder.rs` 逻辑（`GENERATION` 世代号 + `PeekMessageW` 创建队列 + 吞掉 `Win`/`Alt+Space` 直到所有修饰键释放）；将 `app.emit` 替换为 `async_channel::Sender<HotkeyRecordEvent>` 推送给 GPUI 设置页。 |
| **开机自启动** | `tauri-plugin-autostart` | `winreg = "0.55"` (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `"Bangumini"`) | 写入 `"\"<current_exe>\" --autostart"`；启动时若已启用则刷新路径（与旧 `lib.rs` 行为一致）；带 `--autostart` 启动时保持窗口隐藏。 |
| **版本更新与分发类型检测** | `src/api/update-check.ts`, `tauri-plugin-updater`, `lib.rs` (`detect_distribution_kind`) | `reqwest` + `minisign-verify` + `semver` + `winreg` | 请求 `https://github.com/Bangumini/Bangumini/releases/latest/download/latest.json`（带 `Cache-Control: no-cache, no-store, max-age=0`、`Pragma: no-cache`）；使用原 `tauri.conf.json` 公钥进行 `minisign` 签名验证；沿用 `detect_distribution_kind()`（`Bangumini.portable` / `Uninstall` 注册表 / 安装路径）区分 `installer` 与 `portable`；便携版点击打开 zip 下载 URL，安装版下载 `-setup.exe` 并验签后以 `/D=<dir>`（或 MSI `INSTALLDIR=<dir>`）启动并退出；30 分钟节流与跳过版本逻辑迁移至 `bangumini-core`。 |
| **封面图片缓存与渲染** | `src/components/CachedImage.tsx`, `src-tauri/src/lib.rs` (`cache_image`, `delete_cached_files`) | `reqwest` + `tokio::fs` + `image` crate + `gpui::RenderImage` | 校验 HTTP(S) 与占位图过滤正则，使用代理客户端 (`Bangumini/1.0` UA, 20 MiB 上限) 落盘至 `%LOCALAPPDATA%\com.bangumini.app\covers\{hash_url:016x}.{ext}` 并后台写入 `image_cache` 表；UI 层异步解码为 `Arc<RenderImage>` 并缓存于内存 `HashMap<String, Arc<RenderImage>>`（加载失败不闪烁破图，保留深色占位框）。 |
| **Raycast 暗色 Token 与 UI** | `src/index.css`, `src/components/*`, `src/pages/*` | `gpui-kit 0.13.0` (`gpui_component` + `gpui_base` + `gpui_pre`) | 960×640 无边框居中不可调窗口、`WindowBackgroundAppearance::Blurred`（`#1c1c1e` @ 86% alpha）、`WS_EX_TOOLWINDOW`、Raycast token 映射（`#0e0e10` / `#1c1c1e` / `#232325` / `#2a2a2d` / `#ededef` / `#a1a1aa` / `#6b6b73` / `#8b7cf6` / `#f5c518` / `#4ade80` / `#f87171`）；`InputState` 支持中文/日文 IME；`v_virtual_list` / `List` 虚拟列表；原生无焦点 `WS_EX_NOACTIVATE` Toast 弹窗（`y=70%`, 宽 `160..520`, 高 `50`, 持续 `800..5000ms`）+ `FocusHold` 保护。 |
| **认证与结构化诊断日志** | `CONTEXT.md`, `src/api/auth-diagnostics.ts`, `src-tauri/src/auth_diagnostics.rs`, `docs/adr/0001-local-structured-diagnostic-logging.md` | `bangumini-core::auth::diagnostics` (`serde_json` + `Mutex` 文件轮转) | 保留 `%LOCALAPPDATA%\com.bangumini.app\logs\auth.jsonl` + `auth.previous.jsonl`（512 KiB 轮转）及严格事件/字段白名单；**修复现有缺陷**：在 `event_spec` 白名单补齐 `lib.rs` 已发出的 `callback.stale_session_dropped` 和 `callback.skipped_connection`；同步预留 ADR-0001 `bangumini.log` 结构化事件目录扩展接口。 |

---

## 4. WebView2 `localStorage` → 原生配置迁移路径

### 4.1 数据源与存储位置（Windows 实机核验）

Tauri 2 在 Windows 上将数据分布在两处目录（本次已在开发机实测确认存在）：
- **WebView2 `localStorage`（待迁移）**: `%LOCALAPPDATA%\com.bangumini.app\EBWebView\Default\Local Storage\leveldb\`
  - Tauri 2 Windows 生产版使用 origin `http://tauri.localhost`（部分配置可能出现 `https://tauri.localhost`），开发版使用 `http://localhost:5173`。
- **SQLite 数据库（原位复用）**: `%APPDATA%\com.bangumini.app\bangumini.db`
- **WinCred 偏置同步凭证（原位复用）**: Windows Credential Manager 目标 `Bangumini.PersonalOffsetSync.v1`
- **原生迁移目标**:
  - 通用与非密配置: `%APPDATA%\com.bangumini.app\config.json`（原子写入：`config.json.tmp` → `rename`）
  - 个人偏置账户状态: `%APPDATA%\com.bangumini.app\airing_offsets.json`（含 `version: 1`、`legacyOwner`、`accounts`、`legacyBackup`）
  - Bangumi OAuth 凭证: Windows Credential Manager 目标 `Bangumini.Auth.v1`（`persistence = "Local"`）

### 4.2 Chromium LevelDB `Local Storage` 二进制解析规范

选用纯 Rust `rusty-leveldb`（无 C++ LevelDB 编译依赖）读取 LevelDB：
1. **锁与只读保护**: 若用户刚关闭或仍有旧版驻留，先将 `leveldb/` 内的 `CURRENT`、`MANIFEST-*`、`*.ldb`、`*.log` 复制到临时目录（跳过 `LOCK`），对临时快照执行只读打开，**永不直接修改或占用原 `EBWebView` 目录**。
2. **Chromium Key 编码解析**:
   - 按优先级扫描 origin 前缀（生产优先于开发）：`http://tauri.localhost` → `https://tauri.localhost` → `http://localhost:5173`。
   - 键格式为 `_<origin>\x00<type_byte><payload>`：
     - `<type_byte> == 0x01`: `<payload>` 为 UTF-8 字节；
     - `<type_byte> == 0x00`: `<payload>` 为 UTF-16LE 字节。
   - 值格式为 `<type_byte><payload>`：
     - `<type_byte> == 0x01`: UTF-8 字符串；
     - `<type_byte> == 0x00`: UTF-16LE 字符串（`u16::from_le_bytes` 解码）。

### 4.3 全量 `localStorage` 键迁移映射表

| 原 `localStorage` Key | 原格式与默认值 | 迁移目标位置与字段 | 转换与边界处理 |
|---|---|---|---|
| `bangumi_token` | string (Access Token) | WinCred `Bangumini.Auth.v1` (`access_token`) | Trim 非空后写入；若不存在则跳过。 |
| `bangumi_refresh_token` | string | WinCred `Bangumini.Auth.v1` (`refresh_token`) | 可选；存在则写入。 |
| `bangumi_expires_at` | stringified epoch (秒 `<1e12` 或毫秒) | WinCred `Bangumini.Auth.v1` (`expires_at_ms: Option<u64>`) | 解析 `u64`；若 `< 1_000_000_000_000` 则 `× 1000` 归一化为毫秒。 |
| `bangumi_username` | string | WinCred `Bangumini.Auth.v1` (`username`) + `config.json` 缓存标识 | 供启动直接恢复账号隔离状态而不必阻塞等待 `/v0/me`。 |
| `bangumini_proxy_config` | JSON `{ enabled, protocol, host, port: string\|number, username, password }` | `config.json` `proxy`（密码字段可选入 WinCred `Bangumini.Proxy.v1` 或保留等价结构；若保留 `config.json` 需明确与旧版对等，建议将 `password` 迁入 `Bangumini.Auth.v1` / `Bangumini.Proxy.v1` 并在无密码时留空） | `port` 兼容 `"8080"` 字符串与数字解析为 `u16`。 |
| `bangumini_shortcut` | string (默认 `"CmdOrCtrl+Shift+B"`) | `config.json` `shortcut.accelerator` | 归一化 `"CmdOrCtrl"` → Windows `"Ctrl"`（或沿用解析器兼容两写法）。 |
| `bangumini_fullscreen_suppress` | `"1" \| "0"` (默认 `true`) | `config.json` `shortcut.fullscreen_suppress: bool` | `"0"` → `false`，其他 → `true`。 |
| `bangumini_airing_offset_accounts_v1` | JSON `{ version: 1, legacyOwner, accounts }` | `airing_offsets.json`（与原 JSON schema 1:1 兼容） | 全量校验 `days ∈ [-365, 365]`、`revision` 非空 `<=128` 字符、`updatedAt >= 0`；非法则拒绝覆盖。 |
| `bangumini_airing_offsets` | JSON `{ [subjectId]: days }`（只读旧备份） | `airing_offsets.json` `legacy_backup` 只读字段 | **永不删改原备份 semantics**；仅当 `legacyOwner == null` 时按原规则导入首次登录账号。 |
| `bangumini_settings_sections_v1` | JSON `Record<SectionKey, boolean>` | `config.json` `ui.settings_sections` | 保留 `account`/`sync`/`shortcut`/`proxy`/`general`/`update` 折叠状态。 |
| `bangumini_cross_season_count` | `"true" \| "false"` (默认 `false`) | `config.json` `general.cross_season_count: bool` | `"true"` → `true`，否则 `false`。 |
| `bangumini_copy_subject_title_with_season` | `"false"` 禁用，其他 `true` | `config.json` `general.copy_title_with_season: bool` | `"false"` → `false`，其他 → `true`。 |
| `bangumini_sidebar_collapsed` | `"1" \| "0"` (默认 `false`) | `config.json` `ui.sidebar_collapsed: bool` | `"1"` → `true`，否则 `false`。 |
| `bangumini_auto_check_update` | `"0"` 禁用，其他 `true` | `config.json` `update.auto_check: bool` | `"0"` → `false`，其他 → `true`。 |
| `bangumini_last_update_check` | ms timestamp string | `config.json` `update.last_check_ms: Option<u64>` | 解析为有效正整数。 |
| `bangumini_skipped_update_version` | version string | `config.json` `update.skipped_version: Option<String>` | 非空字符串。 |
| `bangumini-http-*` / `bangumini-anilist-*` / `bangumini-next-season-*` | 已被 SQLite 取代的旧回退缓存 | **忽略/可选惰性导入后不再写入** | 仅当 `cache_entries` 为空时可视需要回退读取，不主动污染新配置。 |
| *(仅内存)* `sessionStorage`: `bangumini-collections-page-*` | `{ page, focusedIndex }` | 不持久化；GPUI 运行时 `CollectionsState` | 原为单会话状态，随进程生命周期重建。 |

### 4.4 迁移执行流程、幂等性与失败降级

1. **触发时机**: `bangumini-app` 启动时先检查 `config.json` 是否存在且包含 `"migrated_from_webview2": true`。
2. **无感迁移**: 若尚未迁移且 `%LOCALAPPDATA%\com.bangumini.app\EBWebView\Default\Local Storage\leveldb` 存在：
   - 快照复制并解析全部键值；
   - 按 `Bangumini.Auth.v1` → `airing_offsets.json` → `config.json` 顺序写入（仅当对应目标尚无用户新写入数据时覆盖）；
   - 在 `config.json` 标记 `migrated_from_webview2: true` 与 `migrated_at_ms`。
3. **非阻塞与降级**:
   - 若 LevelDB 不存在（全新安装），直接初始化默认 `config.json` 并标记 `migrated_from_webview2: true`。
   - 若因文件锁或损坏导致读取失败：记录一条脱敏诊断/警告日志（不记录 token 内容），**不标记**迁移完成（或允许在设置页提供「重新从旧版导入配置」按钮），正常进入 LoginPage / 主界面，不崩溃、不阻塞启动。
   - 迁移全程**不删除 `EBWebView` 目录**；可在后续大版本中再提供手动清理 WebView2 缓存的设置项。

---

## 5. 必须 1:1 保留的核心行为与 UI 交互契约

### 5.1 路由、布局与全局浮层

- **窗口规格**: `960×640` 逻辑像素、居中、不可调整大小、不可最大化、无系统边框、跳过任务栏（`WS_EX_TOOLWINDOW`）、Acrylic 毛玻璃（`WindowBackgroundAppearance::Blurred` + `#1c1c1e` @ 86% 透明度）、手动启动立即聚焦展示，`--autostart` 启动保持隐藏。
- **路由与壳层**:
  - 未登录: `LoginPage`（浏览器 OAuth 登录 + 手动粘贴 Access Token + 代理设置弹窗 + 免登录检查更新）。
  - 已登录主布局（`Layout`）: 左侧可折叠侧边栏（`196px` 展开 / `60px` 折叠，Logo + 5 个导航项 + 折叠按钮）、顶部拖拽区与筛选/搜索框 + 右侧请求指示器（`FetchIndicator`）、主内容区、底部细进度条（fetching shimmer）、底部快捷键提示栏（随当前页面动态变化）。
    - Tab 顺序与快捷键映射：`Ctrl+1` 收藏（`/collections`）、`Ctrl+2` 日历（`/calendar`）、`Ctrl+5` 下季度（`/next-season`）、`Ctrl+3` 搜索（`/search`）、`Ctrl+4` 设置（`/settings`）。
  - 已登录独立全屏页: `SubjectDetailPage`（`/subject/:id`，无侧边栏，含返回按钮、封面、标题、标签、制作人员/声优/角色、片头/片尾/原声/角色歌、简介与 `[简介原文]` 分段、剧集进度步进、`AiringOffsetControl`、收藏状态调色板、确认弹窗）。
  - **全局浮层**:
    - `WindowPinToggle`: 右上角固定置顶按钮（置顶时禁用失焦隐藏）。
    - `AiringOffsetSyncBootstrap`: 账号切换/恢复期间遮蔽内容并拦截全部键盘输入（优先级 1000），支持网络失败重试；已有缓存用户名时不等待 `/v0/me` 阻塞。
    - `CornerStack`（右下角）: `UpdatePrompt`（发现新版本提醒：去更新 / 跳过此版本 / 关闭）+ `SyncQueueDock`（同步队列胶囊与展开面板：失败/运行中/等待排序、重试/复制错误/忽略、详细错误悬浮 Tooltip）。

### 5.2 键盘快捷键优先级系统（复刻 `useKeyboardShortcuts.ts`）

GPUI 根视图使用显式优先级表驱动 `capture_key_down` 与 `on_key_down`（同优先级后注册胜出，更高优先级优先拦截）：

1. **Priority 1000 (Capture + Bubble)** — `AiringOffsetSyncBootstrap` 账号恢复遮罩激活时吞掉所有按键。
2. **Priority 30 (Bubble)** — `SyncQueueDock` 展开时：`Esc` 收起面板；`UpdatePrompt` 提示不受此拦截。
3. **Priority 20 (Bubble)** — `Layout` 全局导航与筛选调色板：
   - 调色板打开时：`ArrowUp` / `ArrowDown` 移动选项、`Enter` 应用并关闭、`Esc` 关闭并回焦输入框、拦截其余输入键。
   - 常规状态：`Esc`（若在文本输入框且非空 → 清空输入；否则隐藏主窗口）、`Tab`（折叠/展开侧栏，当非独立编辑控件拦截时）、`Ctrl+P`（打开当前页筛选调色板）、`Ctrl+ArrowUp/Down`（循环切换 5 个 Tab）、`Ctrl+1..5`（直达 Tab）、`Ctrl+K` 或非输入态 `/`（聚焦顶部搜索/筛选框）。
4. **Priority 10 (Bubble / Capture)**:
   - `CollectionsPage`: `Ctrl+R`（在看=3 手动全量刷新）、`Ctrl+O`（浏览器打开 `bgm.tv/subject/{id}`）、`Ctrl+Enter`（按季度剥离设置复制标题 + Toast + 隐藏窗口）、`ArrowLeft/Right`（`mod` 或搜索框为空时翻页）、`ArrowUp/Down`（循环移动选中行并滚动可见）、`Enter`（打开详情）。
   - `CalendarPage`: `Ctrl+Enter`、`Ctrl+O`、`ArrowLeft/Right`（未过滤时切换周一..周日 `1..7`）、`Home`（未过滤时跳回今日）、`ArrowUp/Down`、`Enter`。
   - `NextSeasonPage`: `Ctrl+Enter`、`Ctrl+O`（有 Bangumi ID 开 `bgm.tv`，否则开 `anilist.co`）、`ArrowLeft/Right`（未过滤时切换可用分页 `0..6 | tba | nontv`）、`ArrowUp/Down`、`Enter`（有匹配进详情，否则开 AniList）。
   - `SearchPage`: 输入框 `Enter` 若关键词变更则提交搜索并阻断列表打开；`Ctrl+Enter`、`Ctrl+O`、`ArrowLeft/Right` 翻页、`ArrowUp/Down`、`Enter`。
   - `SubjectDetailPage`（Capture 阶段，光标/焦点在 `AiringOffsetControl` 内部时跳过）：`Ctrl+O`、确认对话框 `Enter`/`Esc`、`Ctrl+K` 收藏调色板（`ArrowUp/Down`/`Enter`/`Esc`/`1..5`）、`Ctrl+Enter` 或无脏进度且调色板关闭时 `Enter`（复制标题 + Toast + 隐藏）、非输入态 `Backspace`/`Esc` 返回上页、`ArrowUp/Down` 滚动左栏、`ArrowLeft/Right` 调整 `targetEp`、`Enter`（`isDirty` 时提交进度）。

### 5.3 核心业务算法与协议契约

- **收藏页两阶段与 6 组排序 (`shared/sort-collections.ts` & `ADR-0001`)**:
  - 两级在播判断：`isAiring = airingMap.has(id) || airingTimeMap.has(id)`（含 `deriveManualAiringStates` 手动偏置修正覆盖）。
  - 6 个分组：`airing_not_caught`（未追上进度）、`finished_started`（完结·观看中）、`finished_unwatched`（完结·未观看）、`completed`（已看完）、`airing_caught`（已追上进度）、`pre_air`（即将开播）。
  - 保留 `getInterestWeight`（`0.75 * completion + 0.25 * min(watched/6, 1)`）、`airing_schedule` JST 06:00 跨日折算（`LATE_NIGHT_CUTOFF_MINUTES = 360`、`RECENT_AIRING_WINDOW_MS = 6h`）及 `cross_season` 跨季连续集数累加。
- **列表刷新闸门 (`auto-refresh.ts`, `collections-refresh.ts`, `stale-cache-refresh.ts`)**:
  - 启动及窗口从隐藏/失焦恢复可见时排队自动刷新；若已有刷新在跑或距离上次同范围刷新不足 30s（`AUTO_REFRESH_MIN_INTERVAL`）或离线任务队列非空则跳过；手动 `Ctrl+R` 触发强制窗口（`airingForceWindow` / `episodesForceWindow`）并发请求收藏、日历与 AniList/剧集排期，全部结束后原子提交并差异提示。
- **详情页两阶段加载 (`subject-detail-loader.ts`)**:
  - 阶段 1 立即从缓存展示 `subject`/`collection`/`episodes`/`persons`/`characters`/`relations`/`artistMap` 并叠加待同步任务乐观补丁；阶段 2 并发刷新超 24h（`DETAIL_CACHE_MAX_AGE`）条目与缺失 `summary` 的主题，若期间发生本地修改或新队列任务则保护本地 `collection` 不被迟到网络响应覆盖。
- **个人偏置同步 (`docs/offset-sync-protocol.md`)**:
  - `days ∈ [-365, 365]`，**`days = 0` 是永久 tombstone**；最多 10000 条记录、JSON UTF-8 <= 2 MiB；按 `days + revision`（绝不用 `updatedAt`）三路合并；冲突保留旧 `base`，冲突解决即使采用远端也必须生成新 `revision`。

---

## 6. 分阶段 Wave 2+ 模块拆解与严格文件所有权

为确保同 Wave 内并行 Worker **零文件写入冲突**，每个 Wave 在冻结接口后拆分独立 crate/模块目录；跨模块调用仅依赖前一 Wave 已定稿并验证通过的 trait 与类型。

### Wave 2：纯 Rust 核心领域、存储、迁移与协议层 (`bangumini-core`)

前置准备（Coordinator 或指定接口文件先行提交空壳骨架后开启并行）：创建 `native/rust-toolchain.toml`、`native/Cargo.toml` 及各 crate `Cargo.toml` 与公共 `lib.rs` 骨架。

| Worker | 严格文件所有权（只允许编辑以下路径） | 交付内容 | 依赖的冻结契约 |
|---|---|---|---|
| **core-domain** | `native/crates/bangumini-core/src/models/**`, `native/crates/bangumini-core/src/domain/**` | 全部 API/领域结构体、6 组排序 (`sort_collections`)、JST 排期计算 (`airing_schedule`)、在播目标筛选 (`airing_targets`)、跨季计数 (`cross_season`)、偏置纯函数 (`airing_offset`)、拼音关键字 (`pinyin_keywords`)、标题去季正则 (`subject_title_copy`) | 标准库 + `serde` + `chrono` + `pinyin` + `regex` |
| **core-storage** | `native/crates/bangumini-core/src/cache/**`, `native/crates/bangumini-core/src/config/**`, `native/crates/bangumini-core/src/queue/**` | `rusqlite` 连接管理与 6 表 Schema/PRAGMA 迁移、两级 airing/episodes/collection/detail 缓存仓储、100 天 TTL 清理、`collection_task_queue` 持久化与指数退避队列、NativeConfig 读写与 **WebView2 LevelDB 迁移器 (`rusty-leveldb`)** | `models::*` + `domain::*` |
| **core-net-auth** | `native/crates/bangumini-core/src/auth/**`, `native/crates/bangumini-core/src/api/**`, `native/crates/bangumini-core/src/updater/**` | `reqwest` 代理客户端构建器、Bangumi REST 客户端（15s/3次/401 单飞刷新）、AniList GraphQL 客户端（8s/10s + `Retry-After`）、Token 状态机 (`authSessionRevision`)、`auth_diagnostics` 白名单日志（补齐遗漏的 2 个事件）、GitHub `latest.json` + `minisign-verify` 更新检查器 | `models::*` + `CredentialStore` trait |
| **core-offset-sync** | `native/crates/bangumini-core/src/offset_sync/**` | 协议 v1 文档校验与三路合并 (`merge_offset_sync_records`)、账号偏置快照持久化 (`airing_offsets.json`)、分块 WinCred 配置存储适配器、WebDAV (`GET`/`MKCOL`/`PUT`) + S3 SigV4 (`aws-sigv4`) 强 ETag CAS 存储、与 UI 无关的 `SyncManager` 协调状态机 | `models::*` + `SecretStorage` trait + `reqwest` proxy builder |

- **Wave 2 验收门禁**: `cargo test -p bangumini-core` 全绿（含内存 SQLite、LevelDB 模拟快照迁移、Mock HTTP 401/412/重定向拒绝/2 MiB 截断/取消关闭、纯模型合并回归）。

### Wave 3：Windows 平台壳层与系统服务层 (`bangumini-platform`)

| Worker | 严格文件所有权 | 交付内容 | 依赖的冻结契约 |
|---|---|---|---|
| **plat-window-shell** | `native/crates/bangumini-platform/src/paths.rs`, `win32_window.rs`, `tray.rs`, `toast.rs`, `clipboard.rs`, `lib.rs` | 全路径解析、Win32 `WS_EX_TOOLWINDOW` + `GWLP_WNDPROC` (`Alt+Space`) + `SetWindowPos` 前台唤醒 + `show_guard` + 置顶切换、`tray-icon 0.28` 菜单与显式 quit 销毁、`WS_EX_NOACTIVATE` 原生提示窗与 `FocusHold`、剪贴板读写 | `windows 0.62`, `tray-icon 0.28`, `raw-window-handle 0.6` |
| **plat-input-os** | `native/crates/bangumini-platform/src/hotkey.rs`, `hotkey_recorder.rs`, `oauth_server.rs`, `autostart.rs`, `distribution.rs`, `keyring_store.rs` | `global-hotkey 0.11` + 全屏 `±1px` 抑制 + 修饰键松开轮询、`WH_KEYBOARD_LL` 录制器 + 世代保护、双栈 `19840` OAuth 回调服务、`winreg` 自启动、`installer`/`portable` 检测、`keyring-core 1.0.1` + `windows-native-keyring-store 1.1.0` (`Bangumini.PersonalOffsetSync.v1` + `Bangumini.Auth.v1`) | `bangumini-core` traits (`CredentialStore`, `SecretStorage`, `AuthDiagnosticsSink`) |

- **Wave 3 验收门禁**: `cargo test -p bangumini-platform`（含真实 WinCred 临时条目读写删测试、双栈 OAuth 本地回环 HTTP 回调测试、路径与分发检测测试）。

### Wave 4：GPUI 主题、壳层框架、快捷键系统与核心页面 (`bangumini-ui` Part A + `bangumini-app`)

| Worker | 严格文件所有权 | 交付内容 | 依赖的冻结契约 |
|---|---|---|---|
| **ui-shell-infra** | `native/crates/bangumini-ui/src/theme.rs`, `keymap.rs`, `app_state.rs`, `image_cache.rs`, `lib.rs`, `native/crates/bangumini-app/**` | Raycast 暗色主题映射、优先级快捷键分发引擎（1000/30/20/10 语义）、全局状态与后台 Worker 启动（OAuth 恢复、迁移触发、离线任务 Worker、自动刷新闸门、更新节流、图片缓存解码）、`bangumini-app` 主入口与 `--smoke-exit` | `bangumini-core`, `bangumini-platform` |
| **ui-components-core** | `native/crates/bangumini-ui/src/components/layout.rs`, `subject_row.rs`, `cached_image.rs`, `custom_select.rs`, `window_pin_toggle.rs`, `fetch_indicator.rs`, `sync_queue_dock.rs`, `update_prompt.rs`, `proxy_modal.rs`, `mod.rs` | 侧边栏（可折叠）+ 顶栏拖拽 + 搜索/筛选输入（IME 就绪）+ `FilterPalette` + 底部快捷键提示栏、`SubjectRow`、`CachedImage`、`SyncQueueDock`、`UpdatePrompt`、`WindowPinToggle`、`ProxySettingsModal` | `ui-shell-infra` 冻结的 `AppState` / `Keymap` / `Theme` 接口 |
| **ui-pages-primary** | `native/crates/bangumini-ui/src/pages/login.rs`, `collections.rs`, `calendar.rs`, `next_season.rs`, `search.rs`, `mod.rs` | 登录页（OAuth + 手动 Token + 代理 + 检查更新）、收藏页（5 分类、6 组折叠/展示、分页、拼音筛选、Ctrl+R 手动刷新、自动刷新响应）、放送日历页、新番预告页（AniList + Bangumi 匹配缓存）、搜索页（分页 + `Enter` 提交保护） | `ui-shell-infra`, `ui-components-core` |

### Wave 5：详情页、偏置同步 UI、设置页、安装包打包与切换清理

| Worker | 严格文件所有权 | 交付内容 | 依赖的冻结契约 |
|---|---|---|---|
| **ui-detail-settings** | `native/crates/bangumini-ui/src/pages/subject_detail.rs`, `settings.rs`, `native/crates/bangumini-ui/src/components/airing_offset_control.rs`, `airing_offset_sync_settings.rs`, `airing_offset_sync_bootstrap.rs`, `shortcut_recorder.rs` | 条目详情两阶段渲染、剧集步进与确认对话框、收藏状态调色板 (`Ctrl+K`)、`AiringOffsetControl`（屏蔽详情快捷键）、`AiringOffsetSyncBootstrap`（账号切换 1000 级屏障）、`SettingsPage`（6 个可折叠分区、自动更新下载与重启、便携版链接）、`ShortcutRecorder`（连接 `WH_KEYBOARD_LL`）、`AiringOffsetSyncSettings`（WebDAV/S3 表单与逐条冲突解决） | Wave 4 全部导出接口 |
| **cutover-packaging** | `.github/workflows/release.yml`, `native/packaging/**`, `AGENTS.md`, `README.md`, 根目录切换清理（仅在 Wave 5 验收通过后执行） | Windows WiX (`.msi`) / NSIS (`-setup.exe`) / `portable.zip` 打包脚本与 `minisign` 签名 `latest.json` 生成、更新 CI Workflow、验证迁移后旧 Tauri 源码清理或归档 | `bangumini-app` release 编译产物 |

*注*：Wave 4 若需进一步并行，`ui-shell-infra` 应先在 Wave 4 Day-0 提交 `theme.rs`、`keymap.rs`、`app_state.rs` 的公共签名，随后 `ui-components-core` 与 `ui-pages-primary` 即可零冲突并行开发；Wave 5 中 `cutover-packaging` 的清理动作必须在 `ui-detail-settings` 验收及 Wave 5 Verifier 签字通过后才合并。

---

## 7. 测试迁移与全量验证策略

### 7.1 现有 27 个 Node `.mjs` 测试与 Rust 测试迁移映射表

在 Wave 2–4 共存期间，继续保留 `npm test` 与 `npm run test:startup` 作为回归对照；每个 Rust 模块落地时必须同步实现对应纯 Rust 自动化测试，最终在 Wave 5 由 `cargo test --workspace` 全权接管：

| 原测试脚本 (`scripts/` / `src-tauri/`) | 原测试覆盖点 | 目标 Rust Crate 与测试形式 |
|---|---|---|
| `test-airing-schedule.mjs` | JST 06:00 跨日、已播集数、下一集/最近集、`6h` 窗口 | `bangumini-core` `domain::airing_schedule::tests`（纯单元测试，1:1 搬迁用例） |
| `test-airing-offset.mjs`, `test-airing-offset-settings.mjs`, `test-airing-offset-accounts.mjs` | 偏置边界 `[-365,365]`、日历/收藏投影、账号隔离、`legacyOwner` 迁移与备份保留 | `bangumini-core` `domain::airing_offset::tests` & `offset_sync::account_store::tests` |
| `test-airing-offset-sync-model.mjs` | 协议 v1 校验、2 MiB/10000 条限制、0 tombstone、三路合并冲突与基线 | `bangumini-core` `offset_sync::protocol::tests`（1:1 移植全部边界用例） |
| `test-offset-sync-config-store.mjs` | WinCred 分块 (`<=384` char)、先写块后切 `.head`、损坏回退 | `bangumini-core` `offset_sync::config_store::tests`（内存 Mock `SecretStorage`） |
| `test-offset-sync-fetch.mjs`, `offset_sync::tests` (Rust) | 仅 HTTPS、禁用重定向、2 MiB 流式限长、取消/超时立即关 socket | `bangumini-core` `offset_sync::http_guard::tests`（`tokio::net::TcpListener` 真实回环 socket） |
| `test-offset-sync-storage.mjs`, `test-offset-sync-browser-runtime.mjs` | WebDAV `MKCOL`/405/`If-Match`、S3 SigV4 `forcePathStyle`/`If-None-Match`、强 ETag 校验、409/412 | `bangumini-core` `offset_sync::storage::tests`（本地 HTTP Mock 验证真实 SigV4 签名头与 WebDAV 请求） |
| `test-airing-offset-sync-manager.mjs`, `test-airing-offset-sync-settings.mjs`, `test-airing-offset-sync-bootstrap.mjs` | 自动防抖/退避、412 4 次重读、冲突选择生成新 revision、账号切换遮罩与防串号 | `bangumini-core` `offset_sync::manager::tests` + `bangumini-ui` 状态机测试 |
| `test-oauth-refresh.mjs`, `auth_diagnostics::tests` (Rust) | 过期判别、单飞 refresh、`authSessionRevision` 防覆盖、白名单脱敏、512 KiB 轮转 | `bangumini-core` `auth::tests` & `auth::diagnostics::tests` |
| `test-collection-cache.mjs`, `test-manual-sync.mjs`, `test-collection-worker.mjs` | 并发合并防覆盖、启动 `running->pending` 恢复、指数退避、乐观投影、服务端原样持久化 | `bangumini-core` `cache::tests` & `queue::tests`（内存 `rusqlite` + Mock HTTP） |
| `test-stale-cache-refresh.mjs`, `test-auto-refresh.mjs` | 后台刷新去重、30s 冷却闸门、手动/自动互斥锁、启动/焦点触发 | `bangumini-core` `cache::refresh_gate::tests` |
| `test-anilist-airing.mjs`, `test-anilist-next-season.mjs` | AniList 429/`Retry-After`/GraphQL 重试、下季度分页与过期过滤 | `bangumini-core` `api::anilist::tests`（Mock HTTP） |
| `test-subject-title-copy.mjs` | 中日英文季度标号剥离正则与开关状态 | `bangumini-core` `domain::subject_title_copy::tests` |
| `test-keyboard-dispatch.mjs`, `test-keyboard-commit.mjs` | Capture/Bubble 优先级、`Input` 焦点下 `Up`/`Down`/`Enter`、`Esc` 顺序、遮罩拦截 | `bangumini-ui` `keymap::tests`（纯分发单元 + GPUI `#[gpui::test]` 或状态机测试） |
| `test-collections-render.mjs`, `test-subject-detail-two-phase.mjs` | 6 组排序渲染映射、详情两阶段缓存先显后刷及乐观保护 | `bangumini-core` `domain::sort_collections::tests` + `bangumini-ui` `detail_loader::tests` |
| `test-startup-interactions.mjs` (CDP headless) | 离线/慢网络下首屏立即可交互（筛选、Enter、详情、返回）、重启复用持久缓存 | `bangumini-ui` / `bangumini-app` 集成测试（`TempDir` SQLite + 阻塞 Mock HTTP Channel 验证首屏帧不等待网络）+ `--smoke-exit` |
| *(新增)* WebView2 迁移回归测试 | Chromium LevelDB `_origin\x00\x01key` UTF-8/UTF-16LE 混合键值解析、锁跳过、幂等迁移、失败不覆盖 | `bangumini-core` `config::migration::tests`（使用真实生成的 `rusty-leveldb` fixture DB） |

### 7.2 实机 Windows 集成验证清单（每个 Wave 结束执行）

1. **编译与静态检查**:
   - `cargo check --workspace --all-targets`（0 warnings）
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`（全绿；WinCred 测试在 Windows runner/本机执行）
2. **真机 GUI 冒烟（`bangumini-app`）**:
   - `--smoke-exit`: 验证 `WS_EX_TOOLWINDOW=true`、`WS_EX_APPWINDOW=false`、Acrylic `Blurred` 生效、960×640 逻辑尺寸正确及无崩溃退出。
   - 人工联调清单：
     - 首次启动从本机真实 `%LOCALAPPDATA%\com.bangumini.app\EBWebView\Default\Local Storage\leveldb` 自动无损导入 Token、代理、快捷键与偏置配置；
     - 系统托盘点击 / `Global Shortcut` 勾选切换 / `Ctrl+Shift+B` 呼出与全屏窗口抑制 / `Alt+Space` 屏蔽 / 置顶与失焦自动隐藏 / `WS_EX_NOACTIVATE` Toast 不导致主窗口隐藏；
     - `WH_KEYBOARD_LL` 录制 `Win+...` 与 `Alt+Space`；
     - 搜索与筛选框微软拼音 / 日文 IME 组词上屏正常；
     - 真实 Bangumi OAuth 回调（`19840`）、WebDAV / R2 真实同步与冲突解决、`latest.json` 更新检测与便携/安装形态识别。
