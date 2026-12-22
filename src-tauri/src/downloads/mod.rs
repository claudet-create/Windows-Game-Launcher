pub mod disk;
pub mod manager;
pub mod notify;
pub mod throttle;

pub use manager::{DownloadEvents, DownloadManager, EnqueueError, JobKind, JobState, JobView, ManagerConfig};
pub use throttle::{RateLimiter, Throttle};
