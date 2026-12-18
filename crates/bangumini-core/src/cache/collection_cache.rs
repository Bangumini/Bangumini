//! 收藏列表、日历差分与乐观补丁合并（1:1 对应 `shared/collection-cache.ts` 与 `shared/calendar-cache.ts`）。

use std::collections::{HashMap, HashSet};

use crate::domain::sort_collections::SortedCollection;
use crate::models::{CalendarItem, CollectionType, PagedResponse, SubjectSmall, UserCollection};

/// 离线任务或用户交互产生的局部收藏变更补丁。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionPatch {
    pub ep_status: Option<u32>,
    pub collection_type: Option<CollectionType>,
}

impl CollectionPatch {
    pub fn is_empty(&self) -> bool {
        self.ep_status.is_none() && self.collection_type.is_none()
    }
}

/// 将补丁应用到单条收藏记录并返回新副本。
pub fn apply_collection_patch(
    collection: &UserCollection,
    patch: &CollectionPatch,
) -> UserCollection {
    let mut next = collection.clone();
    if let Some(ep_status) = patch.ep_status {
        next.ep_status = ep_status;
    }
    if let Some(collection_type) = patch.collection_type {
        next.collection_type = collection_type;
    }
    next
}

/// 在分页列表中原地更新或前置插入单条收藏。
pub fn upsert_collection(
    data: &PagedResponse<UserCollection>,
    collection: UserCollection,
) -> PagedResponse<UserCollection> {
    if let Some(idx) = data
        .data
        .iter()
        .position(|item| item.subject_id == collection.subject_id)
    {
        let mut next = data.clone();
        next.data[idx] = collection;
        return next;
    }

    let mut next_items = Vec::with_capacity(data.data.len() + 1);
    next_items.push(collection);
    next_items.extend(data.data.iter().cloned());
    PagedResponse {
        data: next_items,
        total: data.total + 1,
        limit: data.limit,
        offset: data.offset,
    }
}

/// 从分页列表中移除指定 `subject_id`。
pub fn remove_collection(
    data: &PagedResponse<UserCollection>,
    subject_id: u64,
) -> PagedResponse<UserCollection> {
    let Some(idx) = data
        .data
        .iter()
        .position(|item| item.subject_id == subject_id)
    else {
        return data.clone();
    };
    let mut next = data.clone();
    next.data.remove(idx);
    next.total = next.total.saturating_sub(1);
    next
}

/// 按目标分类页过滤更新：匹配该分类则 upsert，否则移除。
pub fn update_collection_list_for_type(
    data: &PagedResponse<UserCollection>,
    collection: &UserCollection,
    collection_type: CollectionType,
) -> PagedResponse<UserCollection> {
    if collection.collection_type == collection_type {
        upsert_collection(data, collection.clone())
    } else {
        remove_collection(data, collection.subject_id)
    }
}

/// 将条目补丁合入指定分类列表；若当前列表不含该条目，可从 `fallback_collection` 投影插入。
pub fn merge_collection_patch_into_list(
    data: &PagedResponse<UserCollection>,
    subject_id: u64,
    patch: &CollectionPatch,
    collection_type: CollectionType,
    fallback_collection: Option<&UserCollection>,
) -> PagedResponse<UserCollection> {
    let source = data
        .data
        .iter()
        .find(|item| item.subject_id == subject_id)
        .or(fallback_collection);
    let Some(source) = source else {
        return data.clone();
    };
    let merged = apply_collection_patch(source, patch);
    if merged.collection_type == collection_type {
        upsert_collection(data, merged)
    } else {
        remove_collection(data, subject_id)
    }
}

/// 保留请求期间产生的本地收藏目标，同时接受服务端的新条目元数据。
pub fn merge_concurrent_collection_changes(
    data: &PagedResponse<UserCollection>,
    original_data: &PagedResponse<UserCollection>,
    live_data: &PagedResponse<UserCollection>,
    collection_type: CollectionType,
) -> PagedResponse<UserCollection> {
    let original_by_id: HashMap<u64, &UserCollection> = original_data
        .data
        .iter()
        .map(|item| (item.subject_id, item))
        .collect();
    let live_by_id: HashMap<u64, &UserCollection> = live_data
        .data
        .iter()
        .map(|item| (item.subject_id, item))
        .collect();

    let mut next = data.clone();
    for &id in original_by_id.keys() {
        if !live_by_id.contains_key(&id) {
            next = remove_collection(&next, id);
        }
    }
    for live in &live_data.data {
        if let Some(original) = original_by_id.get(&live.subject_id)
            && original.collection_type == live.collection_type
            && original.ep_status == live.ep_status
        {
            continue;
        }
        next = merge_collection_patch_into_list(
            &next,
            live.subject_id,
            &CollectionPatch {
                ep_status: Some(live.ep_status),
                collection_type: Some(live.collection_type),
            },
            collection_type,
            Some(live),
        );
    }
    next
}

/// 识别本地（乐观任务、worker 确认）与刷新起点不一致的条目 ID。
pub fn get_local_collection_change_ids(
    original_data: &PagedResponse<UserCollection>,
    live_data: &PagedResponse<UserCollection>,
) -> HashSet<u64> {
    let mut changed = HashSet::new();
    let live_by_id: HashMap<u64, &UserCollection> = live_data
        .data
        .iter()
        .map(|item| (item.subject_id, item))
        .collect();

    for original in &original_data.data {
        match live_by_id.get(&original.subject_id) {
            Some(live)
                if live.collection_type == original.collection_type
                    && live.ep_status == original.ep_status => {}
            _ => {
                changed.insert(original.subject_id);
            }
        }
    }

    let original_ids: HashSet<u64> = original_data
        .data
        .iter()
        .map(|item| item.subject_id)
        .collect();
    for live in &live_data.data {
        if !original_ids.contains(&live.subject_id) {
            changed.insert(live.subject_id);
        }
    }
    changed
}

/// 收藏列表增量对比结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionListDiff {
    pub data: PagedResponse<UserCollection>,
    pub changed: bool,
    pub added_ids: Vec<u64>,
    pub changed_ids: Vec<u64>,
    pub removed_ids: Vec<u64>,
    pub changed_items: Vec<UserCollection>,
}

/// 服务端列表与当前快照的逐条对比；`complete=false`（仅首页）时不推断删除。
pub fn diff_collection_list(
    current: Option<&PagedResponse<UserCollection>>,
    incoming: &PagedResponse<UserCollection>,
    complete: bool,
) -> CollectionListDiff {
    let Some(current) = current else {
        return CollectionListDiff {
            data: incoming.clone(),
            changed: !incoming.data.is_empty() || incoming.total != 0,
            added_ids: incoming.data.iter().map(|item| item.subject_id).collect(),
            changed_ids: Vec::new(),
            removed_ids: Vec::new(),
            changed_items: incoming.data.clone(),
        };
    };

    let current_by_id: HashMap<u64, &UserCollection> = current
        .data
        .iter()
        .map(|item| (item.subject_id, item))
        .collect();
    let mut seen = HashSet::new();
    let mut added_ids = Vec::new();
    let mut changed_ids = Vec::new();
    let mut changed_items = Vec::new();
    let mut data = Vec::with_capacity(incoming.data.len());

    for item in &incoming.data {
        seen.insert(item.subject_id);
        match current_by_id.get(&item.subject_id) {
            None => {
                added_ids.push(item.subject_id);
                changed_items.push(item.clone());
                data.push(item.clone());
            }
            Some(&previous) if previous == item => {
                data.push(previous.clone());
            }
            Some(_) => {
                changed_ids.push(item.subject_id);
                changed_items.push(item.clone());
                data.push(item.clone());
            }
        }
    }

    let removed_ids = if complete {
        current
            .data
            .iter()
            .filter(|item| !seen.contains(&item.subject_id))
            .map(|item| item.subject_id)
            .collect()
    } else {
        Vec::new()
    };

    let merged_data = if complete {
        data
    } else {
        let mut combined = data;
        combined.extend(
            current
                .data
                .iter()
                .filter(|item| !seen.contains(&item.subject_id))
                .cloned(),
        );
        combined
    };

    let order_changed = !complete
        && (merged_data.len() != current.data.len()
            || merged_data
                .iter()
                .zip(current.data.iter())
                .any(|(a, b)| a.subject_id != b.subject_id));

    let changed = !added_ids.is_empty()
        || !changed_ids.is_empty()
        || !removed_ids.is_empty()
        || order_changed
        || current.total != incoming.total;

    let result_data = if changed {
        PagedResponse {
            data: merged_data,
            total: incoming.total,
            limit: incoming.limit,
            offset: incoming.offset,
        }
    } else {
        current.clone()
    };

    CollectionListDiff {
        data: result_data,
        changed,
        added_ids,
        changed_ids,
        removed_ids,
        changed_items,
    }
}

/// 每日放送日历对比结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CalendarDiff {
    pub calendar: Vec<CalendarItem>,
    pub changed: bool,
    pub changed_subjects: Vec<SubjectSmall>,
}

/// 对比服务端日历与内存快照，仅返回新增或变化的预览条目。
pub fn diff_calendar(
    current: Option<&[CalendarItem]>,
    incoming: &[CalendarItem],
) -> CalendarDiff {
    let Some(current) = current else {
        return CalendarDiff {
            calendar: incoming.to_vec(),
            changed: true,
            changed_subjects: incoming.iter().flat_map(|d| d.items.iter().cloned()).collect(),
        };
    };

    if current == incoming {
        return CalendarDiff {
            calendar: current.to_vec(),
            changed: false,
            changed_subjects: Vec::new(),
        };
    }

    let mut current_by_id: HashMap<u64, &SubjectSmall> = HashMap::new();
    for day in current {
        for item in &day.items {
            current_by_id.insert(item.id, item);
        }
    }

    let mut changed_subjects = Vec::new();
    let calendar = incoming
        .iter()
        .map(|day| CalendarItem {
            weekday: day.weekday.clone(),
            items: day
                .items
                .iter()
                .map(|item| match current_by_id.get(&item.id) {
                    Some(&prev) if prev == item => prev.clone(),
                    _ => {
                        changed_subjects.push(item.clone());
                        item.clone()
                    }
                })
                .collect(),
        })
        .collect();

    CalendarDiff {
        calendar,
        changed: true,
        changed_subjects,
    }
}

/// 仅对比收藏分类与进度是否变化（忽略排期变动）。
pub fn has_collection_state_changed(
    previous: &[SortedCollection],
    next: &[SortedCollection],
) -> bool {
    if previous.len() != next.len() {
        return true;
    }
    let prev_by_id: HashMap<u64, &UserCollection> = previous
        .iter()
        .map(|item| (item.collection.subject_id, &item.collection))
        .collect();
    for item in next {
        let Some(&prev) = prev_by_id.get(&item.collection.subject_id) else {
            return true;
        };
        if prev.collection_type != item.collection.collection_type
            || prev.ep_status != item.collection.ep_status
        {
            return true;
        }
    }
    false
}
