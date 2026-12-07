//! Nuono 插件 SDK 的派生宏。
//!
//! 仅保留纯数据结构派生宏 `#[derive(ConfigSchema)]`；指令、触发器与 Agent 工具
//! 一律通过纯 Rust 组合 API（`CommandGroup`、`TypedTool`、`MountedPlugin`）显式声明。

use proc_macro::TokenStream;
use syn::parse_macro_input;

mod config_derive;

/// 从具名字段结构体生成配置三件套：`get_schema()`（Dashboard 表单）、
/// `default_value()`（从字段声明提取默认值 JSON）、
/// `from_value(&Value)`（运行时配置反序列化，供 `LiveConfig` 使用）。
///
/// 字段第一行 `///` 会成为 Dashboard label，完整文档成为 description，因此修改字段文档
/// 会改变产品界面文案。支持 `String`、`bool`、标准整数、`f32`/`f64` 和 `Vec<String>`；
/// 其他类型明确报错。`#[config(...)]` 支持默认值与数字范围（`default`、`min`、`max`），
/// 文案与分组（`label`、`description`、`section`、`order`、`unit`、`step`、`placeholder`），以及
/// `required`、`group_scoped`、`user_scoped` 等标记；标记也可显式写为 `true`/`false`。
/// `String` 可声明 `widget = "text"/"textarea"/"password"/"select"`，`bool` 可声明
/// `widget = "boolean"/"switch"`；裸 `password` 是密码框简写。
/// `options = ["a", "b"]`、标签和值的元组数组或返回选项的迭代表达式可用于字符串与列表。
/// `visible_when(key = "enabled", value = true)` 按另一字段的值显示控件。
/// `Vec<String>` 支持 `editor = "tags"/"multiselect"`、`allow_custom` 和
/// `encoding = "native"/"json_string"`；后者在配置存储中使用 JSON 字符串，业务读取仍为 `Vec`。
/// 默认值按 Rust 类型检查；未知、重复或类型不匹配的属性和不支持的 serde 字段映射明确报错。
///
/// 同时实现 SDK 的 `ConfigSchema` trait，供 `LiveConfig<T>` 自动解析实时快照。
/// `decode_value` / `from_value` 由派生宏直接按字段解码，无需同时派生 `serde::Deserialize`
/// 或编写 `#[serde(crate = "nuono_plugin::serde")]`；对象中的缺省字段使用声明的默认值，
/// 非对象输入和字段类型错误会返回明确错误。
#[proc_macro_derive(ConfigSchema, attributes(config))]
pub fn derive_config_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::ItemStruct);
    config_derive::expand(&input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}
