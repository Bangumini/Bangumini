//! 共享强类型数据模型（1:1 映射 Bangumi、AniList、原生配置、离线队列与偏置同步协议）。
//! 保持与现有 `bangumini.db` SQLite JSON 载荷及 Windows Credential Manager 凭证格式完全兼容。

pub mod anilist;
pub mod bangumi;
pub mod config;
pub mod offset_sync;
pub mod queue;
pub(crate) mod serde_helpers;

pub use anilist::*;
pub use bangumi::*;
pub use config::*;
pub use offset_sync::*;
pub use queue::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_sqlite_subject_with_nulls_and_slim_fields() {
        let slim_json = r#"{
            "id": 12345,
            "type": 2,
            "name": "Test Anime",
            "name_cn": null,
            "short_summary": "Slim summary from collection API",
            "eps": 12,
            "total_episodes": null,
            "score": 8.2,
            "rank": 100,
            "date": null,
            "images": {
                "large": "https://lain.bgm.tv/pic/cover/l/ab.jpg",
                "common": null,
                "medium": "",
                "small": "",
                "grid": ""
            }
        }"#;
        let subject: Subject = serde_json::from_str(slim_json).expect("slim subject should parse");
        assert_eq!(subject.id, 12345);
        assert_eq!(subject.subject_type, SubjectType::Anime);
        assert_eq!(subject.summary, "Slim summary from collection API");
        assert_eq!(subject.score, Some(8.2));
        assert_eq!(subject.rating.total, 0);
        assert_eq!(subject.date, "");
    }

    #[test]
    fn roundtrips_collection_type_and_subject_type() {
        for (val, expected) in [
            (1u8, CollectionType::Wish),
            (2, CollectionType::Collect),
            (3, CollectionType::Doing),
            (4, CollectionType::OnHold),
            (5, CollectionType::Dropped),
        ] {
            let json = serde_json::to_string(&expected).unwrap();
            assert_eq!(json, val.to_string());
            let parsed: CollectionType = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, expected);
        }
        assert!(serde_json::from_str::<CollectionType>("6").is_err());

        let unknown_st: SubjectType = serde_json::from_str("99").unwrap();
        assert_eq!(unknown_st, SubjectType::Other(99));
        assert_eq!(serde_json::to_string(&unknown_st).unwrap(), "99");
        assert_eq!(SubjectType::Anime.label(), Some("动画"));
    }

    #[test]
    fn roundtrips_anilist_cache_and_next_season_models() {
        let scheduled_json =
            r#"{"status":"scheduled","airingAt":1700000000,"episode":5,"fetchedAt":1700000100}"#;
        let rec: AiringCacheRecord = serde_json::from_str(scheduled_json).unwrap();
        assert!(rec.is_scheduled());
        assert_eq!(rec.fetched_at(), 1700000100);

        let no_sched: AiringCacheRecord =
            serde_json::from_str(r#"{"status":"no_schedule","fetchedAt":123}"#).unwrap();
        assert!(!no_sched.is_scheduled());

        let match_json = r#"{"query":"Frieren","bangumiId":400602,"nameCn":"葬送的芙莉莲"}"#;
        let matched: NextSeasonBangumiMatch = serde_json::from_str(match_json).unwrap();
        assert_eq!(matched.bangumi_id, Some(400602));
        assert_eq!(matched.confidence, NextSeasonMatchConfidence::High);
        assert!(matched.candidates.is_empty());

        let low_match = NextSeasonBangumiMatch {
            query: "Test".into(),
            bangumi_id: Some(123),
            name_cn: Some("测试".into()),
            confidence: NextSeasonMatchConfidence::Low,
            candidates: vec![NextSeasonBangumiCandidate {
                id: 123,
                name: "Test".into(),
                name_cn: "测试".into(),
                date: "2027-01-01".into(),
                cover: "https://lain.bgm.tv/pic/cover/c/a.jpg".into(),
                similarity_pct: 74,
            }],
        };
        let encoded = serde_json::to_string(&low_match).unwrap();
        let decoded: NextSeasonBangumiMatch = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, low_match);
        assert_eq!(decoded.candidates[0].display_name(), "测试");
    }

    #[test]
    fn deserializes_partial_native_config_with_defaults() {
        let cfg: NativeConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.migrated_from_webview2);
        assert_eq!(cfg.shortcut.accelerator, DEFAULT_SHORTCUT_ACCELERATOR);
        assert!(cfg.shortcut.fullscreen_suppress);
        assert!(cfg.general.copy_title_with_season);
        assert!(!cfg.general.cross_season_count);
        assert!(cfg.update.auto_check);
        assert_eq!(cfg.proxy.protocol, "http");
    }

    #[test]
    fn roundtrips_offset_sync_config_and_database() {
        let s3_json = r#"{
            "provider": "s3",
            "autoSync": true,
            "prefix": "bangumini",
            "endpoint": "https://example.r2.cloudflarestorage.com",
            "region": "auto",
            "bucket": "my-bucket",
            "accessKeyId": "AKIA",
            "secretAccessKey": "SECRET",
            "forcePathStyle": true
        }"#;
        let cfg: OffsetSyncConfig = serde_json::from_str(s3_json).unwrap();
        assert!(cfg.auto_sync());
        assert_eq!(cfg.prefix(), "bangumini");

        let db_json = r#"{
            "version": 1,
            "legacyOwner": null,
            "accounts": {
                "guest": {
                    "syncEnabled": false,
                    "records": { "100": { "days": -1, "revision": "r1", "updatedAt": 42 } },
                    "bases": {},
                    "syncedAt": {}
                }
            }
        }"#;
        let db: AiringOffsetAccountsDatabase = serde_json::from_str(db_json).unwrap();
        assert_eq!(db.accounts["guest"].records["100"].days, -1);
    }

    #[test]
    fn deserializes_fractional_episode_numbers() {
        let ep_json = r#"{
            "id": 1,
            "subject_id": 2,
            "name": "SP",
            "name_cn": "特别篇",
            "type": 1,
            "sort": 12.5,
            "ep": 1.5,
            "airdate": "2026-08-01",
            "duration": "24:00",
            "status": "Air"
        }"#;
        let ep: Episode = serde_json::from_str(ep_json).unwrap();
        assert_eq!(ep.ep, 1.5);
        assert_eq!(ep.sort, 12.5);
    }
}
