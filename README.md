# Void Launcher

使用 Rust、[GPUI](https://gpui.rs/) 与 [gpui-kit](https://gpui-kit.com/) 构建的跨平台 Minecraft Java Edition 启动器。

详细设计与已锁定决策见 [docs/architecture.md](docs/architecture.md)。

## 当前能力

- 原版正式版与快照版：解析 Mojang `version_manifest_v2.json` 与版本 JSON。
- 加载器安装：支持 Fabric、Forge 与 NeoForge 本体安装，可在创建实例时同时选择并安装；Fabric 使用官方 Meta API，Forge / NeoForge 使用官方 Maven 安装器并在隔离临时目录运行，校验安装器与依赖并保留父原版继承元数据。
- 安装流水线：客户端、依赖库、natives、资源索引与资源对象、日志配置、Mojang 托管 Java Runtime。
- 并行下载：文件级并发 + 大文件 HTTP Range 分片；默认 8 连接、16 MiB 起分片、8 MiB/片、单文件最多 4 片。
- 可靠性：SHA-1 / SHA-256 / SHA-512 强制校验（CurseForge 旧文件缺少 SHA-1 时使用官方 MD5）、`.part` + sidecar 跨重启续传、ETag / Last-Modified 条件续传、429/5xx 退避重试、带界面显式告警的镜像回退。
- Modrinth 内容：搜索模组、整合包、资源包与光影，按当前实例的 Minecraft 版本筛选兼容版本；模组与整合包额外匹配 Fabric / Forge / NeoForge / Quilt 加载器，资源包与光影不要求模组加载器。四类内容卡片均显示项目图标，缺图或加载失败时退回首字符；文件复用统一多线程下载队列，模组写入 `mods`，整合包安全下载并校验 `.mrpack`，资源包写入 `resourcepacks`，光影写入 `shaderpacks`。安装光影前会检测实例加载器：1.14+ 按 Sodium + Iris 判断，并识别 Embeddium + Oculus、Rubidium + Oculus；1.14 以下按 OptiFine 判断，并识别 ShadersMod。未检测到时弹窗提供主按钮“现在安装”（自动安装 Sodium + Iris / OptiFine 后继续安装光影）、次按钮“我有未知的光影加载器”（当前实例永久跳过）和弱按钮“仍要安装”（仅本次跳过）。
- CurseForge 内核：后端保留官方 API 搜索、整合包解析、图标映射与自动合并实现及测试，但当前界面暂时删除 CurseForge 入口、API Key 设置与合并展示，后续恢复时不需要重写内核。
- Java：设置页选择或填写 Java 可执行文件/主目录，自动检测本机 Java，支持全盘扫描（带进度与取消）及下载 Java 8 / 17 / 21 / 25；下载按 GraalVM → Zulu → OpenJDK（Temurin）顺序显式回退，留空时按版本要求使用 Mojang Runtime 或系统 Java，Java 17 缺失时回退 Java 21。
- 账户：Microsoft 正版 OAuth 2.0 Authorization Code + PKCE、离线账户、Yggdrasil / authlib-injector；离线账户支持 PNG 皮肤，并通过启动器管理的本地资源包生效。
- 凭据：系统凭据库；不可用时降级为当前会话内存，不写明文。
- 实例：实例隔离 + 全局内容缓存，或共享 `.minecraft` 目录。
- 本机实例识别：扫描所选 `.minecraft/versions`，自动导入原版、Fabric、Forge、NeoForge、Quilt 版本，识别版本隔离目录与 `inheritsFrom` 继承元数据，并兼容 `<版本>-natives`。
- 首次启动 OOBE：设置 Minecraft 根目录，默认位置已预填，可用系统文件夹选择器选择目录；后续可在设置页修改，已有实例不会被移动，选择目录后会自动扫描本机实例。
- 启动：规则过滤、跨平台参数替换、natives 安全解压、进程组 / Windows Job Object 进程树回收、日志捕获与令牌脱敏。
- 任务中心：集中展示下载安装、加载器/整合包、Java 下载、全盘 Java 扫描、游戏启动中与运行中任务；顶部以圆形进度环显示当前可量化任务的聚合总进度、百分比与字节数，提供对应暂停、继续、取消和停止动作，并保留本次会话最近任务记录。
- 界面：精简主页（大圆皮肤头像与名称、实例切换、启动）、实例、版本安装、模组与整合包、账户、设置；内容页支持模组、整合包、资源包与光影四类 Modrinth 内容，卡片显示项目图标并在缺图时退回首字符，当前不显示 CurseForge；实例页优先展示现有实例，内容搜索状态在卡片内收敛，顶部只保留页面相关动作；任务中心不占导航项，侧边栏底部圆形总进度环任务卡片即唯一入口并在选中时使用与其他导航项一致的强调色；色系采用 Material Design 3，支持跟随系统 / 亮色 / 暗色主题。
- 平台操作边界：`launcher-platform` 统一封装目录、凭据库、文件锁、进程树、Java 探测、系统内存、浏览器打开与原生目录选择器。

## 工作区

```text
crates/
  launcher-core/      自研 Minecraft 内核
  launcher-platform/  跨平台操作系统适配
  launcher-app/       GPUI + gpui-kit 桌面界面
```

## 构建与运行

本机 Windows 构建使用仓库内的 `.cargo/config.toml`，以 `rust-lld` 链接：

```powershell
cargo build -p void-launcher
cargo run -p void-launcher
```

运行测试：

```powershell
cargo test --workspace
```

仅手工执行的官方元数据联网冒烟：

```powershell
cargo test -p launcher-core --test live_metadata -- --ignored
```

Modrinth 联网搜索与真实模组下载冒烟：

```powershell
cargo test -p launcher-core --test live_modrinth -- --ignored
```

CurseForge 内核联网搜索冒烟（先设置环境变量 `CURSEFORGE_API_KEY`；当前界面不暴露该来源）：

```powershell
cargo test -p launcher-core --test live_curseforge -- --ignored
```

Forge / NeoForge 官方安装器联网冒烟（需本机 Java）：

```powershell
cargo test -p launcher-core --test live_loader -- --ignored
```

## CurseForge 内核前置条件（暂未在界面开放）

CurseForge 官方 REST API 必须使用调用方自己的 CurseForge for Studios API Key，启动器不会内置共享密钥。当前界面暂时删除 CurseForge 入口与 API Key 设置；内核适配和联网冒烟仍保留，手工测试时可使用环境变量 `CURSEFORGE_API_KEY`。后续恢复界面时再提供系统凭据库与会话内配置入口。

## Microsoft 登录

当前为临时兼容方案：默认使用 Prism Launcher 公开的 Azure 公共客户端 ID，因此 Microsoft 登录页显示 **Prism Launcher** 属于正常情况。可直接在账户页点击“登录 Microsoft”，登录通过系统浏览器 + OAuth 2.0 Authorization Code + PKCE 完成，启动器不会接触 Microsoft 密码。

如需使用自己的应用注册，可在设置页填写 Azure Client ID 覆盖；自定义应用需支持个人 Microsoft 账户、作为公共客户端启用，并添加 `http://localhost` 回环重定向 URI。后续正式发布时应替换为 Void Launcher 专属应用注册。Yggdrasil 登录无需该客户端 ID。

## 首版边界

- 暂不实现 Quilt 加载器本体的下载安装；仍会识别并按现有元数据启动本机已有 Quilt 实例，并向其中安装兼容的 Modrinth 模组、整合包、资源包与光影。
- 暂不实现 `old_beta` / `old_alpha` 旧版本解析。
- 暂不实现启动器自更新、新闻流、遥测和其他第三方内容源；当前界面只开放 Modrinth，CurseForge 内核保留但暂不暴露，也不在内容源之间静默回退。
- 移除实例记录不会删除游戏目录；共享缓存按保守策略保留。
- 核心扩展点保留为编译期 trait：`VersionResolver`、`ArtifactSource`、`AuthProvider`、`JavaProvider`、`LaunchHook` 方向。

## 安全边界

- 版本元数据只从官方端点读取；镜像仅重写具有可信校验和的文件。
- 镜像失败改用 Mojang 官方源时必须在界面和任务记录中明确提示，不允许静默回退。
- 认证与修改类请求永不走第三方镜像。
- 非 HTTPS 地址只允许本机回环开发用途。
- ZIP / ZIP Slip、绝对路径、`..`、Windows 保留名与危险符号链接均被拒绝；内容写入前会检查实例独占锁。
- 启动参数日志会脱敏访问令牌。
