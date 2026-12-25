use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 统一路径配置
///
/// 默认路径相对于进程工作目录；嵌入方可通过 with_root 指定部署根目录。
/// 消除代码中硬编码的 "nuono/plugins" 等字符串。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Paths {
    pub root: PathBuf,
    pub plugins: PathBuf,
    pub scripts: PathBuf,
    pub data: PathBuf,
    pub logs: PathBuf,
    pub templates: PathBuf,
    pub web_dist: PathBuf,
}

impl Paths {
    /// 基于仓库根目录的默认路径
    pub fn root() -> Self {
        let root = PathBuf::from(".");
        let data = root.join("data");
        Self {
            plugins: root.join("plugins"),
            scripts: root.join("scripts"),
            web_dist: data.join("web"),
            data,
            logs: root.join("logs"),
            templates: root.join("templates"),
            root,
        }
    }

    /// 基于自定义根目录的路径
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let data = root.join("data");
        Self {
            plugins: root.join("plugins"),
            scripts: root.join("scripts"),
            web_dist: data.join("web"),
            data,
            logs: root.join("logs"),
            templates: root.join("templates"),
            root,
        }
    }

    /// 主数据库与备份所在目录（`data/db`）。
    pub fn db_dir(&self) -> PathBuf {
        self.data.join("db")
    }

    /// 数据库备份目录（`data/db/backups`）。
    pub fn db_backups(&self) -> PathBuf {
        self.db_dir().join("backups")
    }

    /// 受管前端静态资源根目录（`data/web`）。
    pub fn web(&self) -> PathBuf {
        self.data.join("web")
    }

    /// 宿主持久资产根目录（`data/assets`），与插件数据和可清理缓存隔离。
    pub fn assets(&self) -> PathBuf {
        self.data.join("assets")
    }

    /// 控制台自定义壁纸目录（`data/assets/wallpapers`）。
    pub fn wallpapers(&self) -> PathBuf {
        self.assets().join("wallpapers")
    }

    /// 帮助卡片自定义顶图与背景图目录（`data/assets/help-card`）。
    pub fn help_card_assets(&self) -> PathBuf {
        help_card_assets_dir(&self.data)
    }

    /// 用户与机器人头像等身份素材目录（`data/assets/identities`）。
    pub fn identity_assets(&self) -> PathBuf {
        self.assets().join("identities")
    }

    /// 宿主管理的 AI 角色素材目录（`data/assets/personas`），按角色稳定 ID 隔离。
    pub fn persona_assets(&self) -> PathBuf {
        self.assets().join("personas")
    }

    /// 个人助手角色卡素材目录（`data/assets/companions`），按角色卡 ID 隔离。
    pub fn companion_assets(&self) -> PathBuf {
        self.assets().join("companions")
    }

    /// 长期记忆多模态素材目录（`data/assets/memory`），按受控素材 ID 存储。
    pub fn memory_assets(&self) -> PathBuf {
        self.assets().join("memory")
    }

    /// 可随时清理的宿主缓存根目录（`data/cache`）。
    pub fn cache(&self) -> PathBuf {
        self.data.join("cache")
    }

    /// AI 文生图等工具生成的临时媒体缓存目录（`data/cache/media`）。
    pub fn generated_media(&self) -> PathBuf {
        self.cache().join("media")
    }

    /// 运行态锁文件与后台任务工作目录（`data/runtime`）。
    pub fn runtime(&self) -> PathBuf {
        self.data.join("runtime")
    }

    /// 服务进程级独占锁文件路径（`data/runtime/service.lock`）。
    pub fn service_lock(&self) -> PathBuf {
        self.runtime().join("service.lock")
    }

    /// 源码插件构建与升级任务目录（`data/runtime/plugin-jobs`）。
    pub fn plugin_jobs(&self) -> PathBuf {
        self.runtime().join("plugin-jobs")
    }

    /// 所有插件独立数据根目录（`data/plugins`）。
    pub fn plugin_data_root(&self) -> PathBuf {
        self.data.join("plugins")
    }

    pub fn is_reserved_plugin_name(name: &str) -> bool {
        nuono_domain::deployment::is_reserved_plugin_name(name)
    }

    /// 获取指定插件的数据目录（`data/plugins/<插件名>`）。
    pub fn plugin_data(&self, plugin_name: &str) -> PathBuf {
        self.plugin_data_root().join(plugin_name)
    }

    /// 确保数据与日志根目录仅属主可访问（unix 0700；幂等重设历史宽松安装）。
    ///
    /// 明文密钥（`runtime_secrets`、SQLite 整库）的既定安全边界是文件系统权限
    /// （见 `entity/runtime_secrets` 的注释），这里把边界真正建立起来。chmod
    /// 失败只告警不阻断：权限是纵深防御而非功能前提，在特殊文件系统上硬失败
    /// 会把实例锁死在启动。
    pub fn ensure_private_dirs(&self) {
        restrict_private_dir(&self.data);
        restrict_private_dir(&self.logs);
    }
}

/// 根据数据根目录推导帮助卡片自定义素材目录（`data/assets/help-card`）。
pub fn help_card_assets_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("assets").join("help-card")
}

/// 目录不存在则以 0700 创建（连同缺失的父目录）；已存在的真实目录幂等重设为 0700。
///
/// 通过软链接指向的目录不追着 chmod：链接目标可能是部署者与其他服务共享的位置，
/// 静默收紧会破坏别人的写入，此时只依赖部署者自己的权限设置。
#[cfg(unix)]
pub(crate) fn restrict_private_dir(path: &Path) {
    use std::{
        fs, io,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                tracing::debug!(path = %path.display(), "私有目录是软链接，跳过权限收紧");
                return;
            }
            if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
                tracing::warn!(path = %path.display(), %error, "收紧私有目录权限失败");
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Err(error) = builder.create(path) {
                tracing::warn!(path = %path.display(), %error, "创建私有目录失败");
            }
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "检查私有目录状态失败");
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn restrict_private_dir(_path: &Path) {}

impl Default for Paths {
    fn default() -> Self {
        Self::root()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("nuono-paths-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn paths(&self) -> Paths {
            Paths::with_root(&self.0)
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_are_created_and_retightened_at_0700() {
        use std::os::unix::fs::PermissionsExt;
        let root = TestRoot::new();
        let paths = root.paths();
        paths.ensure_private_dirs();
        let mode = |dir: &str| fs::metadata(root.0.join(dir)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("data"), 0o700);
        assert_eq!(mode("logs"), 0o700);

        // 历史宽松安装：已存在的 0755 目录被幂等重设为 0700。
        fs::set_permissions(paths.data.clone(), fs::Permissions::from_mode(0o755)).unwrap();
        paths.ensure_private_dirs();
        assert_eq!(mode("data"), 0o700);

        // 软链接目录不追着 chmod：目标可能是部署者与其他服务共享的位置。
        let shared = root.0.join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.0.join("data-link");
        std::os::unix::fs::symlink(&shared, &link).unwrap();
        restrict_private_dir(&link);
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o755,
            "软链接目标不被收紧"
        );
    }

    #[test]
    fn canonical_data_layout_separates_db_web_assets_cache_runtime_and_plugins() {
        let root = TestRoot::new();
        let paths = root.paths();
        assert!(!paths.data.exists());
        assert_eq!(paths.db_dir(), root.0.join("data/db"));
        assert_eq!(paths.db_backups(), root.0.join("data/db/backups"));
        assert_eq!(paths.web(), root.0.join("data/web"));
        assert_eq!(paths.web_dist, root.0.join("data/web"));
        assert_eq!(paths.assets(), root.0.join("data/assets"));
        assert_eq!(paths.wallpapers(), root.0.join("data/assets/wallpapers"));
        assert_eq!(
            paths.identity_assets(),
            root.0.join("data/assets/identities")
        );
        assert_eq!(paths.persona_assets(), root.0.join("data/assets/personas"));
        assert_eq!(
            paths.companion_assets(),
            root.0.join("data/assets/companions")
        );
        assert_eq!(paths.memory_assets(), root.0.join("data/assets/memory"));
        assert_eq!(paths.cache(), root.0.join("data/cache"));
        assert_eq!(paths.generated_media(), root.0.join("data/cache/media"));
        assert_eq!(paths.runtime(), root.0.join("data/runtime"));
        assert_eq!(
            paths.service_lock(),
            root.0.join("data/runtime/service.lock")
        );
        assert_eq!(paths.plugin_jobs(), root.0.join("data/runtime/plugin-jobs"));
        assert_eq!(
            paths.plugin_data("sample"),
            root.0.join("data/plugins/sample")
        );
        assert!(Paths::is_reserved_plugin_name("db"));
        assert!(Paths::is_reserved_plugin_name("web"));
        assert!(Paths::is_reserved_plugin_name("assets"));
        assert!(Paths::is_reserved_plugin_name("cache"));
        assert!(Paths::is_reserved_plugin_name("runtime"));
        assert!(Paths::is_reserved_plugin_name("plugins"));
    }
}
