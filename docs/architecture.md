# Void Launcher 架构说明

## 目标

Void Launcher 是一个使用 Rust、GPUI 与 gpui-kit 构建的 Minecraft Java Edition 启动器。当前支持原版正式版与快照版、Fabric / Forge / NeoForge 加载器安装启动，以及界面中的 Modrinth 模组、整合包、资源包与光影下载和项目图标展示；CurseForge 内核适配暂时保留但不在界面暴露，同时保留镜像与认证扩展点。

## 核心原则

- Minecraft 内核完全自研，不依赖第三方 Minecraft 启动器框架。
- 平台差异集中在 `launcher-platform`，下载、安装、认证、启动逻辑不散落条件编译。
- 安装采用 `Plan -> Execute -> Verify`，所有不可变内容进入共享缓存并按哈希去重。
- 下载采用全局连接预算、文件级并行与大文件 HTTP Range 分片。
- UI 只通过 `launcher-core` 门面访问内核，GPUI 主线程不执行阻塞 I/O。
- 账户令牌与后端保留的 CurseForge API Key 只进入系统凭据库；密钥环不可用时降级为会话内保存。

## Cargo 工作区

- `launcher-core`：自研 Minecraft 内核，包括元数据解析、安装计划、并行下载、账户认证、Java Runtime、参数构建与进程监督。
- `launcher-platform`：跨平台操作边界，包括标准目录、凭据库、文件锁、进程树、Java 探测、系统内存与浏览器打开。
- `launcher-app`：GPUI + gpui-kit 桌面界面。

## 已锁定的产品决策

- 目标平台：Windows、macOS、Linux。
- 版本：正式版 + 快照版；`old_beta` / `old_alpha` 后续扩展。
- 认证：Microsoft 正版、用户可见离线账户、Yggdrasil / authlib-injector。
- 离线皮肤：仅支持离线账户的 64×64 / 64×32 PNG；启动器保存规范化皮肤并生成头像预览，启动时在实例目录生成 `void-launcher-skin.zip`，原子更新 `options.txt` 的 `resourcePacks` 与 `incompatibleResourcePacks`，切回在线账户或清除皮肤时移除启动器自有条目。
- 目录：用户可选择“实例隔离 + 全局缓存”或共享 `.minecraft`；切换目录或手动重扫时读取 `versions/<版本>/<版本>.json`，导入本机已有实例并保留用户修改的内存、Java 与 JVM 参数。
- 下载：文件级并行；文件 `>= 16 MiB` 时尝试 `8 MiB` 分片，单文件最多 `4` 并发，全局默认 `8` 连接；服务端不支持 Range 时降级单流。
- 下载源：元数据只信官方；镜像只重写具有可信哈希的文件；回退官方源必须显式告警，禁止静默切换。
- 加载器：Fabric 通过官方 Meta API 获取 profile、依赖和 sidecar 校验值；Forge / NeoForge 通过官方 Maven 元数据下载并校验 installer JAR，再在临时 stage 目录运行 `--installClient` 安装器。创建实例时可在同一任务中顺序安装原版与所选加载器，已有实例也可在实例页单独安装或切换。安装前持有实例游戏目录独占锁；只导入加载器版本 JSON 与 `libraries`，继承父原版的下载、日志、运行时与 Java 版本信息；取消会终止安装器进程树。
- 内容：界面当前固定使用 Modrinth 官方 API，支持模组、整合包、`.mrpack`、资源包、光影与项目图标展示；远程图片经共享 Tokio 运行时的 Reqwest HTTP 桥加载，缺图或加载失败时退回首字符。模组与整合包按当前实例的 Minecraft 版本和加载器筛选，资源包与光影只按 Minecraft 版本筛选并分别写入 `resourcepacks` / `shaderpacks`；全部复用统一下载队列与校验，写入前获取实例游戏目录独占锁，并用 `.void-content-assets.json` 记录资源包与光影版本以替换旧文件。安装光影前由 `launcher-core::shader_loader` 检查实例的 `mods` 元数据与版本 JSON：1.14+ 识别 Sodium + Iris、Embeddium + Oculus、Rubidium + Oculus，1.14 以下识别 OptiFine 与 ShadersMod；未检测到时界面提供“现在安装”“我有未知的光影加载器”“仍要安装”三级视觉操作。“现在安装”在 1.14+ 通过 Modrinth 安装 Sodium + Iris，在 1.14 以下通过 `launcher-core::optifine` 从官方源下载 JAR 到 Forge `mods`，随后继续安装光影；实例级 `skip_shader_loader_check` 可永久跳过该实例的后续提示。CurseForge 的搜索、安装、图标映射、自动合并与 API Key 后台实现保留在 `launcher-core`，但界面暂时移除入口与设置。
- 续传：`.part` + sidecar，可跨重启续传，支持暂停、继续、取消与重试。
- Java：优先 Mojang 托管 Runtime，同时发现系统 Java；需要 Java 17 的版本在缺少 Java 17 时回退 Java 21；设置页允许用户选择或输入 Java 可执行文件/主目录、全盘扫描本地固定磁盘，并可按 GraalVM → Zulu → OpenJDK（Temurin）顺序下载 JDK，回退必须显式告警。
- 任务中心：UI 从统一任务状态派生下载安装、Java 下载、Java 扫描、游戏启动准备与运行中任务，聚合当前可量化下载的总字节进度并以 `ProgressCircle` 显示圆形总进度环；安装器、扫描与启动等不可量化阶段显示旋转环与“总进度 —”而非误报 100%。任务中心不提供独立导航项；侧边栏底部用可点击的任务卡片替换原账户摘要，左侧显示圆形总进度环，右侧显示“任务”与进行中数量，整张卡片是唯一入口，并在当前页为任务中心时使用与 `SidebarMenuItem` 相同的 `sidebar_accent` / `sidebar_accent_foreground` 选中态。复用既有取消 / 暂停 / 停止控制；完成、取消、失败事件写入本次会话的任务历史，历史不落盘。
- 信息架构：顶部操作按页面语义显示，`刷新版本` 仅用于主页、实例与版本安装，设置快捷按钮不在设置页重复出现；实例页先显示扫描摘要和实例列表，再显示创建、加载器与最近版本；内容搜索的进行中状态、结果统计与来源警告都在页面内单一位置呈现，不叠加全局重复横幅。
- 生命周期：启动器单实例；不同游戏目录可并行启动，同一共享目录只允许一个运行进程。
- 配置：JSON + schema 版本 + 原子写入 + 迁移；简体中文并保留 i18n key。
- 首次启动：单页 OOBE 设置 Minecraft 根目录；`minecraft_root` 与 `onboarding_completed` 持久化到设置；更改只影响之后创建的实例。
- 扩展：编译期 trait 扩展，不做动态插件 ABI；首版不自更新、不接新闻流、无遥测。

## 安全边界

- 不记录访问令牌、Refresh Token、Authorization 头等敏感信息。
- CurseForge API Key 不写入 `settings.json`、不写入日志、不发送到文件 CDN。
- 第三方镜像不接收认证请求。
- 压缩包解压拒绝绝对路径、`..` 穿越、危险符号链接与越界目标。
- 非官方服务器仅允许 HTTPS；本机开发地址可显式放行 HTTP。

## 当前实现映射

- `launcher-platform`：`AppPaths`、系统凭据库、`InstanceLock`、`ManagedProcess` / `ProcessControl`、Java 探测、`PlatformInfo`、原子写入与原生目录选择器。
- `launcher-core`：`model`、`network`、`download`、`install`、`loader`、`content`、`modrinth`、`curseforge`、`auth`、`launch`、`discovery`、`storage`、`services`、`extensions`。
- `launcher-app`：GPUI + gpui-kit 单窗口界面与后台 Tokio 事件桥。
- 扩展 trait：`VersionResolver`、`ArtifactSource`、`AuthProvider`、`JavaProvider`、`LaunchHook`。
- Microsoft 登录使用系统浏览器回环回调；当前临时默认使用 Prism Launcher 公开的 Azure 公共客户端 ID，登录页显示 Prism Launcher 属于正常情况。设置页可覆盖为用户自己的 Azure Client ID，正式发布前应替换为 Void Launcher 专属应用注册。
