//! Bangumi API 与 SQLite 缓存实体模型（对应 `shared/api/types.ts`）。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::serde_helpers::null_default;

/// Bangumi 条目封面多尺寸 URL。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BangumiImage {
    #[serde(default, deserialize_with = "null_default")]
    pub large: String,
    #[serde(default, deserialize_with = "null_default")]
    pub common: String,
    #[serde(default, deserialize_with = "null_default")]
    pub medium: String,
    #[serde(default, deserialize_with = "null_default")]
    pub small: String,
    #[serde(default, deserialize_with = "null_default")]
    pub grid: String,
}

/// Bangumi 条目评分分布。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rating {
    #[serde(default, deserialize_with = "null_default")]
    pub total: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub count: BTreeMap<String, u32>,
    #[serde(default, deserialize_with = "null_default")]
    pub score: f64,
}

/// Infobox 数组型字段中的单项（`{ "v": "..." }`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfoboxListEntry {
    #[serde(default, deserialize_with = "null_default")]
    pub v: String,
}

/// Infobox 字段值：既可能是纯字符串，也可能是 `{ v }` 列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InfoboxValue {
    Text(String),
    List(Vec<InfoboxListEntry>),
}

impl Default for InfoboxValue {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

/// 条目 Infobox 键值对。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfoboxItem {
    #[serde(default, deserialize_with = "null_default")]
    pub key: String,
    #[serde(default, deserialize_with = "null_default")]
    pub value: InfoboxValue,
}

/// 条目标签。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectTag {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub count: u32,
}

/// Bangumi 条目类型（`1`=书籍、`2`=动画、`3`=音乐、`4`=游戏、`6`=三次元）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "u32", into = "u32")]
pub enum SubjectType {
    Book,
    Anime,
    Music,
    Game,
    Real,
    Other(u32),
}

impl Default for SubjectType {
    fn default() -> Self {
        Self::Other(0)
    }
}

impl SubjectType {
    pub fn as_u32(self) -> u32 {
        match self {
            Self::Book => 1,
            Self::Anime => 2,
            Self::Music => 3,
            Self::Game => 4,
            Self::Real => 6,
            Self::Other(code) => code,
        }
    }

    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Book => Some("书籍"),
            Self::Anime => Some("动画"),
            Self::Music => Some("音乐"),
            Self::Game => Some("游戏"),
            Self::Real => Some("三次元"),
            Self::Other(_) => None,
        }
    }

    pub fn label_or_empty(self) -> &'static str {
        self.label().unwrap_or("")
    }
}

impl From<u32> for SubjectType {
    fn from(value: u32) -> Self {
        match value {
            1 => Self::Book,
            2 => Self::Anime,
            3 => Self::Music,
            4 => Self::Game,
            6 => Self::Real,
            other => Self::Other(other),
        }
    }
}

impl From<SubjectType> for u32 {
    fn from(value: SubjectType) -> Self {
        value.as_u32()
    }
}

/// Bangumi 收藏状态（`1`=想看、`2`=看过、`3`=在看、`4`=搁置、`5`=抛弃）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CollectionType {
    Wish = 1,
    Collect = 2,
    Doing = 3,
    OnHold = 4,
    Dropped = 5,
}

impl CollectionType {
    pub const ALL: [Self; 5] = [
        Self::Wish,
        Self::Collect,
        Self::Doing,
        Self::OnHold,
        Self::Dropped,
    ];

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Wish),
            2 => Some(Self::Collect),
            3 => Some(Self::Doing),
            4 => Some(Self::OnHold),
            5 => Some(Self::Dropped),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Wish => "想看",
            Self::Collect => "看过",
            Self::Doing => "在看",
            Self::OnHold => "搁置",
            Self::Dropped => "抛弃",
        }
    }
}

impl Serialize for CollectionType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.as_u8())
    }
}

impl<'de> Deserialize<'de> for CollectionType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CollectionType;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an integer collection type between 1 and 5")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                u8::try_from(value)
                    .ok()
                    .and_then(CollectionType::from_u8)
                    .ok_or_else(|| E::custom(format!("invalid collection type: {value}")))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u8::try_from(value)
                    .ok()
                    .and_then(CollectionType::from_u8)
                    .ok_or_else(|| E::custom(format!("invalid collection type: {value}")))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// 每日放送返回的子条目信息（`/calendar`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubjectSmall {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub url: String,
    #[serde(rename = "type", default)]
    pub subject_type: SubjectType,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name_cn: String,
    #[serde(default, deserialize_with = "null_default")]
    pub summary: String,
    #[serde(default, deserialize_with = "null_default")]
    pub air_date: String,
    #[serde(default, deserialize_with = "null_default")]
    pub air_weekday: u8,
    #[serde(default, deserialize_with = "null_default")]
    pub images: BangumiImage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<Rating>,
    #[serde(default, deserialize_with = "null_default")]
    pub rank: u32,
}

/// Bangumi 条目详情 / 收藏内嵌精简条目。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Subject {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name_cn: String,
    #[serde(rename = "type", default)]
    pub subject_type: SubjectType,
    #[serde(default, deserialize_with = "null_default")]
    pub images: BangumiImage,
    #[serde(
        default,
        alias = "short_summary",
        deserialize_with = "null_default"
    )]
    pub summary: String,
    #[serde(default, deserialize_with = "null_default")]
    pub eps: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub total_episodes: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub rating: Rating,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, deserialize_with = "null_default")]
    pub rank: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_weekday: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<SubjectTag>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infobox: Option<Vec<InfoboxItem>>,
}

impl From<&SubjectSmall> for Subject {
    fn from(small: &SubjectSmall) -> Self {
        Self {
            id: small.id,
            name: small.name.clone(),
            name_cn: small.name_cn.clone(),
            subject_type: small.subject_type,
            images: small.images.clone(),
            summary: small.summary.clone(),
            eps: 0,
            total_episodes: 0,
            rating: small.rating.clone().unwrap_or_default(),
            score: None,
            rank: small.rank,
            date: small.air_date.clone(),
            air_date: None,
            air_weekday: Some(small.air_weekday),
            tags: None,
            infobox: None,
        }
    }
}

/// 放送星期元信息。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Weekday {
    #[serde(default, deserialize_with = "null_default")]
    pub en: String,
    #[serde(default, deserialize_with = "null_default")]
    pub cn: String,
    #[serde(default, deserialize_with = "null_default")]
    pub ja: String,
    pub id: u8,
}

/// `/calendar` 每日放送分组。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CalendarItem {
    pub weekday: Weekday,
    #[serde(default, deserialize_with = "null_default")]
    pub items: Vec<SubjectSmall>,
}

/// 用户头像多尺寸 URL。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAvatar {
    #[serde(default, deserialize_with = "null_default")]
    pub large: String,
    #[serde(default, deserialize_with = "null_default")]
    pub medium: String,
    #[serde(default, deserialize_with = "null_default")]
    pub small: String,
}

/// Bangumi 当前登录用户信息（`/v0/me`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: u64,
    pub username: String,
    #[serde(default, deserialize_with = "null_default")]
    pub nickname: String,
    #[serde(default, deserialize_with = "null_default")]
    pub avatar: UserAvatar,
    #[serde(default, deserialize_with = "null_default")]
    pub sign: String,
    #[serde(default, deserialize_with = "null_default")]
    pub user_group: u32,
}

/// 用户单条收藏记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserCollection {
    #[serde(default, deserialize_with = "null_default")]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub tags: Vec<String>,
    pub subject: Subject,
    pub subject_id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub vol_status: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub ep_status: u32,
    #[serde(default)]
    pub subject_type: SubjectType,
    #[serde(rename = "type")]
    pub collection_type: CollectionType,
    #[serde(default, deserialize_with = "null_default")]
    pub rate: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub private: bool,
}

/// 分页响应包装。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagedResponse<T> {
    #[serde(default)]
    pub data: Vec<T>,
    #[serde(default, deserialize_with = "null_default")]
    pub total: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub limit: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub offset: u32,
}

/// 搜索接口响应（`/v0/search/subjects`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub data: Vec<Subject>,
    #[serde(default, deserialize_with = "null_default")]
    pub total: u32,
}

/// 关联人物头像 URL。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonImages {
    #[serde(default, deserialize_with = "null_default")]
    pub large: String,
    #[serde(default, deserialize_with = "null_default")]
    pub medium: String,
    #[serde(default, deserialize_with = "null_default")]
    pub small: String,
    #[serde(default, deserialize_with = "null_default")]
    pub grid: String,
}

/// 条目关联制作人员（`/v0/subjects/{id}/persons`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedPerson {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    pub person_type: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<PersonImages>,
    #[serde(default, deserialize_with = "null_default")]
    pub relation: String,
    #[serde(default, deserialize_with = "null_default")]
    pub career: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub short_summary: String,
}

pub type Person = RelatedPerson;

/// 条目关联条目（OP/ED/OST/续作等，`/v0/subjects/{id}/subjects`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectRelation {
    pub id: u64,
    #[serde(rename = "type", default)]
    pub subject_type: SubjectType,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name_cn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<BangumiImage>,
    #[serde(default, deserialize_with = "null_default")]
    pub relation: String,
}

pub type RelatedSubject = SubjectRelation;

/// 关联角色头像 URL。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharacterImages {
    #[serde(default, deserialize_with = "null_default")]
    pub large: String,
    #[serde(default, deserialize_with = "null_default")]
    pub medium: String,
    #[serde(default, deserialize_with = "null_default")]
    pub small: String,
    #[serde(default, deserialize_with = "null_default")]
    pub grid: String,
}

/// 角色关联声优简讯。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonInfo {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    pub person_type: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<PersonImages>,
}

/// 条目关联角色（`/v0/subjects/{id}/characters`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedCharacter {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    pub character_type: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<CharacterImages>,
    #[serde(default, deserialize_with = "null_default")]
    pub relation: String,
    #[serde(default, deserialize_with = "null_default")]
    pub actors: Vec<PersonInfo>,
}

pub type Character = RelatedCharacter;

/// 剧集条目（`/v0/episodes`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub subject_id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name_cn: String,
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    pub ep_type: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub sort: f64,
    #[serde(default, deserialize_with = "null_default")]
    pub ep: f64,
    #[serde(default, deserialize_with = "null_default")]
    pub airdate: String,
    #[serde(default, deserialize_with = "null_default")]
    pub duration: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
}
