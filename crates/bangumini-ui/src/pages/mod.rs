//! 应用页面视图导出（Wave 4/5 填充完整交互实现）。

pub mod calendar;
pub mod collections;
pub mod login;
pub mod next_season;
pub mod search;
pub mod settings;
pub mod subject_detail;

pub use calendar::CalendarPage;
pub use collections::CollectionsPage;
pub use login::LoginPage;
pub use next_season::NextSeasonPage;
pub use search::SearchPage;
pub use settings::SettingsPage;
pub use subject_detail::SubjectDetailPage;
