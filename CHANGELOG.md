# 更新日志

## 未发布（main）

### 新增能力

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
