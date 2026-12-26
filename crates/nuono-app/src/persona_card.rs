//! SillyTavern / Chara Card（v1 / v2 / v3）角色卡解析器：
//! 支持直接导入 `.json` 文本卡或携带 `chara` / `ccv3` 元数据块的 `.png` 图片角色卡，
//! 自动提取角色名、简介、人设提示词与内嵌世界书（`character_book` → `PersonaLoreEntry`）。

use base64::Engine as _;
use nuono_error::{NuonoError, Result};
use serde_json::Value;

use crate::persona::{
    MAX_LOREBOOK_CONTENT_BYTES, MAX_LOREBOOK_ENTRIES, MAX_LOREBOOK_KEYWORDS_PER_ENTRY,
    MAX_LOREBOOK_TITLE_BYTES, PersonaInput, PersonaLoreEntry,
};

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_CARD_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SYSTEM_PROMPT_BYTES: usize = 65_536;
const MAX_DESCRIPTION_BYTES: usize = 4_096;

/// 解析完成的角色卡导入结果。
#[derive(Debug, Clone)]
pub struct ParsedCharaCard {
    pub input: PersonaInput,
    pub is_png: bool,
    pub lorebook_count: usize,
    pub warnings: Vec<String>,
}

/// 从原始字节流解析 SillyTavern PNG 或 JSON 角色卡。
pub fn parse_chara_card_bytes(bytes: &[u8]) -> Result<ParsedCharaCard> {
    if bytes.is_empty() {
        return Err(NuonoError::Validation("角色卡文件为空".into()));
    }
    if bytes.starts_with(PNG_SIGNATURE) {
        let json_text = extract_chara_json_from_png(bytes)?;
        let mut parsed = parse_chara_card_json(&json_text)?;
        parsed.is_png = true;
        return Ok(parsed);
    }
    if bytes.len() > MAX_CARD_JSON_BYTES {
        return Err(NuonoError::Validation("角色卡 JSON 文件过大".into()));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        NuonoError::Validation("无法识别角色卡格式，仅支持 PNG 或 UTF-8 JSON".into())
    })?;
    parse_chara_card_json(text)
}

/// 遍历 PNG 块结构，提取 `ccv3` 或 `chara` 文本块中的 Base64 JSON 载荷。
fn extract_chara_json_from_png(bytes: &[u8]) -> Result<String> {
    let mut offset = PNG_SIGNATURE.len();
    let mut ccv3_payload: Option<String> = None;
    let mut chara_payload: Option<String> = None;

    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        let Some(data_end) = data_start.checked_add(length) else {
            return Err(NuonoError::Validation("PNG 角色卡块长度异常".into()));
        };
        let Some(next_offset) = data_end.checked_add(4) else {
            return Err(NuonoError::Validation("PNG 角色卡结构不完整".into()));
        };
        if next_offset > bytes.len() {
            return Err(NuonoError::Validation("PNG 角色卡文件截断或损坏".into()));
        }
        let data = &bytes[data_start..data_end];
        if chunk_type == b"tEXt"
            && let Some((keyword, raw_value)) = parse_png_text_chunk(data)
        {
            match keyword {
                "ccv3" if ccv3_payload.is_none() => {
                    ccv3_payload = Some(raw_value.to_owned());
                }
                "chara" if chara_payload.is_none() => {
                    chara_payload = Some(raw_value.to_owned());
                }
                _ => {}
            }
        } else if chunk_type == b"iTXt"
            && let Some((keyword, raw_value)) = parse_png_itxt_chunk(data)
        {
            match keyword {
                "ccv3" if ccv3_payload.is_none() => {
                    ccv3_payload = Some(raw_value.to_owned());
                }
                "chara" if chara_payload.is_none() => {
                    chara_payload = Some(raw_value.to_owned());
                }
                _ => {}
            }
        }
        if chunk_type == b"IEND" {
            break;
        }
        offset = next_offset;
    }

    let encoded = ccv3_payload.or(chara_payload).ok_or_else(|| {
        NuonoError::Validation("该 PNG 图片中未找到 SillyTavern 角色卡数据（chara / ccv3）".into())
    })?;
    decode_base64_json(&encoded)
}

fn parse_png_text_chunk(data: &[u8]) -> Option<(&str, &str)> {
    let nul = data.iter().position(|&b| b == 0)?;
    let keyword = std::str::from_utf8(&data[..nul]).ok()?;
    let value = std::str::from_utf8(&data[nul + 1..]).ok()?;
    Some((keyword, value))
}

/// 解析未压缩的 PNG `iTXt` 块：`keyword\0 compression_flag(0) compression_method(0) lang\0 translated\0 text`。
fn parse_png_itxt_chunk(data: &[u8]) -> Option<(&str, &str)> {
    let nul = data.iter().position(|&b| b == 0)?;
    let keyword = std::str::from_utf8(&data[..nul]).ok()?;
    let rest = data.get(nul + 1..)?;
    if rest.len() < 2 || rest[0] != 0 {
        return None;
    }
    let after_flags = &rest[2..];
    let lang_nul = after_flags.iter().position(|&b| b == 0)?;
    let after_lang = after_flags.get(lang_nul + 1..)?;
    let trans_nul = after_lang.iter().position(|&b| b == 0)?;
    let text_bytes = after_lang.get(trans_nul + 1..)?;
    let value = std::str::from_utf8(text_bytes).ok()?;
    Some((keyword, value))
}

fn decode_base64_json(encoded: &str) -> Result<String> {
    let compact: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.is_empty() || compact.len() > MAX_CARD_JSON_BYTES * 2 {
        return Err(NuonoError::Validation(
            "PNG 角色卡元数据为空或超出大小限制".into(),
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.as_bytes()))
        .map_err(|_| NuonoError::Validation("PNG 角色卡 Base64 数据解码失败".into()))?;
    if decoded.len() > MAX_CARD_JSON_BYTES {
        return Err(NuonoError::Validation("解码后的角色卡 JSON 过大".into()));
    }
    String::from_utf8(decoded)
        .map_err(|_| NuonoError::Validation("解码后的角色卡数据不是合法 UTF-8 文本".into()))
}

fn pick_str<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_owned()
}

fn clean_text(raw: &str) -> String {
    raw.replace('\0', "").trim().to_owned()
}

fn parse_string_list(value: Option<&Value>) -> Vec<String> {
    let Some(val) = value else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .flat_map(|s| s.split([',', '，']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(s) = val.as_str() {
        return s
            .split([',', '，'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    Vec::new()
}

fn extract_lorebook(data: &Value, warnings: &mut Vec<String>) -> Vec<PersonaLoreEntry> {
    let Some(book) = data.get("character_book").filter(|v| v.is_object()) else {
        return Vec::new();
    };
    let raw_entries: Vec<&Value> = match book.get("entries") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(Value::Object(map)) => map.values().collect(),
        _ => return Vec::new(),
    };

    let mut entries = Vec::new();
    let mut skipped_empty = 0usize;
    let mut truncated_count = 0usize;

    for raw in raw_entries {
        if entries.len() >= MAX_LOREBOOK_ENTRIES {
            truncated_count += 1;
            continue;
        }
        let content = clean_text(pick_str(raw, "content"));
        if content.is_empty() {
            skipped_empty += 1;
            continue;
        }
        let mut keywords = parse_string_list(raw.get("keys").or_else(|| raw.get("key")));
        keywords.extend(parse_string_list(
            raw.get("secondary_keys")
                .or_else(|| raw.get("keysecondary")),
        ));
        let mut dedup_kw = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for kw in keywords {
            let trimmed = clean_text(&kw);
            if trimmed.is_empty() || trimmed.len() > 64 {
                continue;
            }
            if seen.insert(trimmed.to_lowercase()) {
                dedup_kw.push(trimmed);
                if dedup_kw.len() >= MAX_LOREBOOK_KEYWORDS_PER_ENTRY {
                    break;
                }
            }
        }
        if dedup_kw.is_empty() {
            skipped_empty += 1;
            continue;
        }
        let raw_title = pick_str(raw, "comment");
        let raw_title = if raw_title.is_empty() {
            pick_str(raw, "name")
        } else {
            raw_title
        };
        let title = if raw_title.is_empty() {
            truncate_utf8_bytes(&dedup_kw[0], MAX_LOREBOOK_TITLE_BYTES)
        } else {
            truncate_utf8_bytes(&clean_text(raw_title), MAX_LOREBOOK_TITLE_BYTES)
        };
        let enabled = raw
            .get("enabled")
            .and_then(Value::as_bool)
            .or_else(|| raw.get("disable").and_then(Value::as_bool).map(|d| !d))
            .unwrap_or(true);
        let bounded_content = truncate_utf8_bytes(&content, MAX_LOREBOOK_CONTENT_BYTES);
        if bounded_content.len() < content.len() {
            warnings.push(format!("词条「{title}」内容超过 1024 字节，已自动截断"));
        }
        entries.push(PersonaLoreEntry {
            title,
            keywords: dedup_kw,
            content: bounded_content,
            enabled,
        });
    }

    if truncated_count > 0 {
        warnings.push(format!(
            "原世界书条目超过上限（{MAX_LOREBOOK_ENTRIES} 条），已忽略多余的 {truncated_count} 条"
        ));
    }
    if skipped_empty > 0 {
        warnings.push(format!(
            "已跳过 {skipped_empty} 条缺少触发词或正文的空白词条"
        ));
    }
    entries
}

/// 解析 SillyTavern Chara Card v1 / v2 / v3 JSON 文本为 `PersonaInput`。
pub fn parse_chara_card_json(raw_json: &str) -> Result<ParsedCharaCard> {
    let root: Value = serde_json::from_str(raw_json.trim())
        .map_err(|_| NuonoError::Validation("角色卡 JSON 解析失败，请检查文件格式".into()))?;
    let data = root.get("data").filter(|v| v.is_object()).unwrap_or(&root);

    let name = truncate_utf8_bytes(&clean_text(pick_str(data, "name")), 512);
    if name.is_empty() {
        return Err(NuonoError::Validation("角色卡缺少角色名称（name）".into()));
    }

    let mut warnings = Vec::new();
    let card_system = clean_text(pick_str(data, "system_prompt"));
    let card_desc = clean_text(pick_str(data, "description"));
    let personality = clean_text(pick_str(data, "personality"));
    let scenario = clean_text(pick_str(data, "scenario"));
    let mes_example = clean_text(pick_str(data, "mes_example"));
    let first_mes = clean_text(pick_str(data, "first_mes"));
    let creator_notes = clean_text(pick_str(data, "creator_notes"));

    // 组合成结构清晰的明文人设提示词，并替换 SillyTavern 常见 `{{char}}` 占位符。
    let replace_char = |text: &str| text.replace("{{char}}", &name).replace("{{CHAR}}", &name);
    let mut prompt_sections = Vec::new();
    if !card_system.is_empty() {
        prompt_sections.push(replace_char(&card_system));
    }
    if !card_desc.is_empty() {
        prompt_sections.push(format!("【角色设定】\n{}", replace_char(&card_desc)));
    }
    if !personality.is_empty() {
        prompt_sections.push(format!("【性格特点】\n{}", replace_char(&personality)));
    }
    if !scenario.is_empty() {
        prompt_sections.push(format!("【背景与场景】\n{}", replace_char(&scenario)));
    }
    if !mes_example.is_empty() {
        prompt_sections.push(format!("【对话示例】\n{}", replace_char(&mes_example)));
    } else if !first_mes.is_empty() {
        prompt_sections.push(format!("【开场口吻参考】\n{}", replace_char(&first_mes)));
    }

    let assembled_prompt = prompt_sections.join("\n\n");
    let system_prompt = truncate_utf8_bytes(&assembled_prompt, MAX_SYSTEM_PROMPT_BYTES);
    if system_prompt.len() < assembled_prompt.len() {
        warnings.push("角色卡设定总长度超过 64 KB，已自动截断尾部内容".into());
    }

    let summary_source = if !creator_notes.is_empty() {
        creator_notes
    } else if !personality.is_empty() {
        personality
    } else {
        card_desc
    };
    let short_summary: String = replace_char(&summary_source)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect();
    let description = truncate_utf8_bytes(&short_summary, MAX_DESCRIPTION_BYTES);

    let lorebook = extract_lorebook(data, &mut warnings);
    let lorebook_count = lorebook.len();

    let input = PersonaInput {
        name,
        description,
        system_prompt,
        lorebook,
        ..Default::default()
    };
    input.validate()?;

    Ok(ParsedCharaCard {
        input,
        is_png: false,
        lorebook_count,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_png_with_text_chunk(keyword: &str, text: &str) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        let mut chunk_data = keyword.as_bytes().to_vec();
        chunk_data.push(0);
        chunk_data.extend_from_slice(text.as_bytes());
        out.extend_from_slice(&(chunk_data.len() as u32).to_be_bytes());
        out.extend_from_slice(b"tEXt");
        out.extend_from_slice(&chunk_data);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    #[test]
    fn parses_chara_card_v2_json_with_character_book_lore() {
        let json = r#"{
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": {
                "name": "菲比",
                "description": "{{char}} 是拉古那隐海修会的教士。",
                "personality": "温柔、虔诚、偶尔天然呆",
                "scenario": "在鸣潮交流群里和大家聊天",
                "creator_notes": "鸣潮二游角色卡",
                "character_book": {
                    "entries": [
                        {
                            "comment": "隐海修会",
                            "keys": ["修会", "拉古那"],
                            "content": "隐海修会是拉古那的教团组织，信奉岁主英白拉多。",
                            "enabled": true
                        },
                        {
                            "name": "停用词条",
                            "keys": ["测试"],
                            "content": "默认关闭的条目",
                            "enabled": false
                        }
                    ]
                }
            }
        }"#;
        let parsed = parse_chara_card_bytes(json.as_bytes()).unwrap();
        assert!(!parsed.is_png);
        assert_eq!(parsed.input.name, "菲比");
        assert_eq!(parsed.input.description, "鸣潮二游角色卡");
        assert!(
            parsed
                .input
                .system_prompt
                .contains("菲比 是拉古那隐海修会的教士。")
        );
        assert!(
            parsed
                .input
                .system_prompt
                .contains("温柔、虔诚、偶尔天然呆")
        );
        assert_eq!(parsed.lorebook_count, 2);
        assert_eq!(parsed.input.lorebook[0].title, "隐海修会");
        assert_eq!(parsed.input.lorebook[0].keywords, vec!["修会", "拉古那"]);
        assert!(parsed.input.lorebook[0].enabled);
        assert!(!parsed.input.lorebook[1].enabled);
    }

    #[test]
    fn parses_png_chara_text_chunk_and_rejects_plain_png() {
        let card = r#"{"name":"今汐","description":"今州令尹","personality":"端庄温柔"}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(card.as_bytes());
        let png = build_png_with_text_chunk("chara", &encoded);

        let parsed = parse_chara_card_bytes(&png).unwrap();
        assert!(parsed.is_png);
        assert_eq!(parsed.input.name, "今汐");
        assert!(parsed.input.system_prompt.contains("今州令尹"));

        let plain_png = build_png_with_text_chunk("Software", "nuono");
        assert!(parse_chara_card_bytes(&plain_png).is_err());
    }
}
