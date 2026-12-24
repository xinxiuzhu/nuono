//! 界面主题偏好设置的 HTTP 接口（首次启动时会自动从旧版 `theme_config.toml` 导入一次初始配置）。
use crate::api::input::ApiJson as Json;
use crate::{AppState, api::ApiResponse};
use axum::extract::State;
use nuono_app::preferences::{ThemeConfig, ThemeService, ThemeStore};
pub(crate) async fn initialize(
    db: &nuono_runtime::db::Database,
    paths: &nuono_runtime::core::Paths,
) -> nuono_runtime::error::Result<()> {
    if let Some(config) = db.load_theme().await? {
        config.validate()?;
        return Ok(());
    }
    let path = paths.data.join("theme_config.toml");
    let seed = match tokio::fs::read_to_string(&path).await {
        Ok(content) => toml::from_str(&content).map_err(|e| {
            nuono_runtime::error::NuonoError::ConfigLoad(format!("{}: {e}", path.display()))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ThemeConfig::default(),
        Err(error) => {
            return Err(nuono_runtime::error::NuonoError::ConfigLoad(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    ThemeService::new(db).initialize(&seed).await?;
    Ok(())
}
pub async fn get_theme(State(state): State<AppState>) -> crate::api::ApiReply<ThemeConfig> {
    match ThemeService::new(&state.db).get().await {
        Ok(config) => ApiResponse::ok(config),
        Err(error) => ApiResponse::from_err(&error),
    }
}
pub async fn save_theme(
    State(state): State<AppState>,
    Json(body): Json<ThemeConfig>,
) -> crate::api::ApiReply<()> {
    match ThemeService::new(&state.db).save(&body).await {
        Ok(()) => ApiResponse::ok(()),
        Err(error) => ApiResponse::from_err(&error),
    }
}
pub fn router() -> axum::Router<AppState> {
    axum::Router::new().route("/theme", axum::routing::get(get_theme).post(save_theme))
}
