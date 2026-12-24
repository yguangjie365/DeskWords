//! 学习队列生成（PRD BR-2、BR-3）。
//!
//! 规则：
//! - 到期复习词全部排在新词之前
//! - 新词数量受当日额度限制
//! - 跨来源按小写归一化去重，重复词只出现一次

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueItemKind {
    Review,
    New,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    pub word: String,
    pub kind: QueueItemKind,
}

/// 构建当日队列。
///
/// `due_reviews` 为到期复习词，`new_words` 为候选新词（含生词本），
/// `daily_new_limit` 为当日新词额度。
pub fn build_queue(
    due_reviews: &[String],
    new_words: &[String],
    daily_new_limit: usize,
) -> Vec<QueueItem> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for word in due_reviews {
        if seen.insert(word.to_lowercase()) {
            out.push(QueueItem {
                word: word.clone(),
                kind: QueueItemKind::Review,
            });
        }
    }

    let mut added = 0usize;
    for word in new_words {
        if added >= daily_new_limit {
            break;
        }
        if seen.insert(word.to_lowercase()) {
            out.push(QueueItem {
                word: word.clone(),
                kind: QueueItemKind::New,
            });
            added += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reviews_come_before_new_words() {
        let queue = build_queue(&v(&["alpha"]), &v(&["beta"]), 10);
        assert_eq!(queue[0].kind, QueueItemKind::Review);
        assert_eq!(queue[1].kind, QueueItemKind::New);
    }

    #[test]
    fn daily_new_limit_is_enforced() {
        let queue = build_queue(&[], &v(&["a", "b", "c", "d"]), 2);
        assert_eq!(queue.len(), 2);
        assert!(queue.iter().all(|i| i.kind == QueueItemKind::New));
    }

    #[test]
    fn duplicate_words_appear_once_case_insensitive() {
        let queue = build_queue(&v(&["Abandon"]), &v(&["abandon", "ability"]), 10);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].word, "Abandon");
        assert_eq!(queue[1].word, "ability");
    }

    #[test]
    fn already_scheduled_word_does_not_consume_quota() {
        let queue = build_queue(&v(&["alpha", "beta"]), &v(&["beta", "gamma"]), 1);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[2].word, "gamma");
    }
}
