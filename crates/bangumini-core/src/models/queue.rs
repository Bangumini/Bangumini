//! 离线收藏同步任务队列模型（兼容 `collection_task_queue` 表与 `src/api/collection-tasks.ts`）。

use serde::{Deserialize, Serialize};

use super::bangumi::CollectionType;

/// SQLite `collection_task_queue.status` 枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersistentCollectionTaskStatus {
    Pending,
    Running,
    Failed,
    Done,
}

/// 离线任务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectionTaskKind {
    #[serde(rename = "set-collection-type")]
    SetCollectionType,
    #[serde(rename = "set-progress")]
    SetProgress,
    #[serde(rename = "complete-progress")]
    CompleteProgress,
}

impl CollectionTaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SetCollectionType => "set-collection-type",
            Self::SetProgress => "set-progress",
            Self::CompleteProgress => "complete-progress",
        }
    }
}

/// 修改收藏分类任务载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCollectionTypeTaskPayload {
    pub username: String,
    #[serde(rename = "subjectId")]
    pub subject_id: u64,
    #[serde(rename = "subjectTitle")]
    pub subject_title: String,
    #[serde(
        rename = "previousType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_type: Option<CollectionType>,
    #[serde(rename = "nextType")]
    pub next_type: CollectionType,
}

/// 更新单集/追番进度任务载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetProgressTaskPayload {
    pub username: String,
    #[serde(rename = "subjectId")]
    pub subject_id: u64,
    #[serde(rename = "subjectTitle")]
    pub subject_title: String,
    #[serde(
        rename = "previousType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_type: Option<CollectionType>,
    #[serde(rename = "targetEp")]
    pub target_ep: u32,
    #[serde(rename = "ensureWatching")]
    pub ensure_watching: bool,
}

/// 一键看完/补齐进度任务载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteProgressTaskPayload {
    pub username: String,
    #[serde(rename = "subjectId")]
    pub subject_id: u64,
    #[serde(rename = "subjectTitle")]
    pub subject_title: String,
    #[serde(
        rename = "previousType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_type: Option<CollectionType>,
    #[serde(rename = "targetEp")]
    pub target_ep: u32,
    #[serde(rename = "totalEp")]
    pub total_ep: u32,
    #[serde(rename = "ensureWatching")]
    pub ensure_watching: bool,
    #[serde(rename = "markWatched")]
    pub mark_watched: bool,
}

/// 队列任务载荷联合类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CollectionTaskPayload {
    CompleteProgress(CompleteProgressTaskPayload),
    SetProgress(SetProgressTaskPayload),
    SetCollectionType(SetCollectionTypeTaskPayload),
}

/// 持久化队列行结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentCollectionTask<T = serde_json::Value> {
    pub id: String,
    pub kind: CollectionTaskKind,
    pub payload: T,
    pub status: PersistentCollectionTaskStatus,
    #[serde(rename = "attemptCount")]
    pub attempt_count: u32,
    #[serde(rename = "lastError")]
    pub last_error: Option<String>,
    #[serde(rename = "runAfter")]
    pub run_after: i64,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "updatedAt")]
    pub updated_at: i64,
}
