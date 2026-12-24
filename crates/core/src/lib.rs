//! DeskWords 核心逻辑层。
//!
//! 这里只放与平台无关、可测试的规则：SM-2 调度、队列生成。
//! 不依赖 Windows、不读写文件、不访问网络，便于在任意平台跑单元测试。

pub mod queue;
pub mod sm2;

pub use queue::{build_queue, QueueItem, QueueItemKind};
pub use sm2::{review, CardState, Grade, ReviewOutcome};
