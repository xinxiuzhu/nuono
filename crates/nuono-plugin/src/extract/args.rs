//! 强类型位置参数游标与多参数解析提取器（[`ParsedArgs`]、[`Rest`]、[`FromArg`]、[`FromCommandArgs`]）。
//!
//! 让插件指令无需手写切片匹配与逐个 `.parse::<T>()` 样板即可安全解析多个位置参数、
//! 可选尾随参数以及包含空格的剩余文本。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;
use std::str::FromStr;

use async_trait::async_trait;

use super::{CommandContext, CommandRejection, CommandResult, FromCommandContext, ParsedArg};

/// 按空白依次读取指令位置参数的只读游标。
#[derive(Debug, Clone)]
pub struct ArgCursor<'a> {
    remaining: &'a str,
    consumed: usize,
}

impl<'a> ArgCursor<'a> {
    /// 从已去首尾空白的原始参数串构造游标。
    #[must_use]
    pub fn new(raw: &'a str) -> Self {
        Self {
            remaining: raw.trim(),
            consumed: 0,
        }
    }

    /// 剩余未解析文本是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remaining.trim_start().is_empty()
    }

    /// 下一个待消费参数的 1 起始序号（用于生成清晰的中文错误提示）。
    #[must_use]
    pub fn next_position(&self) -> usize {
        self.consumed + 1
    }

    /// 查看剩余未消费的原始文本（已去除前导空白），不推进游标。
    #[must_use]
    pub fn peek_rest(&self) -> &'a str {
        self.remaining.trim_start()
    }

    /// 消费下一个以空白分隔的参数词元。
    pub fn next_token(&mut self) -> Option<&'a str> {
        let rest = self.remaining.trim_start();
        if rest.is_empty() {
            self.remaining = "";
            return None;
        }
        self.consumed += 1;
        match rest.find(char::is_whitespace) {
            Some(idx) => {
                let token = &rest[..idx];
                self.remaining = rest[idx..].trim_start();
                Some(token)
            }
            None => {
                self.remaining = "";
                Some(rest)
            }
        }
    }

    /// 消费从当前位置直到结尾的全部剩余文本（保留中间空格，去除首尾空白）。
    pub fn take_rest(&mut self) -> &'a str {
        let rest = self.remaining.trim();
        self.remaining = "";
        if !rest.is_empty() {
            self.consumed += 1;
        }
        rest
    }
}

/// 消费从当前位置直到结尾的剩余全部文本（保留中间空白，适用于原因、留言、查询语句等尾随参数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rest(pub String);

impl Deref for Rest {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 单个位置参数的解析 Trait（供 [`ParsedArgs`] 元组与自定义参数结构体组合使用）。
///
/// 内置支持常见标量（`String`、整数、浮点、`bool`、`char`、IP 地址）、[`Rest`]、
/// [`ParsedArg<T>`]（包装任意自定义 `FromStr` 类型）以及尾随可选参数 [`Option<T>`]。
pub trait FromArg: Sized + Send {
    /// 从参数游标中解析当前位置的值。
    fn parse_arg(cursor: &mut ArgCursor<'_>) -> CommandResult<Self>;
}

fn parse_scalar_token<T: FromStr>(cursor: &mut ArgCursor<'_>) -> CommandResult<T> {
    let pos = cursor.next_position();
    let Some(token) = cursor.next_token() else {
        return Err(CommandRejection::reply(format!("缺少第 {pos} 个参数")));
    };
    token
        .parse::<T>()
        .map_err(|_| CommandRejection::reply(format!("第 {pos} 个参数格式无效: {token}")))
}

macro_rules! impl_from_arg_scalar {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl FromArg for $ty {
                fn parse_arg(cursor: &mut ArgCursor<'_>) -> CommandResult<Self> {
                    parse_scalar_token(cursor)
                }
            }
        )+
    };
}

impl_from_arg_scalar!(
    String, bool, char, i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize, f32, f64,
    IpAddr, Ipv4Addr, Ipv6Addr,
);

impl FromArg for Rest {
    fn parse_arg(cursor: &mut ArgCursor<'_>) -> CommandResult<Self> {
        let pos = cursor.next_position();
        let rest = cursor.take_rest();
        if rest.is_empty() {
            return Err(CommandRejection::reply(format!("缺少第 {pos} 个参数")));
        }
        Ok(Self(rest.to_owned()))
    }
}

impl<T: FromStr + Send> FromArg for ParsedArg<T> {
    fn parse_arg(cursor: &mut ArgCursor<'_>) -> CommandResult<Self> {
        parse_scalar_token::<T>(cursor).map(Self)
    }
}

impl<T: FromArg> FromArg for Option<T> {
    fn parse_arg(cursor: &mut ArgCursor<'_>) -> CommandResult<Self> {
        if cursor.is_empty() {
            return Ok(None);
        }
        T::parse_arg(cursor).map(Some)
    }
}

/// 从整条指令的参数游标中解析复合参数结构（自动为 1–5 元组实现，也支持业务结构体自行实现）。
pub trait FromCommandArgs: Sized + Send {
    /// 从参数游标解析目标类型。
    fn from_command_args(cursor: &mut ArgCursor<'_>) -> CommandResult<Self>;
}

macro_rules! impl_from_command_args_tuple {
    ($($ty:ident),+) => {
        impl<$($ty: FromArg),+> FromCommandArgs for ($($ty,)+) {
            #[expect(non_snake_case, reason = "宏复用泛型类型名作为位置参数局部变量名")]
            fn from_command_args(cursor: &mut ArgCursor<'_>) -> CommandResult<Self> {
                $(
                    let $ty = $ty::parse_arg(cursor)?;
                )+
                Ok(($($ty,)+))
            }
        }
    };
}

impl_from_command_args_tuple!(T1);
impl_from_command_args_tuple!(T1, T2);
impl_from_command_args_tuple!(T1, T2, T3);
impl_from_command_args_tuple!(T1, T2, T3, T4);
impl_from_command_args_tuple!(T1, T2, T3, T4, T5);

/// 强类型多参数提取器。
///
/// 支持直接解构位置元组、可选尾随参数和剩余文本，也支持实现了 [`FromCommandArgs`] 的自定义参数结构体：
///
/// ```rust
/// use nuono_plugin::prelude::*;
///
/// async fn retro_checkin(
///     ParsedArgs((day, count, note)): ParsedArgs<(u32, u32, Option<Rest>)>,
/// ) -> CommandResult<String> {
///     let note = note.map(|r| r.0).unwrap_or_default();
///     Ok(format!("补签 {day} 日 {count} 次 {note}"))
/// }
/// # let _ = CommandGroup::new().command("补签", retro_checkin);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArgs<T>(pub T);

impl<T> Deref for ParsedArgs<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl<S, T> FromCommandContext<S> for ParsedArgs<T>
where
    S: Send + Sync,
    T: FromCommandArgs,
{
    async fn from_command_context(
        ctx: &CommandContext<'_>,
        _state: &S,
    ) -> std::result::Result<Self, CommandRejection> {
        let mut cursor = ArgCursor::new(ctx.args_str());
        T::from_command_args(&mut cursor).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_tuples_optional_trailing_and_rest_text() {
        let mut cursor = ArgCursor::new("12 5  补签 说明  内容 ");
        let (day, count, reason): (u32, u32, Option<Rest>) =
            FromCommandArgs::from_command_args(&mut cursor).unwrap();
        assert_eq!(day, 12);
        assert_eq!(count, 5);
        assert_eq!(reason.as_deref(), Some("补签 说明  内容"));
        assert!(cursor.is_empty());

        let mut short = ArgCursor::new("7 2");
        let (day, count, reason): (u32, u32, Option<Rest>) =
            FromCommandArgs::from_command_args(&mut short).unwrap();
        assert_eq!((day, count), (7, 2));
        assert!(reason.is_none());
    }

    #[test]
    fn reports_missing_and_invalid_positions_clearly() {
        let mut missing = ArgCursor::new("7");
        let err = <(u32, u32) as FromCommandArgs>::from_command_args(&mut missing).unwrap_err();
        let CommandRejection::Reply(msg) = err else {
            panic!("缺参应返回友好回复");
        };
        assert!(msg.contains("第 2 个参数"), "unexpected msg: {msg}");

        let mut bad_optional = ArgCursor::new("7 oops");
        let err = <(u32, Option<u32>) as FromCommandArgs>::from_command_args(&mut bad_optional)
            .unwrap_err();
        let CommandRejection::Reply(msg) = err else {
            panic!("可选参数若已提供但格式错误，应明确提示而非静默当作 None");
        };
        assert!(msg.contains("第 2 个参数"), "unexpected msg: {msg}");
        assert!(msg.contains("oops"), "unexpected msg: {msg}");
    }

    #[test]
    fn supports_custom_from_str_via_parsed_arg_inside_tuple() {
        #[derive(Debug, PartialEq, Eq)]
        enum Region {
            Cn,
            Global,
        }

        impl FromStr for Region {
            type Err = ();
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    "cn" => Ok(Self::Cn),
                    "global" => Ok(Self::Global),
                    _ => Err(()),
                }
            }
        }

        let mut cursor = ArgCursor::new("10001 global");
        let (uid, ParsedArg(region)): (u64, ParsedArg<Region>) =
            FromCommandArgs::from_command_args(&mut cursor).unwrap();
        assert_eq!(uid, 10001);
        assert_eq!(region, Region::Global);
    }
}
