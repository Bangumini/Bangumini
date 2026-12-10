//! 应用更新检查、semver 比较、Minisign 验签与 30 分钟节流状态模块。

pub mod client;
pub mod state;
pub mod verify;

pub use client::{
    AvailableUpdate, DEFAULT_PLATFORM_KEY, DEFAULT_UPDATE_ENDPOINT, LatestReleaseManifest,
    PlatformUpdateAsset, UPDATE_CHECK_TIMEOUT, UpdateClient, filter_update_for_auto_check,
};
pub use state::{
    AUTO_CHECK_THROTTLE_MS, clear_skipped_version, get_portable_download_url, is_newer_version,
    is_version_skipped, normalize_version_str, parse_semver_str, record_check_success,
    should_auto_check, skip_version,
};
pub use verify::{
    BANGUMINI_UPDATER_PUBKEY, decode_base64, decode_minisign_public_key,
    decode_minisign_signature, encode_base64, verify_payload_signature, verify_reader_signature,
};

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use reqwest::Client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::models::UpdateConfig;

    use super::*;

    // 来自 minisign-verify 官方文档的真实 Ed25519/BLAKE2b 测试向量（payload = b"test"）
    const TEST_PUBKEY_B64: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const TEST_PUBKEY_TEXT: &str = "untrusted comment: minisign public key: E1B9830F18B08F44\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const TEST_SIGNATURE_TEXT: &str = "untrusted comment: signature from minisign secret key\nRUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\ntrusted comment: timestamp:1633700835\tfile:test\tprehashed\nwLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==";

    #[test]
    fn decodes_official_bangumini_tauri_pubkey_and_verifies_minisign_vectors() {
        // 1. 验证来自 src-tauri/tauri.conf.json 的正式公钥能正确解码
        let official_pk = decode_minisign_public_key(BANGUMINI_UPDATER_PUBKEY)
            .expect("official tauri.conf.json pubkey must decode");
        assert!(
            official_pk
                .untrusted_comment()
                .is_some_and(|c| c.contains("7F05C821F73D2EFC"))
        );

        // 2. 验证原始 minisign 文本与 Tauri Base64 封装两种格式都能验签通过
        let wrapped_pubkey = encode_base64(TEST_PUBKEY_TEXT.as_bytes());
        let wrapped_sig = encode_base64(TEST_SIGNATURE_TEXT.as_bytes());

        verify_payload_signature(TEST_PUBKEY_B64, b"test", TEST_SIGNATURE_TEXT, false).unwrap();
        verify_payload_signature(&wrapped_pubkey, b"test", &wrapped_sig, false).unwrap();
        verify_reader_signature(&wrapped_pubkey, Cursor::new(b"test"), &wrapped_sig).unwrap();

        // 3. 篡改载荷或使用错误公钥必须拒绝
        assert!(
            verify_payload_signature(&wrapped_pubkey, b"tampered", &wrapped_sig, false).is_err()
        );
        assert!(
            verify_payload_signature(BANGUMINI_UPDATER_PUBKEY, b"test", &wrapped_sig, false)
                .is_err()
        );
    }

    #[test]
    fn semver_throttle_and_skipped_version_helpers() {
        assert!(is_newer_version("1.2.9", "v1.3.0").unwrap());
        assert!(is_newer_version("v1.2.9", "1.2.10").unwrap());
        assert!(!is_newer_version("1.2.9", "v1.2.9").unwrap());
        assert!(!is_newer_version("1.3.0", "1.2.9").unwrap());

        let mut cfg = UpdateConfig::default();
        let t0 = 1_700_000_000_000_u64;
        assert!(should_auto_check(&cfg, t0));

        record_check_success(&mut cfg, t0);
        assert!(!should_auto_check(&cfg, t0 + AUTO_CHECK_THROTTLE_MS - 1));
        assert!(should_auto_check(&cfg, t0 + AUTO_CHECK_THROTTLE_MS));

        cfg.auto_check = false;
        assert!(!should_auto_check(&cfg, t0 + AUTO_CHECK_THROTTLE_MS * 10));
        cfg.auto_check = true;

        skip_version(&mut cfg, "v1.3.0");
        assert!(is_version_skipped(&cfg, "1.3.0"));
        assert!(is_version_skipped(&cfg, "v1.3.0"));
        assert!(!is_version_skipped(&cfg, "1.3.1"));

        let update = AvailableUpdate {
            current_version: "1.2.9".to_string(),
            version: "1.3.0".to_string(),
            raw_version: "v1.3.0".to_string(),
            notes: None,
            pub_date: None,
            download_url: "https://example.invalid/setup.exe".to_string(),
            signature: "sig".to_string(),
        };
        assert!(filter_update_for_auto_check(&cfg, Some(update.clone())).is_none());
        clear_skipped_version(&mut cfg);
        assert!(filter_update_for_auto_check(&cfg, Some(update)).is_some());

        assert_eq!(
            get_portable_download_url("v1.3.0"),
            "https://github.com/Bangumini/Bangumini/releases/download/v1.3.0/Bangumini_1.3.0_portable.zip"
        );
        assert_eq!(
            get_portable_download_url(""),
            "https://github.com/Bangumini/Bangumini/releases/latest"
        );
    }

    #[tokio::test]
    async fn fetches_latest_json_with_no_cache_headers_and_verifies_installer_download() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let wrapped_pubkey = encode_base64(TEST_PUBKEY_TEXT.as_bytes());
        let wrapped_sig = encode_base64(TEST_SIGNATURE_TEXT.as_bytes());

        let server = tokio::spawn(async move {
            let mut captured_headers = Vec::new();
            for idx in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                captured_headers.push(req.to_ascii_lowercase());

                let (status, body) = match idx {
                    0 => (
                        200,
                        serde_json::json!({
                            "version": "v1.3.0",
                            "notes": "Bug fixes",
                            "pub_date": "2026-12-10T00:00:00Z",
                            "platforms": {
                                "windows-x86_64": {
                                    "signature": wrapped_sig,
                                    "url": format!("http://{addr}/Bangumini_1.3.0_x64-setup.exe")
                                }
                            }
                        })
                        .to_string(),
                    ),
                    1 => (200, "test".to_string()),
                    _ => (
                        200,
                        serde_json::json!({
                            "version": "v1.2.9",
                            "platforms": {
                                "windows-x86_64": {
                                    "signature": "unused",
                                    "url": format!("http://{addr}/old.exe")
                                }
                            }
                        })
                        .to_string(),
                    ),
                };

                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            captured_headers
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let client = UpdateClient::with_client(http)
            .with_endpoint(format!("http://{addr}/latest.json"))
            .with_current_version("1.2.9")
            .with_pubkey(wrapped_pubkey);

        let update = client
            .check_for_update()
            .await
            .unwrap()
            .expect("1.3.0 should be newer than 1.2.9");
        assert_eq!(update.version, "1.3.0");
        assert_eq!(update.raw_version, "v1.3.0");

        let payload = client.download_and_verify(&update).await.unwrap();
        assert_eq!(payload, b"test");

        // 同版本不视为可用更新
        let client_same = client.with_current_version("1.3.0");
        assert!(client_same.check_for_update().await.unwrap().is_none());

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].contains("cache-control: no-cache, no-store, max-age=0"));
        assert!(reqs[0].contains("pragma: no-cache"));
    }
}
