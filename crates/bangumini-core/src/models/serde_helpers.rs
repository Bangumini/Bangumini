//! Serde 反序列化辅助工具（容忍既有 SQLite JSON 缓存中的缺失或 `null` 字段）。

use serde::{Deserialize, Deserializer};

/// 将 JSON 中的 `null` 或缺失字段反序列化为类型默认值 `T::default()`。
pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}
