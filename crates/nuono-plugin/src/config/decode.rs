use crate::{NuonoError, NuonoResult, Value, serde_json};

/// 读取配置对象映射，确保根节点始终是 JSON 对象。
#[doc(hidden)]
pub fn decode_object(value: &Value) -> NuonoResult<&serde_json::Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| NuonoError::ConfigValidation("配置必须是 JSON 对象".into()))
}

/// 将显式声明为 `encoding = "json_string"` 的字符串数组字段编码为存储层所需的 JSON 字符串格式。
#[doc(hidden)]
pub fn normalize_json_string_lists(value: &mut Value, keys: &[&str]) -> NuonoResult<()> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| NuonoError::ConfigValidation("配置必须是 JSON 对象".into()))?;
    for key in keys {
        let Some(value) = object.get_mut(*key) else {
            continue;
        };
        if let Value::Array(items) = value {
            if items.iter().any(|item| !item.is_string()) {
                return Err(NuonoError::ConfigValidation(format!(
                    "配置字段 {key} 必须是字符串列表"
                )));
            }
            let encoded = serde_json::to_string(items).map_err(|_| {
                NuonoError::ConfigValidation(format!("配置字段 {key} 的字符串列表编码失败"))
            })?;
            *value = Value::String(encoded);
        }
    }
    Ok(())
}

/// 解码配置中的字符串字段。
#[doc(hidden)]
pub fn decode_string(object: &serde_json::Map<String, Value>, key: &str) -> NuonoResult<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置字段 {key} 必须是字符串")))
}

/// 解码配置中的布尔字段。
#[doc(hidden)]
pub fn decode_bool(object: &serde_json::Map<String, Value>, key: &str) -> NuonoResult<bool> {
    object
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置字段 {key} 必须是布尔值")))
}

/// 解码配置中的标准整数字段，并在超出目标整数宽度时返回明确校验错误。
#[doc(hidden)]
pub fn decode_int<T>(object: &serde_json::Map<String, Value>, key: &str) -> NuonoResult<T>
where
    T: TryFrom<i64> + TryFrom<u64>,
{
    let value = object
        .get(key)
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置缺少字段 {key}")))?;
    if let Some(number) = value.as_i64() {
        return T::try_from(number)
            .map_err(|_| NuonoError::ConfigValidation(format!("配置字段 {key} 超出允许整数范围")));
    }
    if let Some(number) = value.as_u64() {
        return T::try_from(number)
            .map_err(|_| NuonoError::ConfigValidation(format!("配置字段 {key} 超出允许整数范围")));
    }
    Err(NuonoError::ConfigValidation(format!(
        "配置字段 {key} 必须是整数"
    )))
}

/// 供派生宏按目标类型解码 `f32`/`f64` 配置字段的内部适配契约。
#[doc(hidden)]
pub trait DecodeConfigFloat: Sized {
    fn from_config_f64(value: f64, key: &str) -> NuonoResult<Self>;
}

impl DecodeConfigFloat for f64 {
    fn from_config_f64(value: f64, key: &str) -> NuonoResult<Self> {
        if value.is_finite() {
            Ok(value)
        } else {
            Err(NuonoError::ConfigValidation(format!(
                "配置字段 {key} 必须是有限数字"
            )))
        }
    }
}

impl DecodeConfigFloat for f32 {
    fn from_config_f64(value: f64, key: &str) -> NuonoResult<Self> {
        let narrowed = value as f32;
        if narrowed.is_finite() {
            Ok(narrowed)
        } else {
            Err(NuonoError::ConfigValidation(format!(
                "配置字段 {key} 超出允许浮点范围"
            )))
        }
    }
}

/// 解码配置中的浮点数字段（支持 `f32` 与 `f64`）。
#[doc(hidden)]
pub fn decode_float<T: DecodeConfigFloat>(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> NuonoResult<T> {
    let value = object
        .get(key)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置字段 {key} 必须是有限数字")))?;
    T::from_config_f64(value, key)
}

/// 解码配置中的原生字符串列表字段。
#[doc(hidden)]
pub fn decode_string_list(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> NuonoResult<Vec<String>> {
    let items = object
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置字段 {key} 必须是字符串列表")))?;
    items
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                NuonoError::ConfigValidation(format!("配置字段 {key} 列表项必须是字符串"))
            })
        })
        .collect()
}

/// 解码显式声明为 `encoding = "json_string"` 的字符串列表字段（兼容 JSON 字符串存储与原生数组输入）。
#[doc(hidden)]
pub fn decode_json_string_list(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> NuonoResult<Vec<String>> {
    let value = object
        .get(key)
        .ok_or_else(|| NuonoError::ConfigValidation(format!("配置缺少字段 {key}")))?;
    match value {
        Value::String(encoded) => serde_json::from_str::<Vec<String>>(encoded).map_err(|_| {
            NuonoError::ConfigValidation(format!("配置字段 {key} 必须是 JSON 编码的字符串列表"))
        }),
        Value::Array(_) => decode_string_list(object, key),
        _ => Err(NuonoError::ConfigValidation(format!(
            "配置字段 {key} 必须是 JSON 编码的字符串列表"
        ))),
    }
}
