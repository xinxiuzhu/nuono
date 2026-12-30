//! Nuono 应用层业务契约与抽象端口（与底层数据库存储、HTTP 服务及具体聊天平台实现解耦）。
//!
//! 本 crate 负责跨层共享的业务契约、事件管线编排、权限与准入范围模型、Agent 端口与数据结构以及出站动作校验；
//! 具体的持久化实现由 `nuono-storage` 提供，Agent 执行引擎由 `nuono-agent` 提供，宿主运行时装配由 `nuono-runtime` 与 `nuono-server` 负责。

pub mod action;
pub mod business_runtime;
pub mod media;
pub mod pipeline;
pub mod rich_message;
pub mod transport;

pub mod auth;
pub mod permission;

pub mod settings;

pub mod entitlement;
pub mod plugin_extensions;

pub mod agent;
pub mod ai;
pub mod model_catalog;
pub mod persona;
pub mod persona_card;

pub mod clock;
pub mod log_context;

pub mod adapter;
pub mod bot_instances;
pub mod config_schema;
pub mod config_validation;
pub mod configuration;
pub mod configuration_resources;
pub mod platform;

pub mod legacy_action;

pub mod accounts;
pub mod assistant;
pub mod companion;
pub mod companion_data;
pub mod personal_profile;

pub mod image_output;
pub mod localization;
pub mod message_interactions;
pub mod preferences;

pub mod plugin_data;
pub mod plugin_manifest;
pub mod plugin_role;
pub mod plugin_scope;

pub mod account_security;

pub mod account_registration;

pub mod filter;

pub mod group_authorization;
pub mod groups;

pub mod account_provisioning;

pub mod vector_store;
pub mod web_settings;

pub mod account_merge;
pub mod managed_messages;
pub mod plugin_identity;
pub mod scheduled_tasks;
