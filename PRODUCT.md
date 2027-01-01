# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

主要用户是希望在桌面环境中直接控制版本、账户、模组、整合包、资源包、光影和游戏目录的 Minecraft Java Edition 玩家。他们使用 Windows、macOS 或 Linux，并希望可靠地安装和启动游戏，而不是把控制权完全交给一体化启动器。

## Product Purpose

Void Launcher 负责可靠地解析、下载、校验、安装并启动 Minecraft Java Edition 原版正式版和快照版，支持安装 Fabric、Forge 与 NeoForge 加载器，当前界面从 Modrinth 官方 API 安装兼容的模组、整合包、资源包和光影并显示项目图标；CurseForge 内核适配暂时保留但不在界面暴露。成功意味着用户能够清楚看到下载、校验和安装状态，并在失败、重启或网络异常后恢复，而不是面对不可解释的黑盒结果。

## Positioning

- 自研 Minecraft 启动内核，而不是封装现成启动器框架。
- 下载过程透明、可验证：官方元数据、强制哈希校验、带显式提示的可信镜像回退、续传与可诊断错误。
- 通过独立平台操作层提供 Windows、macOS、Linux 一致的桌面体验。
- 账户、Java、版本解析、内容源与启动钩子通过编译期边界扩展，不提前引入动态插件系统。
- 本地优先、凭据安全，首版默认无遥测。

## Operating Context

- 产品形态是 Windows、macOS、Linux 桌面应用。`PRODUCT.md` 的 schema 没有独立 desktop 枚举，因此平台值记录为 `adaptive`，不表示移动端产品。
- 主要界面语言为简体中文，使用中性、简洁、专业的技术语气。
- 用户可选择“实例隔离 + 全局内容缓存”或共享 `.minecraft` 目录两种游戏目录模式。
- 首次启动进入单页 OOBE 设置 Minecraft 位置，默认位置预填，可通过系统文件夹选择器选择或手动输入；支持正/反斜杠、盘符大小写和常见全角标点规范化，并即时显示目录识别结果。完成后进入主界面，后续可在设置页修改。共享模式直接使用该目录，隔离模式会在其下创建 `instances/<实例 ID>`；修改位置不移动已有实例文件。选择或切换目录时会扫描 `versions/<版本>/<版本>.json`，将本机已有版本自动导入实例列表；支持识别原版、Fabric、Forge、NeoForge、Quilt、版本隔离目录与 `inheritsFrom` 继承元数据。
- 设置页提供 Java 运行环境配置：可填写 Java 主目录或可执行文件、原生文件选择、自动检测系统 Java，并可对全部本地固定磁盘进行带进度和取消的全盘扫描；留空时按版本要求使用 Mojang Runtime 或自动发现系统 Java，需要 Java 17 的版本在没有 Java 17 时自动回退 Java 21，本机已有实例同样继承该全局设置。
- 设置页支持下载 Java 8 / 17 / 21 / 25，下载源严格按 GraalVM → Zulu → OpenJDK（Temurin）顺序尝试，任何回退都必须显式提示并记录，禁止静默切换。
- 账户体系同时支持 Microsoft 正版、用户可见离线账户和 Yggdrasil / authlib-injector。
- 主页只保留三个核心区：大圆皮肤头像与名称、固定展示的实例切换面板、大号“启动”；下载进度等临时状态只在任务进行时出现。
- 任务中心集中展示下载安装、Java 下载、全盘 Java 扫描、游戏启动中与运行中任务；顶部以圆形进度环聚合当前可量化下载的总进度、百分比与已下载/总字节数，无法量化时显示旋转进度环与“总进度 —”。进行中任务提供对应的暂停 / 继续 / 取消 / 停止动作，并保留本次会话最近 40 条完成、取消或失败记录。历史记录不跨重启持久化。
- 侧边栏底部直接使用任务进度卡片替换原有“当前账户”摘要，不再重复显示账户与任务状态文字：卡片左侧为圆形总进度环，右侧显示“任务”和进行中数量，整张卡片可点击进入任务中心。任务中心不提供独立导航项，底部任务卡片即唯一入口；进入任务中心后卡片复用与其他侧边栏选项一致的 `sidebar_accent` 选中背景与前景色。
- 主页实例区域固定展示切换面板：顶部显示“当前实例”标签、实例名与“浏览实例”按钮，下方横向展示已收藏实例；没有收藏时直接显示“没有常用实例”。实例页提供收藏/取消收藏操作，已收藏实例按当前实例、最近启动时间、创建时间排序。
- 信息架构按主任务排序：实例页先展示扫描摘要和实例列表，再提供创建、加载器与最近版本；内容搜索状态只在搜索卡片内单一呈现，不叠加全局横幅；顶部操作只显示当前页面相关动作，刷新版本仅在主页、实例与版本安装页出现，设置快捷入口不在设置页重复显示。
- Microsoft 登录由系统浏览器完成；当前临时使用 Prism Launcher 的公开 Azure 公共客户端 ID 作为兼容默认值，登录页显示 Prism Launcher 属于正常情况。用户可在设置页填写自己的 Azure Client ID 覆盖，后续应替换为 Void Launcher 专属应用注册。
- 版本元数据只信任 Mojang 官方来源；可选 BMCLAPI 或自定义镜像只重写具有可信校验和的文件。
- 内容源只信任官方 API；当前界面固定使用 Modrinth，不显示来源切换、CurseForge 入口或 CurseForge API Key 设置。CurseForge 内核模块保留，但不在界面中静默启用或作为回退来源。
- 安装光影前会检查目标实例的游戏目录与版本元数据：Minecraft 1.14+ 按 Sodium + Iris 判断，同时识别 Embeddium + Oculus、Rubidium + Oculus；1.14 以下按 OptiFine 判断，同时识别 ShadersMod。未检测到时必须弹出三选项提示：主按钮“现在安装”自动安装当前版本推荐加载器（1.14+ 为 Sodium + Iris，1.14 以下为 OptiFine，随后继续安装光影）；次按钮“我有未知的光影加载器”仅对当前实例永久跳过检查；弱按钮“仍要安装”仅本次跳过、下次继续提示。其他已收录加载器只参与识别，不提供自动安装，不得静默当作已安装加载器。
- 镜像下载失败后切换 Mojang 官方源时，界面必须明确提示并记录在任务信息中，禁止静默回退。
- 实例可由用户手动安装、修复和启动；不同游戏目录可并行运行，同一共享目录同一时间只允许一个运行进程。
- 实例页提供模组加载器安装卡片：用户选择当前实例与 Fabric / Forge / NeoForge，可填写指定版本或留空选择最新稳定版；原版缺失时先安装对应 Minecraft 版本，安装完成后才切换实例版本绑定。创建并安装实例时也可直接选择原版 / Fabric / Forge / NeoForge 与可选加载器版本，在同一任务中顺序完成原版与加载器安装。Forge 与 NeoForge 的官方安装器只在临时 stage 目录运行，不写用户真实 `launcher_profiles.json`，取消会终止安装器进程树并保持原实例绑定不变。

## Capabilities and Constraints

已确认能力：

- 支持正式版与快照版的原版安装与启动。
- 支持 Fabric、Forge 与 NeoForge 加载器本体安装，并支持在创建实例时同时安装：Fabric 从官方 Meta API 获取 profile 与依赖并强制校验 SHA-1；Forge / NeoForge 从官方 Maven 元数据选择兼容版本，下载并校验安装器 JAR，在隔离临时目录运行官方 `--installClient` 安装流程，仅导入加载器版本目录与 `libraries`，再合并父原版元数据用于启动。Java 安装器优先使用实例或全局 Java 设置，未指定时按原版要求自动发现，Java 17 缺失时回退 Java 21。
- 支持多线程文件级下载，并对大文件使用 HTTP Range 分片；默认参数为 8 个全局连接、16 MiB 分片阈值、8 MiB/分片、单文件最多 4 个分片，服务端不支持 Range 时降级单流。
- 支持任务中心：下载与安装、Java 下载、全盘 Java 扫描、游戏启动和运行状态集中在独立页面；顶部以圆形进度环聚合总进度、百分比与字节数；任务中心可直接暂停 / 继续 / 取消下载、停止 Java 扫描或停止游戏进程，并按类别显示本次会话最近任务结果。
- 支持 SHA-1 / SHA-256 / SHA-512 强制校验；CurseForge 旧文件仅在未提供 SHA-1 时使用官方返回的 MD5 回退校验，`.part` 与 sidecar 续传、ETag / Last-Modified 条件续传、429/5xx 退避重试、暂停、继续、取消和带显式告警的镜像回退保持统一。
- 支持 Modrinth 模组、整合包、资源包与光影搜索、兼容版本筛选和安装：四类内容卡片都显示 Modrinth 项目图标，远程图片加载失败或缺少图标时退回首字符；模组写入当前实例的 `mods` 目录，整合包安全解析 `.mrpack`、下载整合包内文件并解压 `overrides` / `client-overrides`，资源包写入 `resourcepacks`，光影写入 `shaderpacks`，全部复用统一多线程下载队列、哈希校验、暂停、继续与取消。光影安装前还会检查目标实例是否具备受支持的光影加载器；选择“现在安装”时会通过 Modrinth 安装 Sodium + Iris（1.14+）或从 OptiFine 官方源下载 JAR 到 Forge `mods` 目录（1.14 以下），完成后继续安装光影；用户选择“我有未知的光影加载器”后通过实例级 `skip_shader_loader_check` 持久化，后续该实例不再弹窗。
- 内核保留 CurseForge 官方 API 的模组与整合包搜索、安装适配、图标映射、自动合并与相关测试，但当前界面暂时移除 CurseForge 入口、API Key 设置和合并结果展示，避免向用户暴露尚未启用的内容源。
- 内容安装只作用于当前选中的实例：模组与整合包要求识别到 Minecraft 版本和 Fabric / Forge / NeoForge / Quilt 加载器；资源包与光影只要求识别到 Minecraft 版本，不要求模组加载器，其中光影需要实例在游戏中自行启用 Iris 或 OptiFine。所有安装前都持有实例游戏目录独占锁，实例运行或锁被占用时拒绝写入，不触碰其他实例或未选中的游戏目录。
- 支持 Mojang 托管 Java Runtime、系统 Java 发现、用户手动指定 Java、全盘扫描 Java，以及按 GraalVM → Zulu → OpenJDK（Temurin）顺序下载并安装 JDK。
- 账户令牌与后端保留的 CurseForge API Key 写入系统凭据库；凭据库不可用时只保留当前会话，不写明文，也支持 `CURSEFORGE_API_KEY` 环境变量；当前界面不提供 CurseForge Key 配置入口。
- 支持 Microsoft OAuth Authorization Code + PKCE、离线账户、Yggdrasil / authlib-injector。
- 离线账户支持设置玩家名与 64×64 / 64×32 PNG 皮肤；启动时生成并启用启动器拥有的本地资源包，不上传皮肤文件，切换账户或清除皮肤时移除该资源包条目。
- 支持扫描并导入所选根目录下的本机已有版本；兼容 HMCL/PCL 常见的 `<版本>-natives` 目录，缺失 natives 时从现有依赖库安全解压，不改写版本 JSON 或已有存档。
- 支持实例隔离、共享 `.minecraft`、多实例进程监督和日志捕获。
- 日志和错误信息必须对访问令牌脱敏。

首版明确边界：

- Quilt 加载器本体的下载安装不在当前范围内；启动器仍会识别并按本机现有元数据启动已有 Quilt 实例，也可向其中安装兼容的 Modrinth 模组、整合包、资源包与光影，缺少运行文件时明确报错。
- `old_beta` 与 `old_alpha` 旧版本不在首版范围内。
- 首版不包含启动器自更新、新闻流与遥测；界面内容源暂时只接 Modrinth 官方 API，CurseForge 后端实现保留但暂不暴露，也不在内容源之间静默回退。
- 不提供动态插件 ABI；扩展点保持为编译期 trait：`VersionResolver`、`ArtifactSource`、`AuthProvider`、`JavaProvider`、`LaunchHook`。
- 非 HTTPS 地址只允许本机回环开发用途。
- 真实正版账户端到端启动使用临时 Prism Launcher 客户端 ID 或用户自定义 Azure Client ID，并依赖用户提供真实 Microsoft 账户；上线前应替换为 Void Launcher 专属应用注册。

## Brand Commitments

- 产品名称保持为 **Void Launcher**。
- 产品界面使用中性、简洁、专业的中文技术语气。
- 色系采用 **Material Design 3** 基准配色（主色、次色、表面、容器、描边、错误色各一套亮/暗语义）；仅借用 MD3 色系，不整体照搬 MD3 组件形态。
- 助手的猫娘人格与称呼规则不进入产品界面、文案或品牌表达。
- 当前没有既有品牌视觉资产、用户案例、宣传文案或第三方背书，不得虚构。

## Interface Rules

- 所有页面、卡片、表单分组和按钮组都必须保留明确 gap；同级元素不得贴边。页面容器采用约 24px 内边距与 20px 区块间距，卡片采用约 20px 内边距与 20px 主要分组间距；卡片标题与说明保持 4–8px 紧凑关系，表单控件与按钮组保留 12–16px，字段与主操作按钮遵循所在卡片统一 gap，不再增加一次性专用间距；窄窗口允许换行，但不得挤压为紧贴。
- 按钮内部只放动作文字，不装载状态、计数、路径、解释或装饰信息；状态与结果必须放在按钮外的独立文本、badge 或提示条中。
- 有选中态或单值选择的内容使用单选组、下拉框等选择控件，不用按钮外观承载选中状态。
- 同重要性和同作用域的按钮必须使用相同高度与相同宽度；按钮保持紧凑，常规桌面操作高度控制在 30–34px，通过 primary / secondary / danger / ghost variant 与固定尺寸角色区分层级。主页“启动”是唯一允许的大号焦点按钮（约 56px 高），其他页面不得模仿。
- 按钮文字必须在桌面尺寸下保持单行，必要时缩短为纯动作词；不得通过换行或多行说明撑大按钮。
- 表单控件与操作按钮同行时必须对齐控件主体：输入框配按钮采用底部对齐，单选组配按钮放入同一控件行并垂直居中；不得让按钮相对“标签 + 控件”整体居中。
- 动效只用于有意义的状态反馈：元素进入、账户或实例切换与任务状态反馈；使用克制的 opacity 与位置变化，不添加弹跳、夸张缩放或头像装饰光环，并遵循系统减少动态效果设置。

## Evidence on Hand

- `README.md`：产品能力、构建方式、Microsoft 客户端 ID 前置条件与首版边界。
- `docs/architecture.md`：已锁定的架构、安全边界、下载策略和工作区结构。
- `crates/launcher-core`：自研元数据、下载、安装、认证、启动、存储与扩展 trait 实现。
- `crates/launcher-platform`：跨平台目录、凭据库、锁、进程树、Java 探测和系统信息边界。
- `crates/launcher-app`：GPUI + gpui-kit 桌面界面与线程间事件桥。
- 自动化测试与本地 Mock HTTP 夹具覆盖下载分片、Range 降级、续传、重试、暂停取消、校验失败、Microsoft 刷新链、Yggdrasil、安装计划、Java Runtime、natives 与启动参数。
- `crates/launcher-core/tests/modrinth_install.rs` 覆盖 `.mrpack` 索引、SHA-512 校验、资源包与光影目录安装、内容安装记录、实例锁与 `client-overrides` 优先级；`live_modrinth.rs` 提供手工执行的真实 Modrinth 搜索及模组、资源包、光影下载冒烟。
- `crates/launcher-core/tests/curseforge_install.rs` 覆盖 CurseForge API Key 请求头、搜索、模组安装、整合包 `manifest.json`、批量文件查询、覆盖目录与缺少 Key 的失败路径；`live_curseforge.rs` 提供需设置 `CURSEFORGE_API_KEY` 的联网冒烟。
- `crates/launcher-core/tests/loader_install.rs` 使用本地 Mock HTTP 覆盖 Fabric 版本选择、缺失 SHA-1 sidecar 校验、并行依赖下载与 profile 写入；加载器单元测试覆盖 Forge / NeoForge 版本映射、官方安装器 URL、安装 stage 导入、安装标记继承与 Forge 参数占位符展开。
- `crates/launcher-core/tests/live_loader.rs` 提供手工执行的真实 Forge / NeoForge 官方安装器联网冒烟，需本机存在满足版本要求的 Java。
- `crates/launcher-core/src/content.rs` 单元测试覆盖 Modrinth / CurseForge 自动合并、GitHub 与 Discord URL 规范化、严格作者/项目名匹配以及不满足条件时不合并。
- `crates/launcher-core/src/shader_loader.rs` 单元测试覆盖 1.14+ / 1.14- 光影加载器规则、Fabric / Forge / NeoForge 模组元数据解析，以及 Sodium + Iris、Embeddium + Oculus、Rubidium + Oculus、OptiFine、ShadersMod 识别。
- `crates/launcher-core/src/optifine.rs` 与 `tests/live_optifine.rs` 覆盖 OptiFine 官方版本列表解析、签名下载链接解析、JAR 完整性校验与真实下载冒烟。
- `crates/launcher-core/tests/live_metadata.rs` 是手工执行的官方元数据联网冒烟测试。
- 当前没有用户研究、客户案例、公开基准、外部评测或品牌素材；这些内容不得在后续工作中编造。

## Product Principles

1. 可靠性先于功能数量：先保证下载、校验、安装和启动闭环正确，再扩展加载器能力。
2. 透明与可验证：用户应能理解当前状态，失败信息应说明问题与恢复方式，内容必须经过可信校验。
3. 用户保留控制权：目录模式、账户类型、Java 路径、内存与 JVM 参数由用户明确选择。
4. 本地优先与凭据安全：默认不收集遥测，敏感令牌只进入系统凭据库或会话内存。
5. 在稳定边界上扩展：共享不可变内容、隔离可变状态，通过编译期接口扩展，不提前建设动态插件平台。

## Accessibility & Inclusion

- 键盘可操作，控件具备可访问名称，颜色对比度基线为 WCAG AA。
- 支持亮色、暗色与跟随系统主题。
- 最小支持窗口为 900×620，内容区域可滚动，窄窗口下表单允许换行。
- 首版界面语言为简体中文，并为后续本地化保留文案 key 结构。
- 尚未建立正式的外部无障碍认证或用户测试证据；后续如需要，应单独验证并记录。
