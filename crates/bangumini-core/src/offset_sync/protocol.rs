//! 个人放送偏置同步协议 v1 校验、三路合并与配置/路径规范化。
//! 对应 `shared/airing-offset-sync.ts` 与 `shared/offset-sync-config.ts`。

use std::collections::BTreeSet;

use serde_json::Value;
use url::Url;

use crate::domain::airing_offset::is_valid_airing_offset_days;
use crate::models::{
    MAX_OFFSET_REVISION_LEN, MAX_OFFSET_SYNC_BYTES, MAX_OFFSET_SYNC_RECORDS,
    OFFSET_SYNC_DOCUMENT_KIND, OffsetSyncConfig, OffsetSyncConflict, OffsetSyncDocument,
    OffsetSyncRecord, OffsetSyncRecords,
};
use crate::traits::{CoreError, CoreResult};

/// JavaScript `Number.MAX_SAFE_INTEGER` (`2^53 - 1`)，用于严格兼容跨端整数安全范围。
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// 三路合并候选结果（与 `shared/airing-offset-sync.ts` 保持 1:1 语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOffsetSyncResult {
    pub local: OffsetSyncRecords,
    pub remote: OffsetSyncRecords,
    pub base: OffsetSyncRecords,
    pub conflicts: Vec<OffsetSyncConflict>,
}

/// 校验规范十进制正安全整数 subjectId 字符串（`1..=9007199254740991`，无前导零）。
pub fn parse_valid_subject_id_key(key: &str) -> Option<u64> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || !(b'1'..=b'9').contains(&bytes[0]) {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let id = key.parse::<u64>().ok()?;
    if (1..=MAX_SAFE_INTEGER).contains(&id) {
        Some(id)
    } else {
        None
    }
}

/// 校验单个 `revision` 是否非空且不超过 128 个 UTF-16 code units。
pub fn is_valid_revision(revision: &str) -> bool {
    !revision.is_empty() && revision.encode_utf16().count() <= MAX_OFFSET_REVISION_LEN
}

/// 校验单条记录字段合法性。
pub fn validate_offset_sync_record(record: &OffsetSyncRecord) -> CoreResult<()> {
    if !is_valid_airing_offset_days(record.days) {
        return Err(CoreError::Validation("Invalid offset sync record".into()));
    }
    if !is_valid_revision(&record.revision) {
        return Err(CoreError::Validation("Invalid offset sync record".into()));
    }
    if record.updated_at > MAX_SAFE_INTEGER {
        return Err(CoreError::Validation("Invalid offset sync record".into()));
    }
    Ok(())
}

/// 校验整份记录映射（条数上限 10000，key 合法且各记录有效）。
pub fn validate_offset_sync_records(records: &OffsetSyncRecords) -> CoreResult<()> {
    if records.len() > MAX_OFFSET_SYNC_RECORDS {
        return Err(CoreError::Validation("Too many offset sync records".into()));
    }
    for (key, record) in records {
        if parse_valid_subject_id_key(key).is_none() {
            return Err(CoreError::Validation(
                "Invalid offset sync subject ID".into(),
            ));
        }
        validate_offset_sync_record(record)?;
    }
    Ok(())
}

fn validate_record_json_value(value: &Value) -> CoreResult<OffsetSyncRecord> {
    let obj = value
        .as_object()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;
    if obj.len() != 3 {
        return Err(CoreError::Validation("Invalid offset sync record".into()));
    }
    let days_val = obj
        .get("days")
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;
    let rev_val = obj
        .get("revision")
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;
    let updated_val = obj
        .get("updatedAt")
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;

    let days_i64 = days_val
        .as_i64()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;
    let days = i32::try_from(days_i64)
        .map_err(|_| CoreError::Validation("Invalid offset sync record".into()))?;
    let revision = rev_val
        .as_str()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;
    let updated_at = updated_val
        .as_u64()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync record".into()))?;

    let record = OffsetSyncRecord {
        days,
        revision: revision.to_string(),
        updated_at,
    };
    validate_offset_sync_record(&record)?;
    Ok(record)
}

pub(crate) fn parse_records_json_value(value: &Value) -> CoreResult<OffsetSyncRecords> {
    let obj = value
        .as_object()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync records".into()))?;
    if obj.len() > MAX_OFFSET_SYNC_RECORDS {
        return Err(CoreError::Validation("Too many offset sync records".into()));
    }
    let mut records = OffsetSyncRecords::new();
    for (key, rec_val) in obj {
        if parse_valid_subject_id_key(key).is_none() {
            return Err(CoreError::Validation(
                "Invalid offset sync subject ID".into(),
            ));
        }
        let record = validate_record_json_value(rec_val)?;
        records.insert(key.clone(), record);
    }
    Ok(records)
}

/// 解析并严格校验 v1 同步文档（含 2 MiB UTF-8 上限、精确字段白名单与精确账号匹配）。
pub fn parse_offset_sync_document(raw: &str, account: &str) -> CoreResult<OffsetSyncDocument> {
    if raw.len() > MAX_OFFSET_SYNC_BYTES {
        return Err(CoreError::Validation(
            "Offset sync document exceeds 2 MiB".into(),
        ));
    }
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| CoreError::Validation("Invalid offset sync document".into()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| CoreError::Validation("Invalid offset sync document or account".into()))?;
    if obj.len() != 4 {
        return Err(CoreError::Validation(
            "Invalid offset sync document or account".into(),
        ));
    }
    let schema_version = obj
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreError::Validation("Invalid offset sync document or account".into()))?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::Validation("Invalid offset sync document or account".into()))?;
    let doc_account = obj
        .get("account")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::Validation("Invalid offset sync document or account".into()))?;
    let records_val = obj
        .get("records")
        .ok_or_else(|| CoreError::Validation("Invalid offset sync document or account".into()))?;

    if schema_version != 1 || kind != OFFSET_SYNC_DOCUMENT_KIND || doc_account != account {
        return Err(CoreError::Validation(
            "Invalid offset sync document or account".into(),
        ));
    }

    let records = parse_records_json_value(records_val)?;
    Ok(OffsetSyncDocument {
        schema_version: 1,
        kind: OFFSET_SYNC_DOCUMENT_KIND.to_string(),
        account: account.to_string(),
        records,
    })
}

/// 创建并校验可上传的 v1 同步文档（并验证序列化后 UTF-8 不超过 2 MiB）。
pub fn create_offset_sync_document(
    account: &str,
    records: &OffsetSyncRecords,
) -> CoreResult<OffsetSyncDocument> {
    validate_offset_sync_records(records)?;
    let document = OffsetSyncDocument {
        schema_version: 1,
        kind: OFFSET_SYNC_DOCUMENT_KIND.to_string(),
        account: account.to_string(),
        records: records.clone(),
    };
    let serialized = serde_json::to_string(&document)
        .map_err(|_| CoreError::Validation("Invalid offset sync document".into()))?;
    if serialized.len() > MAX_OFFSET_SYNC_BYTES {
        return Err(CoreError::Validation(
            "Offset sync document exceeds 2 MiB".into(),
        ));
    }
    Ok(document)
}

/// 比较两条记录（包含 `days`、`revision` 与 `updatedAt`）。
pub fn same_offset_sync_record(
    a: Option<&OffsetSyncRecord>,
    b: Option<&OffsetSyncRecord>,
) -> bool {
    a == b
}

/// 比较两个记录映射（所有键值对完全一致）。
pub fn same_offset_sync_records(a: &OffsetSyncRecords, b: &OffsetSyncRecords) -> bool {
    a == b
}

/// 纯三路合并（仅以 `days + revision` 判定修改意图，绝不以 `updatedAt` 裁决冲突）。
pub fn merge_offset_sync_records(
    base: &OffsetSyncRecords,
    local: &OffsetSyncRecords,
    remote: &OffsetSyncRecords,
) -> CoreResult<MergeOffsetSyncResult> {
    validate_offset_sync_records(base)?;
    validate_offset_sync_records(local)?;
    validate_offset_sync_records(remote)?;

    let mut next_local = OffsetSyncRecords::new();
    let mut next_remote = OffsetSyncRecords::new();
    let mut next_base = OffsetSyncRecords::new();
    let mut conflicts = Vec::new();

    let keys: BTreeSet<&str> = base
        .keys()
        .chain(local.keys())
        .chain(remote.keys())
        .map(String::as_str)
        .collect();

    for key in keys {
        // 缺失 key 从不表示删除；恢复默认也必须携带永久保留的 days=0 记录。
        let previous = base.get(key);
        let local_record = local.get(key).or(previous);
        let remote_record = remote.get(key).or(previous);

        // revision 表达编辑意图；updatedAt 仅显示，不参与修改检测或胜负判定。
        let local_changed = match (local_record, previous) {
            (Some(l), Some(p)) => l.days != p.days || l.revision != p.revision,
            (None, None) => false,
            _ => true,
        };
        let remote_changed = match (remote_record, previous) {
            (Some(r), Some(p)) => r.days != p.days || r.revision != p.revision,
            (None, None) => false,
            _ => true,
        };

        if let (Some(l), Some(r)) = (local_record, remote_record)
            && local_changed
            && remote_changed
            && l.days != r.days
        {
            next_local.insert(key.to_string(), l.clone());
            next_remote.insert(key.to_string(), r.clone());
            // 冲突必须保留旧基线，包括首次同步时没有基线这一事实。
            if let Some(p) = previous {
                next_base.insert(key.to_string(), p.clone());
            }
            let subject_id = parse_valid_subject_id_key(key)
                .ok_or_else(|| CoreError::Validation("Invalid offset sync subject ID".into()))?;
            conflicts.push(OffsetSyncConflict {
                subject_id,
                local: l.clone(),
                remote: r.clone(),
            });
            continue;
        }

        // 值已相同则直接采用远端版本，避免仅 revision 不同引发来回写入。
        let same_days = match (local_record, remote.get(key)) {
            (Some(l), Some(r_raw)) => l.days == r_raw.days,
            _ => false,
        };
        let merged = if same_days {
            remote_record
        } else if local_changed {
            local_record
        } else {
            remote_record
        };

        if let Some(m) = merged {
            next_local.insert(key.to_string(), m.clone());
            next_remote.insert(key.to_string(), m.clone());
            next_base.insert(key.to_string(), m.clone());
        }
    }

    Ok(MergeOffsetSyncResult {
        local: next_local,
        remote: next_remote,
        base: next_base,
        conflicts,
    })
}

/// 校验并规范化存储目录前缀。
pub fn normalize_offset_sync_prefix(prefix: &str) -> CoreResult<String> {
    let value = prefix.trim().trim_matches('/');
    if value.is_empty()
        || value.encode_utf16().count() > 512
        || value.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.chars().any(|c| {
                    ('\u{0000}'..='\u{001f}').contains(&c) || matches!(c, '\\' | '?' | '#' | '%')
                })
        })
    {
        return Err(CoreError::Validation(
            "存储目录不能为空，也不能包含路径跳转、百分号或查询参数".into(),
        ));
    }
    Ok(value.to_string())
}

/// 生成统一远端对象键：`<prefix>/accounts/<encodeURIComponent(account)>/airing-offsets.v1.json`。
pub fn offset_sync_object_key(prefix: &str, account: &str) -> CoreResult<String> {
    if account.is_empty()
        || account.encode_utf16().count() > 128
        || account
            .chars()
            .any(|c| ('\u{0000}'..='\u{001f}').contains(&c) || c == '/' || c == '\\')
    {
        return Err(CoreError::Validation("Bangumi 账号标识无效".into()));
    }
    let normalized_prefix = normalize_offset_sync_prefix(prefix)?;
    Ok(format!(
        "{normalized_prefix}/accounts/{}/airing-offsets.v1.json",
        encode_uri_component(account)
    ))
}

/// 精确等价于 JavaScript `encodeURIComponent`（不编码 `A-Z a-z 0-9 - _ . ! ~ * ' ( )`）。
fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(*byte as char),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

pub(crate) fn secure_endpoint(raw: &str) -> CoreResult<String> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed)
        .map_err(|_| CoreError::Validation("请输入完整的 HTTPS 存储地址".into()))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CoreError::Validation(
            "存储地址必须使用 HTTPS，且不能包含凭证、查询参数或片段".into(),
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// 校验并规范化 WebDAV / S3 同步配置。
pub fn normalize_offset_sync_config(input: &OffsetSyncConfig) -> CoreResult<OffsetSyncConfig> {
    let prefix = normalize_offset_sync_prefix(input.prefix())?;
    match input {
        OffsetSyncConfig::WebDav {
            auto_sync,
            url,
            username,
            password,
            ..
        } => {
            let trimmed_user = username.trim();
            if trimmed_user.is_empty() || password.is_empty() {
                return Err(CoreError::Validation("请填写 WebDAV 用户名和密码".into()));
            }
            Ok(OffsetSyncConfig::WebDav {
                auto_sync: *auto_sync,
                prefix,
                url: secure_endpoint(url)?,
                username: trimmed_user.to_string(),
                password: password.clone(),
            })
        }
        OffsetSyncConfig::S3 {
            auto_sync,
            endpoint,
            region,
            bucket,
            access_key_id,
            secret_access_key,
            session_token,
            force_path_style,
            ..
        } => {
            let trimmed_bucket = bucket.trim();
            if trimmed_bucket.is_empty()
                || trimmed_bucket.encode_utf16().count() > 255
                || trimmed_bucket.chars().any(|c| {
                    c.is_whitespace()
                        || ('\u{0000}'..='\u{001f}').contains(&c)
                        || matches!(c, '/' | '\\' | '?' | '#')
                })
            {
                return Err(CoreError::Validation("请填写有效的 S3 Bucket 名称".into()));
            }
            let trimmed_region = region.trim();
            let trimmed_access = access_key_id.trim();
            if trimmed_region.is_empty() || trimmed_access.is_empty() || secret_access_key.is_empty()
            {
                return Err(CoreError::Validation(
                    "请填写 S3 Region、Access Key ID 和 Secret Access Key".into(),
                ));
            }
            let normalized_token = session_token.as_ref().filter(|s| !s.is_empty()).cloned();
            Ok(OffsetSyncConfig::S3 {
                auto_sync: *auto_sync,
                prefix,
                endpoint: secure_endpoint(endpoint)?,
                region: trimmed_region.to_string(),
                bucket: trimmed_bucket.to_string(),
                access_key_id: trimmed_access.to_string(),
                secret_access_key: secret_access_key.clone(),
                session_token: normalized_token,
                force_path_style: *force_path_style,
            })
        }
    }
}

/// 生成隔离目标基线键（密钥轮换不改变基线，不同账号/目标/WebDAV 登录身份不共享基线）。
pub fn offset_sync_target_key(input: &OffsetSyncConfig, account: &str) -> CoreResult<String> {
    let config = normalize_offset_sync_config(input)?;
    let key = offset_sync_object_key(config.prefix(), account)?;
    let json = match &config {
        OffsetSyncConfig::WebDav { url, username, .. } => {
            serde_json::to_string(&("webdav", url, username, key))
        }
        OffsetSyncConfig::S3 {
            endpoint,
            region,
            bucket,
            force_path_style,
            ..
        } => serde_json::to_string(&("s3", endpoint, region, bucket, *force_path_style, key)),
    }
    .map_err(|_| CoreError::Validation("同步配置无效".into()))?;
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(days: i32, revision: &str, updated_at: u64) -> OffsetSyncRecord {
        OffsetSyncRecord {
            days,
            revision: revision.to_string(),
            updated_at,
        }
    }

    fn rec(days: i32) -> OffsetSyncRecord {
        record(days, "edit-1", 1)
    }

    fn doc(records: OffsetSyncRecords, account: &str) -> OffsetSyncDocument {
        OffsetSyncDocument {
            schema_version: 1,
            kind: OFFSET_SYNC_DOCUMENT_KIND.to_string(),
            account: account.to_string(),
            records,
        }
    }

    fn recs(items: impl IntoIterator<Item = (&'static str, OffsetSyncRecord)>) -> OffsetSyncRecords {
        items
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    #[test]
    fn roundtrip_preserves_offsets_tombstone_and_exact_account() {
        let records = recs([
            ("1", rec(-365)),
            ("2", rec(0)),
            ("9007199254740991", rec(365)),
        ]);
        let expected = doc(records.clone(), "alice");
        let created = create_offset_sync_document("alice", &records).unwrap();
        assert_eq!(created, expected);
        let raw = serde_json::to_string(&created).unwrap();
        assert_eq!(parse_offset_sync_document(&raw, "alice").unwrap(), expected);
    }

    #[test]
    fn rejects_invalid_documents_and_records_atomically() {
        for raw in ["", "{", "null", "[]", "true"] {
            assert!(parse_offset_sync_document(raw, "alice").is_err());
        }

        let base_doc = serde_json::to_value(doc(OffsetSyncRecords::new(), "alice")).unwrap();
        let invalid_patches = [
            serde_json::json!({"schemaVersion": 2}),
            serde_json::json!({"schemaVersion": "1"}),
            serde_json::json!({"kind": "other"}),
            serde_json::json!({"account": "Alice"}),
            serde_json::json!({"account": "alice "}),
            serde_json::json!({"account": "昵称"}),
            serde_json::json!({"records": null}),
            serde_json::json!({"records": []}),
            serde_json::json!({"records": 1}),
        ];
        for patch in invalid_patches {
            let mut v = base_doc.clone();
            for (k, val) in patch.as_object().unwrap() {
                v.as_object_mut().unwrap().insert(k.clone(), val.clone());
            }
            assert!(
                parse_offset_sync_document(&serde_json::to_string(&v).unwrap(), "alice").is_err()
            );
        }

        for key in [
            "0",
            "-1",
            "01",
            "1.0",
            "1e2",
            " 1",
            "9007199254740992",
            "__proto__",
            "constructor",
            "prototype",
        ] {
            let raw = serde_json::json!({
                "schemaVersion": 1,
                "kind": OFFSET_SYNC_DOCUMENT_KIND,
                "account": "alice",
                "records": {
                    "1": rec(1),
                    key: rec(2),
                }
            })
            .to_string();
            assert!(
                parse_offset_sync_document(&raw, "alice").is_err(),
                "expected key {key} to fail"
            );
        }

        let invalid_records = [
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"days": 366, "revision": "edit-1", "updatedAt": 1}),
            serde_json::json!({"days": -366, "revision": "edit-1", "updatedAt": 1}),
            serde_json::json!({"days": 0.5, "revision": "edit-1", "updatedAt": 1}),
            serde_json::json!({"days": "1", "revision": "edit-1", "updatedAt": 1}),
            serde_json::json!({"days": 1, "revision": "", "updatedAt": 1}),
            serde_json::json!({"days": 1, "revision": "x".repeat(129), "updatedAt": 1}),
            serde_json::json!({"days": 1, "revision": 1, "updatedAt": 1}),
            serde_json::json!({"days": 1, "revision": "r", "updatedAt": -1}),
            serde_json::json!({"days": 1, "revision": "r", "updatedAt": 0.5}),
            serde_json::json!({"days": 1, "revision": "r", "updatedAt": MAX_SAFE_INTEGER + 1}),
        ];
        for invalid in invalid_records {
            let raw = serde_json::json!({
                "schemaVersion": 1,
                "kind": OFFSET_SYNC_DOCUMENT_KIND,
                "account": "alice",
                "records": {
                    "1": rec(1),
                    "2": invalid,
                }
            })
            .to_string();
            assert!(parse_offset_sync_document(&raw, "alice").is_err());
        }

        for invalid_typed in [
            record(366, "r", 1),
            record(-366, "r", 1),
            record(1, "", 1),
            record(1, &"x".repeat(129), 1),
            record(1, "r", MAX_SAFE_INTEGER + 1),
        ] {
            let map = recs([("1", rec(1)), ("2", invalid_typed)]);
            assert!(create_offset_sync_document("alice", &map).is_err());
        }
    }

    #[test]
    fn enforces_utf8_byte_limit_and_10000_records_limit() {
        assert_eq!(MAX_OFFSET_SYNC_BYTES, 2 * 1024 * 1024);
        let raw = serde_json::to_string(&doc(OffsetSyncRecords::new(), "alice")).unwrap();
        let at_limit = format!("{raw}{}", " ".repeat(MAX_OFFSET_SYNC_BYTES - raw.len()));
        assert_eq!(
            parse_offset_sync_document(&at_limit, "alice").unwrap(),
            doc(OffsetSyncRecords::new(), "alice")
        );
        assert!(parse_offset_sync_document(&format!("{at_limit} "), "alice").is_err());

        let unicode = serde_json::to_string(&doc(OffsetSyncRecords::new(), "汉😀")).unwrap();
        let utf16_len = unicode.encode_utf16().count();
        let too_large = format!(
            "{unicode}{}",
            " ".repeat(MAX_OFFSET_SYNC_BYTES - utf16_len)
        );
        assert!(parse_offset_sync_document(&too_large, "汉😀").is_err());

        let many: OffsetSyncRecords = (1..=10_000)
            .map(|i| (i.to_string(), rec(0)))
            .collect();
        assert_eq!(
            create_offset_sync_document("alice", &many)
                .unwrap()
                .records
                .len(),
            10_000
        );
        let many_raw = serde_json::to_string(&doc(many.clone(), "alice")).unwrap();
        assert_eq!(
            parse_offset_sync_document(&many_raw, "alice")
                .unwrap()
                .records
                .len(),
            10_000
        );

        let mut excess = many.clone();
        excess.insert("10001".to_string(), rec(1));
        assert!(create_offset_sync_document("alice", &excess).is_err());
        let excess_raw = serde_json::to_string(&doc(excess, "alice")).unwrap();
        assert!(parse_offset_sync_document(&excess_raw, "alice").is_err());

        let multibyte: OffsetSyncRecords = many
            .keys()
            .map(|k| (k.clone(), record(1, &"汉".repeat(128), 1)))
            .collect();
        assert!(create_offset_sync_document("alice", &multibyte).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_snapshots_created_document() {
        let mut with_future =
            serde_json::to_value(doc(OffsetSyncRecords::new(), "alice")).unwrap();
        with_future
            .as_object_mut()
            .unwrap()
            .insert("future".into(), serde_json::json!(1));
        assert!(parse_offset_sync_document(&with_future.to_string(), "alice").is_err());

        let record_with_future = serde_json::json!({
            "schemaVersion": 1,
            "kind": OFFSET_SYNC_DOCUMENT_KIND,
            "account": "alice",
            "records": {
                "1": { "days": 1, "revision": "r", "updatedAt": 1, "future": 1 }
            }
        });
        assert!(parse_offset_sync_document(&record_with_future.to_string(), "alice").is_err());

        let mut records = recs([("1", record(1, &"r".repeat(128), MAX_SAFE_INTEGER))]);
        let created = create_offset_sync_document("alice", &records).unwrap();
        records.get_mut("1").unwrap().days = 2;
        assert_eq!(created.records["1"].days, 1);
    }

    #[test]
    fn equality_includes_revision_and_updated_at() {
        assert!(same_offset_sync_record(None, None));
        assert!(!same_offset_sync_record(Some(&rec(0)), None));
        assert!(!same_offset_sync_record(None, Some(&rec(0))));
        assert!(same_offset_sync_record(Some(&rec(1)), Some(&rec(1))));
        assert!(!same_offset_sync_record(Some(&rec(1)), Some(&rec(2))));
        assert!(!same_offset_sync_record(
            Some(&rec(1)),
            Some(&record(1, "new-edit", 1))
        ));
        assert!(!same_offset_sync_record(
            Some(&rec(1)),
            Some(&record(1, "edit-1", 2))
        ));
        assert!(same_offset_sync_records(
            &OffsetSyncRecords::new(),
            &OffsetSyncRecords::new()
        ));
        assert!(!same_offset_sync_records(
            &recs([("1", rec(0))]),
            &OffsetSyncRecords::new()
        ));
        assert!(!same_offset_sync_records(
            &OffsetSyncRecords::new(),
            &recs([("1", rec(0))])
        ));
        assert!(!same_offset_sync_records(
            &recs([("1", rec(0))]),
            &recs([("2", rec(0))])
        ));
        assert!(same_offset_sync_records(
            &recs([("2", rec(0)), ("1", rec(1))]),
            &recs([("1", rec(1)), ("2", rec(0))])
        ));
        assert!(!same_offset_sync_records(
            &recs([("1", rec(0))]),
            &recs([("1", record(0, "new-edit", 1))])
        ));
    }

    #[test]
    fn merges_disjoint_and_unilateral_changes_without_mutating_inputs() {
        let base = recs([("1", record(1, "base-1", 1)), ("2", record(2, "base-2", 1))]);
        let local = recs([
            ("1", record(-1, "local-1", 1)),
            ("2", record(2, "base-2", 1)),
            ("3", record(0, "local-3", 1)),
        ]);
        let remote = recs([
            ("1", record(1, "base-1", 1)),
            ("2", record(3, "remote-2", 1)),
            ("4", record(4, "remote-4", 1)),
        ]);
        let expected = recs([
            ("1", record(-1, "local-1", 1)),
            ("2", record(3, "remote-2", 1)),
            ("3", record(0, "local-3", 1)),
            ("4", record(4, "remote-4", 1)),
        ]);
        let merged = merge_offset_sync_records(&base, &local, &remote).unwrap();
        assert_eq!(merged.local, expected);
        assert_eq!(merged.remote, expected);
        assert_eq!(merged.base, expected);
        assert!(merged.conflicts.is_empty());

        let first = merge_offset_sync_records(
            &OffsetSyncRecords::new(),
            &recs([("1", rec(1))]),
            &recs([("2", rec(2))]),
        )
        .unwrap();
        let first_expected = recs([("1", rec(1)), ("2", rec(2))]);
        assert_eq!(first.local, first_expected);
        assert_eq!(first.remote, first_expected);
        assert_eq!(first.base, first_expected);
        assert!(first.conflicts.is_empty());
    }

    #[test]
    fn bilateral_different_days_conflict_and_preserve_old_base() {
        let cases = [
            (
                recs([("1", record(1, "base", 1))]),
                recs([("1", record(2, "local", 0))]),
                recs([("1", record(3, "remote", MAX_SAFE_INTEGER))]),
            ),
            (
                OffsetSyncRecords::new(),
                recs([("1", record(0, "restore-default", 999))]),
                recs([("1", record(7, "old-remote", 0))]),
            ),
            (
                recs([("1", record(1, "base", 1))]),
                recs([("1", record(1, "changed-back", 1))]),
                recs([("1", record(2, "remote", 1))]),
            ),
            (
                recs([("1", record(1, "base", 1))]),
                recs([("1", record(2, "local", 1))]),
                recs([("1", record(1, "remote-changed-back", 1))]),
            ),
        ];

        for (base, local, remote) in cases {
            let expected_conflicts = vec![OffsetSyncConflict {
                subject_id: 1,
                local: local["1"].clone(),
                remote: remote["1"].clone(),
            }];
            let merged = merge_offset_sync_records(&base, &local, &remote).unwrap();
            assert_eq!(merged.local, local);
            assert_eq!(merged.remote, remote);
            assert_eq!(merged.base, base);
            assert_eq!(merged.conflicts, expected_conflicts);

            let remerged =
                merge_offset_sync_records(&merged.base, &merged.local, &merged.remote).unwrap();
            assert_eq!(remerged, merged);
        }

        let merged = merge_offset_sync_records(
            &recs([("1", record(1, "base", 1))]),
            &recs([("1", record(2, "local", 1)), ("2", record(4, "new-local", 1))]),
            &recs([
                ("1", record(3, "remote", 1)),
                ("3", record(5, "new-remote", 1)),
            ]),
        )
        .unwrap();
        assert_eq!(
            merged.base,
            recs([
                ("1", record(1, "base", 1)),
                ("2", record(4, "new-local", 1)),
                ("3", record(5, "new-remote", 1)),
            ])
        );
        assert_eq!(
            merged.remote,
            recs([
                ("1", record(3, "remote", 1)),
                ("2", record(4, "new-local", 1)),
                ("3", record(5, "new-remote", 1)),
            ])
        );
        assert_eq!(
            merged.local,
            recs([
                ("1", record(2, "local", 1)),
                ("2", record(4, "new-local", 1)),
                ("3", record(5, "new-remote", 1)),
            ])
        );
    }

    #[test]
    fn same_days_converge_to_remote_version_regardless_of_updated_at() {
        for base in [
            OffsetSyncRecords::new(),
            recs([("1", record(1, "base", 1))]),
            recs([("1", record(2, "base", 1))]),
        ] {
            let remote = recs([("1", record(2, "remote", 0))]);
            let merged =
                merge_offset_sync_records(&base, &recs([("1", record(2, "local", 999_999))]), &remote)
                    .unwrap();
            assert_eq!(merged.local, remote);
            assert_eq!(merged.remote, remote);
            assert_eq!(merged.base, remote);
            assert!(merged.conflicts.is_empty());
            assert_eq!(
                merge_offset_sync_records(&merged.base, &merged.local, &merged.remote).unwrap(),
                merged
            );
        }

        let tombstone = recs([("1", record(0, "remote-reset", 0))]);
        let merged = merge_offset_sync_records(
            &OffsetSyncRecords::new(),
            &recs([("1", record(0, "local-reset", 100))]),
            &tombstone,
        )
        .unwrap();
        assert_eq!(merged.local, tombstone);
        assert_eq!(merged.remote, tombstone);
        assert_eq!(merged.base, tombstone);
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn conflict_resolution_updates_base_to_seen_remote_and_reconflicts_on_new_remote() {
        let original = merge_offset_sync_records(
            &recs([("1", record(1, "old-base", 1))]),
            &recs([("1", record(2, "local", 1))]),
            &recs([("1", record(3, "seen-remote", 1))]),
        )
        .unwrap();
        let seen = original.conflicts[0].remote.clone();
        let mut selected_base = original.base.clone();
        selected_base.insert("1".into(), seen.clone());

        let keep_local =
            merge_offset_sync_records(&selected_base, &original.local, &original.remote).unwrap();
        assert_eq!(keep_local.local, recs([("1", record(2, "local", 1))]));
        assert_eq!(keep_local.remote, recs([("1", record(2, "local", 1))]));
        assert_eq!(keep_local.base, recs([("1", record(2, "local", 1))]));
        assert!(keep_local.conflicts.is_empty());

        let changed_remote = recs([("1", record(4, "new-remote", 1))]);
        let retry =
            merge_offset_sync_records(&selected_base, &original.local, &changed_remote).unwrap();
        assert_eq!(
            retry.conflicts,
            vec![OffsetSyncConflict {
                subject_id: 1,
                local: record(2, "local", 1),
                remote: record(4, "new-remote", 1),
            }]
        );
        assert_eq!(retry.base, recs([("1", seen.clone())]));

        let adopt_remote =
            merge_offset_sync_records(&selected_base, &recs([("1", seen.clone())]), &original.remote)
                .unwrap();
        assert_eq!(adopt_remote.local, recs([("1", seen.clone())]));
        assert!(adopt_remote.conflicts.is_empty());

        let explicit_choice = record(3, "adopt-remote-choice", 1);
        let reconflict = merge_offset_sync_records(
            &selected_base,
            &recs([("1", explicit_choice.clone())]),
            &changed_remote,
        )
        .unwrap();
        assert_eq!(
            reconflict.conflicts,
            vec![OffsetSyncConflict {
                subject_id: 1,
                local: explicit_choice,
                remote: changed_remote["1"].clone(),
            }]
        );
    }

    #[test]
    fn updated_at_alone_is_not_an_edit_intent() {
        let base = recs([("1", record(1, "base", 1))]);
        let remote = recs([("1", record(2, "remote-edit", 0))]);
        let merged_r = merge_offset_sync_records(
            &base,
            &recs([("1", record(1, "base", 99_999))]),
            &remote,
        )
        .unwrap();
        assert_eq!(merged_r.local, remote);
        assert!(merged_r.conflicts.is_empty());

        let local = recs([("1", record(2, "local-edit", 0))]);
        let merged_l = merge_offset_sync_records(
            &base,
            &local,
            &recs([("1", record(1, "base", 99_999))]),
        )
        .unwrap();
        assert_eq!(merged_l.remote, local);
        assert!(merged_l.conflicts.is_empty());
    }

    #[test]
    fn missing_keys_never_delete_and_preserve_changed_back_revision() {
        let cases = [
            (
                OffsetSyncRecords::new(),
                recs([("1", record(7, "local", 1))]),
                OffsetSyncRecords::new(),
                recs([("1", record(7, "local", 1))]),
            ),
            (
                recs([("1", record(7, "base", 1))]),
                recs([("1", record(0, "reset", 1))]),
                OffsetSyncRecords::new(),
                recs([("1", record(0, "reset", 1))]),
            ),
            (
                recs([("1", record(7, "base", 1))]),
                recs([("1", record(7, "changed-back", 1))]),
                OffsetSyncRecords::new(),
                recs([("1", record(7, "changed-back", 1))]),
            ),
            (
                recs([("1", record(0, "reset", 1))]),
                OffsetSyncRecords::new(),
                OffsetSyncRecords::new(),
                recs([("1", record(0, "reset", 1))]),
            ),
            (
                recs([("1", record(7, "base", 1))]),
                OffsetSyncRecords::new(),
                recs([("1", record(8, "remote", 1))]),
                recs([("1", record(8, "remote", 1))]),
            ),
        ];

        for (base, local, remote, expected) in cases {
            let merged = merge_offset_sync_records(&base, &local, &remote).unwrap();
            assert_eq!(merged.local, expected);
            assert_eq!(merged.remote, expected);
            assert_eq!(merged.base, expected);
            assert!(merged.conflicts.is_empty());
        }
    }

    #[test]
    fn config_and_object_key_validation_matches_ts() {
        assert_eq!(
            offset_sync_object_key(" /bangumini/ ", "中文%alice").unwrap(),
            "bangumini/accounts/%E4%B8%AD%E6%96%87%25alice/airing-offsets.v1.json"
        );
        assert!(offset_sync_object_key("../bad", "alice").is_err());
        assert!(offset_sync_object_key("ok", "a/b").is_err());
        assert!(offset_sync_object_key("ok", "").is_err());

        let cfg = OffsetSyncConfig::S3 {
            auto_sync: false,
            prefix: " bangumini/ ".into(),
            endpoint: "https://example.r2.cloudflarestorage.com/".into(),
            region: " auto ".into(),
            bucket: " my-bucket ".into(),
            access_key_id: " AKIA ".into(),
            secret_access_key: " SECRET ".into(),
            session_token: Some(String::new()),
            force_path_style: true,
        };
        let normalized = normalize_offset_sync_config(&cfg).unwrap();
        match &normalized {
            OffsetSyncConfig::S3 {
                prefix,
                endpoint,
                region,
                bucket,
                access_key_id,
                secret_access_key,
                session_token,
                ..
            } => {
                assert_eq!(prefix, "bangumini");
                assert_eq!(endpoint, "https://example.r2.cloudflarestorage.com");
                assert_eq!(region, "auto");
                assert_eq!(bucket, "my-bucket");
                assert_eq!(access_key_id, "AKIA");
                assert_eq!(secret_access_key, " SECRET ");
                assert_eq!(session_token, &None);
            }
            _ => panic!("expected s3"),
        }
        assert!(offset_sync_target_key(&normalized, "alice").is_ok());
    }
}
