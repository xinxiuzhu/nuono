//! Nuono 宿主与部署级扩展接口（L3 扩展层）。
//!
//! 本 crate 面向框架内核与部署级扩展插件，与面向普通业务插件的 [`nuono_plugin`]
//! 物理分离。普通业务插件无需引入此 crate；需要接入部署级准入策略、权限能力、
//! 账号合并或持久化存储清单的扩展插件可按需引入，并通过 [`prelude`] 使用
//! [`PluginDescriptorHostExt`]、[`MountedPluginHostExt`] 与 [`PluginContextHostExt`]。

#![forbid(unsafe_code)]
#![warn(
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::exhaustive_enums,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::allow_attributes_without_reason
)]

use std::sync::Arc;

pub use nuono_app::account_merge::{
    AccountMergeContext, AccountMergeParticipant, AccountMergeRead, AccountMergeTransaction,
    MergeStateRecord, MergeStepSummary, UserMergeParticipant, register_user_merge_participant,
    unregister_user_merge_participant,
};
pub use nuono_app::auth::{
    CapabilityProvider, CapabilityProviderError, Role, extension_capabilities,
    has_extension_capability, set_capability_provider,
};
pub use nuono_app::business_runtime::BusinessGate;
pub use nuono_app::entitlement::ServiceEntitlement;
pub use nuono_app::group_authorization::{
    GroupAuthorization, GroupGrantRequest, PluginGrantDelegation,
};
pub use nuono_app::plugin_extensions::PluginExtensions;
pub use nuono_app::plugin_role::PluginRole;
pub use nuono_domain::database::{DatabaseColumnPolicy, DatabaseFieldType, DatabaseTablePolicy};
pub use nuono_plugin::core::framework_control::{FrameworkControl, FrameworkControlSignal};

/// 插件卸载后仍保留在数据库中的持久化存储清单声明。
pub mod storage_manifest {
    pub use nuono_app::plugin_manifest::{
        AccountMergePolicy, AccountReference, PersistentAsset, PluginStorageDeclaration,
        PluginStorageVersion, PortableManifest, migration_checksum, normalize_table_prefix,
        validate_table_prefix,
    };
}

/// 宿主在开源构建里留空的服务权益判定切点。
///
/// 默认开放群服务与私聊服务并遵循助手设置。部署扩展通过
/// [`PluginDescriptorHostExt::host_extensions`] 与
/// [`MountedPluginHostExt::with_service_entitlement`] 声明实现，由宿主统一管理启停。
/// `set_*` 仅供需要固定到进程结束的嵌入部署使用。
pub mod core_seams {
    pub use nuono_app::entitlement::{
        AllActive, EntitlementDecision, EntitlementRecord, EntitlementUpsert,
        FEATURE_GROUP_BOT_ACCESS, FEATURE_USER_PRIVATE_BOT, FEATURE_USER_WEB_AI,
        GroupEntitlementQuery, SOURCE_BILLING, SOURCE_MANUAL, SOURCE_TRIAL, STATUS_ACTIVE,
        STATUS_REVOKED, SUBJECT_GROUP, SUBJECT_USER, ServiceEntitlement,
        ServiceEntitlementAlreadyRegistered, UserEntitlementQuery, check_group_entitlement,
        check_user_entitlement, has_entitlement_provider, is_group_active, is_user_active,
        requires_assistant_grant, set_service_entitlement,
    };
}

/// 账号角色与能力：框架闭集 + 扩展点注册。
///
/// 插件通过 [`PluginDescriptorHostExt::host_extensions`] 或
/// [`MountedPluginHostExt::with_capabilities`] 声明 [`CapabilityProvider`]，
/// 前端再按能力字符串展示对应入口。未注册时前端拿不到任何扩展能力，入口自然不出现。
pub mod auth {
    pub use nuono_app::auth::{
        CapabilityProvider, CapabilityProviderError, Role, extension_capabilities,
        has_extension_capability, set_capability_provider,
    };
}

/// 由宿主托管的插件配置快照与带前置条件的配置补丁。
pub mod configuration {
    pub use nuono_app::configuration::{
        GroupConfigurationCandidates, OverridePatch, PlatformRoleProof, PluginConfigurationAccess,
        PluginConfigurationSnapshot,
    };
    pub use nuono_app::configuration_resources::{
        ConfigurationResource, ConfigurationResourceDefinition,
    };
}

/// 宿主与部署级扩展声明构造器（面向框架内核或部署级扩展插件，普通业务插件无需使用）。
#[must_use]
pub struct HostExtensionDescriptor {
    pub(crate) plugin_role: PluginRole,
    pub(crate) config_resources: Vec<configuration::ConfigurationResourceDefinition>,
    pub(crate) config_version: i64,
    pub(crate) config_migration: Option<Arc<dyn nuono_app::config_schema::ConfigurationMigration>>,
    pub(crate) storage_declaration: Option<storage_manifest::PluginStorageDeclaration>,
    pub(crate) database_management: Vec<DatabaseTablePolicy>,
    pub(crate) protects_services: bool,
    pub(crate) capabilities: Option<Arc<dyn CapabilityProvider>>,
    pub(crate) account_merge: Option<Arc<dyn AccountMergeParticipant>>,
}

impl std::fmt::Debug for HostExtensionDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostExtensionDescriptor")
            .field("plugin_role", &self.plugin_role)
            .field("config_version", &self.config_version)
            .field("protects_services", &self.protects_services)
            .finish_non_exhaustive()
    }
}

impl Default for HostExtensionDescriptor {
    fn default() -> Self {
        Self {
            plugin_role: PluginRole::Feature,
            config_resources: Vec::new(),
            config_version: 1,
            config_migration: None,
            storage_declaration: None,
            database_management: Vec::new(),
            protects_services: false,
            capabilities: None,
            account_merge: None,
        }
    }
}

impl HostExtensionDescriptor {
    /// 设置插件在宿主中的运行角色（默认 `PluginRole::Feature`，策略管控、运维等基础设施类插件可设为 `PluginRole::Service`）。
    pub fn plugin_role(mut self, role: PluginRole) -> Self {
        self.plugin_role = role;
        self
    }

    /// 声明由宿主托管的配置资源定义。
    pub fn config_resources(
        mut self,
        resources: Vec<configuration::ConfigurationResourceDefinition>,
    ) -> Self {
        self.config_resources = resources;
        self
    }

    /// 设置持久化配置结构版本号。
    pub fn config_version(mut self, version: i64) -> Self {
        self.config_version = version;
        self
    }

    /// 注册配置版本迁移器。
    pub fn config_migration(
        mut self,
        migration: Arc<dyn nuono_app::config_schema::ConfigurationMigration>,
    ) -> Self {
        self.config_migration = Some(migration);
        self
    }

    /// 声明包含表清单与增量 SQL 的持久化存储元数据。
    pub fn storage_declaration(
        mut self,
        declaration: storage_manifest::PluginStorageDeclaration,
    ) -> Self {
        self.storage_declaration = Some(declaration);
        self
    }

    /// 声明可供管理端浏览或维护的数据库表策略。
    pub fn database_management(mut self, policies: Vec<DatabaseTablePolicy>) -> Self {
        self.database_management = policies;
        self
    }

    /// 静态声明本插件提供部署级服务权益策略（确保加载失败或尚未完成挂载时严格 fail-closed）。
    pub fn protects_services(mut self, required: bool) -> Self {
        self.protects_services = required;
        self
    }

    /// 静态绑定扩展权限能力提供者。
    pub fn capabilities(mut self, provider: Arc<dyn CapabilityProvider>) -> Self {
        self.capabilities = Some(provider);
        self
    }

    /// 注册用户账号合并事务参与者。
    pub fn account_merge(mut self, participant: Arc<dyn AccountMergeParticipant>) -> Self {
        self.account_merge = Some(participant);
        self
    }
}

mod private {
    pub trait Sealed {}

    impl Sealed for nuono_plugin::PluginDescriptor {}
    impl Sealed for nuono_plugin::MountedPlugin {}
    impl Sealed for nuono_plugin::PluginContext {}
}

/// 供宿主运行时从 [`nuono_plugin::PluginDescriptor`] 中读取已注册的账号合并参与者。
#[doc(hidden)]
#[must_use]
pub fn account_merge_from_descriptor(
    descriptor: &nuono_plugin::PluginDescriptor,
) -> Option<Arc<dyn AccountMergeParticipant>> {
    descriptor
        .account_merge
        .as_deref()
        .and_then(|slot| slot.downcast_ref::<Arc<dyn AccountMergeParticipant>>())
        .cloned()
}

/// 为 [`nuono_plugin::PluginDescriptor`] 附加 L3 宿主/部署级扩展声明能力。
pub trait PluginDescriptorHostExt: private::Sealed + Sized {
    /// 配置宿主与部署级扩展声明（角色、存储清单、表管理策略、权限能力、账号合并等）。
    #[must_use]
    fn host_extensions(
        self,
        configure: impl FnOnce(HostExtensionDescriptor) -> HostExtensionDescriptor,
    ) -> Self;
}

impl PluginDescriptorHostExt for nuono_plugin::PluginDescriptor {
    fn host_extensions(
        mut self,
        configure: impl FnOnce(HostExtensionDescriptor) -> HostExtensionDescriptor,
    ) -> Self {
        let current = HostExtensionDescriptor {
            plugin_role: self.plugin_role,
            config_resources: std::mem::take(&mut self.config_resources),
            config_version: self.config_version,
            config_migration: self.config_migration.take(),
            storage_declaration: self.storage_declaration.take(),
            database_management: std::mem::take(&mut self.database_management),
            protects_services: self.protects_services,
            capabilities: self.capabilities.take(),
            account_merge: self.account_merge.take().and_then(|slot| {
                slot.downcast_ref::<Arc<dyn AccountMergeParticipant>>()
                    .cloned()
            }),
        };
        let next = configure(current);
        self.plugin_role = next.plugin_role;
        self.config_resources = next.config_resources;
        self.config_version = next.config_version;
        self.config_migration = next.config_migration;
        self.storage_declaration = next.storage_declaration;
        self.database_management = next.database_management;
        self.protects_services = next.protects_services;
        self.capabilities = next.capabilities;
        self.account_merge = next
            .account_merge
            .map(|participant| Arc::new(participant) as Arc<dyn std::any::Any + Send + Sync>);
        self
    }
}

/// 为 [`nuono_plugin::MountedPlugin`] 附加运行期服务权益与扩展能力挂载方法。
pub trait MountedPluginHostExt: private::Sealed + Sized {
    /// 绑定运行期服务权益策略提供者。
    #[must_use]
    fn with_service_entitlement(self, entitlement: Arc<dyn ServiceEntitlement>) -> Self;

    /// 绑定运行期扩展权限能力提供者。
    #[must_use]
    fn with_capabilities(self, capabilities: Arc<dyn CapabilityProvider>) -> Self;
}

impl MountedPluginHostExt for nuono_plugin::MountedPlugin {
    fn with_service_entitlement(mut self, entitlement: Arc<dyn ServiceEntitlement>) -> Self {
        self.service_entitlement = Some(entitlement);
        self
    }

    fn with_capabilities(mut self, capabilities: Arc<dyn CapabilityProvider>) -> Self {
        self.capabilities = Some(capabilities);
        self
    }
}

/// 为 [`nuono_plugin::PluginContext`] 附加框架控制信号等宿主特权句柄。
pub trait PluginContextHostExt: private::Sealed {
    /// 获取框架控制信号发送器（如触发宿主重启/关闭信号）。
    #[must_use]
    fn framework_control(&self) -> &FrameworkControl;
}

impl PluginContextHostExt for nuono_plugin::PluginContext {
    fn framework_control(&self) -> &FrameworkControl {
        self.host_framework_control()
    }
}

/// 宿主与部署级扩展插件便捷入口。
pub mod prelude {
    pub use crate::core_seams::{
        EntitlementDecision, FEATURE_GROUP_BOT_ACCESS, FEATURE_USER_PRIVATE_BOT,
        FEATURE_USER_WEB_AI, GroupEntitlementQuery, SOURCE_BILLING, SOURCE_MANUAL, SOURCE_TRIAL,
        STATUS_ACTIVE, STATUS_REVOKED, SUBJECT_GROUP, SUBJECT_USER, ServiceEntitlement,
        UserEntitlementQuery,
    };
    pub use crate::{
        AccountMergeParticipant, BusinessGate, CapabilityProvider, HostExtensionDescriptor,
        MountedPluginHostExt, PluginContextHostExt, PluginDescriptorHostExt, PluginRole, Role,
    };
}
