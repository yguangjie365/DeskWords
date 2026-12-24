//! SM-2 间隔重复调度（PRD BR-1，v3 三档作答）。
//!
//! 三档作答映射：
//! - 认识 → quality = 4
//! - 模糊 → quality = 2
//! - 不认识 → quality = 1
//!
//! 规则：
//! - EF 更新公式：EF' = EF + (0.1 - (5-q) * (0.08 + (5-q) * 0.02))，下限 1.3
//! - 不认识 / 模糊（q < 3）：重复次数归零，间隔重置为 1 天，当天队列回炉
//!   （具体重排位置由会话队列决定：不认识插回 4 词后，模糊间隔 8 词且单日最多 1 次）
//! - 认识：第 1 次 1 天，第 2 次 6 天，之后 round(上次间隔 × EF)

/// 用户对一张卡片的作答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    /// “认识”
    Know,
    /// “模糊”
    Fuzzy,
    /// “不认识”（v3 新增）
    Unknown,
}

impl Grade {
    /// SM-2 的 quality 分数。
    pub fn quality(self) -> u8 {
        match self {
            Grade::Know => 4,
            Grade::Fuzzy => 2,
            Grade::Unknown => 1,
        }
    }
}

/// 一张卡片的调度状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardState {
    /// 难度因子，初始 2.5，下限 1.3。
    pub ef: f64,
    /// 当前间隔（天）。
    pub interval_days: u32,
    /// 连续答对次数。
    pub repetitions: u32,
}

impl Default for CardState {
    fn default() -> Self {
        Self {
            ef: 2.5,
            interval_days: 0,
            repetitions: 0,
        }
    }
}

/// 一次作答后的结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewOutcome {
    /// 更新后的卡片状态。
    pub next: CardState,
    /// 是否需要当天再出现一次（模糊 / 不认识时 true）。
    pub requeue_today: bool,
}

const MIN_EF: f64 = 1.3;

/// 根据作答推进调度状态。
pub fn review(state: CardState, grade: Grade) -> ReviewOutcome {
    let q = grade.quality() as f64;
    let delta = 0.1 - (5.0 - q) * (0.08 + (5.0 - q) * 0.02);
    let ef = (state.ef + delta).max(MIN_EF);

    if matches!(grade, Grade::Fuzzy | Grade::Unknown) {
        return ReviewOutcome {
            next: CardState {
                ef,
                interval_days: 1,
                repetitions: 0,
            },
            requeue_today: true,
        };
    }

    let repetitions = state.repetitions + 1;
    let interval_days = match repetitions {
        1 => 1,
        2 => 6,
        _ => ((state.interval_days as f64) * ef).round().max(1.0) as u32,
    };

    ReviewOutcome {
        next: CardState {
            ef,
            interval_days,
            repetitions,
        },
        requeue_today: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
    }

    #[test]
    fn first_known_gives_one_day() {
        let out = review(CardState::default(), Grade::Know);
        assert_eq!(out.next.interval_days, 1);
        assert_eq!(out.next.repetitions, 1);
        approx(out.next.ef, 2.5);
        assert!(!out.requeue_today);
    }

    #[test]
    fn second_known_gives_six_days() {
        let first = review(CardState::default(), Grade::Know).next;
        let second = review(first, Grade::Know);
        assert_eq!(second.next.interval_days, 6);
        assert_eq!(second.next.repetitions, 2);
    }

    #[test]
    fn third_known_multiplies_by_ef() {
        let first = review(CardState::default(), Grade::Know).next;
        let second = review(first, Grade::Know).next;
        let third = review(second, Grade::Know);
        // 6 * 2.5 = 15
        assert_eq!(third.next.interval_days, 15);
        assert_eq!(third.next.repetitions, 3);
    }

    #[test]
    fn fuzzy_resets_and_requeues() {
        let learned = review(CardState::default(), Grade::Know).next;
        let out = review(learned, Grade::Fuzzy);
        assert_eq!(out.next.interval_days, 1);
        assert_eq!(out.next.repetitions, 0);
        assert!(out.requeue_today);
        // q=2 时 EF 下降 0.32
        approx(out.next.ef, 2.5 - 0.32);
    }

    #[test]
    fn unknown_resets_and_requeues_with_larger_ef_penalty() {
        let learned = review(CardState::default(), Grade::Know).next;
        let out = review(learned, Grade::Unknown);
        assert_eq!(out.next.interval_days, 1);
        assert_eq!(out.next.repetitions, 0);
        assert!(out.requeue_today);
        // q=1 时 EF 下降 0.54
        approx(out.next.ef, 2.5 - 0.54);
    }

    #[test]
    fn ef_never_below_floor() {
        let mut state = CardState::default();
        for _ in 0..50 {
            state = review(state, Grade::Fuzzy).next;
        }
        assert!(state.ef >= 1.3 - 1e-9);
        approx(state.ef, 1.3);
    }
}
