# 更新日志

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
