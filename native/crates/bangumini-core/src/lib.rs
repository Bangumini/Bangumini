//! Bangumini 核心领域模型、存储缓存、网络客户端、偏置同步与更新检查。
//! 本 crate 不依赖任何 UI 框架或 Windows 壳层 API。

pub mod api;
pub mod auth;
pub mod cache;
pub mod config;
pub mod domain;
pub mod models;
pub mod offset_sync;
pub mod queue;
pub mod startup_log;
pub mod traits;
pub mod updater;
