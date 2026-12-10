//! 待查询播出时间与剧集排期的条目筛选逻辑（对应 `shared/airing-targets.ts`）。

use std::collections::{HashMap, HashSet};

use crate::models::{CalendarItem, UserCollection};

/// 需要向 AniList 查询播出时间的条目摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiringTimeTarget {
    pub subject_id: u64,
    pub name: String,
    pub name_cn: String,
}

/// 筛选结果：包含日历在播、未收录但未看完、全部需查剧集表 ID 与 AniList 查询目标。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AiringSubjectSelection {
    pub airing_ids: Vec<u64>,
    pub stale_airing_ids: Vec<u64>,
    pub all_episode_ids: Vec<u64>,
    pub targets: Vec<AiringTimeTarget>,
}

/// 从 Bangumi `/calendar` 构建 `subject_id -> weekday_id (1..=7)` 映射。
pub fn build_airing_weekday_map(calendar: Option<&[CalendarItem]>) -> HashMap<u64, u8> {
    let mut map = HashMap::new();
    let Some(calendar) = calendar else {
        return map;
    };

    for day in calendar {
        for item in &day.items {
            map.insert(item.id, day.weekday.id);
        }
    }
    map
}

/// 选出需要 AniList 播出时间与 BGM 剧集表的条目。
/// BGM 日历是在播的一级信号；未收录进日历且未看完的条目需要 AniList 二次确认。
pub fn select_airing_subjects(
    collections: &[UserCollection],
    calendar: Option<&[CalendarItem]>,
    watching: bool,
) -> AiringSubjectSelection {
    if !watching {
        return AiringSubjectSelection::default();
    }

    let airing_map = build_airing_weekday_map(calendar);
    let airing_ids: Vec<u64> = collections
        .iter()
        .filter(|item| airing_map.contains_key(&item.subject_id))
        .map(|item| item.subject_id)
        .collect();

    let stale_airing_ids: Vec<u64> = collections
        .iter()
        .filter(|item| !airing_map.contains_key(&item.subject_id))
        .filter(|item| {
            let total = if item.subject.eps > 0 {
                item.subject.eps
            } else {
                item.subject.total_episodes
            };
            total == 0 || item.ep_status < total
        })
        .map(|item| item.subject_id)
        .collect();

    let mut target_set = HashSet::new();
    let mut all_episode_ids = Vec::new();
    for id in airing_ids.iter().chain(stale_airing_ids.iter()).copied() {
        if target_set.insert(id) {
            all_episode_ids.push(id);
        }
    }

    let targets = collections
        .iter()
        .filter(|item| target_set.contains(&item.subject_id) && !item.subject.name.is_empty())
        .map(|item| AiringTimeTarget {
            subject_id: item.subject_id,
            name: item.subject.name.clone(),
            name_cn: item.subject.name_cn.clone(),
        })
        .collect();

    AiringSubjectSelection {
        airing_ids,
        stale_airing_ids,
        all_episode_ids,
        targets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{CollectionType, Subject, SubjectSmall, SubjectType, Weekday};

    fn make_collection(id: u64, name: &str, eps: u32, ep_status: u32) -> UserCollection {
        UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject_id: id,
            subject: Subject {
                id,
                name: name.to_string(),
                name_cn: format!("{name}_cn"),
                subject_type: SubjectType::Anime,
                eps,
                total_episodes: eps,
                ..Default::default()
            },
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type: CollectionType::Doing,
            rate: 0,
            private: false,
        }
    }

    #[test]
    fn returns_empty_when_not_watching() {
        let cols = vec![make_collection(1, "Show", 12, 3)];
        let sel = select_airing_subjects(&cols, None, false);
        assert!(sel.airing_ids.is_empty());
        assert!(sel.stale_airing_ids.is_empty());
        assert!(sel.all_episode_ids.is_empty());
        assert!(sel.targets.is_empty());
    }

    #[test]
    fn separates_calendar_airing_and_stale_incomplete_subjects() {
        let cols = vec![
            make_collection(1, "OnCal", 12, 12),
            make_collection(2, "OffCalUnfinished", 24, 10),
            make_collection(3, "OffCalFinished", 12, 12),
            make_collection(4, "", 0, 0),
        ];
        let cal = vec![CalendarItem {
            weekday: Weekday {
                id: 5,
                ..Default::default()
            },
            items: vec![SubjectSmall {
                id: 1,
                ..Default::default()
            }],
        }];

        let sel = select_airing_subjects(&cols, Some(&cal), true);
        assert_eq!(sel.airing_ids, vec![1]);
        assert_eq!(sel.stale_airing_ids, vec![2, 4]);
        assert_eq!(sel.all_episode_ids, vec![1, 2, 4]);
        assert_eq!(sel.targets.len(), 2);
        assert_eq!(sel.targets[0].subject_id, 1);
        assert_eq!(sel.targets[1].subject_id, 2);
    }
}
