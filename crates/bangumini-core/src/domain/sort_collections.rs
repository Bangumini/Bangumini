//! 在看收藏六组分类排序、兴趣权重与标签展示（对应 `shared/sort-collections.ts`）。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Timelike};
use serde::{Deserialize, Serialize};

use crate::models::{CalendarItem, UserCollection};

/// 收藏列表 6 个语义分组（与展示顺序及左侧强调色绑定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortedGroup {
    AiringNotCaught,
    FinishedStarted,
    FinishedUnwatched,
    Completed,
    AiringCaught,
    PreAir,
}

impl SortedGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::AiringNotCaught => "未追上进度",
            Self::FinishedStarted => "完结 · 观看中",
            Self::FinishedUnwatched => "完结 · 未观看",
            Self::AiringCaught => "已追上进度",
            Self::PreAir => "即将开播",
            Self::Completed => "已看完",
        }
    }

    pub fn color(self) -> &'static str {
        match self {
            Self::AiringNotCaught => "#f59e0b",
            Self::FinishedStarted => "#60a5fa",
            Self::FinishedUnwatched => "#94a3b8",
            Self::AiringCaught => "#34d399",
            Self::PreAir => "#e879f9",
            Self::Completed => "#eab308",
        }
    }
}

/// 分组元信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionMeta {
    pub group: SortedGroup,
    pub weekday: u8,
    pub aired_ep: u32,
}

/// 排序后的单条收藏及其分组元信息。
#[derive(Debug, Clone, PartialEq)]
pub struct SortedCollection {
    pub collection: UserCollection,
    pub group: SortedGroup,
    pub weekday: u8,
    pub aired_ep: u32,
}

impl SortedCollection {
    pub fn meta(&self) -> CollectionMeta {
        CollectionMeta {
            group: self.group,
            weekday: self.weekday,
            aired_ep: self.aired_ep,
        }
    }
}

/// 泛型成员存在性抽象，使 `airing_signal_map` 可直接接收任意 `HashMap`/`BTreeMap`/`HashSet`/`BTreeSet`。
pub trait SubjectSignalSet {
    fn contains_subject(&self, subject_id: u64) -> bool;
}

impl<V, S: std::hash::BuildHasher> SubjectSignalSet for HashMap<u64, V, S> {
    fn contains_subject(&self, subject_id: u64) -> bool {
        self.contains_key(&subject_id)
    }
}

impl<V> SubjectSignalSet for BTreeMap<u64, V> {
    fn contains_subject(&self, subject_id: u64) -> bool {
        self.contains_key(&subject_id)
    }
}

impl<S: std::hash::BuildHasher> SubjectSignalSet for HashSet<u64, S> {
    fn contains_subject(&self, subject_id: u64) -> bool {
        self.contains(&subject_id)
    }
}

impl SubjectSignalSet for BTreeSet<u64> {
    fn contains_subject(&self, subject_id: u64) -> bool {
        self.contains(&subject_id)
    }
}

/// 供“未传在播信号集合”场景使用的空信号占位类型。
pub type EmptySignalSet = HashSet<u64>;

/// 星期中文全称（`1`..=`7`）。
pub fn weekday_cn(weekday: u8) -> &'static str {
    match weekday {
        1 => "星期一",
        2 => "星期二",
        3 => "星期三",
        4 => "星期四",
        5 => "星期五",
        6 => "星期六",
        7 => "星期日",
        _ => "",
    }
}

/// 获取本地当前时间的 Bangumi 星期（`1`=周一 .. `7`=周日）。
pub fn get_today_bangumi_weekday() -> u8 {
    Local::now().weekday().number_from_monday() as u8
}

fn get_today_date_key() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// 计算目标星期相对于今天的天数偏移（`0..=6`）。
pub fn weekday_offset(weekday: u8, today: u8) -> u8 {
    ((i32::from(weekday) - i32::from(today)).rem_euclid(7)) as u8
}

fn get_total_ep(c: &UserCollection) -> u32 {
    if c.subject.total_episodes > 0 {
        c.subject.total_episodes
    } else {
        c.subject.eps
    }
}

fn get_known_total_ep(c: &UserCollection) -> Option<u32> {
    if c.subject.total_episodes > 0 {
        Some(c.subject.total_episodes)
    } else if c.subject.eps > 0 {
        Some(c.subject.eps)
    } else {
        None
    }
}

/// 计算在播且未追平条目的兴趣权重。
/// 短篇作品仅凭少量已看集数不应获得过高权重，因此完成度外还加入最多六集的观看深度。
pub fn get_interest_weight(c: &UserCollection) -> Option<f64> {
    let total_episodes = get_known_total_ep(c)?;
    let watched_episodes = f64::from(c.ep_status);
    let completion = (watched_episodes / f64::from(total_episodes)).clamp(0.0, 1.0);
    let watch_depth = (watched_episodes / 6.0).clamp(0.0, 1.0);
    Some(0.75 * completion + 0.25 * watch_depth)
}

fn get_weekday_from_date(date_str: &str) -> u8 {
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
        .map(|d| d.weekday().number_from_monday() as u8)
        .unwrap_or(0)
}

fn get_bangumi_weekday_from_millis_in_tz<Tz: TimeZone>(ms: i64, tz: &Tz) -> u8 {
    DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.with_timezone(tz).weekday().number_from_monday() as u8)
        .unwrap_or(0)
}

/// 从 Unix 时间戳（秒）提取本地当天分钟数（`0..=1439`）。
pub fn get_airing_minutes(airing_at_sec: i64) -> u32 {
    DateTime::from_timestamp(airing_at_sec, 0)
        .map(|dt| {
            let local = dt.with_timezone(&Local);
            local.hour() * 60 + local.minute()
        })
        .unwrap_or(0)
}

/// 计算单条收藏的分组与排期元信息（使用系统本地日期判断开播与否）。
pub fn get_collection_meta<S: SubjectSignalSet>(
    c: &UserCollection,
    airing_map: &HashMap<u64, u8>,
    aired_ep_map: &HashMap<u64, u32>,
    airing_signal_map: Option<&S>,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    airing_state_overrides: Option<&HashMap<u64, bool>>,
) -> CollectionMeta {
    let today_date_key = get_today_date_key();
    get_collection_meta_in_tz(
        c,
        airing_map,
        aired_ep_map,
        airing_signal_map,
        next_airing_at_map,
        airing_state_overrides,
        &today_date_key,
        &Local,
    )
}

/// 可注入日期与时区的分组元信息计算（便于确定性单元测试）。
#[allow(clippy::too_many_arguments)]
pub fn get_collection_meta_in_tz<S: SubjectSignalSet, Tz: TimeZone>(
    c: &UserCollection,
    airing_map: &HashMap<u64, u8>,
    aired_ep_map: &HashMap<u64, u32>,
    airing_signal_map: Option<&S>,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    airing_state_overrides: Option<&HashMap<u64, bool>>,
    today_date_key: &str,
    tz: &Tz,
) -> CollectionMeta {
    let next_airing_at = next_airing_at_map
        .and_then(|m| m.get(&c.subject_id).copied())
        .filter(|&ms| ms != 0);
    let next_airing_weekday = next_airing_at
        .map(|ms| get_bangumi_weekday_from_millis_in_tz(ms, tz))
        .unwrap_or(0);

    let weekday = if next_airing_weekday != 0 {
        next_airing_weekday
    } else if let Some(&w) = airing_map.get(&c.subject_id).filter(|&&w| w != 0) {
        w
    } else if let Some(w) = c.subject.air_weekday.filter(|&w| w != 0) {
        w
    } else if !c.subject.date.is_empty() {
        get_weekday_from_date(&c.subject.date)
    } else {
        0
    };

    let total_ep = get_total_ep(c);
    // BGM 日历为主要在播信号；AniList 仅在 BGM 日历缺失时辅助判定。
    let is_airing = airing_state_overrides
        .and_then(|m| m.get(&c.subject_id).copied())
        .unwrap_or_else(|| {
            airing_map.contains_key(&c.subject_id)
                || airing_signal_map.is_some_and(|s| s.contains_subject(c.subject_id))
        });

    // BGM 剧集数据缺失时保持当前进度，避免网络失败把条目提前推入未追平组。
    let aired_ep = if is_airing {
        aired_ep_map.get(&c.subject_id).copied().unwrap_or(c.ep_status)
    } else {
        total_ep
    };

    let group = if is_airing
        && !c.subject.date.is_empty()
        && c.subject.date.as_str() > today_date_key
    {
        SortedGroup::PreAir
    } else if total_ep > 0 && c.ep_status >= total_ep {
        SortedGroup::Completed
    } else if !is_airing && c.ep_status == 0 {
        SortedGroup::FinishedUnwatched
    } else if is_airing && c.ep_status < aired_ep {
        SortedGroup::AiringNotCaught
    } else if is_airing {
        SortedGroup::AiringCaught
    } else {
        SortedGroup::FinishedStarted
    };

    CollectionMeta {
        group,
        weekday,
        aired_ep,
    }
}

/// 对收藏列表执行 6 组分组与组内排序。
pub fn sort_collections<S: SubjectSignalSet>(
    collections: &[UserCollection],
    calendar: &[CalendarItem],
    today: u8,
    aired_ep_map: &HashMap<u64, u32>,
    airing_signal_map: Option<&S>,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    airing_state_overrides: Option<&HashMap<u64, bool>>,
) -> Vec<SortedCollection> {
    let today_date_key = get_today_date_key();
    sort_collections_in_tz(
        collections,
        calendar,
        today,
        aired_ep_map,
        airing_signal_map,
        next_airing_at_map,
        airing_state_overrides,
        &today_date_key,
        &Local,
    )
}

/// 可注入日期与时区的收藏排序（便于确定性单元测试）。
#[allow(clippy::too_many_arguments)]
pub fn sort_collections_in_tz<S: SubjectSignalSet, Tz: TimeZone>(
    collections: &[UserCollection],
    calendar: &[CalendarItem],
    today: u8,
    aired_ep_map: &HashMap<u64, u32>,
    airing_signal_map: Option<&S>,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    airing_state_overrides: Option<&HashMap<u64, bool>>,
    today_date_key: &str,
    tz: &Tz,
) -> Vec<SortedCollection> {
    let mut airing_map = HashMap::new();
    for day in calendar {
        for item in &day.items {
            airing_map.insert(item.id, day.weekday.id);
        }
    }

    let mut group_i: Vec<(UserCollection, CollectionMeta)> = Vec::new();
    let mut group_iia: Vec<(UserCollection, CollectionMeta)> = Vec::new();
    let mut group_iib: Vec<(UserCollection, CollectionMeta)> = Vec::new();
    let mut group_iii: Vec<(UserCollection, CollectionMeta)> = Vec::new();
    let mut group_iv: Vec<(UserCollection, CollectionMeta)> = Vec::new();
    let mut group_v: Vec<(UserCollection, CollectionMeta)> = Vec::new();

    for c in collections {
        let meta = get_collection_meta_in_tz(
            c,
            &airing_map,
            aired_ep_map,
            airing_signal_map,
            next_airing_at_map,
            airing_state_overrides,
            today_date_key,
            tz,
        );
        let item = (c.clone(), meta);
        match meta.group {
            SortedGroup::AiringNotCaught => group_i.push(item),
            SortedGroup::FinishedStarted => group_iia.push(item),
            SortedGroup::FinishedUnwatched => group_iib.push(item),
            SortedGroup::AiringCaught => group_iii.push(item),
            SortedGroup::PreAir => group_v.push(item),
            SortedGroup::Completed => group_iv.push(item),
        }
    }

    let sort_by_weekday_then_time =
        |a: &(UserCollection, CollectionMeta), b: &(UserCollection, CollectionMeta)| {
            let ta = next_airing_at_map
                .and_then(|m| m.get(&a.0.subject_id).copied())
                .filter(|&ms| ms != 0);
            let tb = next_airing_at_map
                .and_then(|m| m.get(&b.0.subject_id).copied())
                .filter(|&ms| ms != 0);

            let wa = ta
                .map(|ms| get_bangumi_weekday_from_millis_in_tz(ms, tz))
                .unwrap_or_else(|| airing_map.get(&a.0.subject_id).copied().unwrap_or(0));
            let wb = tb
                .map(|ms| get_bangumi_weekday_from_millis_in_tz(ms, tz))
                .unwrap_or_else(|| airing_map.get(&b.0.subject_id).copied().unwrap_or(0));

            let offset_cmp = weekday_offset(wa, today).cmp(&weekday_offset(wb, today));
            if offset_cmp != std::cmp::Ordering::Equal {
                return offset_cmp;
            }
            if let (Some(ta), Some(tb)) = (ta, tb) {
                if ta != tb {
                    return ta.cmp(&tb);
                }
            }

            let title_a = if a.0.subject.name_cn.is_empty() {
                &a.0.subject.name
            } else {
                &a.0.subject.name_cn
            };
            let title_b = if b.0.subject.name_cn.is_empty() {
                &b.0.subject.name
            } else {
                &b.0.subject.name_cn
            };
            title_a.cmp(title_b)
        };

    // Group I：有总集数的条目先按兴趣权重降序；权重相同或总集数未知时按更新时刻排序。
    group_i.sort_by(|a, b| {
        let interest_a = get_interest_weight(&a.0);
        let interest_b = get_interest_weight(&b.0);
        match (interest_a, interest_b) {
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(ia), Some(ib)) if ia != ib => ib.total_cmp(&ia),
            _ => sort_by_weekday_then_time(a, b),
        }
    });
    group_iii.sort_by(sort_by_weekday_then_time);

    // Group V：按开播日期数值升序。
    let parse_ymd = |date: &str| -> (u32, u32, u32) {
        let mut parts = date.split('-');
        let y = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let m = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let d = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (y, m, d)
    };
    group_v.sort_by(|a, b| parse_ymd(&a.0.subject.date).cmp(&parse_ymd(&b.0.subject.date)));

    // Group IIa, IIb, IV：保持原始 API 顺序。
    group_i
        .into_iter()
        .chain(group_iia)
        .chain(group_iib)
        .chain(group_iii)
        .chain(group_v)
        .chain(group_iv)
        .map(|(collection, meta)| SortedCollection {
            collection,
            group: meta.group,
            weekday: meta.weekday,
            aired_ep: meta.aired_ep,
        })
        .collect()
}

/// 生成条目行右侧状态提示文本（如 `今日 23:30 更新`、`继续观看 14`）。
pub fn get_display_label(
    c: &UserCollection,
    meta: &CollectionMeta,
    today: u8,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    now_ms: i64,
    episode_offsets: Option<&HashMap<u64, u32>>,
) -> Option<String> {
    get_display_label_in_tz(c, meta, today, next_airing_at_map, now_ms, episode_offsets, &Local)
}

/// 可注入时区的状态提示文本生成函数。
pub fn get_display_label_in_tz<Tz: TimeZone>(
    c: &UserCollection,
    meta: &CollectionMeta,
    today: u8,
    next_airing_at_map: Option<&HashMap<u64, i64>>,
    now_ms: i64,
    episode_offsets: Option<&HashMap<u64, u32>>,
    tz: &Tz,
) -> Option<String> {
    match meta.group {
        SortedGroup::PreAir => {
            if !c.subject.date.is_empty() {
                let parts: Vec<&str> = c.subject.date.split('-').collect();
                if parts.len() == 3 {
                    if let (Ok(m), Ok(d)) = (parts[1].parse::<u32>(), parts[2].parse::<u32>()) {
                        return Some(format!("{m}月{d}日 开播"));
                    }
                }
            }
            Some("即将开播".to_string())
        }
        SortedGroup::AiringCaught => {
            if meta.weekday == 0 {
                return Some("等待更新".to_string());
            }

            let next_airing_at = next_airing_at_map
                .and_then(|m| m.get(&c.subject_id).copied())
                .filter(|&ms| ms != 0);

            if let Some(ms) = next_airing_at {
                if let (Some(air_utc), Some(now_utc)) = (
                    DateTime::from_timestamp_millis(ms),
                    DateTime::from_timestamp_millis(now_ms),
                ) {
                    let air_dt = air_utc.with_timezone(tz);
                    let now_dt = now_utc.with_timezone(tz);
                    let effective_weekday = air_dt.weekday().number_from_monday() as u8;
                    let day_offset = (air_dt.date_naive() - now_dt.date_naive()).num_days();
                    let label = match day_offset {
                        0 => "今日".to_string(),
                        1 => "明日".to_string(),
                        d if d >= 7 => {
                            let short = weekday_cn(effective_weekday).trim_start_matches("星期");
                            format!("下周{short}")
                        }
                        _ => weekday_cn(effective_weekday).replacen("星期", "周", 1),
                    };
                    return Some(format!(
                        "{label} {:02}:{:02} 更新",
                        air_dt.hour(),
                        air_dt.minute()
                    ));
                }
            }

            let tomorrow = if today >= 7 { 1 } else { today + 1 };
            let label = if meta.weekday == today {
                "今日".to_string()
            } else if meta.weekday == tomorrow {
                "明日".to_string()
            } else {
                weekday_cn(meta.weekday).replacen("星期", "周", 1)
            };
            Some(format!("{label}更新"))
        }
        SortedGroup::AiringNotCaught | SortedGroup::FinishedStarted => {
            let episode_offset = episode_offsets
                .and_then(|m| m.get(&c.subject_id).copied())
                .unwrap_or(0);
            Some(format!("继续观看 {}", c.ep_status + 1 + episode_offset))
        }
        SortedGroup::Completed => Some("已看完".to_string()),
        SortedGroup::FinishedUnwatched => Some("开始观看".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;
    use crate::domain::airing_schedule::{
        AiringEpisode, AiringObservation, derive_airing_schedule, get_next_episode_airing_at,
    };
    use crate::models::{CollectionType, Subject, SubjectSmall, SubjectType, Weekday};

    fn jst_tz() -> FixedOffset {
        FixedOffset::east_opt(9 * 3600).unwrap()
    }

    fn jst_ms(date: &str, hour: u32, minute: u32) -> i64 {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let t = chrono::NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
        (chrono::NaiveDateTime::new(d, t) - chrono::TimeDelta::hours(9))
            .and_utc()
            .timestamp_millis()
    }

    fn make_subject(id: u64, name: &str, name_cn: &str, date: &str, eps: u32) -> Subject {
        Subject {
            id,
            name: name.to_string(),
            name_cn: name_cn.to_string(),
            subject_type: SubjectType::Anime,
            date: date.to_string(),
            eps,
            total_episodes: eps,
            ..Default::default()
        }
    }

    fn make_collection(subject: Subject, ep_status: u32) -> UserCollection {
        UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject_id: subject.id,
            subject,
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type: CollectionType::Doing,
            rate: 0,
            private: false,
        }
    }

    fn make_calendar(weekday_id: u8, subjects: &[&Subject]) -> Vec<CalendarItem> {
        vec![CalendarItem {
            weekday: Weekday {
                id: weekday_id,
                ..Default::default()
            },
            items: subjects
                .iter()
                .map(|s| SubjectSmall {
                    id: s.id,
                    name: s.name.clone(),
                    name_cn: s.name_cn.clone(),
                    air_date: s.date.clone(),
                    air_weekday: weekday_id,
                    ..Default::default()
                })
                .collect(),
        }]
    }

    #[test]
    fn late_night_collection_group_transitions_and_display_label() {
        let subject = make_subject(627136, "うしろの正面カムイさん", "从后面来的神威先生", "2026-07-03", 12);
        let mut collection = make_collection(subject.clone(), 1);
        let calendar = make_calendar(5, &[&subject]);
        let late_episodes = vec![
            AiringEpisode { ep: 7.0, airdate: "2026-08-14".into() },
            AiringEpisode { ep: 8.0, airdate: "2026-08-21".into() },
            AiringEpisode { ep: 9.0, airdate: "2026-08-28".into() },
        ];
        let obs = AiringObservation {
            airing_at: jst_ms("2026-08-22", 1, 30) / 1000,
            episode: 8,
            fetched_at: 1,
        };
        let schedule = derive_airing_schedule(Some(5), &late_episodes, &obs);
        let signal_map = HashMap::from([(subject.id, obs)]);

        let before = sort_collections_in_tz(
            &[collection.clone()],
            &calendar,
            6,
            &HashMap::from([(subject.id, 1)]),
            Some(&signal_map),
            Some(&HashMap::from([(subject.id, jst_ms("2026-08-22", 1, 30))])),
            None,
            "2026-08-22",
            &jst_tz(),
        );
        assert_eq!(before[0].group, SortedGroup::AiringCaught);

        let after_boundary = jst_ms("2026-08-22", 1, 30);
        let next_at = get_next_episode_airing_at(&late_episodes, Some(&schedule), after_boundary).unwrap();
        let next_map = HashMap::from([(subject.id, next_at)]);
        let after = sort_collections_in_tz(
            &[collection.clone()],
            &calendar,
            6,
            &HashMap::from([(subject.id, 2)]),
            Some(&signal_map),
            Some(&next_map),
            None,
            "2026-08-22",
            &jst_tz(),
        );
        assert_eq!(after[0].group, SortedGroup::AiringNotCaught);

        collection.ep_status = 2;
        let mut meta = after[0].meta();
        meta.group = SortedGroup::AiringCaught;
        let label = get_display_label_in_tz(
            &collection,
            &meta,
            6,
            Some(&next_map),
            after_boundary,
            None,
            &jst_tz(),
        )
        .unwrap();
        assert!(label.starts_with("下周"), "label was {label}");
    }

    #[test]
    fn unstarted_airing_and_local_signal_do_not_downgrade_to_finished() {
        let unstarted = make_subject(900001, "Unstarted", "未开始看", "2026-07-10", 12);
        let col = make_collection(unstarted.clone(), 0);
        let signal = HashSet::from([unstarted.id]);

        let with_signal = sort_collections_in_tz(
            &[col.clone()],
            &[],
            5,
            &HashMap::from([(unstarted.id, 7)]),
            Some(&signal),
            Some(&HashMap::from([(unstarted.id, jst_ms("2026-09-04", 22, 30))])),
            None,
            "2026-08-28",
            &jst_tz(),
        );
        assert_eq!(with_signal[0].group, SortedGroup::AiringNotCaught);

        let without_signal = sort_collections_in_tz::<EmptySignalSet, _>(
            &[col],
            &[],
            5,
            &HashMap::new(),
            None,
            None,
            None,
            "2026-08-28",
            &jst_tz(),
        );
        assert_eq!(without_signal[0].group, SortedGroup::FinishedUnwatched);

        let locally_uncaught = make_subject(900002, "Local", "本地缓存", "2020-01-01", 12);
        let local_col = make_collection(locally_uncaught.clone(), 3);
        let without_local = sort_collections_in_tz::<EmptySignalSet, _>(
            &[local_col.clone()],
            &[],
            1,
            &HashMap::from([(locally_uncaught.id, 5)]),
            None,
            None,
            None,
            "2026-08-28",
            &jst_tz(),
        );
        assert_eq!(without_local[0].group, SortedGroup::FinishedStarted);

        let local_signal = HashSet::from([locally_uncaught.id]);
        let with_local = sort_collections_in_tz(
            &[local_col],
            &[],
            1,
            &HashMap::from([(locally_uncaught.id, 5)]),
            Some(&local_signal),
            None,
            None,
            "2026-08-28",
            &jst_tz(),
        );
        assert_eq!(with_local[0].group, SortedGroup::AiringNotCaught);
    }

    #[test]
    fn interest_weight_and_equal_interest_time_sorting() {
        let low = make_subject(910001, "Low", "低兴趣", "2026-07-01", 12);
        let unknown = make_subject(910002, "Unknown", "未知总集数", "2026-07-01", 0);
        let high = make_subject(910003, "High", "高兴趣", "2026-07-01", 12);

        let low_col = make_collection(low.clone(), 1);
        let unknown_col = make_collection(unknown.clone(), 5);
        let high_col = make_collection(high.clone(), 6);

        assert_eq!(get_interest_weight(&high_col), Some(0.625));
        assert_eq!(get_interest_weight(&unknown_col), None);

        let cal = make_calendar(1, &[&low, &unknown, &high]);
        let aired = HashMap::from([(low.id, 7), (unknown.id, 7), (high.id, 7)]);
        let sorted = sort_collections_in_tz::<EmptySignalSet, _>(
            &[unknown_col, low_col, high_col],
            &cal,
            1,
            &aired,
            None,
            None,
            None,
            "2026-08-28",
            &jst_tz(),
        );
        let ids: Vec<u64> = sorted.iter().map(|s| s.collection.subject_id).collect();
        assert_eq!(ids, vec![high.id, low.id, unknown.id]);

        let later = make_subject(910004, "Later", "稍晚更新", "2026-07-01", 12);
        let earlier = make_subject(910005, "Earlier", "较早更新", "2026-07-01", 12);
        let eq_cal = make_calendar(1, &[&later, &earlier]);
        let eq_sorted = sort_collections_in_tz::<EmptySignalSet, _>(
            &[
                make_collection(later.clone(), 3),
                make_collection(earlier.clone(), 3),
            ],
            &eq_cal,
            1,
            &HashMap::from([(later.id, 4), (earlier.id, 4)]),
            None,
            Some(&HashMap::from([
                (later.id, jst_ms("2026-09-21", 21, 0)),
                (earlier.id, jst_ms("2026-09-21", 19, 0)),
            ])),
            None,
            "2026-09-20",
            &jst_tz(),
        );
        let eq_ids: Vec<u64> = eq_sorted.iter().map(|s| s.collection.subject_id).collect();
        assert_eq!(eq_ids, vec![earlier.id, later.id]);
    }

    #[test]
    fn all_six_groups_ordering_and_cross_season_display_label() {
        let s_not_caught = make_subject(1, "A", "未追平", "2026-07-01", 12);
        let s_fin_started = make_subject(2, "B", "补番中", "2025-01-01", 12);
        let s_fin_unwatched = make_subject(3, "C", "未开始", "2025-01-01", 12);
        let s_caught = make_subject(4, "D", "已追平", "2026-07-01", 12);
        let s_pre_air = make_subject(5, "E", "未开播", "2026-10-05", 12);
        let s_completed = make_subject(6, "F", "已看完", "2025-01-01", 12);

        let cal = make_calendar(1, &[&s_not_caught, &s_caught, &s_pre_air]);
        let aired = HashMap::from([(1, 5), (4, 3)]);
        let sorted = sort_collections_in_tz::<EmptySignalSet, _>(
            &[
                make_collection(s_completed, 12),
                make_collection(s_pre_air, 0),
                make_collection(s_caught, 3),
                make_collection(s_fin_unwatched, 0),
                make_collection(s_fin_started, 2),
                make_collection(s_not_caught, 1),
            ],
            &cal,
            1,
            &aired,
            None,
            None,
            None,
            "2026-09-01",
            &jst_tz(),
        );

        let groups: Vec<SortedGroup> = sorted.iter().map(|s| s.group).collect();
        assert_eq!(
            groups,
            vec![
                SortedGroup::AiringNotCaught,
                SortedGroup::FinishedStarted,
                SortedGroup::FinishedUnwatched,
                SortedGroup::AiringCaught,
                SortedGroup::PreAir,
                SortedGroup::Completed,
            ]
        );

        let label_cross = get_display_label_in_tz(
            &sorted[0].collection,
            &sorted[0].meta(),
            1,
            None,
            0,
            Some(&HashMap::from([(1, 12)])),
            &jst_tz(),
        );
        assert_eq!(label_cross.as_deref(), Some("继续观看 14"));

        assert_eq!(
            SortedGroup::AiringNotCaught.label(),
            "未追上进度"
        );
        assert_eq!(SortedGroup::PreAir.color(), "#e879f9");
    }
}
