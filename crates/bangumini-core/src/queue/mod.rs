//! 离线收藏同步任务队列与乐观状态投影。

pub mod persistent;
pub mod worker;

pub use persistent::*;
pub use worker::*;

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::{Arc, Mutex};

    use tokio::sync::{Notify, oneshot};

    use crate::cache::{
        SqliteCache, apply_collection_patch, get_collections_cache_key,
        update_collection_list_for_type,
    };
    use crate::domain::sort_collections::{SortedGroup, get_collection_meta_in_tz};
    use crate::models::{
        CollectionTaskKind, CollectionType, CompleteProgressTaskPayload, Episode, PagedResponse,
        PersistentCollectionTaskStatus, SetCollectionTypeTaskPayload, SetProgressTaskPayload,
        Subject, SubjectType, UserCollection,
    };
    use crate::traits::{AppNotifier, BoxFuture, CoreError, CoreResult, ToastRequest};

    use super::*;

    const USER: &str = "worker-test-user";
    const SUBJECT_ID: u64 = 7;

    struct FakeClock {
        now: AtomicI64,
    }

    impl FakeClock {
        fn new(start: i64) -> Self {
            Self {
                now: AtomicI64::new(start),
            }
        }
        fn tick(&self, delta: i64) -> i64 {
            self.now.fetch_add(delta, Ordering::SeqCst) + delta
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            self.now.load(Ordering::SeqCst)
        }
    }

    fn make_collection(collection_type: CollectionType, ep_status: u32) -> UserCollection {
        UserCollection {
            updated_at: "2020-01-01T00:00:00Z".into(),
            comment: Some(String::new()),
            tags: Vec::new(),
            subject: Subject {
                id: SUBJECT_ID,
                subject_type: SubjectType::Anime,
                name: "Worker fixture".into(),
                name_cn: "测试条目".into(),
                eps: 2,
                total_episodes: 2,
                date: "2020-01-01".into(),
                air_weekday: Some(3),
                ..Default::default()
            },
            subject_id: SUBJECT_ID,
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type,
            rate: 0,
            private: false,
        }
    }

    fn make_page(data: Vec<UserCollection>) -> PagedResponse<UserCollection> {
        let total = data.len() as u32;
        PagedResponse {
            data,
            total,
            limit: 30,
            offset: 0,
        }
    }

    fn group_of(c: &UserCollection) -> SortedGroup {
        let empty_airing = std::collections::HashMap::new();
        let empty_aired = std::collections::HashMap::new();
        get_collection_meta_in_tz::<std::collections::HashSet<u64>, _>(
            c,
            &empty_airing,
            &empty_aired,
            None,
            None,
            None,
            "2026-01-01",
            &chrono::Utc,
        )
        .group
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CacheUpdate {
        key: String,
        col_type: Option<CollectionType>,
        ep_status: Option<u32>,
        group: Option<SortedGroup>,
    }

    struct MemoryObserver {
        single: Mutex<Option<UserCollection>>,
        lists: Mutex<BTreeMap<u8, PagedResponse<UserCollection>>>,
        updates: Mutex<Vec<CacheUpdate>>,
        events: Mutex<Vec<CollectionTaskEvent>>,
    }

    impl MemoryObserver {
        fn new(initial: UserCollection) -> Self {
            let mut lists = BTreeMap::new();
            for t in CollectionType::ALL {
                let page = if t == initial.collection_type {
                    make_page(vec![initial.clone()])
                } else {
                    make_page(vec![])
                };
                lists.insert(t.as_u8(), page);
            }
            Self {
                single: Mutex::new(Some(initial)),
                lists: Mutex::new(lists),
                updates: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
            }
        }

        fn apply_visible(&self, visible: &UserCollection) {
            *self.single.lock().unwrap() = Some(visible.clone());
            self.updates.lock().unwrap().push(CacheUpdate {
                key: "collection".into(),
                col_type: Some(visible.collection_type),
                ep_status: Some(visible.ep_status),
                group: Some(group_of(visible)),
            });

            let mut lists = self.lists.lock().unwrap();
            for t in CollectionType::ALL {
                let updated = update_collection_list_for_type(
                    lists.get(&t.as_u8()).unwrap(),
                    visible,
                    t,
                );
                let item = updated.data.iter().find(|i| i.subject_id == SUBJECT_ID);
                self.updates.lock().unwrap().push(CacheUpdate {
                    key: format!("collections:{}", t.as_u8()),
                    col_type: item.map(|i| i.collection_type),
                    ep_status: item.map(|i| i.ep_status),
                    group: item.map(group_of),
                });
                lists.insert(t.as_u8(), updated);
            }
        }

        fn assert_no_regression(&self, begin: usize, target_type: CollectionType, target_ep: u32, target_group: SortedGroup) {
            let updates = self.updates.lock().unwrap();
            let slice = &updates[begin..];
            assert!(slice.iter().any(|u| u.key == "collection"));
            assert!(slice.iter().any(|u| u.key.starts_with("collections:")));
            for u in slice {
                let should_contain =
                    u.key == "collection" || u.key == format!("collections:{}", target_type.as_u8());
                if should_contain {
                    assert_eq!(u.col_type, Some(target_type), "regression at {u:?}");
                    assert_eq!(u.ep_status, Some(target_ep), "regression at {u:?}");
                    assert_eq!(u.group, Some(target_group), "regression at {u:?}");
                } else {
                    assert_eq!(u.col_type, None, "regression at {u:?}");
                }
            }
        }
    }

    impl CollectionTaskObserver for MemoryObserver {
        fn on_task_event(&self, event: CollectionTaskEvent) {
            self.events.lock().unwrap().push(event);
        }

        fn on_optimistic_task_enqueued(&self, task: &CollectionTask) {
            let current = self.single.lock().unwrap().clone().unwrap();
            if let Some(patch) =
                get_optimistic_collection_patch_for_subject(SUBJECT_ID, std::slice::from_ref(task))
            {
                let optimistic = apply_collection_patch(&current, &patch);
                self.apply_visible(&optimistic);
            }
        }

        fn on_collection_synced(
            &self,
            _revision: u64,
            _username: &str,
            visible_collection: &UserCollection,
        ) {
            self.apply_visible(visible_collection);
        }
    }

    enum ApiResponse {
        GetCollection(CoreResult<Option<UserCollection>>, Option<Gate>),
        PostCollection(CoreResult<()>),
        GetEpisodes(CoreResult<PagedResponse<Episode>>),
        PatchEpisodes(CoreResult<()>),
    }

    struct Gate {
        entered: Arc<AtomicBool>,
        entered_notify: Arc<Notify>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl Gate {
        fn pair() -> (Self, oneshot::Sender<()>, Arc<AtomicBool>, Arc<Notify>) {
            let (tx, rx) = oneshot::channel();
            let entered = Arc::new(AtomicBool::new(false));
            let notify = Arc::new(Notify::new());
            (
                Self {
                    entered: entered.clone(),
                    entered_notify: notify.clone(),
                    release: Mutex::new(Some(rx)),
                },
                tx,
                entered,
                notify,
            )
        }
    }

    struct MockApi {
        expected: Mutex<VecDeque<ApiResponse>>,
    }

    impl MockApi {
        fn new() -> Self {
            Self {
                expected: Mutex::new(VecDeque::new()),
            }
        }
        fn push(&self, resp: ApiResponse) {
            self.expected.lock().unwrap().push_back(resp);
        }
        fn assert_drained(&self) {
            assert!(
                self.expected.lock().unwrap().is_empty(),
                "unconsumed mock API expectations"
            );
        }
    }

    impl CollectionTaskApi for MockApi {
        fn get_user_collection<'a>(
            &'a self,
            _username: &'a str,
            _subject_id: u64,
        ) -> BoxFuture<'a, CoreResult<Option<UserCollection>>> {
            let next = self.expected.lock().unwrap().pop_front().expect("get_user_collection");
            Box::pin(async move {
                match next {
                    ApiResponse::GetCollection(res, gate) => {
                        if let Some(g) = gate {
                            g.entered.store(true, Ordering::SeqCst);
                            g.entered_notify.notify_waiters();
                            let rx = g.release.lock().unwrap().take().unwrap();
                            let _ = rx.await;
                        }
                        res
                    }
                    _ => panic!("unexpected API call: expected get_user_collection"),
                }
            })
        }

        fn post_user_collection(
            &self,
            _subject_id: u64,
            _collection_type: CollectionType,
        ) -> BoxFuture<'_, CoreResult<()>> {
            let next = self.expected.lock().unwrap().pop_front().expect("post_user_collection");
            Box::pin(async move {
                match next {
                    ApiResponse::PostCollection(res) => res,
                    _ => panic!("unexpected API call: expected post_user_collection"),
                }
            })
        }

        fn get_episodes(&self, _subject_id: u64) -> BoxFuture<'_, CoreResult<PagedResponse<Episode>>> {
            let next = self.expected.lock().unwrap().pop_front().expect("get_episodes");
            Box::pin(async move {
                match next {
                    ApiResponse::GetEpisodes(res) => res,
                    _ => panic!("unexpected API call: expected get_episodes"),
                }
            })
        }

        fn patch_subject_episodes(
            &self,
            _subject_id: u64,
            _episode_ids: Vec<u64>,
            _episode_type: u8,
        ) -> BoxFuture<'_, CoreResult<()>> {
            let next = self.expected.lock().unwrap().pop_front().expect("patch_subject_episodes");
            Box::pin(async move {
                match next {
                    ApiResponse::PatchEpisodes(res) => res,
                    _ => panic!("unexpected API call: expected patch_subject_episodes"),
                }
            })
        }
    }

    struct CaptureNotifier {
        toasts: Mutex<Vec<ToastRequest>>,
    }

    impl CaptureNotifier {
        fn new() -> Self {
            Self {
                toasts: Mutex::new(Vec::new()),
            }
        }
    }

    impl AppNotifier for CaptureNotifier {
        fn show_toast(&self, toast: ToastRequest) {
            self.toasts.lock().unwrap().push(toast);
        }
        fn open_external_url(&self, _url: &str) -> CoreResult<()> {
            Ok(())
        }
    }

    fn seed_db_with_initial(db: &SqliteCache, initial: &UserCollection) {
        for t in CollectionType::ALL {
            let page = if t == initial.collection_type {
                make_page(vec![initial.clone()])
            } else {
                make_page(vec![])
            };
            db.write_cached_value(&get_collections_cache_key(t, USER), &page)
                .unwrap();
        }
    }

    #[test]
    fn retry_backoff_and_recovery_and_corrupt_task_cleanup() {
        assert_eq!(get_retry_delay_ms(0), 30_000);
        assert_eq!(get_retry_delay_ms(1), 60_000);
        assert_eq!(get_retry_delay_ms(5), 960_000);
        assert_eq!(get_retry_delay_ms(6), 1_800_000);
        assert_eq!(get_retry_delay_ms(20), 1_800_000);

        let db = SqliteCache::open_in_memory().unwrap();
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let api = Arc::new(MockApi::new());
        let observer = Arc::new(MemoryObserver::new(make_collection(CollectionType::Doing, 1)));
        let worker = CollectionTaskWorker::new(
            db.clone(),
            Arc::new(DefaultCollectionTaskExecutor::new(api)),
            observer,
            None,
            Arc::new(|| Some((1, USER.into()))),
            Arc::new(|| true),
        )
        .with_clock(clock.clone());

        // 模拟崩溃前遗留 running 任务
        db.with_connection(|c| {
            c.execute(
                "INSERT INTO collection_task_queue (id, kind, payload_json, status, attempt_count, last_error, run_after, created_at, updated_at)
                 VALUES ('set-collection-type:worker-test-user:1', 'set-collection-type', '{\"username\":\"worker-test-user\",\"subjectId\":1,\"subjectTitle\":\"A\",\"nextType\":2}', 'running', 0, NULL, 9999999999999, 100, 100)",
                [],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();

        let recovered = worker.get_queue().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].status, PersistentCollectionTaskStatus::Running);
        assert_eq!(recovered[0].run_after, 9_999_999_999_999);
    }

    #[tokio::test]
    async fn worker_keeps_foreign_and_ambiguous_rows_dormant() {
        let db = SqliteCache::open_in_memory().unwrap();
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let owner = Arc::new(std::sync::Mutex::new(Some((1, USER.to_string()))));
        let worker = CollectionTaskWorker::new(
            db.clone(),
            Arc::new(DefaultCollectionTaskExecutor::new(Arc::new(MockApi::new()))),
            Arc::new(NoopCollectionTaskObserver),
            None,
            {
                let owner = owner.clone();
                Arc::new(move || owner.lock().unwrap().clone())
            },
            Arc::new(|| false),
        )
        .with_clock(clock);
        let foreign = serde_json::json!({"username":"fixture-b", "subjectId":1, "subjectTitle":"Fixture", "nextType":2});
        upsert_persistent_collection_task_at(
            &db,
            "foreign",
            CollectionTaskKind::SetCollectionType,
            &foreign,
            0,
        )
        .unwrap();
        upsert_persistent_collection_task_at(
            &db,
            "ambiguous",
            CollectionTaskKind::SetCollectionType,
            &serde_json::json!({"subjectId":1}),
            0,
        )
        .unwrap();
        assert!(worker.get_queue().unwrap().is_empty());
        assert_eq!(worker.kick().await.unwrap(), None);
        assert!(worker.ignore_task("foreign").is_err());
        assert!(worker.retry_task("ambiguous").is_err());
        assert_eq!(read_persistent_collection_tasks(&db).unwrap().len(), 2);
        *owner.lock().unwrap() = Some((2, "fixture-b".into()));
        assert_eq!(worker.get_queue().unwrap()[0].id, "foreign");
    }

    #[cfg(windows)]
    #[test]
    fn detail_progress_recovers_after_temporary_readonly_open() {
        use crate::models::CollectionTaskPayload;
        use std::fs;

        let dir = std::env::temp_dir().join(format!("bangumini-queue-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("bangumini.db");
        // 保持另一个连接打开，以便覆盖主库和 WAL 各自降级只读的情况。
        let owner = SqliteCache::open(&path).unwrap();
        owner.with_connection(|c| {
            c.execute_batch("ALTER TABLE collection_task_queue ADD COLUMN operation_id TEXT").unwrap();
            Ok(())
        }).unwrap();
        for (file, mark_watched) in [(path.clone(), false), (dir.join("bangumini.db-wal"), true)] {
            let orig = fs::metadata(&file).unwrap().permissions();
            let mut perms = orig.clone();
            perms.set_readonly(true);
            fs::set_permissions(&file, perms).unwrap();
            let db = SqliteCache::open(&path).unwrap();
            let worker = CollectionTaskWorker::new(
                db.clone(),
                Arc::new(DefaultCollectionTaskExecutor::new(Arc::new(MockApi::new()))),
                Arc::new(NoopCollectionTaskObserver),
                None,
                Arc::new(|| Some((1, USER.into()))),
                Arc::new(|| false),
            );
            let payload = CompleteProgressTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Doing),
                target_ep: if mark_watched { 2 } else { 1 },
                total_ep: 2,
                ensure_watching: false,
                mark_watched,
            };
            let before = worker.get_queue().unwrap();
            let result = worker.enqueue_complete_progress(payload.clone());
            fs::set_permissions(&file, orig).unwrap();
            assert!(matches!(result, Err(CoreError::Storage(code)) if code == "SQLITE_READONLY"));
            assert_eq!(worker.get_queue().unwrap(), before);

            let task = worker.enqueue_complete_progress(payload.clone()).unwrap().unwrap();
            assert_eq!(task.status, PersistentCollectionTaskStatus::Pending);
            assert_eq!(task.payload, CollectionTaskPayload::CompleteProgress(payload));
            assert_eq!(get_collection_task_queue(&owner).unwrap(), vec![task]);
            db.with_connection(|c| {
                c.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
                Ok(())
            }).unwrap();
        }
        owner.with_connection(|c| {
            c.execute_batch("PRAGMA query_only = ON").unwrap();
            Ok(())
        }).unwrap();
        assert!(matches!(
            upsert_persistent_collection_task(&owner, "blocked", CollectionTaskKind::SetProgress, &()),
            Err(CoreError::Storage(code)) if code == "SQLITE_READONLY"
        ));
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }


    // ---------- Ported from scripts/test-collection-worker.mjs ----------

    #[tokio::test]
    async fn ported_worker_mark_watched_does_not_regress_to_watching() {
        let db = SqliteCache::open_in_memory().unwrap();
        let initial = make_collection(CollectionType::Doing, 1);
        seed_db_with_initial(&db, &initial);
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let api = Arc::new(MockApi::new());
        let observer = Arc::new(MemoryObserver::new(initial));
        let worker = CollectionTaskWorker::new(
            db.clone(),
            Arc::new(DefaultCollectionTaskExecutor::new(api.clone())),
            observer.clone(),
            None,
            Arc::new(|| Some((1, USER.into()))),
            Arc::new(|| true),
        )
        .with_clock(clock);

        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Doing, 1))), None));
        api.push(ApiResponse::GetEpisodes(Ok(PagedResponse {
            data: vec![
                Episode { id: 101, ep_type: 0, sort: 1.0, ..Default::default() },
                Episode { id: 102, ep_type: 0, sort: 2.0, ..Default::default() },
            ],
            total: 2,
            limit: 30,
            offset: 0,
        })));
        api.push(ApiResponse::PatchEpisodes(Ok(())));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Doing, 2))), None));
        api.push(ApiResponse::PostCollection(Ok(())));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Collect, 2))), None));

        let task = worker
            .enqueue_complete_progress(CompleteProgressTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Doing),
                target_ep: 2,
                total_ep: 2,
                ensure_watching: false,
                mark_watched: true,
            })
            .unwrap()
            .unwrap();
        assert_eq!(task.status, PersistentCollectionTaskStatus::Pending);
        let begin = observer.updates.lock().unwrap().len();

        let next = worker.kick().await.unwrap();
        assert_eq!(next, None);
        api.assert_drained();
        assert!(worker.get_queue().unwrap().is_empty());
        observer.assert_no_regression(begin, CollectionType::Collect, 2, SortedGroup::Completed);
    }

    #[tokio::test]
    async fn ported_worker_ensure_watching_keeps_completed_group() {
        let db = SqliteCache::open_in_memory().unwrap();
        let initial = make_collection(CollectionType::Doing, 1);
        seed_db_with_initial(&db, &initial);
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let api = Arc::new(MockApi::new());
        let observer = Arc::new(MemoryObserver::new(initial));
        let worker = CollectionTaskWorker::new(
            db.clone(),
            Arc::new(DefaultCollectionTaskExecutor::new(api.clone())),
            observer.clone(),
            None,
            Arc::new(|| Some((1, USER.into()))),
            Arc::new(|| true),
        )
        .with_clock(clock);

        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Doing, 1))), None));
        api.push(ApiResponse::GetEpisodes(Ok(PagedResponse {
            data: vec![
                Episode { id: 101, ep_type: 0, sort: 1.0, ..Default::default() },
                Episode { id: 102, ep_type: 0, sort: 2.0, ..Default::default() },
            ],
            total: 2,
            limit: 30,
            offset: 0,
        })));
        api.push(ApiResponse::PatchEpisodes(Ok(())));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Doing, 2))), None));

        worker
            .enqueue_complete_progress(CompleteProgressTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Doing),
                target_ep: 2,
                total_ep: 2,
                ensure_watching: true,
                mark_watched: false,
            })
            .unwrap();
        let begin = observer.updates.lock().unwrap().len();

        worker.kick().await.unwrap();
        api.assert_drained();
        assert!(worker.get_queue().unwrap().is_empty());
        observer.assert_no_regression(begin, CollectionType::Doing, 2, SortedGroup::Completed);
    }

    #[tokio::test]
    async fn ported_worker_late_response_does_not_overwrite_newly_enqueued_target() {
        let db = SqliteCache::open_in_memory().unwrap();
        let initial = make_collection(CollectionType::Doing, 1);
        seed_db_with_initial(&db, &initial);
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let api = Arc::new(MockApi::new());
        let observer = Arc::new(MemoryObserver::new(initial));
        let worker = Arc::new(
            CollectionTaskWorker::new(
                db.clone(),
                Arc::new(DefaultCollectionTaskExecutor::new(api.clone())),
                observer.clone(),
                None,
                Arc::new(|| Some((1, USER.into()))),
                Arc::new(|| true),
            )
            .with_clock(clock.clone()),
        );

        let (gate, release_tx, entered, entered_notify) = Gate::pair();
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Doing, 1))), None));
        api.push(ApiResponse::PostCollection(Ok(())));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Collect, 1))), Some(gate)));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Collect, 1))), None));
        api.push(ApiResponse::PostCollection(Ok(())));
        api.push(ApiResponse::GetCollection(Ok(Some(make_collection(CollectionType::Dropped, 1))), None));

        let old_task = worker
            .enqueue_set_collection_type(SetCollectionTypeTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Doing),
                next_type: CollectionType::Collect,
            })
            .unwrap()
            .unwrap();

        let worker_for_task = worker.clone();
        let kick_handle = tokio::spawn(async move { worker_for_task.kick().await });

        while !entered.load(Ordering::SeqCst) {
            entered_notify.notified().await;
        }
        assert_eq!(
            worker.get_queue().unwrap()[0].status,
            PersistentCollectionTaskStatus::Running
        );

        // 推进时钟确保新任务拥有独立 ID 与严格更新的时间戳
        clock.tick(10);
        let new_task = worker
            .enqueue_set_collection_type(SetCollectionTypeTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Collect),
                next_type: CollectionType::Dropped,
            })
            .unwrap()
            .unwrap();
        assert_ne!(new_task.id, old_task.id);
        assert_eq!(new_task.status, PersistentCollectionTaskStatus::Pending);
        assert_eq!(worker.get_queue().unwrap().len(), 2);

        let begin = observer.updates.lock().unwrap().len();
        release_tx.send(()).unwrap();
        kick_handle.await.unwrap().unwrap();

        api.assert_drained();
        assert!(worker.get_queue().unwrap().is_empty());
        let finished_count = observer
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.status == CollectionTaskEventStatus::Finished)
            .count();
        assert_eq!(finished_count, 2);
        observer.assert_no_regression(
            begin,
            CollectionType::Dropped,
            1,
            SortedGroup::FinishedStarted,
        );
    }

    #[tokio::test]
    async fn worker_failure_schedules_exponential_backoff_and_toasts() {
        let db = SqliteCache::open_in_memory().unwrap();
        let initial = make_collection(CollectionType::Doing, 1);
        seed_db_with_initial(&db, &initial);
        let clock = Arc::new(FakeClock::new(1_700_000_000_000));
        let api = Arc::new(MockApi::new());
        let observer = Arc::new(MemoryObserver::new(initial));
        let notifier = Arc::new(CaptureNotifier::new());
        let worker = CollectionTaskWorker::new(
            db.clone(),
            Arc::new(DefaultCollectionTaskExecutor::new(api.clone())),
            observer.clone(),
            Some(notifier.clone()),
            Arc::new(|| Some((1, USER.into()))),
            Arc::new(|| true),
        )
        .with_clock(clock.clone());

        api.push(ApiResponse::GetCollection(
            Err(CoreError::Network("timeout".into())),
            None,
        ));
        worker
            .enqueue_set_collection_type(SetCollectionTypeTaskPayload {
                username: USER.into(),
                subject_id: SUBJECT_ID,
                subject_title: "测试条目".into(),
                previous_type: Some(CollectionType::Doing),
                next_type: CollectionType::Collect,
            })
            .unwrap();

        let next_run = worker.kick().await.unwrap();
        assert_eq!(next_run, Some(1_700_000_030_000));
        assert_eq!(notifier.toasts.lock().unwrap().len(), 1);
        let queue = worker.get_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].status, PersistentCollectionTaskStatus::Failed);
        assert_eq!(queue[0].attempt_count, 1);
        assert_eq!(queue[0].run_after, 1_700_000_030_000);
        assert_eq!(worker.next_retry_delay_ms().unwrap(), Some(30_000));

        // 到达退避时刻后再次失败，指数退避至 60s
        clock.tick(30_000);
        api.push(ApiResponse::GetCollection(
            Err(CoreError::Network("still down".into())),
            None,
        ));
        let next_run_2 = worker.kick().await.unwrap();
        assert_eq!(next_run_2, Some(1_700_000_090_000));
        assert_eq!(worker.get_queue().unwrap()[0].attempt_count, 2);

        // 忽略任务则立即从队列删除
        worker.ignore_task(&queue[0].id).unwrap();
        assert!(worker.get_queue().unwrap().is_empty());
        let _ = CollectionTaskKind::SetProgress;
        let _ = SetProgressTaskPayload {
            username: USER.into(),
            subject_id: SUBJECT_ID,
            subject_title: "测试".into(),
            previous_type: None,
            target_ep: 1,
            ensure_watching: true,
        };
    }
}
