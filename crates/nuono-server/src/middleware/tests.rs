use super::{
    PluginWebRequirement, client_connection, is_public_api_request, is_setup_write_request,
    logout_needs_csrf_check, management_request_needs_session, plugin_web_requirement,
    plugin_web_target, route_capability,
};
use axum::http::Method;
use nuono_runtime::auth::{Capability, Role};
use nuono_runtime::plugin::PluginWebAccessPolicy;

#[test]
fn logout_keeps_session_exemption_but_carries_csrf_check() {
    // 公开豁免不变：会话可能已过期，登出仍必须能清 Cookie。
    assert!(is_public_api_request(&Method::POST, "/api/auth/logout"));
    // 但启用管理认证时，登出这一状态变更要过 CSRF 双提交校验。
    assert!(logout_needs_csrf_check(
        true,
        &Method::POST,
        "/api/auth/logout"
    ));
    // 本机无认证模式没有可劫持的会话，不校验（否则无 Cookie 的匿名登出会被 403）。
    assert!(!logout_needs_csrf_check(
        false,
        &Method::POST,
        "/api/auth/logout"
    ));
    // 其它方法/路径不触发。
    assert!(!logout_needs_csrf_check(
        true,
        &Method::GET,
        "/api/auth/logout"
    ));
    assert!(!logout_needs_csrf_check(
        true,
        &Method::POST,
        "/api/auth/login"
    ));
    assert!(!logout_needs_csrf_check(
        true,
        &Method::POST,
        "/api/auth/logout/extra"
    ));
    assert!(!logout_needs_csrf_check(
        true,
        &Method::POST,
        "/api/auth/logoutx"
    ));
}

#[test]
fn native_activity_identifiers_always_require_a_staff_session() {
    for path in ["/api/statistics", "/api/statistics/"] {
        assert_eq!(
            route_capability(&Method::GET, path),
            Capability::ViewObservability
        );
        assert!(management_request_needs_session(
            false,
            &Method::GET,
            path,
            PluginWebAccessPolicy::ManageRuntime,
        ));
    }
    assert!(Role::Owner.has(Capability::ViewObservability));
    assert!(Role::Admin.has(Capability::ViewObservability));
    assert!(!Role::User.has(Capability::ViewObservability));
}

#[test]
fn database_connection_editor_always_requires_an_owner_session() {
    for method in [Method::GET, Method::POST] {
        for path in ["/api/config/database", "/api/config/database/"] {
            assert!(!is_public_api_request(&method, path));
            assert_eq!(route_capability(&method, path), Capability::ManageDatabase);
            assert!(management_request_needs_session(
                false,
                &method,
                path,
                PluginWebAccessPolicy::ManageRuntime,
            ));
        }
    }
    assert!(Role::Owner.has(Capability::ManageDatabase));
    assert!(!Role::Admin.has(Capability::ManageDatabase));
    assert!(!Role::User.has(Capability::ManageDatabase));
}

#[test]
fn disabled_admin_auth_still_requires_real_identity_for_account_and_group_routes() {
    for (method, path) in [
        (Method::GET, "/api/account/profile"),
        (Method::GET, "/api/account/avatar"),
        (Method::POST, "/api/account/avatar"),
        (Method::DELETE, "/api/account/avatar"),
        (Method::POST, "/api/auth/password"),
        (Method::GET, "/api/notifications"),
        (Method::POST, "/api/notifications/1/read"),
        (Method::GET, "/api/groups"),
        (Method::GET, "/api/groups/"),
        (Method::POST, "/api/groups/1/toggle"),
        (Method::GET, "/api/groups/1/plugins"),
        (Method::POST, "/api/groups/1/plugins/demo/config"),
        (Method::DELETE, "/api/groups/1/plugins/demo/config"),
    ] {
        assert!(
            management_request_needs_session(
                false,
                &method,
                path,
                PluginWebAccessPolicy::ManageRuntime,
            ),
            "{method} {path} 依赖真实账号，关闭本地管理认证也必须注入已认证身份"
        );
    }
}

#[test]
fn disabled_admin_auth_preserves_anonymous_runtime_and_public_routes() {
    for path in ["/api/system/operations", "/api/stats", "/api/config"] {
        assert!(!management_request_needs_session(
            false,
            &Method::GET,
            path,
            PluginWebAccessPolicy::ManageRuntime,
        ));
        assert!(management_request_needs_session(
            true,
            &Method::GET,
            path,
            PluginWebAccessPolicy::ManageRuntime,
        ));
    }
    for enabled in [false, true] {
        for (method, path) in [
            (Method::GET, "/api/auth/status"),
            (Method::POST, "/api/auth/login"),
            (Method::GET, "/api/setup/status"),
        ] {
            assert!(!management_request_needs_session(
                enabled,
                &method,
                path,
                PluginWebAccessPolicy::ManageRuntime,
            ));
        }
        assert!(!management_request_needs_session(
            enabled,
            &Method::GET,
            "/api/plugin/demo/public",
            PluginWebAccessPolicy::Public,
        ));
    }
}

/// 该路由是否会把普通用户挡在外面。
///
/// 保留这个名字的语义（原来是 `requires_admin_role`）好让下面的用例继续 pin 同一件事：
/// 重构前后「谁进得来」必须逐条一致。现在的实现是查能力再问角色，而不是查白名单。
fn requires_admin_role(method: &Method, path: &str) -> bool {
    !Role::User.has(route_capability(method, path))
}

#[test]
fn plugin_web_target_preserves_exact_plugin_relative_path() {
    assert_eq!(
        plugin_web_target("/api/plugin/wutheringwaves/callback"),
        Some(("wutheringwaves", "/callback".to_string()))
    );
    assert_eq!(
        plugin_web_target("/api/plugin/wutheringwaves"),
        Some(("wutheringwaves", "/".to_string()))
    );
    assert_eq!(plugin_web_target("/api/plugin/"), None);
    assert_eq!(plugin_web_target("/api/plugins/wutheringwaves"), None);
}

#[test]
fn plugin_web_access_policy_maps_to_three_distinct_requirements() {
    use nuono_runtime::plugin::PluginWebAccessPolicy;

    assert_eq!(
        plugin_web_requirement(PluginWebAccessPolicy::Public),
        PluginWebRequirement::Public
    );
    assert_eq!(
        plugin_web_requirement(PluginWebAccessPolicy::Authenticated),
        PluginWebRequirement::Authenticated
    );
    assert_eq!(
        plugin_web_requirement(PluginWebAccessPolicy::ManageRuntime),
        PluginWebRequirement::Capability(Capability::ManageRuntime)
    );
}

#[test]
fn untrusted_peer_cannot_spoof_client_address_or_https() {
    let headers = axum::http::HeaderMap::from_iter([
        (
            "x-forwarded-for".parse().unwrap(),
            "203.0.113.9".parse().unwrap(),
        ),
        (
            "x-forwarded-proto".parse().unwrap(),
            "https".parse().unwrap(),
        ),
    ]);
    let peer = "198.51.100.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    assert_eq!(connection.ip.to_string(), "198.51.100.7");
    assert!(!connection.is_https);
}

#[test]
fn trusted_proxy_can_forward_client_address_and_https() {
    let headers = axum::http::HeaderMap::from_iter([
        (
            "forwarded".parse().unwrap(),
            "for=203.0.113.9;proto=https".parse().unwrap(),
        ),
        (
            "x-forwarded-for".parse().unwrap(),
            "198.51.100.99".parse().unwrap(),
        ),
    ]);
    let peer = "10.0.0.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    assert_eq!(connection.ip.to_string(), "203.0.113.9");
    assert!(connection.is_https);
}

#[test]
fn malformed_trusted_proxy_headers_fall_back_to_peer_address() {
    let headers = axum::http::HeaderMap::from_iter([(
        "forwarded".parse().unwrap(),
        "for=_hidden;proto=http".parse().unwrap(),
    )]);
    let peer = "10.0.0.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    assert_eq!(connection.ip.to_string(), "10.0.0.7");
    assert!(!connection.is_https);
}

/// 追加式代理（nginx 默认行为）会把客户端伪造的 XFF 留在最左侧。
/// 客户端地址必须取最右的非可信 IP，取最左等于让客户端自报地址。
#[test]
fn append_mode_xff_takes_rightmost_untrusted_ip() {
    let headers = axum::http::HeaderMap::from_iter([
        (
            "x-forwarded-for".parse().unwrap(),
            "203.0.113.9, 198.51.100.7".parse().unwrap(),
        ),
        (
            "x-forwarded-proto".parse().unwrap(),
            "https".parse().unwrap(),
        ),
    ]);
    let peer = "10.0.0.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    assert_eq!(connection.ip.to_string(), "198.51.100.7");
    assert!(connection.is_https);
}

/// 转发链上全是可信代理时按无客户端信息处理，回退直连地址。
#[test]
fn fully_trusted_forward_chain_falls_back_to_peer() {
    let headers = axum::http::HeaderMap::from_iter([(
        "x-forwarded-for".parse().unwrap(),
        "10.0.0.8, 10.0.0.9".parse().unwrap(),
    )]);
    let peer = "10.0.0.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    assert_eq!(connection.ip.to_string(), "10.0.0.7");
    assert!(!connection.is_https);
}

/// 多层 Forwarded 链同样从右向左取第一个非可信条目，且协议取自同一条目。
#[test]
fn forwarded_chain_takes_rightmost_untrusted_entry_with_its_proto() {
    let headers = axum::http::HeaderMap::from_iter([(
        "forwarded".parse().unwrap(),
        "for=203.0.113.9;proto=https, for=10.0.0.9;proto=http"
            .parse()
            .unwrap(),
    )]);
    let peer = "10.0.0.7:443".parse().unwrap();
    let connection = client_connection(&headers, Some(peer), &["10.0.0.0/8".to_string()]);
    // 最右的 10.0.0.9 可信，向左找到 203.0.113.9；proto 用同一条目的 https。
    assert_eq!(connection.ip.to_string(), "203.0.113.9");
    assert!(connection.is_https);
}

#[test]
fn public_api_matching_requires_the_expected_method_and_exact_path() {
    assert!(is_public_api_request(&Method::GET, "/api/public/branding"));
    assert!(is_public_api_request(
        &Method::GET,
        "/api/public/branding/logo"
    ));
    assert!(!is_public_api_request(
        &Method::POST,
        "/api/public/branding"
    ));
    assert!(!is_public_api_request(
        &Method::GET,
        "/api/public/branding/logo/extra"
    ));
    assert!(!is_public_api_request(&Method::GET, "/api/account/avatar"));
}

#[test]
fn existing_public_endpoints_keep_only_their_actual_methods() {
    assert!(is_public_api_request(&Method::POST, "/api/auth/login"));
    assert!(!is_public_api_request(&Method::GET, "/api/auth/login"));
}

#[test]
fn retired_workflow_webhooks_have_no_public_authentication_bypass() {
    for path in [
        "/api/sop/webhooks/demo/external",
        "/api/sop/events/ticket.closed/external",
    ] {
        assert!(!is_public_api_request(&Method::POST, path));
        assert!(!is_public_api_request(&Method::GET, path));
    }
}

#[test]
fn setup_status_is_public_but_setup_write_is_not_path_public() {
    // 读状态可以无条件公开：只返回 needs_setup 布尔值。
    assert!(is_public_api_request(&Method::GET, "/api/setup/status"));

    // 写入端点绝不能进入纯路径放行表，否则建号后会留下永久开放的注册口。
    assert!(!is_public_api_request(&Method::POST, "/api/setup"));
}

#[test]
fn setup_write_matcher_is_exact_on_method_and_path() {
    assert!(is_setup_write_request(&Method::POST, "/api/setup"));
    assert!(!is_setup_write_request(&Method::GET, "/api/setup"));
    assert!(!is_setup_write_request(&Method::POST, "/api/setup/status"));
    assert!(!is_setup_write_request(&Method::POST, "/api/setup/extra"));
    assert!(!is_setup_write_request(&Method::POST, "/api/setupx"));
}

#[test]
fn mail_flow_endpoints_are_public_only_on_their_own_method() {
    for path in [
        "/api/auth/register",
        "/api/auth/verify-email",
        "/api/auth/verify-registration-otp",
        "/api/auth/resend-verification",
        "/api/auth/forgot-password",
        "/api/auth/reset-password",
        "/api/account/email/confirm",
    ] {
        assert!(
            is_public_api_request(&Method::POST, path),
            "{path} 应对 POST 公开"
        );
        assert!(
            !is_public_api_request(&Method::GET, path),
            "{path} 不应对 GET 公开"
        );
    }

    assert!(is_public_api_request(
        &Method::GET,
        "/api/auth/registration-status"
    ));
    assert!(!is_public_api_request(
        &Method::POST,
        "/api/auth/registration-status"
    ));
}

#[test]
fn session_bound_account_endpoints_stay_protected() {
    // 发起改邮箱要读当前会话身份，公开它等于让任何人替他人改邮箱。
    assert!(!is_public_api_request(&Method::POST, "/api/account/email"));
    // 建号与列举账号是 owner/admin 专属。
    assert!(!is_public_api_request(&Method::POST, "/api/users"));
    assert!(!is_public_api_request(&Method::GET, "/api/users"));
}

/// 改角色的接口必须先被中间件拦在管理面之外。
///
/// 中间件这一层只认到 `ManageUsers`（admin 也过），「只有 owner 能改角色」由
/// handler 里的 `AssignRoles` 兜。这道测试 pin 的是前半段：普通用户根本进不来。
/// 后半段在 `service::users` 的用例里 —— 两层缺任一层，admin 就能自我提权。
#[test]
fn role_change_route_is_closed_to_plain_users() {
    let cap = route_capability(&Method::PATCH, "/api/users/7/role");
    assert_eq!(cap, Capability::ManageUsers);
    assert!(!Role::User.has(cap));
    assert!(Role::Owner.has(cap));
}

#[test]
fn admin_surface_is_closed_to_plain_users_by_default() {
    // 抽查各类高危管理面：授权是白名单，这些一律要求 admin。
    for (method, path) in [
        (Method::POST, "/api/database/backup"),
        (Method::GET, "/api/database/tables"),
        (Method::GET, "/api/database/catalog"),
        (Method::POST, "/api/database/tables/drop"),
        (
            Method::POST,
            "/api/database/tables/nuono_filter_rules/records",
        ),
        (
            Method::PATCH,
            "/api/database/tables/nuono_filter_rules/records",
        ),
        (
            Method::DELETE,
            "/api/database/tables/nuono_filter_rules/records",
        ),
        (Method::GET, "/api/database/tables/users/schema"),
        (Method::GET, "/api/database/tables/users/rows"),
        (Method::GET, "/api/database/tables/users/export"),
        (Method::GET, "/api/database/backups/example.dump/download"),
        (Method::DELETE, "/api/database/backups/example.dump"),
        (Method::POST, "/api/config"),
        (Method::GET, "/api/config"),
        (Method::GET, "/api/config/message-routes"),
        (Method::GET, "/api/system/info"),
        (Method::GET, "/api/security"),
        (Method::GET, "/api/audit"),
        (Method::GET, "/api/plugins"),
        (Method::GET, "/api/users"),
        (Method::POST, "/api/users"),
        (Method::GET, "/api/logs"),
        (Method::GET, "/api/logs/files"),
        (Method::GET, "/api/logs/files/content"),
        (Method::GET, "/api/bots"),
    ] {
        assert!(
            requires_admin_role(&method, path),
            "{method} {path} 必须要求管理员权限"
        );
    }
}

#[test]
fn user_allowlist_covers_only_own_account_data() {
    for (method, path) in [
        (Method::GET, "/api/auth/status"),
        (Method::POST, "/api/auth/logout"),
        (Method::POST, "/api/auth/password"),
        (Method::GET, "/api/account/profile"),
        (Method::POST, "/api/account/email"),
        (Method::GET, "/api/account/avatar"),
        (Method::POST, "/api/account/avatar"),
        (Method::DELETE, "/api/account/avatar"),
        (Method::GET, "/api/theme"),
        (Method::GET, "/api/public/branding"),
    ] {
        assert!(
            !requires_admin_role(&method, path),
            "{method} {path} 应对普通用户放行"
        );
    }
}

#[test]
fn native_group_controls_require_staff_while_configuration_remains_reachable() {
    assert!(!requires_admin_role(&Method::GET, "/api/groups"));
    for (method, path) in [
        (Method::POST, "/api/groups/123/toggle"),
        (Method::GET, "/api/groups/123/members/bot1"),
        (Method::POST, "/api/groups/123/send/bot1"),
        (Method::POST, "/api/groups/123/ban/bot1"),
        (Method::POST, "/api/groups/123/kick/bot1"),
    ] {
        assert!(
            requires_admin_role(&method, path),
            "{method} {path} 必须要求框架管理员"
        );
    }
}

/// 按群插件设置对客户可达。归属与服务可用性由 service 逐次校验，这里只锁路由可达性。
#[test]
fn group_plugin_routes_are_reachable_by_customers() {
    for (method, path, expected) in [
        (
            Method::GET,
            "/api/groups/123/plugins",
            Capability::ViewGroups,
        ),
        (
            Method::POST,
            "/api/groups/123/plugins/Hello/toggle",
            Capability::ManageGroups,
        ),
        (
            Method::POST,
            "/api/groups/123/plugins/Hello/config",
            Capability::ManageGroups,
        ),
        (
            Method::DELETE,
            "/api/groups/123/plugins/Hello/config",
            Capability::ManageGroups,
        ),
    ] {
        assert!(
            !requires_admin_role(&method, path),
            "{method} {path} 应对普通用户放行"
        );
        assert_eq!(
            route_capability(&method, path),
            expected,
            "{method} {path} 的能力登记与预期不符"
        );
    }

    // 非数字群号（飞书 `oc_` 之类）走同一条分支，不能因为群号不是数字就掉进默认关闭。
    assert_eq!(
        route_capability(&Method::GET, "/api/groups/oc_abc123/plugins"),
        Capability::ViewGroups
    );
}

/// 插件子树不能蹭到既有群路由的规则，既有群路由也不能被插件分支改掉。
///
/// `/plugins/{name}/toggle` 会被 `rest.ends_with("/toggle")` 误吃 —— 两边结论恰好相同，
/// 所以这里逐条 pin 具体能力而不是只 pin「用户能不能进」，否则任一侧被改动都不会亮红。
#[test]
fn group_plugin_paths_and_legacy_group_paths_stay_separated() {
    // 既有映射逐条钉死。
    for (method, path, expected) in [
        (Method::GET, "/api/groups", Capability::ViewGroups),
        (
            Method::POST,
            "/api/groups/123/toggle",
            Capability::ManageAllGroups,
        ),
        (
            Method::GET,
            "/api/groups/123/members/bot1",
            Capability::ManageAllGroups,
        ),
        (
            Method::POST,
            "/api/groups/123/send/bot1",
            Capability::ManageAllGroups,
        ),
        (
            Method::POST,
            "/api/groups/123/ban/bot1",
            Capability::ManageAllGroups,
        ),
        (
            Method::POST,
            "/api/groups/123/kick/bot1",
            Capability::ManageAllGroups,
        ),
        (
            Method::POST,
            "/api/groups/sync/bot1",
            Capability::ManageAllGroups,
        ),
    ] {
        assert_eq!(
            route_capability(&method, path),
            expected,
            "{method} {path} 的既有映射被改动了"
        );
    }

    // 群级插件配置的 DELETE 可达，但群本身的 DELETE 没登记过，必须仍然默认关闭 ——
    // 插件分支只接管 `/{gid}/nuono_plugins/...` 这棵子树。
    assert_eq!(
        route_capability(&Method::DELETE, "/api/groups/123/toggle"),
        Capability::ManageRuntime
    );
    // 全局插件面仍是运维能力，没被群级路由带出可达性。
    assert!(requires_admin_role(&Method::GET, "/api/plugins"));
    assert!(requires_admin_role(
        &Method::POST,
        "/api/plugins/Hello/toggle"
    ));
    assert!(requires_admin_role(
        &Method::POST,
        "/api/plugins/Hello/diagnostics"
    ));
}

/// 单群接口的匹配是分段精确的，更深的路径不能靠后缀或子串蹭进来。
///
/// 这条是加插件路由时发现的既有松动：原实现用 `ends_with("/toggle")`，
/// `/api/groups/123/plugins-extra/Hello/toggle` 因此被放行到了客户侧。
#[test]
fn legacy_group_action_matching_is_segment_exact() {
    for (method, path) in [
        (Method::POST, "/api/groups/123/deep/nested/toggle"),
        (Method::GET, "/api/groups/123/members/bot1/extra"),
        (Method::POST, "/api/groups/123/send/bot1/extra"),
        (Method::POST, "/api/groups/123/togglex"),
        (Method::GET, "/api/groups/123/members/"),
    ] {
        assert_eq!(
            route_capability(&method, path),
            Capability::ManageRuntime,
            "{method} {path} 不是已登记的单群接口，必须默认关闭"
        );
    }
}

/// 插件子树里没登记过的形状一律默认关闭，包括拼错的段名和多出来的层级。
#[test]
fn unregistered_group_plugin_variants_stay_closed() {
    for (method, path) in [
        // 段名拼错：分段精确匹配，子串写法会把它放进来。
        (Method::GET, "/api/groups/123/plugins-extra"),
        (Method::POST, "/api/groups/123/plugins-extra/Hello/toggle"),
        // 动作没登记。
        (Method::POST, "/api/groups/123/plugins/Hello/reset"),
        (Method::POST, "/api/groups/123/plugins"),
        (Method::DELETE, "/api/groups/123/plugins/Hello/toggle"),
        // 层级多了一层。
        (Method::POST, "/api/groups/123/plugins/Hello/config/extra"),
        // 插件名为空。
        (Method::POST, "/api/groups/123/plugins//toggle"),
        // 群号为空。
        (Method::GET, "/api/groups//plugins"),
    ] {
        assert_eq!(
            route_capability(&method, path),
            Capability::ManageRuntime,
            "{method} {path} 未登记时必须默认关闭"
        );
        assert!(
            requires_admin_role(&method, path),
            "{method} {path} 未登记时不能对普通用户放行"
        );
    }
}

#[test]
fn bot_wide_group_sync_stays_admin_only() {
    // 全量同步与新群默认策略都是全局管理操作，没有单群归属可校验，不能交给普通用户。
    assert!(requires_admin_role(&Method::POST, "/api/groups/sync/bot1"));
    assert!(requires_admin_role(&Method::GET, "/api/groups/settings"));
    assert!(requires_admin_role(&Method::PUT, "/api/groups/settings"));
}

#[test]
fn theme_and_branding_writes_stay_admin_only() {
    // 主题和 logo 是全站配置，只读放行、写入收紧。
    assert!(requires_admin_role(&Method::POST, "/api/theme"));
    assert!(requires_admin_role(&Method::POST, "/api/branding/logo"));
    assert!(requires_admin_role(&Method::DELETE, "/api/branding/logo"));
}

#[test]
fn user_allowlist_matching_is_exact() {
    assert!(requires_admin_role(
        &Method::GET,
        "/api/account/profile/extra"
    ));
    assert!(requires_admin_role(&Method::GET, "/api/account/profilex"));
    // 头像放行 GET/POST/DELETE，但父路径 /api/account 不能因此放行。
    assert!(requires_admin_role(&Method::GET, "/api/account"));
}

#[test]
fn public_mail_paths_do_not_leak_via_prefix_or_suffix() {
    // 放行是精确匹配，不能被相邻路径蹭进来。
    assert!(!is_public_api_request(
        &Method::POST,
        "/api/auth/register/extra"
    ));
    assert!(!is_public_api_request(&Method::POST, "/api/auth/registerx"));
    assert!(!is_public_api_request(
        &Method::POST,
        "/api/account/email/confirm/extra"
    ));
    // `/api/account/email/confirm` 公开，但它的父路径不能因此被放行。
    assert!(!is_public_api_request(&Method::POST, "/api/account/email"));
}

/// 未登记的路由必须落到管理能力，也就是默认关闭。
///
/// 这是整套授权最重要的一条。`route_capability` 返回的是 `Capability` 而不是
/// `Option<Capability>`，所以「忘了登记」在类型上就不可能变成「公开」—— 新接口哪怕
/// 一行没写，也只有管理员进得来。这条测试锁住这个兜底不被后人改成放行。
#[test]
fn unregistered_routes_default_to_closed() {
    for path in [
        "/api/something-brand-new",
        "/api/groups/123/unmapped-action",
        "/api/",
    ] {
        assert_eq!(
            route_capability(&Method::POST, path),
            Capability::ManageRuntime,
            "{path} 未登记时必须默认关闭"
        );
        assert!(
            requires_admin_role(&Method::POST, path),
            "{path} 未登记时不能对普通用户放行"
        );
    }
}

/// 能力不只是布尔：同为「管理接口」，用户管理、运维和可观测要能分开。
///
/// 这是换掉布尔白名单的实际收益 —— Stage 7 的 owner 专属操作需要这个区分才能表达。
#[test]
fn management_routes_carry_distinct_capabilities() {
    for path in [
        "/api/logs/files",
        "/api/logs/files/content",
        "/api/logs/files/2026-10-03.log/download",
    ] {
        assert_eq!(
            route_capability(&Method::GET, path),
            Capability::ViewObservability
        );
        assert!(!is_public_api_request(&Method::GET, path));
        assert!(requires_admin_role(&Method::GET, path));
    }
    assert_eq!(
        route_capability(&Method::DELETE, "/api/logs/files/2026-10-03.log"),
        Capability::ManageRuntime
    );
    assert_eq!(
        route_capability(&Method::POST, "/api/users"),
        Capability::ManageUsers
    );
    assert_eq!(
        route_capability(&Method::POST, "/api/database/backup"),
        Capability::ManageDatabase
    );
    assert_eq!(
        route_capability(&Method::GET, "/api/logs"),
        Capability::ViewObservability
    );
    assert_eq!(
        route_capability(&Method::GET, "/api/logs/settings"),
        Capability::ViewObservability
    );
    assert_eq!(
        route_capability(&Method::PATCH, "/api/logs/settings"),
        Capability::ManageRuntime
    );
}

/// 自助接口归属「管自己的账号」，不是任何管理能力。
///
/// 把它们登记成管理能力会让普通用户被自己的账号页挡住 —— 这正是要修的那类错。
#[test]
fn personal_profile_write_uses_authenticated_self_service() {
    assert_eq!(
        route_capability(&Method::PUT, "/api/account/profile"),
        Capability::ManageOwnAccount
    );
    assert!(management_request_needs_session(
        false,
        &Method::PUT,
        "/api/account/profile",
        PluginWebAccessPolicy::ManageRuntime
    ));
    assert!(requires_admin_role(&Method::PUT, "/api/account/profile/2"));
}

#[test]
fn self_service_routes_map_to_own_account_capability() {
    for (method, path) in [
        (Method::GET, "/api/account/profile"),
        (Method::POST, "/api/account/avatar"),
        (Method::POST, "/api/auth/password"),
    ] {
        assert_eq!(
            route_capability(&method, path),
            Capability::ManageOwnAccount,
            "{method} {path} 应归入自助能力"
        );
    }
}

/// `Capability::ALL` 必须真的是全集。
///
/// 它只被穷举测试用，漏加一个变体不会导致编译失败，只会让那些测试假绿。这里用三个角色
/// 的能力并集反查：任何角色持有但 `ALL` 里没有的能力，都是漏登记。
#[test]
fn capability_all_covers_every_granted_capability() {
    for role in [Role::Owner, Role::Admin, Role::User] {
        for capability in role.capabilities() {
            assert!(
                Capability::ALL.contains(capability),
                "{capability} 已授予 {role} 却不在 Capability::ALL 中"
            );
        }
    }
}

/// 管理能力对 owner 必须全开，对普通用户必须全关。
///
/// owner 少任何一项都意味着存在连所有者都做不了的运维动作；用户多任何一项就是越权。
/// 这里只遍历管理能力而不是 `Capability::ALL`：资源能力（`ViewGroups`/`ManageGroups`）
/// 三个角色都持有，它只决定接口可达，跨归属与否由 `Scope` 在 SQL 层决定。
#[test]
fn management_capabilities_are_owner_open_and_user_closed() {
    for capability in [
        Capability::ViewAllGroups,
        Capability::ManageAllGroups,
        Capability::ManageRuntime,
        Capability::ViewObservability,
        Capability::ManageUsers,
        Capability::AssignRoles,
        Capability::ManageDatabase,
    ] {
        assert!(Role::Owner.has(capability), "owner 必须持有 {capability}");
        assert!(!Role::User.has(capability), "普通用户不应持有 {capability}");
    }
}

/// 每个角色都必须能管自己的账号 —— 这是 orion 那个 bug 的根：用户连自己的资料都
/// 得从管理接口进，措辞和权限自然都是管理员视角。
#[test]
fn every_role_can_manage_its_own_account() {
    for role in [Role::Owner, Role::Admin, Role::User] {
        assert!(
            role.has(Capability::ManageOwnAccount),
            "{role} 应能管自己账号"
        );
    }
}

/// 分配角色是 owner 专属：admin 能建 admin 等于任一 admin 可无限自我复制。
#[test]
fn assigning_roles_is_owner_only() {
    assert!(Role::Owner.has(Capability::AssignRoles));
    assert!(!Role::Admin.has(Capability::AssignRoles));
    assert!(!Role::User.has(Capability::AssignRoles));
}

/// 整个数据库与插件键值存储接口仅限站点所有者，管理员和普通用户都不能访问。
#[test]
fn database_routes_are_owner_only() {
    for (method, path) in [
        (Method::GET, "/api/database/tables"),
        (Method::GET, "/api/database/catalog"),
        (Method::POST, "/api/database/tables/drop"),
        (Method::POST, "/api/database/tables/truncate"),
        (Method::GET, "/api/database/backups"),
        (Method::GET, "/api/config/database"),
        (Method::POST, "/api/config/database"),
        (Method::GET, "/api/plugin-debug/plugin-kv"),
        (Method::DELETE, "/api/plugin-debug/plugin-kv"),
        (Method::POST, "/api/plugin-debug/plugin-kv/clear"),
    ] {
        assert_eq!(
            route_capability(&method, path),
            Capability::ManageDatabase,
            "{method} {path} 必须收紧到 ManageDatabase"
        );
    }
    assert!(Role::Owner.has(Capability::ManageDatabase));
    assert!(!Role::Admin.has(Capability::ManageDatabase));
    assert!(!Role::User.has(Capability::ManageDatabase));
}

#[test]
fn webhook_media_and_api_rate_limit_buckets_are_isolated_per_ip() {
    let security = nuono_runtime::config::SecurityConfig {
        rate_limit_per_minute: 2,
        webhook_rate_limit_per_minute: 3,
        ..Default::default()
    };

    let (ingress_key, ingress_limit) =
        super::rate_limit_bucket("/ingress/feishu/bot-1", "203.0.113.10", &security);
    let (legacy_key, legacy_limit) =
        super::rate_limit_bucket("/webhook/feishu", "203.0.113.10", &security);
    let (media_key, media_limit) =
        super::rate_limit_bucket("/media/token-abc", "203.0.113.10", &security);
    let (api_key, api_limit) = super::rate_limit_bucket("/api/status", "203.0.113.10", &security);

    assert_eq!(ingress_key, legacy_key);
    assert_eq!(ingress_limit, 3);
    assert_eq!(legacy_limit, 3);
    assert_eq!(media_limit, 3);
    assert_eq!(api_limit, 2);
    assert_ne!(ingress_key, api_key);
    assert_ne!(media_key, api_key);
    assert_ne!(ingress_key, media_key);

    let limiter = super::RateLimiter::new();
    for _ in 0..3 {
        assert!(limiter.check(&ingress_key, ingress_limit));
    }
    assert!(
        !limiter.check(&ingress_key, ingress_limit),
        "平台回调超过自身阈值后应被拦截"
    );
    assert!(
        limiter.check(&api_key, api_limit),
        "平台回调打满后不应阻断同 IP 的管理接口请求"
    );
    assert!(
        limiter.check(&media_key, media_limit),
        "平台回调打满后不应阻断同 IP 的签名媒体回源"
    );
}
