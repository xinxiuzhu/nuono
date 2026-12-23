# 更新日志

## v0.0.23（2026-12-23）

### 新增能力

- **插件双层生效范围架构（站点准入范围 + 群/个人自助开关）**：新增 PostgreSQL / SQLite 双库迁移 `m0003_plugin_access_scopes` 与关联表 `nuono_plugin_scope_targets`，在 `nuono_plugins` 上引入 `group_scope` / `direct_scope`（支持「所有群/私聊（可排除指定目标）」「仅指定群/账号」「完全关闭」三态），自动迁移历史 `service_config_json` 中的 `area` / `white_list` / `black_list` 并彻底移除旧运行时配置路径；消息指令、自动监听、等待回复、`nuono 帮助` 菜单及 AI Agent 工具暴露全部收口至统一准入判定；管理后台新增「生效范围」面板（带可搜索群组/账号选择器）、插件卡片范围徽章及群插件设置页一键开放/排除联动。
- **自适应识别 Forge 与 Cargo 构建工具**：在编译期与运行时记录并识别当前二进制对应的构建工具（`forge` / `cargo`），在 `nuono 重启`、`nuono 全部更新` 与管理后台自更新/插件重编链路中自动沿用用户原本的构建工具，不再强制回落到 `cargo`。

## v0.0.22（2026-12-23）

### 新增能力

- **核心指令新增 `nuono 清空` / `nuono clear`**：支持在私聊（所有成员可清自己的会话）与群聊/频道（默认需群管或机器人管理员）一键清空当前会话的短期上下文与滚动摘要，长期记忆完整保留；同步补齐 4 语言帮助元数据与权限单测。
- **管理后台 AI 与框架导航全面拍平重构**：移除全站所有手风琴折叠菜单，改为 macOS 风格无折叠平铺 + 轻量分组小标题，并将强关联页面合并为 URL 同步页签工作台（AI 侧合并「模型管理」「能力与工具」「长期记忆」，框架侧合并「自动化」「账号与身份」「数据库」），同时清理全部拆散旧路由与折叠代码。

### 变更与优化

- **修复群聊智能自动引用（`auto`）过于频繁触发的问题**：将 `AUTO_QUOTE_GROUP_SLOW_SECS` 从 8 秒调整至 120 秒，避免正常大模型响应耗时（20～40 秒）在无人插话时也误判为超时回复并强行引用。
- **全站 Apple 视觉细节、120Hz 合成层动效与 IM 轨迹打磨**：统一全站分组白卡、同心圆角、光学字重字距、纯中性滚动条与毛玻璃弹层；全部交互过渡收敛为纯 GPU 合成层动画；修复「会话与轨迹」IM 视图轮询强制回底与刺眼蓝框；重构无立绘角色卡片布局与日志分段控件。

## v0.0.21（2026-12-23）

### 新增能力

- **IM 风格 AI 会话记录与真实群/成员资料补齐**：修复会话列表按内部群 ID 查找导致群名缺失的问题，改为按 `(platform, native_group_id)` 精准匹配群名；新增 `resolve_sender_nicknames` 批量还原成员昵称/群名片，补齐 QQ 群头像、成员头像与 AI 角色头像；管理后台重构为左右气泡 IM 聊天窗口（左侧群成员与引用条、右侧 AI 回复与三色耗时瀑布条、自动滚到底部及「完整群聊 / 仅看 AI 轮次」切换）。
- **群聊发言人昵称与群身份锚定**：在 `AgentContext` 与 `HistoryMessage` 持久化保存发言人可读显示名（群名片优先于昵称）及群身份（群主/管理员），在群消息头与当前消息末尾显式锚定当前发言人身份，并加固群聊提示词与上下文压缩规则，避免多人群聊中把其他群友的外号张冠李戴。
- **插件卸载可选清理配置与业务数据**：`DELETE /api/store/uninstall/{id}` 新增 `purge_config` / `purge_data` 可选参数并随 `StoreJob` 持久化；前端「已安装插件」与「插件商店」统一接入带两个默认不勾选复选框的卸载确认弹窗，仅在构建成功、重启进入新程序且确认旧插件已退出后安全执行配置/密钥复位及 KV/专属业务表/数据目录清理，构建失败或重启前重装绝不误删。

## v0.0.20（2026-12-23）

### 新增能力

- **机器人级默认 AI 角色分配**：复用 `nuono_ai_persona_bindings`（`group_id = ""`）将角色解析升级为「精确群绑定 → 机器人默认角色 → 全局默认角色」三层继承，同时覆盖 OneBot 连接与各平台官方实例；机器人详情抽屉可直接切换默认角色，机器人卡片同步展示角色标签，角色工坊清晰区分机器人绑定与群组绑定。
- **按平台可配「私聊触发方式」**：在各外接聊天平台新增三档私聊触发策略（直接回复 / 仅 `/ai` 或唤醒词 / 关闭私聊），在普通私聊与个人助手双路径同步拦截，并优先复用当前机器人默认角色的触发关键词，避免 AI 抢答其他插件指令（Web 端对话不受影响）。
- **智能自动引用回复（`auto`）**：根据发消息瞬间的实时会话活跃度（插话检测）、回复耗时与私聊/群聊语境零延迟决定是否附带原消息引用条；修复分段连发重复引用问题，仅首段附带引用。
- **会话记录与全链路耗时剖析**：新增 `GET /api/ai/sessions` 与 `GET /api/ai/sessions/{session_id}` 接口，记录推理前上下文与记忆准备（`prepare`）、上下文压缩（`compaction`）、模型耗时与工具耗时；管理后台默认以按群/按人分窗的「会话记录」展示完整上下文与内联三色耗时瀑布条。
- **角色额度用完自定义回复与一键设为全局默认**：新增 `ai_m0007_persona_quota_reply` 迁移，支持按角色配置额度耗尽后的静默不回复或自定义回复话术；角色库支持一键「设为全局默认」，并修复全局默认角色被旧记录覆盖的问题。

### 变更与优化

- **AI 响应速度与输出纯净度优化**：复用模型 HTTP 客户端连接池、并行化推理前数据库读取、将显式记忆提取移出主回复链路异步执行；自动剥离偶发泄露到正文中的 `[AI 回复信息: {...}]` 元数据标记。
- **统一悬浮保存条与「对话设置」渐进式披露重构**：全站配置页统一采用液态玻璃悬浮保存条（支持 `⌘S / Ctrl+S`、零布局抖动）；重构「对话设置」合并默认用户与群组配额（Web 平台自动隐藏群组配额）、折叠低频与高级投递参数，并提供「省流保守 / 均衡推荐 / 深度任务」三档策略预设。

## v0.0.19（2026-12-22）

### 变更与优化

- **后端抽离独立 `nuono-agent` crate 与依赖门禁加固**：将多轮推理编排、工具调度、记忆图谱与睡眠整理执行引擎从 `nuono-app` 抽离为独立 `crates/nuono-agent`，阻断 Agent 改动对 `nuono-storage`、`nuono-plugin`、`nuono-adapter` 的级联重编，并在 `xtask architecture` 中补齐双向依赖门禁；同步移除 `nuono-server` 与 `nuono-core` 残留的历史兼容转发壳。
- **后端核心模块全面模块化**：将 `run`、`account_merge`、`jobs`、`config`、`event_kernel`、`bot`、`plugin`、`source_build`、`platform_identities`、`handler` 等 17 处大文件按职责拆分为清晰子模块与独立测试模块，全仓 18 个 crate 超过 1,500 行的生产文件全部清零。
- **管理后台 WASM 体积瘦身与 6-Crate Workspace 重构**：外置英文词表按需加载并开启不可变强缓存、收敛 `locale_ui` 单态化；抽取 `use_query` 与强类型 API、按业务域拆分为 6 个 Cargo Workspace crate（`dashboard-kit` / `dashboard-ai` / `dashboard-plugins` / `dashboard-database` / `dashboard-ops` + 宿主壳），所有前端模块收敛至 1,300 行以内并实现全站 CSS 样式 token 门禁 100% 覆盖。

## v0.0.18（2026-12-21）

### 新增能力

- **统一群/个人记忆体系、上下文压缩与睡眠整理**：新增 `ai_m0005_context_compaction_and_memory_tiers` 与 `ai_m0006_sleep_consolidation_and_persona_evolution` 迁移；统一 Web 与 QQ 为「群 / 个人」作用域模型，支持滑动窗口上下文自动滚动摘要压缩、热记忆与冷记忆分层检索、定时睡眠记忆整理以及角色人格自演进与审核回滚。
- **重排序（Rerank）与外部 Qdrant 向量库**：支持交叉重排序模型二阶段精排及超时静默降级；向量存储支持内置引擎与外部 Qdrant API（云端或自部署）切换，并补齐长期记忆浏览与管理界面。
- **SystemOne 决策门控协议**：新增 `systemone` 接口协议与决策模型能力，在非只读/高风险工具执行前进行毫秒级结构化风险概率评估，超时或异常时自动回退静态权限规则。
- **多模态媒体生成与语音合成（TTS）**：新增内置画图/改图工具（`media.generate_image`，支持 OpenAI 兼容与 Google Gemini / Imagen 协议）与按需发语音工具（`media.speak`，支持 OpenAI 兼容 `/v1/audio/speech`、Fish Audio `/v1/tts` 与 ElevenLabs `/v1/text-to-speech/{voice_id}`），打通 QQ 语音/图片消息与 Web 平台发图上传/粘贴及内联音频播放。

### 变更与优化

- **`data/` 运行目录规范化重构**：统一整理运行目录为 `data/db/`、`data/web/`、`data/assets/`、`data/cache/`、`data/runtime/` 与 `data/plugins/`，移除旧 `data/web-dist`、`data/hub` 与历史兼容分支。
- **模型服务与默认路由体验重构**：将「服务商与模型」重构为按服务商隔离管理的同屏工作台，新增 Fish Audio / ElevenLabs 等快捷预设与模型拉取适配；全面重设计「默认模型与路由」页面，提供实时可视化容灾链、独立判断备用链、降权熔断策略与 2×2 专用能力/健康度网格，并统一 Token 用量展示为 `K / M` 紧凑单位。

## v0.0.17（2026-12-17）

### 新增能力

- **插件「指令即帮助」SDK 与二级图片帮助卡**：在 `nuono-plugin` 新增 `nuono_plugin::help` 帮助卡片声明、皮肤主题、基于 `nuono-canvas` 的图片渲染器与指纹自失效缓存，并提供 `MountedPlugin::with_auto_help` 一键挂载二级帮助菜单；核心指令 `nuono 帮助` 升级为一级图片帮助目录卡，引导查看各插件前缀帮助。
- **消息广播与发送历史**：扩展 `POST /api/messages/send` 支持远程图片地址与本地 Base64 图片附件（允许纯图或图文混发），新增 `GET /api/messages/history` 查询持久化投递记录；管理后台升级为「消息广播」工作台，支持多群勾选批量群发、风控间隔控制、实时进度条、中止与失败项一键重发。
- **三层消息交互策略与指令引用控制**：消息交互设置升级为「单机覆盖 → 平台默认 → 系统兜底」三层继承模型，新增 `quote_reply` 开关（OneBot v11 默认关闭引用原消息，QQ 官方按协议强制开启）；不支持原生按钮的平台发送帮助卡时只发纯图片，不再拼接多余文字。
- **群组删除与退群自动解绑**：新增 `DELETE /api/groups/{group_id}` 事务清理群组及关联插件/授权/配额/角色绑定并保留审计记录；事件内核识别 OneBot `group_decrease` 与 QQ 官方 `group_del_robot` 自动解绑在群机器人。
- **AI 多模态模型配置与统一双轨配额**：新增 `ai_m0003_persona_budgets` 与 `ai_m0004_model_profile` 迁移，扩展模型协议类型、多模态能力、思考等级与并发上限配置；Web 统一纳入平台模型，角色与群组配额支持按次数或 Token 预算控制。

### 修复与优化

- **管理后台全站视觉与交互重构（v0.0.17）**：全站去框降噪与自适应宽屏布局、迁移至 Solar 双色主题图标、升级暖棉纸材质与内置 HSV 调色盘、优化琥珀橙/警示红语义色；重构实时日志、操作审计、机器人抽屉编辑与平台策略、插件商店右侧抽屉及插件紧凑指令列表；移除冗余「指令中心」并将系统核心指令归位至「框架 → 站点设置 → 系统指令」。
- **稳定性与 CI 兼容修复**：修复 `MountedPlugin::with_auto_help` 重复注册裸触发器的问题；统一终端与前端实时日志格式；清理前后端仓库过期 `docs/` 文档；修复 `xtask source-startup` 测试误触发远端前端热更新以及 `windows-gnu` 目标下 `obscura` 特性编译问题。

## v0.0.16（2026-12-14）

### 新增能力

- **前端静态产物解耦与自动热更新**：移出主仓 `nuono-hub/dist` 构建产物，`nuono-server` 启动时自动从 `dist.nuono.win` 检查、SHA-256 校验、安全解压并免重启热切换 WebUI 资源，同时提供 `GET /api/system/web-dist` 与 `POST /api/system/web-dist/sync` 管理接口。
- **联合事务升级与编译故障隔离**：新增 `POST /store/update-all` 实现框架与已装扩展的统一原子升级、游离 HEAD 自动修复与无损回滚；编译失败时通过编译器诊断精确归因到具体扩展，支持一键暂禁不兼容扩展继续升级及后续恢复编译（`POST /store/enable/{id}`）。

## v0.0.15（2026-12-14）

### 新增能力

- **新增纯 Rust 画布库 `crates/nuono-canvas`**：提供二维画布、图像合成、SVG 渲染与文字排版能力，统一替换 `nuono-core`、`nuono-plugin`、`nuono-server` 对 `image` 的直接依赖。
- **扩展 AI 多模型厂商与联网能力**：新增 Anthropic、Gemini 原生协议支持，补充本地网页抓取与多厂商配置及前端图标（Groq、MiMo、Mistral、NVIDIA、Qianfan、StepFun、xAI）。
- **完善角色与身份媒体能力**：增强角色媒体、身份资源上传及 AI 运行相关接口，并同步更新前端构建产物。

## v0.0.14（2026-12-12）

### 新增能力

- **AI 系统端到端升级（流式对话、网页联网工具、Markdown 渲染与渐进式设置）**：
  - **后端流式输出与停止生成**：为 OpenAI Compatible 与 Responses 协议补充流式工具调用增量解析；为网页个人助手开放低风险只读工具与联网搜索/网页读取能力；新增 `GET /api/chat/sessions/{id}/events` SSE 实时事件流与 `POST /api/chat/sessions/{id}/stop` 停止生成接口；网页对话默认每日额度调整为 `0`（不限制）。
  - **网页对话工作台体验升级**：接入 `EventSource` 实时打字机流式草稿与工具状态提示（联网搜索 / 阅读网页 / 调用工具）及断线轮询兜底；抽离公共安全 Markdown 渲染组件，支持流式 Markdown、代码块一键复制、网页来源引用卡片、生成中「停止生成」按钮、回复一键复制与「重新生成」，并重做为圆角面板 + 底部悬浮胶囊输入栏。
  - **AI 导航重组与渐进式设置体验**：侧栏统一为「AI 总览 / 对话 / AI 设置 ▾ / 模型服务 ▾ / 角色与记忆 ▾ / 记录与统计 ▾」；AI 总览改为纯粹总控 + 功能状态直达列表；5 个 AI 设置子页（网页对话、自动回复、联网能力、工具与权限、长期记忆）统一重构为「关闭仅显一行主开关、开启即刻生效并按需展开常用项 + 折叠高级设置」模式，联网能力三卡合一支持就地填写服务商 API Key。
  - **角色管理与用量分析增强**：角色详情支持点击头像/预览区直接上传、多群批量勾选分配（带群头像且与群组管理实时双向同步），统一「默认说话方式」文案为「默认人设」；用量统计页新增原生 SVG 每日柱状图与模型占比分布图。
- **Milky 适配器群组管理与商店注册**：
  - 支持通过 Milky 协议全量拉取群列表并同步群名称、成员管理与机器人归属；新增官方扩展商店条目 `adapter.milky`。

### 修复与优化

- **后端清理与校验增强**：移除废弃 `ConversationManager`、未接线的 `Anthropic`/`Gemini` 枚举分支与冗余字段；拒绝未知 `agent_autonomy` 值并修复历史保留任务的生效判断。
- **全站界面细节修复**：全局禁用多行文本框右下角拖动条；修复角色编辑弹窗底部圆角裁切与群组分配搜索栏间距。

## v0.0.13（2026-12-09）

### 新增能力

- **控制台导航重组与个人中心重构**：
  - 将原先单页堆叠的 `/account` 拆分为 4 个独立子页（`/account` 个人资料、`/account/bindings` 聊天绑定、`/account/preferences` 功能偏好、`/account/security` 账号安全），并在底部 Dock 新增「我的」一级入口。
  - 取消原先杂乱的「消息」Dock 入口，将 8 个页面按职责归位至「日志 / 机器人 / 插件 / 框架」，管理员 Dock 精简回 7 格；将黑名单与过滤规则合并为「拦截与过滤」（`/system/rules`）。
  - 自研液态玻璃风 `DatePicker` 日期选择器（支持年/月/日三级快速跳转并限制生日不晚于当天），将个人资料页「性别」改为统一下拉选项，移除独立「更换头像」按钮改为直接点击头像上传，并按少即是多原则精简全页括号与冗余文案。
  - 重构 Dock 收起与展开交互为 macOS 风格底边滑藏动效 + 下缘 Home Bar 把手 + 低矮贴底磁吸拉片，不占用 Dock 内部槽位、不干扰插件 Dock 入口。

### 修复与优化

- **修复前台/screen 启动时子进程触碰控制终端导致整组进程被挂起（`SIGTTIN`/`SIGTTOU`）**：
  - `nuono-tooling` 启动器在 Unix 下以独立后台进程组（`process_group(0)`）拉起服务工作进程、源码构建命令与 Git 子进程时，显式将标准输入隔离为 `Stdio::null()`，避免插件或外部工具（如 `ffmpeg`）继承 TTY 并在后台进程组中访问终端，导致整个 Nuono 进程组被内核暂停（`T` 状态）并与所有平台及插件连接失联；保留交互式 CLI 救援子命令的终端输入不受影响。
- **修复入站消息过滤规则接口与入库前校验**：
  - `nuono-app` 与 `nuono-server` 为黑名单和过滤规则写入补充参数与正则语法校验（拒绝非法正则、未知模式与空目标 ID，默认 `filter_type = "receive"`），避免非法正则入库后触发 fail-closed 拦截全站入站消息；前端表单同步对齐 `filter_type` 与 `match_mode`（关键词 / 逻辑组合 / 正则表达式）。
- **视觉与样式细节统一**：
  - 统一全站用户头像为圆角矩形与柔和品牌渐变底；修复个人功能偏好卡片 `<fieldset>` 原生边框与卡片间距异常。

## v0.0.12（2026-12-09）

### 新增能力

- **QQ 官方群组管理与信息同步**：
  - 接入 QQ 官方机器人 v2 群资料、群成员分页查询、代发群消息、禁言与移出成员能力；新增 `POST /api/groups/{group_id}/sync-info/{bot_id}` 单群刷新接口，并将一键刷新扩展至在线 QQ 官方机器人，针对 `11253` 接口白名单错误返回明确提示。
- **数据库浏览器增强与非核心表受控清理**：
  - 新增 `POST /api/database/tables/truncate` 与 `POST /api/database/tables/drop` 接口，支持批量清空或删除非核心数据表并在同一事务内同步插件存储台账与审计日志；管理端数据浏览器整合插件键值存储（`nuono_plugin_kv`）浏览/编辑面板、右键菜单与批量管理栏。
- **新发现群组默认开关**：
  - 支持站长配置新同步或首次发言建档群组的默认群内功能开关状态，不影响已有群组配置。

### 修复与优化

- **修复含 NUL/控制字符特殊群名导致读不到群名且群内失效**：
  - 统一在 `ensure_group`、`upsert_synced_group`、`sync_group_display_name`、`rename_group` 与平台群信息解析阶段清洗 `\0` 及 C0/C1 控制字符，避免触发 SQLite/PostgreSQL 约束失败进而阻断入站消息分发；单群同步异常改为记录告警并跳过，不再中断整次群列表同步。
- **群组管理与实时日志界面优化**：
  - 将群组列表的横向来源胶囊条升级为可扩展的「来源」下拉选择器（超 8 项自动开启搜索）；机器人筛选下拉框、操作弹窗与群内机器人标签补齐圆形头像与 QQ 号/ID 展示，彻底解决生产环境重名机器人无法区分的问题。
  - 拉宽实时日志机器人列宽并补充悬停提示，避免账号 ID 被过度截断。
- **底层内存与 WebSocket 发送性能优化**：
  - 引入 `mimalloc` 全局分配器，优化 WebSocket 大帧 64 KiB 分片发送并移除嵌套 `DashMap` 统计开销。

## v0.0.11（2026-12-08）

### 新增能力

- **群内功能一键批量开关**：
  - 后端新增 `POST /api/groups/batch-toggle` 批量切换接口（逐群校验权限与服务门禁），群组列表顶部操作栏新增「一键关闭 / 一键开启」，自动作用于当前筛选范围内的可操作群组并附二次确认弹窗。
- **动态自动备份调度与留存策略**：
  - 自动备份配置新增可自定义「备份间隔（每 N 天）」、「每日执行时间」、「留存天数」与「最少保留份数」，调度器按配置动态计算下次备份与滚动清理；检测 PostgreSQL 备份工具（`pg_dump`/`psql`）缺失时在界面给出明确告警。
- **通用平台身份绑定口令**：
  - 移除绑定向导中强制选择单个机器人的步骤，`POST /api/account/bindings` 直接签发通用一次性口令，发给同平台任意在线机器人（私聊或群聊均可）即可触发认领，由网页端二次核对平台、作用域与账号后确认生效。

### 修复与优化

- **修复非 HTTPS（HTTP + IP）生产环境下全站剪贴板复制失效**：
  - 统一全站 6 处复制入口，在非安全上下文或 `navigator.clipboard` 受限时自动同步回落 `execCommand("copy")`，并修复群号复制失败时误报成功提示的问题。
- **生产部署体验与控制台打磨**：
  - 全新部署尚未产生备份文件时不再在总览误报待处理告警，改为引导开启自动备份；简化备份删除确认弹窗。
  - 修复浏览器长时间挂机回来后侧栏重启按钮误变灰不可点的问题；黑/白名单等列表配置项升级为标签输入组件（`TagInput`）；修正 AI Token 统计页缓存命中率口径；文档站外链更新至 `https://docs.nuono.win`。

## v0.0.10（2026-12-06）

### 新增能力

- **重启秒启与源码构建指纹校验**：
  - 新增工作区源码指纹计算与构建产物清单记录；通过商店安装/更新插件或手动预编译后，重启指令会直接校验并复用已就绪的最新二进制产物，跳过重复 `cargo build`，大幅缩短重启停机时间。
- **插件逐项开放权限（个人 / 群双维度）**：
  - 新增 `PluginOverrideFieldPolicy` 与对应管理端策略接口，站长可在总开关之外按配置项精细控制「允许个人覆盖」与「允许群覆盖」，实现读取过滤、写入拦截（同时放行恢复默认）以及关闭权限后运行时自动回落站点默认。
- **管理端插件详情重构与独立「开放权限」页签**：
  - 将插件详情拆分为职责清晰的 **「使用设置」**（触发规则与作用范围）、**「插件配置」**（纯站点默认值，去除混杂的可调标签）与 **「开放权限」**（总开关、二维逐项开关矩阵、一键全开/全锁，以及折叠收纳的「高级安全 · 授权签发委托」）。

### 修复与优化

- **修复 QQ 官方按钮自带 `@机器人` 无法触发指令的问题**：
  - QQ 官方消息按钮触发的 `GROUP_MESSAGE_CREATE` 会在正文中携带机器人群内 `member_openid`（`<@!openid>`），且 `mentions` 数组中以 `is_you: true` 标记机器人自身。
  - 在官 Q 适配器、`nuono-plugin` SDK（`Event::bot_identity_ids` 与 `inbound_mentions`）及核心接收日志中统一识别 `mentions[].is_you = true`，将其规范化为机器人身份、正确剥离前导 `@机器人` 并消除尾部重复 `@机器人`。

### 破坏性变更（移除冗余字段）

- **移除 `ServicePolicy` 历史冗余匹配字段**：
  - 移除插件服务设置与 `ServicePolicy` 中已废弃的 `force_prefix`、`disable_force_prefix` 与 `alias`（旧「高级匹配设置」），统一只保留支持多值的 `prefix`（命令前缀）。

## v0.0.9（2026-12-04）

### 新增能力

- **模型服务渠道/能力重构与群/个人多周期 Token 配额**：
  - 拆分 `nuono_ai_providers`（渠道）与 `nuono_ai_models`（按对话/嵌入等能力分类），支持按能力分发连接测试，移除旧 `is_default` 与冗余开关，管理端集成 LobeHub 厂商图标并精简侧栏入口。
  - `nuono_ai_usage_events` 新增账号、群组与计费维度，支持群组与个人独立的分钟/小时/日/月 Token 配额控制与排行统计，运行总览升级为消息/Token 双视角趋势图并优化信息层级，数据统计页统一至新 Bento 设计并新增「今天」时间维度。
- **Nuono 框架 Git 版本切换（#17）**：
  - 新增 `GET /api/store/framework/git`、`POST /api/store/framework/git/refresh`、`POST /api/store/framework/git/checkout`，复用统一构建任务账本、失败自动回滚与重启生效流程；管理端在「系统 → 常规设置」及运行环境提供直接入口。
- **实时日志控制台消息过滤（#17）**：
  - 日志流新增「全部日志 / 隐藏收到消息 / 仅触发与动作」过滤模式，可屏蔽未触发动作的普通用户消息噪音，聚焦排查命令、插件、发送回执与告警错误。
- **插件 SDK 跨平台原生身份辅助**：
  - `MessageContext` 新增 `native_sender_id()`，自动读取 `openid` / `user_id` 并回退数字 ID，简化插件跨平台 `@` 发送者写法。

### 修复与优化

- **防止插件更新误判与 `nuono 全部更新` 版本回退（#17）**：
  - 商店更新检测与 `nuono 全部更新` 改为基于 Git 提交祖先关系及语义化版本号判断是否严格落后；本地已领先于商店固定版本的插件不再标记「可更新」，也不会被 `nuono 全部更新` 或在线更新回退到旧版本。
- **移动端 Web 控制台交互修复（#17）**：
  - `HelpTip` 说明气泡改用 Portal 浮层与显式开关状态（带关闭按钮与点击外部关闭），修复手机端浏览器/WebView 自动弹出且无法关闭的问题。
  - 修复插件配置与系统设置保存栏在手机窄屏下不换行导致「保存配置」按钮被挤出视口不可见的问题。
- **QQ 官方与 OneBot v11 协议对齐**：
  - 官 Q 群聊被动回复自动对原发信人 `at`/`mention` 去重并清理前导空格，普通文本出站编码为 `<@!member_openid>`、Markdown 混排转为 `<qqbot-at-user>`；入站补齐 `mentions`、`author.member_nickname`/`member_role` 及消息推送开关事件（`GROUP_MSG_REJECT/RECEIVE`、`C2C_MSG_REJECT/RECEIVE`）。
  - OneBot v11 入站补齐 `record`/`video`/`file` 媒体段规范化与宽容字符串 `message_id` 解析，开启 `send_video` 能力声明。
- **QQ 官方身份绑定范围说明优化（#17）**：
  - 明确提示官 Q 按私聊与群聊分别发放独立 OpenID 的平台机制，并说明同一 Nuono 账号支持绑定多个群聊与私聊。

## v0.0.7（2026-12-03）

### 新增能力

- **纯聊天跨平台账号双向绑定与统一绑定入口**：
  - 新增核心指令 `nuono 绑定`（`nuono bind`）与 `nuono 账号`（`nuono account`），支持免注册 WebUI 在聊天内完成跨平台账号互通（同时支持群聊与私聊）。
  - 绑定采用三步双端防抢码握手：发起端 `nuono 绑定` 签发 8 位防混淆绑定码（5 分钟有效、仅存 SHA-256 哈希）→ 对端 `nuono 绑定 <绑定码>` 认领并展示发起方身份与合并方向预览、下发 6 位确认码 → 发起端本人 `nuono 绑定 确认 <确认码>` 原子完成合并；支持 `nuono 绑定 取消` 随时作废。
  - 明确双活跃账号合并取舍规则：`shadow + shadow` 默认保留发起方并合并数据；`shadow + registered` 强制保留正式账号；`registered + registered` 拒绝纯聊天合并并引导至 Web 控制台。
  - 放开 `IdentityAccess.bound_identities` 对 `shadow` 账号的单身份限制，多平台互绑后的游客账号立即可在插件中读取完整跨平台身份集，且后续在 Web 端注册转正时原地保留 `user_id` 并自动继承全部已绑定平台。
  - 新增 `nuono 账号` 查看当前账号类型与脱敏平台列表、`nuono 账号 解绑 <序号>` 安全解绑指定平台（游客仅剩最后一个平台身份时防锁死拒绝解绑）。
  - Web 控制台平台绑定/注册口令同步统一为 `<系统前缀> 绑定 <32位口令>`（默认 `nuono 绑定 <32位口令>`），由 `CoreCommandId::Bind` 统一承接，移除旧的裸 `绑定 <32位口令>` 独立路径。
- **强类型通知事件（`NoticeKind`）派发管线**：
  - 将领域模型中的 `DomainEventKind::Notice` 重构为 `#[non_exhaustive]` 强类型枚举 `NoticeKind`，首批覆盖 `BotJoined`、`BotLeft`、`MemberJoined`、`MemberLeft`、`Poke`，以及透传长尾通知的 `Custom { kind, data, raw }`。
  - 在 `DomainEvent` 补齐 `target: Option<IdentityRef>` 语义字段，配合既有 `actor` 与 `conversation`，并在插件 SDK `Event` 上提供 `notice_kind()`、`actor_identity()`、`target_identity()`、`conversation_ref()`、`operator_id_str()`、`target_id_str()`。
  - 管线分流：`Notice` 事件严格仅经过 `Filter`（群启用/黑名单）→ `PluginHost`（仅派发给显式订阅的插件）→ `EventPublish`（发布 `EventType::NoticeReceived`，不写入 `message_history`），绕过 `WaitSession`、`CoreCommands`、命令前缀路由、`TriggerDispatch` 与 `AgentRuntime`。
  - OneBot v11 适配器接入 `group_increase` / `group_decrease` / `friend_add` / `notify.poke`（其余长尾通知走 `Custom`）；QQ 官方适配器接入 `GROUP_ADD_ROBOT` / `GROUP_DEL_ROBOT` / `FRIEND_ADD` / `FRIEND_DEL`（映射为 `BotJoined` / `BotLeft`）。
- **引用消息快照与跨平台消息反查**：
  - 为 `MessageSegment::Reply` 与 `UnifiedSegment::Reply` 增加可选快照字段 `text: Option<String>`、`sender_id: Option<String>` 与 `images: Vec<FileSource>`（运行时投影为 `reply.data.images`），供原包自带引用正文/图片的平台零开销填充，并与当前消息的顶层 `Image` 段隔离。
  - QQ 官方适配器接入 `message_type=103` 引用消息解析（从 `message_scene.ext` 的 `ref_msg_idx`、`message_reference` 与 `msg_elements` 自动提取引用 ID、文本与被引用图片）。
  - 新增跨平台 `Bot::get_message(&route, message_id: &str) -> Result<MessageLookup>`（返回 `MessageLookup::Available(FetchedMessage)` 或 `MessageLookup::Unsupported`）：OneBot 自动映射至 `get_msg`，不支持反查的平台（如 QQ 官方）显式返回 `MessageLookup::Unsupported`。

### 破坏性变更（升级必读）

1. **移除旧接口 `Bot::get_msg(i64)`**：请统一迁移至跨平台 `Bot::get_message(&route, message_id: &str)`，并显式处理 `MessageLookup::Available(msg)` 与 `MessageLookup::Unsupported`。
2. **`PluginDescriptor` 默认事件过滤器由 `PluginEventFilter::ALL` 收紧为 `PluginEventFilter::MESSAGES`**：
   - 纯消息插件无需改动，天然避免误收新增的 `Notice` 通知事件；
   - 需要接收通知事件的插件，请在 `Plugin::describe()` 中显式声明 `.event_filter(PluginEventFilter::MESSAGES | PluginEventFilter::NOTICES)`（或 `PluginEventFilter::NOTICES`）。
3. **`DomainEventKind::Notice` 升级为 `DomainEventKind::Notice(NoticeKind)`**：直接模式匹配领域事件 `Notice` 的内部代码或自定义适配器需同步适配新枚举（`#[non_exhaustive]`，建议保留 `_` 分支）。
4. **Web 控制台绑定验证口令统一纳入系统前缀指令**：一次性绑定/注册口令格式由旧的 `绑定 <32位十六进制码>` 统一为 `<系统前缀> 绑定 <32位十六进制码>`（默认 `nuono 绑定 <32位十六进制码>`），旧裸前缀路径已移除。
5. **`nuono-plugin` SDK 错误类型与演进收口**：`Event::delivery_locale_scope()` 与 `Event::message_target()` 返回值由 `anyhow::Result` 统一收口为 `NuonoResult`（调用处使用 `?` 向上传递到 `anyhow::Result` 时兼容，显式类型标注处需同步调整）；`FetchedMessage` 标记为 `#[non_exhaustive]`，外部模式匹配需保留 `..`。
