//! 个人单番播出日期偏置纯函数（对应 `shared/airing-offset.ts`）。

use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, NaiveDate, TimeDelta};

use crate::domain::airing_schedule::AiringEpisode;
use crate::models::{CalendarItem, Episode, Subject, SubjectSmall, UserCollection, Weekday};

/// 允许设置的最大播出偏置天数（`[-365, 365]`）。
pub const MAX_AIRING_OFFSET_DAYS: i32 = 365;

/// 只读条目偏置映射（`subject_id -> days`）。
pub type AiringOffsets = HashMap<u64, i32>;

/// 校验偏置天数是否位于 `[-365, 365]` 闭区间。
pub fn is_valid_airing_offset_days(days: i32) -> bool {
    days.abs() <= MAX_AIRING_OFFSET_DAYS
}

/// 格式化偏置天数中文展示标签。
pub fn format_airing_offset_days(days: i32) -> String {
    if !is_valid_airing_offset_days(days) || days == 0 {
        return "默认排期".to_string();
    }
    if days < 0 {
        format!("提前{}天", -days)
    } else {
        format!("延后{}天", days)
    }
}

fn is_strict_iso_date(date_key: &str) -> Option<NaiveDate> {
    let bytes = date_key.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    NaiveDate::parse_from_str(date_key, "%Y-%m-%d").ok()
}

/// 仅平移 `YYYY-MM-DD` 日期字符串，不改变剧集编号；空串与非法日期保持原样。
pub fn shift_airing_date(date_key: &str, offset_days: i32) -> String {
    if !is_valid_airing_offset_days(offset_days) || offset_days == 0 {
        return date_key.to_string();
    }
    let Some(date) = is_strict_iso_date(date_key) else {
        return date_key.to_string();
    };
    let Some(shifted) = date.checked_add_signed(TimeDelta::days(i64::from(offset_days))) else {
        return date_key.to_string();
    };
    let year = shifted.year();
    if !(0..=9999).contains(&year) {
        return date_key.to_string();
    }
    shifted.format("%Y-%m-%d").to_string()
}

/// 平移 Bangumi 星期（`1..=7`）。
pub fn shift_airing_weekday(weekday: Option<u8>, offset_days: i32) -> Option<u8> {
    let w = weekday?;
    if !(1..=7).contains(&w) {
        return None;
    }
    if !is_valid_airing_offset_days(offset_days) {
        return Some(w);
    }
    let shifted = (i32::from(w) - 1 + (offset_days % 7) + 7) % 7 + 1;
    Some(shifted as u8)
}

/// 对 `Episode` 列表创建应用日期偏置后的投影副本。
pub fn apply_episode_airing_offset(episodes: &[Episode], offset_days: i32) -> Vec<Episode> {
    if !is_valid_airing_offset_days(offset_days) || offset_days == 0 {
        return episodes.to_vec();
    }
    episodes
        .iter()
        .map(|ep| {
            let mut next = ep.clone();
            next.airdate = shift_airing_date(&ep.airdate, offset_days);
            next
        })
        .collect()
}

/// 对 `AiringEpisode` 列表创建应用日期偏置后的投影副本。
pub fn apply_airing_episode_offset(
    episodes: &[AiringEpisode],
    offset_days: i32,
) -> Vec<AiringEpisode> {
    if !is_valid_airing_offset_days(offset_days) || offset_days == 0 {
        return episodes.to_vec();
    }
    episodes
        .iter()
        .map(|ep| AiringEpisode {
            ep: ep.ep,
            airdate: shift_airing_date(&ep.airdate, offset_days),
        })
        .collect()
}

/// 对 `Subject` 创建应用播出偏置后的投影副本。
pub fn apply_subject_airing_offset(subject: &Subject, offset_days: i32) -> Subject {
    if !is_valid_airing_offset_days(offset_days) || offset_days == 0 {
        return subject.clone();
    }
    let mut next = subject.clone();
    next.date = shift_airing_date(&subject.date, offset_days);
    if let Some(ref air_date) = subject.air_date {
        next.air_date = Some(shift_airing_date(air_date, offset_days));
    }
    next.air_weekday = shift_airing_weekday(subject.air_weekday, offset_days);
    next
}

/// 对 `SubjectSmall` 创建应用播出偏置后的投影副本。
pub fn apply_subject_small_airing_offset(
    subject: &SubjectSmall,
    offset_days: i32,
) -> SubjectSmall {
    if !is_valid_airing_offset_days(offset_days) || offset_days == 0 {
        return subject.clone();
    }
    let mut next = subject.clone();
    next.air_date = shift_airing_date(&subject.air_date, offset_days);
    next.air_weekday = shift_airing_weekday(Some(subject.air_weekday), offset_days)
        .unwrap_or(subject.air_weekday);
    next
}

/// 仅创建渲染投影；绝不将修正写回收藏同步任务或 API 缓存。
pub fn apply_collection_airing_offsets(
    collections: &[UserCollection],
    offsets: &AiringOffsets,
) -> Vec<UserCollection> {
    collections
        .iter()
        .map(|collection| {
            let offset = offsets.get(&collection.subject_id).copied().unwrap_or(0);
            if !is_valid_airing_offset_days(offset) || offset == 0 {
                return collection.clone();
            }
            let mut next = collection.clone();
            next.subject = apply_subject_airing_offset(&collection.subject, offset);
            next
        })
        .collect()
}

/// 只有正篇排期完整且总集数明确时，才按手动修正后的末集判断是否仍在播。
pub fn derive_manual_airing_states(
    collections: &[UserCollection],
    episode_list_map: &HashMap<u64, Vec<AiringEpisode>>,
    aired_ep_map: &HashMap<u64, u32>,
    offsets: &AiringOffsets,
) -> HashMap<u64, bool> {
    let mut states = HashMap::new();
    for collection in collections {
        let id = collection.subject_id;
        if offsets.get(&id).copied().unwrap_or(0) == 0 {
            continue;
        }
        let total = if collection.subject.total_episodes > 0 {
            collection.subject.total_episodes
        } else {
            collection.subject.eps
        };
        let Some(episodes) = episode_list_map.get(&id) else {
            continue;
        };
        let Some(&aired) = aired_ep_map.get(&id) else {
            continue;
        };
        if total == 0 || episodes.len() != total as usize {
            continue;
        }
        let dates_complete = episodes
            .iter()
            .all(|ep| is_strict_iso_date(&ep.airdate).is_some());
        if dates_complete {
            states.insert(id, aired < total);
        }
    }
    states
}

fn default_weekday(id: u8) -> Weekday {
    match id {
        1 => Weekday { id: 1, en: "Monday".into(), cn: "星期一".into(), ja: "月曜日".into() },
        2 => Weekday { id: 2, en: "Tuesday".into(), cn: "星期二".into(), ja: "火曜日".into() },
        3 => Weekday { id: 3, en: "Wednesday".into(), cn: "星期三".into(), ja: "水曜日".into() },
        4 => Weekday { id: 4, en: "Thursday".into(), cn: "星期四".into(), ja: "木曜日".into() },
        5 => Weekday { id: 5, en: "Friday".into(), cn: "星期五".into(), ja: "金曜日".into() },
        6 => Weekday { id: 6, en: "Saturday".into(), cn: "星期六".into(), ja: "土曜日".into() },
        7 => Weekday { id: 7, en: "Sunday".into(), cn: "星期日".into(), ja: "日曜日".into() },
        other => Weekday { id: other, en: String::new(), cn: String::new(), ja: String::new() },
    }
}

/// 日期偏置也影响日历分组；保留源数据及各日元信息，不修改缓存。
pub fn apply_calendar_airing_offsets(
    calendar: &[CalendarItem],
    offsets: &AiringOffsets,
) -> Vec<CalendarItem> {
    let has_any_offset = calendar.iter().any(|day| {
        day.items
            .iter()
            .any(|item| offsets.get(&item.id).copied().unwrap_or(0) != 0)
    });
    if !has_any_offset {
        return calendar.to_vec();
    }

    let mut days: BTreeMap<u8, CalendarItem> = calendar
        .iter()
        .map(|day| {
            (
                day.weekday.id,
                CalendarItem {
                    weekday: day.weekday.clone(),
                    items: Vec::new(),
                },
            )
        })
        .collect();

    for day in calendar {
        for item in &day.items {
            let offset = offsets.get(&item.id).copied().unwrap_or(0);
            let weekday =
                shift_airing_weekday(Some(day.weekday.id), offset).unwrap_or(day.weekday.id);
            let entry = days.entry(weekday).or_insert_with(|| CalendarItem {
                weekday: default_weekday(weekday),
                items: Vec::new(),
            });
            entry
                .items
                .push(apply_subject_small_airing_offset(item, offset));
        }
    }

    days.into_values().collect()
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};

    use super::*;
    use crate::domain::airing_schedule::{
        AiringObservation, ScheduleConfidence, derive_aired_episode_count, derive_airing_schedule,
        get_effective_airing_at, get_latest_episode_airing_at, get_next_episode_airing_at,
        is_recently_aired,
    };
    use crate::domain::sort_collections::{
        EmptySignalSet, SortedGroup, get_display_label, sort_collections,
    };
    use crate::models::{CollectionType, Subject, SubjectType};

    fn at(date: &str, hour: u32, minute: u32) -> i64 {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let t = NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
        (NaiveDateTime::new(d, t) - TimeDelta::hours(9))
            .and_utc()
            .timestamp_millis()
    }

    fn observe(date: &str, hour: u32, minute: u32, episode: u32) -> AiringObservation {
        AiringObservation {
            airing_at: at(date, hour, minute) / 1000,
            episode,
            fetched_at: 1,
        }
    }

    #[test]
    fn offset_validation_formatting_and_shifting() {
        for v in [
            0,
            -1,
            1,
            -7,
            7,
            -MAX_AIRING_OFFSET_DAYS,
            MAX_AIRING_OFFSET_DAYS,
        ] {
            assert!(is_valid_airing_offset_days(v));
        }
        assert!(!is_valid_airing_offset_days(MAX_AIRING_OFFSET_DAYS + 1));
        assert!(!is_valid_airing_offset_days(-MAX_AIRING_OFFSET_DAYS - 1));

        assert_eq!(format_airing_offset_days(0), "默认排期");
        assert_eq!(format_airing_offset_days(-1), "提前1天");
        assert_eq!(format_airing_offset_days(1), "延后1天");

        assert_eq!(shift_airing_date("2026-01-01", -1), "2025-12-31");
        assert_eq!(shift_airing_date("2024-02-28", 1), "2024-02-29");
        assert_eq!(shift_airing_date("2026-02-28", 1), "2026-03-01");
        assert_eq!(shift_airing_date("2026-12-31", 1), "2027-01-01");
        for invalid in ["", "invalid", "2026-02-30", "2026-13-01"] {
            assert_eq!(shift_airing_date(invalid, -1), invalid);
        }

        assert_eq!(shift_airing_weekday(Some(1), -1), Some(7));
        assert_eq!(shift_airing_weekday(Some(7), 1), Some(1));
        assert_eq!(shift_airing_weekday(Some(6), -7), Some(6));
        assert_eq!(shift_airing_weekday(None, 1), None);
    }

    #[test]
    fn episode_and_late_night_offset_projections() {
        let raw: Vec<Episode> = (0..12)
            .map(|i| Episode {
                id: (i + 1) as u64,
                ep: (i + 1) as f64,
                sort: (i + 13) as f64,
                airdate: shift_airing_date("2026-10-03", i * 7),
                ..Default::default()
            })
            .collect();
        let original = raw.clone();
        let raw_airing: Vec<AiringEpisode> = raw.iter().map(AiringEpisode::from).collect();
        let obs = observe("2026-10-24", 22, 30, 5);
        let now = at("2026-10-21", 22, 30);

        let baseline = derive_airing_schedule(Some(6), &raw_airing, &obs);
        assert_eq!(baseline.confidence, ScheduleConfidence::TrackConflict);
        assert_eq!(
            derive_aired_episode_count(&raw_airing, Some(&baseline), now),
            3
        );

        let early = apply_episode_airing_offset(&raw, -7);
        let early_airing: Vec<AiringEpisode> = early.iter().map(AiringEpisode::from).collect();
        let corrected = derive_airing_schedule(Some(6), &raw_airing, &obs);
        assert_eq!(corrected.confidence, ScheduleConfidence::TrackConflict);
        assert_eq!(
            derive_aired_episode_count(&early_airing, Some(&corrected), now),
            4
        );
        assert_eq!(
            get_next_episode_airing_at(&early_airing, Some(&corrected), now),
            Some(at("2026-10-24", 22, 30))
        );
        assert_eq!(
            get_latest_episode_airing_at(&early_airing, Some(&corrected), now),
            Some(at("2026-10-17", 22, 30))
        );
        let just_aired_now = at("2026-10-17", 22, 30) + 1;
        assert!(is_recently_aired(
            get_latest_episode_airing_at(&early_airing, Some(&corrected), just_aired_now),
            just_aired_now,
        ));
        assert_eq!(
            derive_aired_episode_count(&early_airing, Some(&corrected), at("2026-09-25", 22, 30)),
            0
        );
        assert_eq!(
            derive_aired_episode_count(&early_airing, Some(&corrected), at("2026-12-20", 22, 30)),
            12
        );
        assert_eq!(raw, original);
        assert_eq!(apply_episode_airing_offset(&raw, 0), raw);

        let raw_late_night = vec![AiringEpisode {
            ep: 1.0,
            airdate: "2026-08-21".to_string(),
        }];
        let fixed_obs = observe("2026-08-22", 1, 30, 1);
        for days in [-7, -1, 1, 7] {
            let episodes = apply_airing_episode_offset(&raw_late_night, days);
            let actual = shift_airing_date("2026-08-22", days);
            let schedule = derive_airing_schedule(Some(5), &raw_late_night, &fixed_obs);
            assert_eq!(schedule.day_offset, 1);
            assert_eq!(schedule.confidence, ScheduleConfidence::Aligned);
            assert_eq!(
                get_effective_airing_at(&episodes[0], &schedule),
                Some(at(&actual, 1, 30))
            );
            assert_eq!(
                derive_aired_episode_count(&episodes, Some(&schedule), at(&actual, 1, 29)),
                0
            );
            assert_eq!(
                derive_aired_episode_count(&episodes, Some(&schedule), at(&actual, 1, 30)),
                1
            );
        }

        let shifted_without_anilist = apply_airing_episode_offset(
            &[
                AiringEpisode {
                    ep: 1.0,
                    airdate: "2026-08-21".to_string(),
                },
                AiringEpisode {
                    ep: 2.0,
                    airdate: String::new(),
                },
            ],
            -1,
        );
        assert_eq!(
            derive_aired_episode_count(&shifted_without_anilist, None, at("2026-08-20", 0, 0)),
            1
        );
        assert_eq!(
            get_next_episode_airing_at(&shifted_without_anilist, None, now),
            None
        );
    }

    #[test]
    fn collection_calendar_projection_and_manual_airing_states() {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let tomorrow = shift_airing_date(&today, 1);
        let subject = Subject {
            id: 616808,
            subject_type: SubjectType::Anime,
            date: tomorrow.clone(),
            air_weekday: Some(6),
            total_episodes: 12,
            eps: 12,
            ..Default::default()
        };
        let collection = UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject: subject.clone(),
            subject_id: subject.id,
            vol_status: 0,
            ep_status: 0,
            subject_type: SubjectType::Anime,
            collection_type: CollectionType::Doing,
            rate: 0,
            private: false,
        };
        let mut untouched = collection.clone();
        untouched.subject_id = 9;
        untouched.subject.id = 9;

        let collections = vec![collection.clone(), untouched.clone()];
        let projected =
            apply_collection_airing_offsets(&collections, &HashMap::from([(616808, -1)]));
        assert_eq!(projected[0].subject.date, today);
        assert_eq!(projected[0].subject.air_weekday, Some(5));
        assert_eq!(projected[0].ep_status, collection.ep_status);
        assert_eq!(projected[1], untouched);

        let calendar = vec![CalendarItem {
            weekday: default_weekday(6),
            items: vec![
                SubjectSmall {
                    id: 616808,
                    air_date: subject.date.clone(),
                    air_weekday: 6,
                    ..Default::default()
                },
                SubjectSmall {
                    id: 9,
                    air_date: subject.date.clone(),
                    air_weekday: 6,
                    ..Default::default()
                },
            ],
        }];
        let shifted_calendar =
            apply_calendar_airing_offsets(&calendar, &HashMap::from([(616808, -1)]));
        let fri = shifted_calendar
            .iter()
            .find(|d| d.weekday.id == 5)
            .unwrap();
        let sat = shifted_calendar
            .iter()
            .find(|d| d.weekday.id == 6)
            .unwrap();
        assert_eq!(fri.items[0].id, 616808);
        assert_eq!(fri.items[0].air_date, today);
        assert_eq!(
            sat.items.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec![9]
        );
        assert_eq!(
            apply_calendar_airing_offsets(&calendar, &HashMap::new()),
            calendar
        );

        let sorted = sort_collections::<EmptySignalSet>(
            &projected[..1],
            &shifted_calendar,
            5,
            &HashMap::from([(616808, 1)]),
            None,
            None,
            None,
        );
        assert_eq!(sorted[0].group, SortedGroup::AiringNotCaught);
        assert_eq!(sorted[0].weekday, 5);

        let postponed =
            apply_collection_airing_offsets(&[collection.clone()], &HashMap::from([(616808, 1)]));
        let postponed_calendar =
            apply_calendar_airing_offsets(&calendar, &HashMap::from([(616808, 1)]));
        let postponed_sort = sort_collections::<EmptySignalSet>(
            &postponed,
            &postponed_calendar,
            5,
            &HashMap::new(),
            None,
            None,
            None,
        );
        assert_eq!(postponed_sort[0].group, SortedGroup::PreAir);
        let expected_parts: Vec<u32> = postponed[0]
            .subject
            .date
            .split('-')
            .filter_map(|p| p.parse().ok())
            .collect();
        let expected_label = format!("{}月{}日 开播", expected_parts[1], expected_parts[2]);
        assert_eq!(
            get_display_label(
                &postponed[0],
                &postponed_sort[0].meta(),
                5,
                None,
                chrono::Utc::now().timestamp_millis(),
                None,
            ),
            Some(expected_label)
        );

        let raw_airing: Vec<AiringEpisode> = (0..12)
            .map(|i| AiringEpisode {
                ep: (i + 1) as f64,
                airdate: shift_airing_date("2026-10-03", i * 7),
            })
            .collect();
        let early_airing = apply_airing_episode_offset(&raw_airing, -7);

        let mut complete_collection = collection;
        complete_collection.ep_status = 3;
        complete_collection.subject.date = "2026-09-26".to_string();

        let ended_aired = HashMap::from([(616808, 12)]);
        let complete_states = derive_manual_airing_states(
            &[complete_collection.clone()],
            &HashMap::from([(616808, early_airing.clone())]),
            &ended_aired,
            &HashMap::from([(616808, -7)]),
        );
        assert_eq!(complete_states.get(&616808), Some(&false));
        let signal = HashMap::from([(616808, observe("2026-10-24", 22, 30, 5))]);
        assert_eq!(
            sort_collections(
                &[complete_collection.clone()],
                &calendar,
                5,
                &ended_aired,
                Some(&signal),
                None,
                Some(&complete_states),
            )[0]
            .group,
            SortedGroup::FinishedStarted
        );

        let postponed_states = derive_manual_airing_states(
            &[complete_collection.clone()],
            &HashMap::from([(616808, raw_airing)]),
            &HashMap::from([(616808, 11)]),
            &HashMap::from([(616808, 7)]),
        );
        assert_eq!(
            sort_collections::<EmptySignalSet>(
                &[complete_collection.clone()],
                &[],
                5,
                &HashMap::from([(616808, 11)]),
                None,
                None,
                Some(&postponed_states),
            )[0]
            .group,
            SortedGroup::AiringNotCaught
        );

        assert!(
            derive_manual_airing_states(
                &[complete_collection.clone()],
                &HashMap::from([(616808, early_airing[..11].to_vec())]),
                &ended_aired,
                &HashMap::from([(616808, -7)]),
            )
            .is_empty()
        );
        assert!(
            derive_manual_airing_states(
                &[complete_collection],
                &HashMap::from([(616808, early_airing)]),
                &ended_aired,
                &HashMap::new(),
            )
            .is_empty()
        );
    }
}
