//! SQLite 分层缓存、领域缓存规则、刷新闸门与过期清理。

pub mod airing_cache;
pub mod collection_cache;
pub mod episodes_cache;
pub mod refresh_gate;
pub mod sqlite;

pub use airing_cache::*;
pub use collection_cache::*;
pub use episodes_cache::*;
pub use refresh_gate::*;
pub use sqlite::*;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use rusqlite::Connection;

    use crate::domain::sort_collections::{SortedCollection, SortedGroup};
    use crate::models::{
        AiringCacheRecord, BangumiImage, CalendarItem, CollectionType, Episode,
        EpisodeScheduleCache, PagedResponse, Rating, Subject, SubjectSmall, SubjectType,
        UserCollection, Weekday,
    };

    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn make_subject(id: u64) -> Subject {
        Subject {
            id,
            name: format!("Subject {id}"),
            name_cn: format!("条目 {id}"),
            subject_type: SubjectType::Anime,
            eps: 12,
            ..Default::default()
        }
    }

    fn make_collection(id: u64, collection_type: CollectionType, ep_status: u32) -> UserCollection {
        UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject: make_subject(id),
            subject_id: id,
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type,
            rate: 0,
            private: false,
        }
    }

    fn make_page(data: Vec<UserCollection>, total: u32) -> PagedResponse<UserCollection> {
        PagedResponse {
            data,
            total,
            limit: 100,
            offset: 0,
        }
    }

    fn make_small(id: u64) -> SubjectSmall {
        SubjectSmall {
            id,
            url: String::new(),
            subject_type: SubjectType::Anime,
            name: format!("Subject {id}"),
            name_cn: format!("条目 {id}"),
            summary: String::new(),
            air_date: "2026-01-01".to_string(),
            air_weekday: 1,
            images: BangumiImage::default(),
            rating: None,
            rank: 0,
        }
    }

    fn make_day(id: u8, items: Vec<SubjectSmall>) -> CalendarItem {
        CalendarItem {
            weekday: Weekday {
                id,
                en: format!("Day {id}"),
                cn: format!("星期{id}"),
                ja: format!("{id}"),
            },
            items,
        }
    }

    // ---------- SQLite schema, PRAGMA migration, merge protection, 100d TTL ----------

    #[test]
    fn sqlite_schema_tables_index_and_accessed_at_migration() {
        let conn = Connection::open_in_memory().unwrap();
        // 模拟旧版无 accessed_at 列的历史数据库
        conn.execute_batch(
            "
            CREATE TABLE subjects (id INTEGER PRIMARY KEY, payload_json TEXT NOT NULL, updated_at INTEGER NOT NULL);
            INSERT INTO subjects (id, payload_json, updated_at) VALUES (1, '{\"id\":1,\"name\":\"Old\"}', 123456);
            CREATE TABLE subject_collections (username TEXT NOT NULL, subject_id INTEGER NOT NULL, payload_json TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (username, subject_id));
            CREATE TABLE subject_cache_entries (subject_id INTEGER NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (subject_id, kind));
            CREATE TABLE cache_entries (cache_key TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE image_cache (remote_url TEXT PRIMARY KEY, local_path TEXT NOT NULL, updated_at INTEGER NOT NULL);
            ",
        )
        .unwrap();

        let db = SqliteCache::from_existing_connection(conn).unwrap();
        db.with_connection(|c| {
            let mut tables_stmt = c
                .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap();
            let tables: Vec<String> = tables_stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            for expected in [
                "subjects",
                "subject_collections",
                "subject_cache_entries",
                "cache_entries",
                "image_cache",
                "collection_task_queue",
            ] {
                assert!(tables.contains(&expected.to_string()), "missing table {expected}");
            }

            let idx_exists: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_collection_task_queue_status_run_after'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idx_exists, 1);

            let migrated_accessed_at: i64 = c
                .query_row("SELECT accessed_at FROM subjects WHERE id = 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(migrated_accessed_at, 123456);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn subjects_merge_protection_preserves_images_rating_rank_weekday() {
        assert!(!is_useful_image_url(None));
        assert!(!is_useful_image_url(Some("")));
        assert!(!is_useful_image_url(Some("https://bgm.tv/img/no_image.png")));
        assert!(!is_useful_image_url(Some("https://bgm.tv/img/noimage.png")));
        assert!(!is_useful_image_url(Some("https://example.com/no%5Fimage.jpg")));
        assert!(!is_useful_image_url(Some("https://example.com/cover_default.webp?v=1")));
        assert!(is_useful_image_url(Some("https://lain.bgm.tv/pic/cover/l/ab.jpg")));

        let db = SqliteCache::open_in_memory().unwrap();
        let initial = Subject {
            id: 42,
            name: "Initial".into(),
            name_cn: "初始".into(),
            images: BangumiImage {
                large: "https://lain.bgm.tv/pic/cover/l/good.jpg".into(),
                common: "https://lain.bgm.tv/pic/cover/c/good.jpg".into(),
                medium: String::new(),
                small: String::new(),
                grid: String::new(),
            },
            rating: Rating {
                total: 100,
                count: Default::default(),
                score: 8.5,
            },
            rank: 50,
            air_weekday: Some(5),
            ..Default::default()
        };
        db.write_cached_subject_at(initial, NOW).unwrap();

        let degraded = Subject {
            id: 42,
            name: "Updated".into(),
            name_cn: String::new(),
            images: BangumiImage {
                large: "https://example.com/placeholder.jpg".into(),
                common: String::new(),
                medium: "https://lain.bgm.tv/pic/cover/m/new.jpg".into(),
                small: String::new(),
                grid: String::new(),
            },
            rating: Rating::default(),
            rank: 0,
            air_weekday: None,
            ..Default::default()
        };
        let merged = db.write_cached_subject_at(degraded, NOW + 10).unwrap();
        assert_eq!(merged.images.large, "https://lain.bgm.tv/pic/cover/l/good.jpg");
        assert_eq!(merged.images.common, "https://lain.bgm.tv/pic/cover/c/good.jpg");
        assert_eq!(merged.images.medium, "https://lain.bgm.tv/pic/cover/m/new.jpg");
        assert_eq!(merged.rating.total, 100);
        assert_eq!(merged.rank, 50);
        assert_eq!(merged.air_weekday, Some(5));
    }

    #[test]
    fn cleanup_expired_cache_respects_100d_ttl_and_returns_image_paths() {
        let db = SqliteCache::open_in_memory().unwrap();
        let t0 = NOW - CACHE_TTL_MS - 10;
        db.write_cached_subject_at(make_subject(1), t0).unwrap();
        db.write_cached_subject_at(make_subject(2), t0).unwrap();
        // 访问条目 2 刷新其 accessed_at（即使 updated_at 很旧也不会被清理）
        assert!(db.read_cached_subject_at(2, NOW - 1000).is_err() || db.read_cached_subject_at(2, t0 + 1).unwrap().is_some());
        db.with_connection(|c| {
            c.execute("UPDATE subjects SET accessed_at = ?1 WHERE id = 2", rusqlite::params![NOW - 1000])
                .unwrap();
            Ok(())
        })
        .unwrap();

        db.write_cached_image(&CachedImageRecord {
            remote_url: "https://img/old.jpg".into(),
            local_path: "C:/covers/old.jpg".into(),
            updated_at: t0,
        })
        .unwrap();
        db.write_cached_image(&CachedImageRecord {
            remote_url: "https://img/fresh.jpg".into(),
            local_path: "C:/covers/fresh.jpg".into(),
            updated_at: NOW - 1000,
        })
        .unwrap();
        db.write_cached_value_at("expired-key", &"v1", t0).unwrap();

        let expired_paths = db.cleanup_expired_cache_at(NOW).unwrap();
        assert_eq!(expired_paths, vec!["C:/covers/old.jpg".to_string()]);
        assert!(db.read_cached_value_entry_at::<String>("expired-key", true, NOW).unwrap().is_none());
        assert!(db.read_cached_image_at("https://img/fresh.jpg", NOW).unwrap().is_some());

        db.with_connection(|c| {
            let count: i64 = c
                .query_row("SELECT COUNT(*) FROM subjects", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn airing_cache_writes_v2_and_cleans_legacy_keys() {
        let db = SqliteCache::open_in_memory().unwrap();
        db.write_cached_value(&get_legacy_airing_key(99), &"legacy").unwrap();
        assert!(db.read_cached_value::<String>(&get_legacy_airing_key(99)).unwrap().is_some());

        let rec = AiringCacheRecord::Scheduled {
            airing_at: NOW / 1000 + 3600,
            episode: 4,
            fetched_at: NOW,
            retry_after: None,
        };
        write_airing_cache_record(&db, 99, &rec).unwrap();
        assert_eq!(read_airing_cache_record(&db, 99).unwrap(), Some(rec));
        assert!(db.read_cached_value::<String>(&get_legacy_airing_key(99)).unwrap().is_none());
    }

    // ---------- Ported from scripts/test-collection-cache.mjs ----------

    #[test]
    fn ported_test_collection_cache() {
        let watching = make_collection(7, CollectionType::Doing, 2);
        let mut watched = watching.clone();
        watched.collection_type = CollectionType::Collect;
        let watching_page = make_page(vec![watching.clone()], 1);
        let watched_page = make_page(vec![], 0);

        let removed_from_watching =
            update_collection_list_for_type(&watching_page, &watched, CollectionType::Doing);
        assert_eq!(removed_from_watching.data.len(), 0);
        assert_eq!(removed_from_watching.total, 0);

        let inserted_into_watched =
            update_collection_list_for_type(&watched_page, &watched, CollectionType::Collect);
        assert_eq!(inserted_into_watched.data[0].subject_id, 7);
        assert_eq!(inserted_into_watched.total, 1);

        let progressed = merge_collection_patch_into_list(
            &watching_page,
            7,
            &CollectionPatch {
                ep_status: Some(3),
                collection_type: None,
            },
            CollectionType::Doing,
            None,
        );
        assert_eq!(progressed.data[0].ep_status, 3);
        assert_eq!(progressed.data[0].collection_type, CollectionType::Doing);

        let projected_into_empty = merge_collection_patch_into_list(
            &watched_page,
            7,
            &CollectionPatch {
                ep_status: Some(3),
                collection_type: Some(CollectionType::Collect),
            },
            CollectionType::Collect,
            Some(&watching),
        );
        assert_eq!(projected_into_empty.data[0].subject_id, 7);
        assert_eq!(projected_into_empty.data[0].collection_type, CollectionType::Collect);

        let old_sorted = vec![SortedCollection {
            collection: watching.clone(),
            group: SortedGroup::AiringCaught,
            weekday: 5,
            aired_ep: 2,
        }];
        let mut progressed_col = watching.clone();
        progressed_col.ep_status = 3;
        let changed_progress_sorted = vec![SortedCollection {
            collection: progressed_col,
            group: SortedGroup::AiringNotCaught,
            weekday: 5,
            aired_ep: 4,
        }];
        assert!(has_collection_state_changed(&old_sorted, &changed_progress_sorted));

        let changed_schedule_only_sorted = vec![SortedCollection {
            collection: watching.clone(),
            group: SortedGroup::AiringNotCaught,
            weekday: 5,
            aired_ep: 3,
        }];
        assert!(!has_collection_state_changed(&old_sorted, &changed_schedule_only_sorted));

        let mut server_new_meta = watching.clone();
        server_new_meta.subject.name_cn = "新元数据".into();
        let mut live_progressed = watching.clone();
        live_progressed.ep_status = 3;
        let merged_concurrent = merge_concurrent_collection_changes(
            &make_page(vec![server_new_meta.clone(), make_collection(9, CollectionType::Doing, 0)], 2),
            &watching_page,
            &make_page(vec![live_progressed], 1),
            CollectionType::Doing,
        );
        assert_eq!(merged_concurrent.data[0].ep_status, 3);
        assert_eq!(merged_concurrent.data[0].subject.name_cn, "新元数据");
        assert_eq!(merged_concurrent.data.len(), 2);

        let moved_concurrent = merge_concurrent_collection_changes(
            &make_page(vec![server_new_meta], 1),
            &watching_page,
            &make_page(vec![], 0),
            CollectionType::Doing,
        );
        assert_eq!(moved_concurrent.data.len(), 0);

        let added_concurrent = merge_concurrent_collection_changes(
            &make_page(vec![], 0),
            &make_page(vec![], 0),
            &watching_page,
            CollectionType::Doing,
        );
        assert_eq!(added_concurrent.data[0].subject_id, 7);
        assert_eq!(watching_page.data[0].ep_status, 2);
    }

    // ---------- Ported from scripts/test-manual-sync.mjs ----------

    fn scheduled_rec(airing_at: i64, fetched_at: i64, retry_after: Option<i64>) -> AiringCacheRecord {
        AiringCacheRecord::Scheduled {
            airing_at,
            episode: 3,
            fetched_at,
            retry_after,
        }
    }

    #[test]
    fn ported_test_manual_sync() {
        // 1. Collection diffing
        let current = make_page(vec![make_collection(1, CollectionType::Doing, 2), make_collection(2, CollectionType::Doing, 2)], 2);
        let same_diff = diff_collection_list(Some(&current), &current.clone(), true);
        assert!(!same_diff.changed);
        assert!(same_diff.added_ids.is_empty());
        assert!(same_diff.changed_ids.is_empty());
        assert!(same_diff.removed_ids.is_empty());

        let cold_diff = diff_collection_list(None, &current, true);
        assert!(cold_diff.changed);
        assert_eq!(cold_diff.added_ids, vec![1, 2]);
        let empty_cold = diff_collection_list(None, &make_page(vec![], 0), true);
        assert!(!empty_cold.changed);

        let current3 = make_page(
            vec![
                make_collection(1, CollectionType::Doing, 2),
                make_collection(2, CollectionType::Doing, 2),
                make_collection(3, CollectionType::Doing, 2),
            ],
            3,
        );
        let incoming3 = make_page(
            vec![
                make_collection(1, CollectionType::Doing, 2),
                make_collection(2, CollectionType::Doing, 5),
                make_collection(4, CollectionType::Doing, 2),
            ],
            3,
        );
        let diff3 = diff_collection_list(Some(&current3), &incoming3, true);
        assert!(diff3.changed);
        assert_eq!(diff3.added_ids, vec![4]);
        assert_eq!(diff3.changed_ids, vec![2]);
        assert_eq!(diff3.removed_ids, vec![3]);

        // complete=false preserves local items not in first page
        let partial = diff_collection_list(
            Some(&current3),
            &make_page(vec![make_collection(1, CollectionType::Doing, 4)], 2),
            false,
        );
        assert!(partial.changed);
        assert!(partial.removed_ids.is_empty());
        assert_eq!(partial.changed_ids, vec![1]);
        assert_eq!(
            partial.data.data.iter().map(|i| i.subject_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(partial.data.total, 2);

        let reordered = diff_collection_list(
            Some(&current3),
            &make_page(vec![make_collection(2, CollectionType::Doing, 2)], 3),
            false,
        );
        assert!(reordered.changed);
        assert_eq!(
            reordered.data.data.iter().map(|i| i.subject_id).collect::<Vec<_>>(),
            vec![2, 1, 3]
        );

        // 2. Calendar diffing
        let cal1 = vec![make_day(1, vec![make_small(1)]), make_day(2, vec![make_small(2)])];
        assert!(!diff_calendar(Some(&cal1), &cal1.clone()).changed);
        let initial_cal = diff_calendar(None, &cal1);
        assert!(initial_cal.changed);
        assert_eq!(initial_cal.changed_subjects.len(), 2);

        let mut mod_item = make_small(2);
        mod_item.name_cn = "新标题".into();
        let cal2 = vec![make_day(1, vec![make_small(1), mod_item.clone()]), make_day(2, vec![make_small(4)])];
        let cal_current = vec![make_day(1, vec![make_small(1), make_small(2)]), make_day(2, vec![make_small(3)])];
        let cal_diff = diff_calendar(Some(&cal_current), &cal2);
        assert!(cal_diff.changed);
        assert_eq!(cal_diff.changed_subjects, vec![mod_item, make_small(4)]);

        // 3. ForceWindow
        let win = ForceWindow::default();
        assert_eq!(win.current(), 0);
        assert!(!win.is_active(NOW));
        assert_eq!(win.forced_round_start(NOW), 0);
        assert_eq!(win.request(NOW), NOW);
        assert_eq!(win.forced_round_start(NOW + FORCE_WINDOW_MS - 1), NOW);
        assert!(!win.is_active(NOW + FORCE_WINDOW_MS));
        assert_eq!(win.forced_round_start(NOW + FORCE_WINDOW_MS), 0);
        assert_eq!(win.current(), NOW);

        // 4. Airing refresh rules
        assert!(should_refresh_airing_record(None, NOW, 0));
        assert!(should_refresh_airing_record(None, NOW, NOW));
        let future = scheduled_rec((NOW + 1000) / 1000, NOW - FORCE_WINDOW_MS, None);
        assert!(!should_refresh_airing_record(Some(&future), NOW, 0));
        assert!(!should_refresh_airing_record(Some(&future), NOW, NOW));

        let rec = scheduled_rec(NOW / 1000, NOW - 1000, None);
        let due = rec.fetched_at() + AIRING_REFRESH_MIN_INTERVAL;
        assert!(!should_refresh_airing_record(Some(&rec), due - 1, 0));
        assert!(should_refresh_airing_record(Some(&rec), due, 0));

        let retry = scheduled_rec(NOW / 1000, NOW - 1000, Some(due + 60_000));
        assert!(!should_refresh_airing_record(Some(&retry), due + 59_999, 0));
        assert!(should_refresh_airing_record(Some(&retry), due + 60_000, 0));
        assert!(should_refresh_airing_record(Some(&retry), NOW, NOW));

        for status_rec in [
            AiringCacheRecord::NotFound { fetched_at: NOW - AIRING_NEGATIVE_CACHE_MAX_AGE },
            AiringCacheRecord::NoSchedule { fetched_at: NOW - AIRING_NEGATIVE_CACHE_MAX_AGE },
        ] {
            assert!(!should_refresh_airing_record(Some(&status_rec), NOW, 0));
            assert!(!should_refresh_airing_record(Some(&status_rec), NOW, NOW));
            assert!(should_refresh_airing_record(Some(&status_rec), NOW + 1, 0));
            assert!(should_refresh_airing_record(Some(&status_rec), NOW + 1, NOW + 1));
        }

        // 5. Episodes refresh rules
        assert!(should_refresh_episode_record(None, NOW, 0));
        assert!(should_refresh_episode_record(None, NOW, NOW));
        let ep_rec = EpisodeScheduleCache {
            episodes: Vec::<Episode>::new(),
            checked_at: NOW - EPISODES_CACHE_MAX_AGE,
        };
        assert!(!should_refresh_episode_record(Some(&ep_rec), NOW, 0));
        assert!(should_refresh_episode_record(Some(&ep_rec), NOW + 1, 0));

        // 5b. Finished old anime uses extended 7d TTL unless on calendar / AniList scheduled / forced
        let old_ep = Episode {
            id: 1,
            ep_type: 0,
            sort: 1.0,
            ep: 1.0,
            airdate: "2024-01-01".to_string(),
            ..Default::default()
        };
        assert!(is_episode_schedule_finished(
            std::slice::from_ref(&old_ep),
            1,
            false,
            false,
            NOW,
        ));
        assert!(!is_episode_schedule_finished(
            std::slice::from_ref(&old_ep),
            1,
            true,
            false,
            NOW,
        ));
        assert!(!is_episode_schedule_finished(
            std::slice::from_ref(&old_ep),
            1,
            false,
            true,
            NOW,
        ));
        assert!(!is_episode_schedule_finished(
            std::slice::from_ref(&old_ep),
            12,
            false,
            false,
            NOW,
        ));
        let finished_age = episode_schedule_max_age_ms(
            std::slice::from_ref(&old_ep),
            1,
            false,
            false,
            NOW,
        );
        assert_eq!(finished_age, EPISODES_FINISHED_CACHE_MAX_AGE);
        let finished_rec = EpisodeScheduleCache {
            episodes: vec![old_ep],
            checked_at: NOW - EPISODES_CACHE_MAX_AGE - 60_000,
        };
        assert!(!should_refresh_episode_record_with_max_age(
            Some(&finished_rec),
            NOW,
            0,
            finished_age,
        ));
        assert!(should_refresh_episode_record_with_max_age(
            Some(&finished_rec),
            NOW,
            NOW,
            finished_age,
        ));

        // 6. Real force windows across delayed batch
        let airing_win = ForceWindow::default();
        let ep_win = ForceWindow::default();
        airing_win.request(NOW);
        ep_win.request(NOW);
        let delayed = NOW + 7 * 60_000;
        let round_rec = scheduled_rec((NOW - 60_000) / 1000, NOW, None);
        assert!(!should_refresh_airing_record(
            Some(&round_rec),
            delayed,
            airing_win.forced_round_start(delayed),
        ));
        let round_ep = EpisodeScheduleCache {
            episodes: vec![],
            checked_at: NOW + 1,
        };
        assert!(!should_refresh_episode_record(
            Some(&round_ep),
            delayed,
            ep_win.forced_round_start(delayed),
        ));

        // 7. Merge airing maps & is_same_airing_schedule
        let old = scheduled_rec((NOW - 60_000) / 1000, NOW - 1000, None);
        let fresh = scheduled_rec((NOW - 60_000) / 1000, NOW, Some(NOW + 1000));
        let mut m1 = HashMap::new();
        m1.insert(1, fresh.clone());
        let mut m2 = HashMap::new();
        m2.insert(1, old.clone());
        m2.insert(2, old.clone());
        let merged = merge_airing_record_maps(&[Some(&m1), None, Some(&m2)]);
        assert_eq!(merged.get(&1), Some(&fresh));
        assert_eq!(merged.get(&2), Some(&old));
        assert!(is_same_airing_schedule(Some(&old), &fresh));
        assert!(!is_same_airing_schedule(None, &fresh));
    }

    // ---------- Ported from scripts/test-auto-refresh.mjs ----------

    #[test]
    fn ported_test_auto_refresh() {
        let gate = AutoRefreshGate::default();
        assert!(gate.can_auto_refresh("user:3", NOW));
        gate.mark_started("user:3", NOW);
        assert!(!gate.can_auto_refresh("user:3", NOW + AUTO_REFRESH_MIN_INTERVAL_MS - 1));
        assert!(gate.can_auto_refresh("user:3", NOW + AUTO_REFRESH_MIN_INTERVAL_MS));
        assert!(gate.can_auto_refresh("user:1", NOW));
        assert!(gate.can_auto_refresh("bob:3", NOW + 1000));

        assert!(gate.try_begin());
        assert!(gate.in_flight());
        assert!(!gate.try_begin());
        gate.end();
        assert!(!gate.in_flight());
        assert!(gate.try_begin());
        gate.end();

        let lifecycle = AutoRefreshLifecycle::new();
        let rx = lifecycle.subscribe();
        assert!(lifecycle.start(true, NOW));
        assert!(!lifecycle.start(true, NOW + 100));
        assert!(lifecycle.has_pending());
        assert_eq!(lifecycle.consume(), NOW);
        assert!(!lifecycle.has_pending());

        // Steady visible does not re-queue
        assert!(!lifecycle.notify_visibility(true, NOW + 200));
        assert!(!lifecycle.has_pending());
        // Hidden -> visible queues once
        assert!(!lifecycle.notify_visibility(false, NOW + 300));
        assert!(!lifecycle.has_pending());
        assert!(lifecycle.notify_visibility(true, NOW + 400));
        assert_eq!(lifecycle.consume(), NOW + 400);

        // Earliest timestamp preserved across multiple requests
        assert_eq!(lifecycle.request(1000), 1000);
        assert_eq!(lifecycle.request(5000), 1000);
        assert_eq!(lifecycle.consume(), 1000);
        assert_eq!(lifecycle.consume(), 0);
        assert!(rx.try_recv().is_ok());
    }

    // ---------- Ported from scripts/test-stale-cache-refresh.mjs ----------

    struct MemorySlot<T> {
        data: Mutex<Option<T>>,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl<T: Clone> MemorySlot<T> {
        fn new(initial: T) -> Self {
            Self {
                data: Mutex::new(Some(initial)),
                writes: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn value(&self) -> T {
            self.data.lock().unwrap().clone().unwrap()
        }
        fn write_count(&self) -> usize {
            self.writes.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl<T: Clone + Send + Sync + 'static> CacheStateSlot<T> for MemorySlot<T> {
        fn get(&self) -> Option<T> {
            self.data.lock().unwrap().clone()
        }
        fn set(&self, value: T) {
            *self.data.lock().unwrap() = Some(value);
            self.writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn ported_test_stale_cache_refresh() {
        let coord = StaleRefreshCoordinator::new();

        // 1. Fresh update writes once
        let fresh_slot = MemorySlot::new(1i32);
        let changed = coord
            .refresh_if_changed::<i32, _, _, fn(&i32, &i32) -> bool, fn(&i32, &i32, &i32) -> i32>(
                &fresh_slot,
                "fresh-cache",
                1,
                || async { Ok(2) },
                None,
                None,
            )
            .await;
        assert!(changed);
        assert_eq!(fresh_slot.value(), 2);
        assert_eq!(fresh_slot.write_count(), 1);

        // 2. Local mutation during refresh protects against stale network overwrite
        let local_slot = MemorySlot::new(1i32);
        let (tx, rx) = tokio::sync::oneshot::channel::<i32>();
        let coord_clone = coord.clone();
        let slot_ref = &local_slot;
        let protected_fut = coord_clone.refresh_if_changed::<i32, _, _, fn(&i32, &i32) -> bool, fn(&i32, &i32, &i32) -> i32>(
            slot_ref,
            "protected-cache",
            1,
            || async move { Ok(rx.await.unwrap()) },
            None,
            None,
        );
        tokio::pin!(protected_fut);
        tokio::select! {
            biased;
            _ = &mut protected_fut => panic!("should wait on channel"),
            _ = tokio::task::yield_now() => {}
        }
        local_slot.set(99);
        tx.send(2).unwrap();
        let protected_changed = protected_fut.await;
        assert!(!protected_changed);
        assert_eq!(local_slot.value(), 99);
        assert_eq!(local_slot.write_count(), 1);

        // 3. Deduplicated in-flight refresh & independent coordinators
        let shared_slot = MemorySlot::new(1i32);
        let other_coord = StaleRefreshCoordinator::new();
        let other_slot = MemorySlot::new(1i32);
        let (tx2, rx2) = tokio::sync::oneshot::channel::<i32>();
        let mut rx_opt = Some(rx2);
        let mut f1 = Box::pin(coord.refresh_if_changed::<i32, _, _, fn(&i32, &i32) -> bool, fn(&i32, &i32, &i32) -> i32>(
            &shared_slot,
            "shared",
            1,
            || {
                let r = rx_opt.take().unwrap();
                async move { Ok(r.await.unwrap()) }
            },
            None,
            None,
        ));
        tokio::select! {
            biased;
            _ = &mut f1 => panic!("first refresh should wait on channel"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(coord.has_cache_refresh_in_flight(&["shared"]));
        let mut f2 = Box::pin(coord.refresh_if_changed::<i32, _, _, fn(&i32, &i32) -> bool, fn(&i32, &i32, &i32) -> i32>(
            &shared_slot,
            "shared",
            1,
            || async { panic!("deduped caller must not run second refresh") },
            None,
            None,
        ));
        tokio::select! {
            biased;
            _ = &mut f2 => panic!("deduped caller should wait on first refresh"),
            _ = tokio::task::yield_now() => {}
        }
        let f3 = other_coord.refresh_if_changed::<i32, _, _, fn(&i32, &i32) -> bool, fn(&i32, &i32, &i32) -> i32>(
            &other_slot,
            "shared",
            1,
            || async { Ok(3) },
            None,
            None,
        );
        tx2.send(2).unwrap();
        let (r1, r2, r3) = tokio::join!(f1, f2, f3);
        assert!(r1);
        assert!(r2);
        assert!(r3);
        assert_eq!(shared_slot.write_count(), 1);
        assert_eq!(other_slot.value(), 3);
        assert!(!coord.has_cache_refresh_in_flight(&["shared"]));
        assert!(coord.get_last_cache_refresh_at(&["shared"]) > 0);
        assert_eq!(coord.get_last_cache_refresh_at(&["calendar"]), 0);

        // 4. merge_latest keeps live progress while adopting remote metadata
        #[derive(Clone, PartialEq, Debug)]
        struct Item {
            title: &'static str,
            progress: i32,
        }
        let merge_slot = MemorySlot::new(Item {
            title: "旧",
            progress: 1,
        });
        let (tx3, rx3) = tokio::sync::oneshot::channel::<Item>();
        let merge_fut = coord.refresh_if_changed_with_merge(
            &merge_slot,
            "merged",
            merge_slot.value(),
            || async move { Ok(rx3.await.unwrap()) },
            |next, live, original| Item {
                title: next.title,
                progress: if live.progress != original.progress {
                    live.progress
                } else {
                    next.progress
                },
            },
        );
        tokio::pin!(merge_fut);
        tokio::select! {
            biased;
            _ = &mut merge_fut => panic!("should wait"),
            _ = tokio::task::yield_now() => {}
        }
        merge_slot.set(Item {
            title: "旧",
            progress: 2,
        });
        tx3.send(Item {
            title: "新",
            progress: 1,
        })
        .unwrap();
        assert!(merge_fut.await);
        assert_eq!(
            merge_slot.value(),
            Item {
                title: "新",
                progress: 2
            }
        );

        // 5. begin_cache_refresh & wait_for_cache_refresh
        let guard = coord.begin_cache_refresh("calendar");
        assert!(coord.has_cache_refresh_in_flight(&["calendar"]));
        guard.finish();
        assert!(!coord.has_cache_refresh_in_flight(&["calendar"]));
        assert!(coord.get_last_cache_refresh_at(&["calendar"]) > 0);
        coord.wait_for_cache_refresh(&["calendar"]).await;
    }

    #[test]
    fn write_cached_collections_persists_batch_in_single_transaction() {
        let db = SqliteCache::open_in_memory().unwrap();
        let items = vec![
            make_collection(101, CollectionType::Collect, 12),
            make_collection(102, CollectionType::Collect, 24),
            make_collection(103, CollectionType::Collect, 13),
        ];
        db.write_cached_collections_at("alice", &items, NOW).unwrap();

        for item in &items {
            let entry = db
                .read_cached_collection_at("alice", item.subject_id, NOW)
                .unwrap()
                .expect("collection should exist");
            assert_eq!(entry.subject_id, item.subject_id);
            assert_eq!(entry.ep_status, item.ep_status);
            assert_eq!(entry.collection_type, CollectionType::Collect);
        }

        // 再次批量写入更新 ep_status 与状态
        let updated = vec![make_collection(102, CollectionType::Doing, 5)];
        db.write_cached_collections_at("alice", &updated, NOW + 500)
            .unwrap();
        let entry = db
            .read_cached_collection_at("alice", 102, NOW + 500)
            .unwrap()
            .expect("updated collection should exist");
        assert_eq!(entry.collection_type, CollectionType::Doing);
        assert_eq!(entry.ep_status, 5);
    }
}
