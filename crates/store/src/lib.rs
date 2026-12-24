//! 本地存储层：单词、学习状态、作答事件。
//!
//! 设计取舍：
//! - 单文件 SQLite，便于备份（打包一个文件即可）。
//! - 日期用“自 epoch 起的天数”（i64），避免时区与日期库依赖。
//! - 调度逻辑不在这里实现，全部调用 `deskwords-core`，保证规则只有一份。

use std::path::Path;

use deskwords_core::{review, CardState, Grade};
use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS word (
    id          INTEGER PRIMARY KEY,
    spelling    TEXT NOT NULL UNIQUE,
    phonetic    TEXT NOT NULL DEFAULT '',
    translation TEXT NOT NULL DEFAULT '',
    definition  TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS book (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    word_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS word_book (
    word_id INTEGER NOT NULL REFERENCES word(id),
    book_id TEXT NOT NULL REFERENCES book(id),
    PRIMARY KEY (word_id, book_id)
);
CREATE TABLE IF NOT EXISTS enabled_book (
    book_id TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS root (
    key     TEXT PRIMARY KEY,
    meaning TEXT NOT NULL DEFAULT '',
    origin  TEXT NOT NULL DEFAULT '',
    class   TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS word_root (
    word_id  INTEGER NOT NULL REFERENCES word(id),
    root_key TEXT NOT NULL REFERENCES root(key),
    PRIMARY KEY (word_id, root_key)
);
CREATE TABLE IF NOT EXISTS sentence (
    id      INTEGER PRIMARY KEY,
    english TEXT NOT NULL,
    chinese TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS word_sentence (
    word_id     INTEGER NOT NULL REFERENCES word(id),
    sentence_id INTEGER NOT NULL REFERENCES sentence(id),
    PRIMARY KEY (word_id, sentence_id)
);
CREATE TABLE IF NOT EXISTS setting (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS learning_state (
    word_id       INTEGER PRIMARY KEY REFERENCES word(id),
    ef            REAL NOT NULL DEFAULT 2.5,
    interval_days INTEGER NOT NULL DEFAULT 0,
    repetitions   INTEGER NOT NULL DEFAULT 0,
    due_day       INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS review_event (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    word_id     INTEGER NOT NULL,
    day         INTEGER NOT NULL,
    grade       TEXT NOT NULL,
    reviewed_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_state_due ON learning_state(due_day);
CREATE INDEX IF NOT EXISTS idx_event_day ON review_event(day);
";

/// 卡片展示所需的单词信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordCard {
    pub id: i64,
    pub spelling: String,
    pub phonetic: String,
    pub translation: String,
    pub definition: String,
}

/// 一个词根/词缀。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootInfo {
    pub key: String,
    pub meaning: String,
    pub origin: String,
}

/// 一条中英对照例句。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Example {
    pub english: String,
    pub chinese: String,
}

/// 卡片展开后需要的数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardDetails {
    pub definition: String,
    pub roots: Vec<RootInfo>,
    pub examples: Vec<Example>,
}

/// 统计面板所需的数据。
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub today_done: i64,
    pub due: i64,
    pub streak: i64,
    pub accuracy: f64,
    pub total_events: i64,
    /// (间隔区间, 正确率, 样本数)
    pub curve: Vec<(String, f64, i64)>,
}

/// 导入词根时使用的一条记录。
#[derive(Debug, Clone)]
pub struct RootEntry {
    pub key: String,
    pub meaning: String,
    pub origin: String,
    pub class: String,
    pub examples: Vec<String>,
}

/// 一条待导入的词条。
#[derive(Debug, Clone)]
pub struct ImportEntry {
    pub spelling: String,
    pub phonetic: String,
    pub translation: String,
    pub definition: String,
    /// (词书 id, 词书显示名)
    pub books: Vec<(String, String)>,
}

/// 本地数据库。
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(SCHEMA)?;
        // 兼容早期开发库：旧版 word 表没有 definition 列。列已存在时忽略错误。
        let _ = self.conn.execute(
            "ALTER TABLE word ADD COLUMN definition TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = self.conn.execute(
            "ALTER TABLE learning_state ADD COLUMN started_day INTEGER NOT NULL DEFAULT -1",
            [],
        );
        let _ = self.conn.execute(
            "ALTER TABLE review_event ADD COLUMN interval_days INTEGER NOT NULL DEFAULT 0",
            [],
        );
        Ok(())
    }

    pub fn word_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM word", [], |row| row.get(0))
    }

    /// 导入一条词条及其所属词书（供构建期导入工具使用）。
    pub fn import_entries(&mut self, entries: &[ImportEntry]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert_word = tx.prepare(
                "INSERT OR IGNORE INTO word(spelling, phonetic, translation, definition)
                 VALUES(?1, ?2, ?3, ?4)",
            )?;
            let mut find_word = tx.prepare("SELECT id FROM word WHERE spelling = ?1")?;
            let mut insert_book =
                tx.prepare("INSERT OR IGNORE INTO book(id, name) VALUES(?1, ?2)")?;
            let mut link_book =
                tx.prepare("INSERT OR IGNORE INTO word_book(word_id, book_id) VALUES(?1, ?2)")?;

            for entry in entries {
                insert_word.execute(params![
                    entry.spelling,
                    entry.phonetic,
                    entry.translation,
                    entry.definition
                ])?;
                let word_id: i64 =
                    find_word.query_row(params![entry.spelling], |row| row.get(0))?;
                for (book_id, book_name) in &entry.books {
                    insert_book.execute(params![book_id, book_name])?;
                    link_book.execute(params![word_id, book_id])?;
                }
            }
        }
        tx.execute(
            "UPDATE book SET word_count =
                (SELECT COUNT(*) FROM word_book wb WHERE wb.book_id = book.id)",
            [],
        )?;
        tx.commit()
    }

    /// 导入词根，并按示例词回连到已存在的词条。
    pub fn import_roots(&mut self, roots: &[RootEntry]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert_root = tx.prepare(
                "INSERT OR REPLACE INTO root(key, meaning, origin, class) VALUES(?1, ?2, ?3, ?4)",
            )?;
            let mut find_word =
                tx.prepare("SELECT id FROM word WHERE lower(spelling) = lower(?1)")?;
            let mut link =
                tx.prepare("INSERT OR IGNORE INTO word_root(word_id, root_key) VALUES(?1, ?2)")?;

            for root in roots {
                insert_root.execute(params![root.key, root.meaning, root.origin, root.class])?;
                for example in &root.examples {
                    if let Ok(word_id) =
                        find_word.query_row(params![example], |row| row.get::<_, i64>(0))
                    {
                        link.execute(params![word_id, root.key])?;
                    }
                }
            }
        }
        tx.commit()
    }

    /// 列出全部词条（id 与拼写），供构建期匹配例句。
    pub fn all_words(&self) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare("SELECT id, spelling FROM word")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// 按拼写查词（大小写不敏感）。
    pub fn find_word(&self, spelling: &str) -> rusqlite::Result<Option<WordCard>> {
        self.conn
            .query_row(
                "SELECT id, spelling, phonetic, translation, definition
                 FROM word WHERE lower(spelling) = lower(?1)",
                params![spelling],
                |row| {
                    Ok(WordCard {
                        id: row.get(0)?,
                        spelling: row.get(1)?,
                        phonetic: row.get(2)?,
                        translation: row.get(3)?,
                        definition: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// 把词加入指定词书；词书不存在时创建，并自动启用。
    pub fn add_to_book(
        &mut self,
        word_id: i64,
        book_id: &str,
        book_name: &str,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO book(id, name) VALUES(?1, ?2)",
            params![book_id, book_name],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO word_book(word_id, book_id) VALUES(?1, ?2)",
            params![word_id, book_id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
            params![book_id],
        )?;
        tx.execute(
            "UPDATE book SET word_count =
                (SELECT COUNT(*) FROM word_book wb WHERE wb.book_id = book.id)",
            [],
        )?;
        tx.commit()
    }

    pub fn root_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM root", [], |row| row.get(0))
    }

    pub fn root_link_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM word_root", [], |row| row.get(0))
    }

    /// 卡片展开区所需的数据。
    pub fn card_details(&self, word_id: i64) -> rusqlite::Result<CardDetails> {
        let definition: String = self
            .conn
            .query_row(
                "SELECT definition FROM word WHERE id = ?1",
                params![word_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();

        let mut stmt = self.conn.prepare(
            "SELECT r.key, r.meaning, r.origin
             FROM root r
             JOIN word_root wr ON wr.root_key = r.key
             WHERE wr.word_id = ?1
             ORDER BY r.key",
        )?;
        let roots = stmt
            .query_map(params![word_id], |row| {
                Ok(RootInfo {
                    key: row.get(0)?,
                    meaning: row.get(1)?,
                    origin: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut stmt = self.conn.prepare(
            "SELECT s.english, s.chinese
             FROM sentence s
             JOIN word_sentence ws ON ws.sentence_id = s.id
             WHERE ws.word_id = ?1
             ORDER BY s.id
             LIMIT 3",
        )?;
        let examples = stmt
            .query_map(params![word_id], |row| {
                Ok(Example {
                    english: row.get(0)?,
                    chinese: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(CardDetails {
            definition,
            roots,
            examples,
        })
    }

    /// 批量导入例句（构建期使用）。
    pub fn import_sentences(
        &mut self,
        rows: &[(i64, String, String, Vec<i64>)],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert_sentence = tx.prepare(
                "INSERT OR IGNORE INTO sentence(id, english, chinese) VALUES(?1, ?2, ?3)",
            )?;
            let mut link = tx.prepare(
                "INSERT OR IGNORE INTO word_sentence(word_id, sentence_id) VALUES(?1, ?2)",
            )?;
            for (sentence_id, english, chinese, word_ids) in rows {
                insert_sentence.execute(params![sentence_id, english, chinese])?;
                for word_id in word_ids {
                    link.execute(params![word_id, sentence_id])?;
                }
            }
        }
        tx.commit()
    }

    /// 列出全部词书及词数，按词书 id 排序。
    pub fn books(&self) -> rusqlite::Result<Vec<(String, String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, word_count FROM book ORDER BY id")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM setting WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO setting(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 每日新词额度，默认 20，范围 5–100。
    pub fn daily_new_limit(&self) -> rusqlite::Result<i64> {
        Ok(self
            .setting("daily_new")?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(20)
            .clamp(5, 100))
    }

    pub fn set_daily_new_limit(&self, limit: i64) -> rusqlite::Result<()> {
        self.set_setting("daily_new", &limit.clamp(5, 100).to_string())
    }

    pub fn new_words_today(&self, today: i64) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM learning_state WHERE started_day = ?1",
            params![today],
            |row| row.get(0),
        )
    }

    pub fn enabled_book_ids(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT book_id FROM enabled_book ORDER BY book_id")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub fn set_enabled_books(&mut self, ids: &[String]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM enabled_book", [])?;
        for id in ids {
            tx.execute(
                "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
                params![id],
            )?;
        }
        tx.commit()
    }

    /// 首次启动时默认启用全部词书；已有选择则不动。
    pub fn ensure_enabled_books(&mut self) -> rusqlite::Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM enabled_book", [], |row| row.get(0))?;
        if count == 0 {
            self.conn.execute(
                "INSERT OR IGNORE INTO enabled_book(book_id) SELECT id FROM book",
                [],
            )?;
        }
        Ok(())
    }

    /// 批量写入词条，重复单词忽略。
    pub fn seed(&mut self, words: &[(&str, &str, &str)]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO word(spelling, phonetic, translation) VALUES(?1, ?2, ?3)",
            )?;
            for (spelling, phonetic, translation) in words {
                stmt.execute(params![spelling, phonetic, translation])?;
            }
        }
        tx.commit()
    }

    /// 取出下一个该学的词：到期复习词优先；新词受每日额度与词书选择限制。
    pub fn next_card(&self, today: i64) -> rusqlite::Result<Option<WordCard>> {
        let limit = self.daily_new_limit()?;
        let started_today = self.new_words_today(today)?;
        self.conn
            .query_row(
                "SELECT w.id, w.spelling, w.phonetic, w.translation, w.definition
                 FROM word w
                 LEFT JOIN learning_state s ON s.word_id = w.id
                 WHERE (s.word_id IS NOT NULL AND s.due_day <= ?1)
                    OR (s.word_id IS NULL
                        AND ?3 < ?2
                        AND (NOT EXISTS(SELECT 1 FROM enabled_book)
                             OR EXISTS(SELECT 1 FROM word_book wb
                                       JOIN enabled_book eb ON eb.book_id = wb.book_id
                                       WHERE wb.word_id = w.id)))
                 ORDER BY CASE WHEN s.word_id IS NULL THEN 1 ELSE 0 END,
                          COALESCE(s.due_day, 0),
                          w.id
                 LIMIT 1",
                params![today, limit, started_today],
                |row| {
                    Ok(WordCard {
                        id: row.get(0)?,
                        spelling: row.get(1)?,
                        phonetic: row.get(2)?,
                        translation: row.get(3)?,
                        definition: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// 按 id 取单张词卡（供当日会话队列使用）。
    pub fn word_by_id(&self, id: i64) -> rusqlite::Result<Option<WordCard>> {
        self.conn
            .query_row(
                "SELECT id, spelling, phonetic, translation, definition FROM word WHERE id = ?1",
                params![id],
                |row| {
                    Ok(WordCard {
                        id: row.get(0)?,
                        spelling: row.get(1)?,
                        phonetic: row.get(2)?,
                        translation: row.get(3)?,
                        definition: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// 构建当日会话队列：到期复习词优先，新词受每日额度与词书限制。
    ///
    /// 与 `next_card` 的筛选口径一致，但一次性返回全部待学词 id，
    /// 便于应用层在会话内按三态作答重排（不认识回炉、模糊巩固、认识移出）。
    pub fn session_words(&self, today: i64) -> rusqlite::Result<Vec<i64>> {
        let limit = self.daily_new_limit()?;
        let started_today = self.new_words_today(today)?;
        let mut stmt = self.conn.prepare(
            "SELECT w.id FROM word w
             LEFT JOIN learning_state s ON s.word_id = w.id
             WHERE (s.word_id IS NOT NULL AND s.due_day <= ?1)
                OR (s.word_id IS NULL
                    AND ?3 < ?2
                    AND (NOT EXISTS(SELECT 1 FROM enabled_book)
                         OR EXISTS(SELECT 1 FROM word_book wb
                                   JOIN enabled_book eb ON eb.book_id = wb.book_id
                                   WHERE wb.word_id = w.id)))
             ORDER BY CASE WHEN s.word_id IS NULL THEN 1 ELSE 0 END,
                      COALESCE(s.due_day, 0),
                      w.id",
        )?;
        let mut ids = Vec::new();
        let mut new_count = 0usize;
        let remaining_new = (limit - started_today).max(0) as usize;
        let rows = stmt.query_map(params![today, limit, started_today], |row| {
            row.get::<_, i64>(0)
        })?;
        for id in rows {
            let id = id?;
            let is_new: bool = self.conn.query_row(
                "SELECT s.word_id IS NULL FROM word w
                     LEFT JOIN learning_state s ON s.word_id = w.id
                     WHERE w.id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            if is_new {
                if new_count >= remaining_new {
                    break;
                }
                new_count += 1;
            }
            ids.push(id);
        }
        Ok(ids)
    }

    /// 记录一次作答并推进调度。
    pub fn answer(
        &mut self,
        word_id: i64,
        grade: Grade,
        today: i64,
        reviewed_at: i64,
    ) -> rusqlite::Result<()> {
        let state = self.load_state(word_id)?;
        let outcome = review(state, grade);
        let due_day = if outcome.requeue_today {
            today
        } else {
            today + outcome.next.interval_days as i64
        };

        self.conn.execute(
            "INSERT INTO learning_state(word_id, ef, interval_days, repetitions, due_day, started_day)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(word_id) DO UPDATE SET
                ef = excluded.ef,
                interval_days = excluded.interval_days,
                repetitions = excluded.repetitions,
                due_day = excluded.due_day,
                started_day = learning_state.started_day",
            params![
                word_id,
                outcome.next.ef,
                outcome.next.interval_days as i64,
                outcome.next.repetitions as i64,
                due_day,
                today
            ],
        )?;

        self.conn.execute(
            "INSERT INTO review_event(word_id, day, grade, reviewed_at, interval_days)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                word_id,
                today,
                grade_text(grade),
                reviewed_at,
                state.interval_days as i64
            ],
        )?;

        Ok(())
    }

    /// 统计面板数据（今日完成、待复习、连续天数、正确率、遗忘曲线）。
    pub fn stats(&self, today: i64) -> rusqlite::Result<Stats> {
        let today_done: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM review_event WHERE day = ?1",
            params![today],
            |row| row.get(0),
        )?;
        let total_events: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM review_event", [], |row| row.get(0))?;
        let know_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM review_event WHERE grade = 'know'",
            [],
            |row| row.get(0),
        )?;
        let accuracy = if total_events == 0 {
            0.0
        } else {
            know_count as f64 / total_events as f64
        };

        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT day FROM review_event ORDER BY day DESC")?;
        let days: Vec<i64> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut streak = 0i64;
        if let Some(&first) = days.first() {
            if first == today || first == today - 1 {
                let mut expected = first;
                for day in &days {
                    if *day == expected {
                        streak += 1;
                        expected -= 1;
                    } else if *day < expected {
                        break;
                    }
                }
            }
        }

        let mut stmt = self.conn.prepare(
            "SELECT CASE
                        WHEN interval_days <= 1 THEN '1 天'
                        WHEN interval_days <= 6 THEN '2–6 天'
                        WHEN interval_days <= 29 THEN '7–29 天'
                        ELSE '30 天以上'
                    END AS bucket,
                    SUM(CASE WHEN grade = 'know' THEN 1 ELSE 0 END) * 1.0 / COUNT(*),
                    COUNT(*)
             FROM review_event
             GROUP BY bucket
             ORDER BY MIN(interval_days)",
        )?;
        let curve = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(Stats {
            today_done,
            due: self.due_count(today)?,
            streak,
            accuracy,
            total_events,
            curve,
        })
    }

    pub fn due_count(&self, today: i64) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM learning_state WHERE due_day <= ?1",
            params![today],
            |row| row.get(0),
        )
    }

    pub fn event_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM review_event", [], |row| row.get(0))
    }

    fn load_state(&self, word_id: i64) -> rusqlite::Result<CardState> {
        self.conn
            .query_row(
                "SELECT ef, interval_days, repetitions FROM learning_state WHERE word_id = ?1",
                params![word_id],
                |row| {
                    Ok(CardState {
                        ef: row.get(0)?,
                        interval_days: row.get::<_, i64>(1)? as u32,
                        repetitions: row.get::<_, i64>(2)? as u32,
                    })
                },
            )
            .optional()
            .map(|state| state.unwrap_or_default())
    }
}

fn grade_text(grade: Grade) -> &'static str {
    match grade {
        Grade::Know => "know",
        Grade::Fuzzy => "fuzzy",
        Grade::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .seed(&[
                ("alpha", "/a/", "第一个"),
                ("beta", "/b/", "第二个"),
                ("gamma", "/g/", "第三个"),
            ])
            .unwrap();
        store
    }

    #[test]
    fn seeds_words_once() {
        let mut store = seeded();
        store.seed(&[("alpha", "", "")]).unwrap();
        assert_eq!(store.word_count().unwrap(), 3);
    }

    #[test]
    fn new_words_come_in_id_order() {
        let store = seeded();
        assert_eq!(store.next_card(0).unwrap().unwrap().spelling, "alpha");
    }

    #[test]
    fn known_word_is_not_due_until_tomorrow() {
        let mut store = seeded();
        let card = store.next_card(0).unwrap().unwrap();
        store.answer(card.id, Grade::Know, 0, 1000).unwrap();

        // 当天剩余两个新词，alpha 已到期日 = 1
        assert_eq!(store.next_card(0).unwrap().unwrap().spelling, "beta");
        assert_eq!(store.due_count(0).unwrap(), 0);
        assert_eq!(store.due_count(1).unwrap(), 1);
        assert_eq!(store.next_card(1).unwrap().unwrap().spelling, "alpha");
    }

    #[test]
    fn fuzzy_word_returns_same_day() {
        let mut store = seeded();
        let card = store.next_card(0).unwrap().unwrap();
        store.answer(card.id, Grade::Fuzzy, 0, 1000).unwrap();

        assert_eq!(store.due_count(0).unwrap(), 1);
        assert_eq!(store.next_card(0).unwrap().unwrap().spelling, "alpha");
    }

    #[test]
    fn every_answer_writes_an_event() {
        let mut store = seeded();
        let card = store.next_card(0).unwrap().unwrap();
        store.answer(card.id, Grade::Know, 0, 1000).unwrap();
        store.answer(card.id, Grade::Fuzzy, 0, 1001).unwrap();
        assert_eq!(store.event_count().unwrap(), 2);
    }

    #[test]
    fn empty_database_returns_none() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.next_card(0).unwrap().is_none());
    }

    fn sample_entry(spelling: &str, book: &str) -> ImportEntry {
        ImportEntry {
            spelling: spelling.to_string(),
            phonetic: String::new(),
            translation: "释义".to_string(),
            definition: String::new(),
            books: vec![(book.to_string(), "测试词书".to_string())],
        }
    }

    #[test]
    fn import_entries_lists_books_with_counts() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .import_entries(&[sample_entry("alpha", "cet4"), sample_entry("beta", "cet4")])
            .unwrap();

        assert_eq!(store.word_count().unwrap(), 2);
        let books = store.books().unwrap();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].0, "cet4");
        assert_eq!(books[0].2, 2);
    }

    #[test]
    fn import_is_idempotent() {
        let mut store = Store::open_in_memory().unwrap();
        let entries = [sample_entry("alpha", "cet4")];
        store.import_entries(&entries).unwrap();
        store.import_entries(&entries).unwrap();
        assert_eq!(store.word_count().unwrap(), 1);
        assert_eq!(store.books().unwrap()[0].2, 1);
    }

    #[test]
    fn disabled_book_words_are_filtered() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .import_entries(&[sample_entry("alpha", "cet4"), sample_entry("beta", "cet6")])
            .unwrap();
        store.set_enabled_books(&["cet6".to_string()]).unwrap();

        assert_eq!(store.enabled_book_ids().unwrap(), vec!["cet6".to_string()]);
        assert_eq!(store.next_card(0).unwrap().unwrap().spelling, "beta");
    }

    #[test]
    fn daily_new_limit_stops_new_words() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .seed(&[
                ("a", "", ""),
                ("b", "", ""),
                ("c", "", ""),
                ("d", "", ""),
                ("e", "", ""),
                ("f", "", ""),
            ])
            .unwrap();
        store.set_daily_new_limit(5).unwrap();

        for _ in 0..5 {
            let card = store.next_card(0).unwrap().unwrap();
            store.answer(card.id, Grade::Know, 0, 0).unwrap();
        }

        assert_eq!(store.new_words_today(0).unwrap(), 5);
        assert!(store.next_card(0).unwrap().is_none());
    }

    #[test]
    fn settings_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        store.set_daily_new_limit(30).unwrap();
        assert_eq!(store.daily_new_limit().unwrap(), 30);

        store.set_daily_new_limit(999).unwrap();
        assert_eq!(store.daily_new_limit().unwrap(), 100);
    }

    #[test]
    fn card_details_include_examples() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("abandon", "", "")]).unwrap();
        let card = store.next_card(0).unwrap().unwrap();

        store
            .import_sentences(&[(
                1,
                "They had to abandon the plan.".to_string(),
                "他们不得不放弃这个计划。".to_string(),
                vec![card.id],
            )])
            .unwrap();

        let details = store.card_details(card.id).unwrap();
        assert_eq!(details.examples.len(), 1);
        assert_eq!(details.examples[0].chinese, "他们不得不放弃这个计划。");
    }

    #[test]
    fn stats_reflect_answers() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("a", "", ""), ("b", "", "")]).unwrap();

        let first = store.next_card(0).unwrap().unwrap();
        store.answer(first.id, Grade::Know, 0, 0).unwrap();
        let second = store.next_card(0).unwrap().unwrap();
        store.answer(second.id, Grade::Fuzzy, 0, 0).unwrap();

        let stats = store.stats(0).unwrap();
        assert_eq!(stats.today_done, 2);
        assert_eq!(stats.total_events, 2);
        assert_eq!(stats.streak, 1);
        assert_eq!(stats.due, 1);
        assert!((stats.accuracy - 0.5).abs() < 1e-9);
        assert!(!stats.curve.is_empty());
    }

    #[test]
    fn find_word_and_add_to_custom_book() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("Abandon", "", "")]).unwrap();

        let card = store.find_word("abandon").unwrap().unwrap();
        assert_eq!(card.spelling, "Abandon");

        store.add_to_book(card.id, "custom", "生词本").unwrap();
        assert!(store
            .enabled_book_ids()
            .unwrap()
            .contains(&"custom".to_string()));
        assert_eq!(store.books().unwrap()[0].2, 1);
    }

    #[test]
    fn roots_link_only_existing_words() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("perceive", "", "")]).unwrap();
        store
            .import_roots(&[RootEntry {
                key: "-ceive".to_string(),
                meaning: "to take".to_string(),
                origin: "Latin".to_string(),
                class: "root".to_string(),
                examples: vec!["perceive".to_string(), "missingword".to_string()],
            }])
            .unwrap();

        assert_eq!(store.root_count().unwrap(), 1);
        assert_eq!(store.root_link_count().unwrap(), 1);

        let card = store.next_card(0).unwrap().unwrap();
        let details = store.card_details(card.id).unwrap();
        assert_eq!(details.roots.len(), 1);
        assert_eq!(details.roots[0].key, "-ceive");
    }

    #[test]
    fn session_words_respect_daily_new_limit() {
        let mut store = Store::open_in_memory().unwrap();
        store.set_daily_new_limit(5).unwrap();
        store
            .seed(&[
                ("alpha", "", ""),
                ("beta", "", ""),
                ("gamma", "", ""),
                ("delta", "", ""),
                ("epsilon", "", ""),
                ("zeta", "", ""),
            ])
            .unwrap();

        let ids = store.session_words(10).unwrap();
        assert_eq!(ids.len(), 5);
        let card = store.word_by_id(ids[0]).unwrap().unwrap();
        assert_eq!(card.spelling, "alpha");
    }

    #[test]
    fn unknown_answer_records_event_and_due_today() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("alpha", "", "")]).unwrap();
        let card = store.next_card(5).unwrap().unwrap();

        store.answer(card.id, Grade::Unknown, 5, 1000).unwrap();
        let state = store.load_state(card.id).unwrap();
        assert_eq!(state.repetitions, 0);
        assert_eq!(state.interval_days, 1);
        assert_eq!(store.due_count(5).unwrap(), 1);
        assert_eq!(store.stats(5).unwrap().today_done, 1);
    }
}
