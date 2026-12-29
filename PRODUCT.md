# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

主要用户是希望在桌面环境中直接控制版本、账户、下载内容和游戏目录的 Minecraft Java Edition 玩家。他们使用 Windows、macOS 或 Linux，并希望可靠地安装和启动原版游戏，而不是把控制权完全交给一体化启动器。

## Product Purpose

Void Launcher 负责可靠地解析、下载、校验、安装并启动 Minecraft Java Edition 原版正式版和快照版。成功意味着用户能够安装并启动受支持的版本，清楚看到下载、校验和安装状态，并在失败、重启或网络异常后恢复，而不是面对不可解释的黑盒结果。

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
- Microsoft 登录由系统浏览器完成；Azure 公共客户端 ID 由部署者或用户提供，启动器不内置第三方客户端 ID。
- 版本元数据只信任 Mojang 官方来源；可选 BMCLAPI 或自定义镜像只重写具有可信校验和的文件。
- 镜像下载失败后切换 Mojang 官方源时，界面必须明确提示并记录在任务信息中，禁止静默回退。
- 实例可由用户手动安装、修复和启动；不同游戏目录可并行运行，同一共享目录同一时间只允许一个运行进程。

## Capabilities and Constraints

已确认能力：

- 支持正式版与快照版的原版安装与启动。
- 支持多线程文件级下载，并对大文件使用 HTTP Range 分片；默认参数为 8 个全局连接、16 MiB 分片阈值、8 MiB/分片、单文件最多 4 个分片，服务端不支持 Range 时降级单流。
- 支持 SHA-1 强制校验、`.part` 与 sidecar 续传、ETag / Last-Modified 条件续传、429/5xx 退避重试、暂停、继续、取消和带显式告警的镜像回退。
- 支持 Mojang 托管 Java Runtime、系统 Java 发现、用户手动指定 Java、全盘扫描 Java，以及按 GraalVM → Zulu → OpenJDK（Temurin）顺序下载并安装 JDK。
- 令牌写入系统凭据库；凭据库不可用时只保留当前会话，不写明文。
- 支持 Microsoft OAuth Authorization Code + PKCE、离线账户、Yggdrasil / authlib-injector。
- 支持扫描并导入所选根目录下的本机已有版本；兼容 HMCL/PCL 常见的 `<版本>-natives` 目录，缺失 natives 时从现有依赖库安全解压，不改写版本 JSON 或已有存档。
- 支持实例隔离、共享 `.minecraft`、多实例进程监督和日志捕获。
- 日志和错误信息必须对访问令牌脱敏。

首版明确边界：

- Forge、NeoForge、Fabric、Quilt 等加载器的下载安装与整合包管理不在首版范围内；首版会识别并尝试按本机现有元数据启动这些已有实例，缺少运行文件时明确报错。
- `old_beta` 与 `old_alpha` 旧版本不在首版范围内。
- 首版不包含启动器自更新、新闻流、遥测、模组管理或整合包管理。
- 不提供动态插件 ABI；扩展点保持为编译期 trait：`VersionResolver`、`ArtifactSource`、`AuthProvider`、`JavaProvider`、`LaunchHook`。
- 非 HTTPS 地址只允许本机回环开发用途。
- 真实正版账户端到端启动仍依赖部署者配置 Azure Client ID 和用户提供真实账户。

## Brand Commitments

- 产品名称保持为 **Void Launcher**。
- 产品界面使用中性、简洁、专业的中文技术语气。
- 界面采用 **Void Graphite + Teal** 视觉语言：石墨绿暗色侧栏、低饱和冷色背景与青绿色主操作强调色；亮色与暗色主题保持同一套语义色关系。
- 助手的猫娘人格与称呼规则不进入产品界面、文案或品牌表达。
- 当前没有既有品牌视觉资产、用户案例、宣传文案或第三方背书，不得虚构。

## Interface Rules

- 所有页面、卡片、表单分组和按钮组都必须保留明确 gap；同级元素不得贴边。页面容器采用约 24px 内边距与 20px 区块间距，卡片采用约 20px 内边距与 16px 内容间距，表单分组与操作组保留 12–16px，标签与控件保留 8px；窄窗口允许换行，但不得挤压为紧贴。
- 按钮内部只放动作文字，不装载状态、计数、路径、解释或装饰信息；状态与结果必须放在按钮外的独立文本、badge 或提示条中。
- 有选中态或单值选择的内容使用单选组、下拉框等选择控件，不用按钮外观承载选中状态。
- 同重要性和同作用域的按钮必须使用相同高度与相同宽度；按钮保持紧凑，常规桌面操作高度控制在 30–34px，通过 primary / secondary / danger / ghost variant 与固定尺寸角色区分层级，不使用超大按钮或随机宽度表达重要性。
- 按钮文字必须在桌面尺寸下保持单行，必要时缩短为纯动作词；不得通过换行或多行说明撑大按钮。

## Evidence on Hand

- `README.md`：产品能力、构建方式、Microsoft 客户端 ID 前置条件与首版边界。
- `docs/architecture.md`：已锁定的架构、安全边界、下载策略和工作区结构。
- `crates/launcher-core`：自研元数据、下载、安装、认证、启动、存储与扩展 trait 实现。
- `crates/launcher-platform`：跨平台目录、凭据库、锁、进程树、Java 探测和系统信息边界。
- `crates/launcher-app`：GPUI + gpui-kit 桌面界面与线程间事件桥。
- 自动化测试与本地 Mock HTTP 夹具覆盖下载分片、Range 降级、续传、重试、暂停取消、校验失败、Microsoft 刷新链、Yggdrasil、安装计划、Java Runtime、natives 与启动参数。
- `crates/launcher-core/tests/live_metadata.rs` 是手工执行的官方元数据联网冒烟测试。
- 当前没有用户研究、客户案例、公开基准、外部评测或品牌素材；这些内容不得在后续工作中编造。

## Product Principles

1. 可靠性先于功能数量：先保证下载、校验、安装和启动闭环正确，再扩展加载器或模组能力。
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
