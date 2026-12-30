//! Bangumi REST、AniList GraphQL 与代理 HTTP 客户端模块。

pub mod anilist;
pub mod bangumi;
pub mod proxy;

pub use anilist::{
    AIRING_MAX_ATTEMPTS, AIRING_REQUEST_TIMEOUT, AIRING_RETRY_BASE_DELAY, ANILIST_API_URL,
    AniListClient, NEXT_SEASON_REQUEST_TIMEOUT, get_next_season_info, next_season_info_for,
};
pub use bangumi::{
    AuthTokenProvider, BANGUMI_API_BASE_URL, BANGUMI_MAX_ATTEMPTS,
    BANGUMI_MAX_CONCURRENT_REQUESTS, BANGUMI_RATE_LIMIT_MAX_DELAY, BANGUMI_REQUEST_TIMEOUT,
    BANGUMI_RETRY_BASE_DELAY, BangumiApiError, BangumiClient, BangumiRequestLimiter,
    NoAuthProvider, PatchSubjectEpisodesRequest, PostUserCollectionRequest, SearchAnimeMatch,
    SearchSort, SearchSubjectsParams, UserCollectionsParams,
};
pub use proxy::{
    DEFAULT_APP_VERSION, HTTP_POOL_IDLE_TIMEOUT, HTTP_POOL_MAX_IDLE_PER_HOST, ProxyHolder,
    ResolvedProxy, build_http_client, default_user_agent, format_user_agent, proxy_client_builder,
    resolve_proxy_with_env,
};
