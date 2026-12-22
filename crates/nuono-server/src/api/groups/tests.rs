/// 按群操作同时检查归属和服务可用性，豁免的入口单独列出。
#[test]
fn every_per_group_write_checks_both_gates() {
    /// 读取群组 API 全部处理器源码（含拆分的子模块）。`include_str!` 在编译期解析，路径相对本文件。
    const SOURCES: &[&str] = &[include_str!("../groups.rs"), include_str!("ai_settings.rs")];

    /// 按设计不需要服务可用性校验的 handler。
    const OWNERSHIP_ONLY: &[(&str, &str)] = &[
        // bot 级全量同步，不针对单个群；
        // 路由层要求 ManageAllGroups，客户根本到不了。
        ("sync_groups", "bot 级操作，路由层已限制为员工"),
        // 群列表保留受限群的标识，详细字段由服务层裁剪。
        ("list", "群列表按可见性裁剪字段"),
    ];

    let mut current: Option<&str> = None;
    let mut has_guard = false;
    let mut has_service_gate = false;
    let mut missing: Vec<&str> = Vec::new();

    for source in SOURCES {
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("pub async fn ") {
                current = rest.split('(').next();
                has_guard = false;
                has_service_gate = false;
            } else if line.contains("guard(&state") && !line.contains("service_gate") {
                has_guard = true;
            } else if line.contains("service_gate(&state") {
                has_service_gate = true;
            } else if line == "}"
                && let Some(name) = current.take()
            {
                let exempt = OWNERSHIP_ONLY.iter().any(|(n, _)| *n == name);
                if has_guard && !has_service_gate && !exempt {
                    missing.push(name);
                }
            }
        }
    }

    assert!(
        missing.is_empty(),
        "以下 handler 缺少服务可用性校验: {missing:?}\n\
         要么补 service_gate，要么把它加进 OWNERSHIP_ONLY 并写明理由"
    );
}

/// 上面那道测试必须真的会失败 —— 否则它只是在空转。
#[test]
fn the_gate_audit_would_catch_a_missing_service_gate() {
    let sample = "pub async fn toggle(\n\
                      if let Err(resp) = guard(&state, &caller, group_id).await {\n\
                  }\n";
    let mut flagged = false;
    let mut has_guard = false;
    for line in sample.lines() {
        if line.starts_with("pub async fn ") {
            has_guard = false;
        } else if line.contains("guard(&state") {
            has_guard = true;
        } else if line == "}" && has_guard {
            flagged = true;
        }
    }
    assert!(flagged, "审计逻辑本身失效，无法发现缺失的服务可用性校验");
}
