//! 本地存储层：只读内容库 + 可写进度库。
//!
//! 设计取舍：
//! - **内容库**（`content.db`）：词条、词书、词根、例句，随包分发、只读；构建期由 importer 生成。
//! - **进度库**（`deskwords.db`）：设置、学习状态、作答事件、生词本，用户唯一可写数据，也是备份主体。
//! - 进度以 `spelling` 为键，而不是内容库自增 `word.id`：内容库重建后 id 可能变化，
//!   拼写才是跨内容版本稳定的身份。
//! - 日期用“自 epoch 起的天数”（i64），避免时区与日期库依赖。
//! - 调度逻辑不在这里实现，全部调用 `deskwords-core`，保证规则只有一份。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use deskwords_core::{review, CardState, Grade};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};

/// 内容库标识；未来若支持第二种词源，必须换 id 并拒绝跨语料恢复进度。
pub const CONTENT_ID: &str = "ecdict";
pub const CUSTOM_BOOK_ID: &str = "custom";
pub const CUSTOM_BOOK_NAME: &str = "生词本";

/// 内容库 schema 版本（写入 `PRAGMA user_version`）。
const CONTENT_SCHEMA_VERSION: i64 = 1;
/// 进度库 schema 版本。v3 起进度以 spelling 为键，并与内容库分文件。
const SCHEMA_VERSION: i64 = 3;
/// 旧版单库（内容 + 进度同文件）的最高版本。
const LEGACY_SCHEMA_VERSION: i64 = 2;

const CONTENT_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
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
CREATE INDEX IF NOT EXISTS idx_word_book_book ON word_book(book_id);
";

/// 进度库 schema。`learning_state` / `review_event` / `custom_word` 以 spelling 为键。
const PROGRESS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS setting (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS enabled_book (
    book_id TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS custom_word (
    spelling  TEXT PRIMARY KEY,
    added_day INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS learning_state (
    spelling      TEXT PRIMARY KEY,
    ef            REAL NOT NULL DEFAULT 2.5,
    interval_days INTEGER NOT NULL DEFAULT 0,
    repetitions   INTEGER NOT NULL DEFAULT 0,
    due_day       INTEGER NOT NULL,
    started_day   INTEGER NOT NULL DEFAULT -1
);
CREATE TABLE IF NOT EXISTS review_event (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    spelling      TEXT NOT NULL,
    day           INTEGER NOT NULL,
    grade         TEXT NOT NULL,
    reviewed_at   INTEGER NOT NULL,
    interval_days INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_state_due ON learning_state(due_day);
CREATE INDEX IF NOT EXISTS idx_event_day ON review_event(day);
CREATE INDEX IF NOT EXISTS idx_event_spelling ON review_event(spelling);
";

const CONTENT_REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("meta", &["key", "value"]),
    (
        "word",
        &["id", "spelling", "phonetic", "translation", "definition"],
    ),
    ("book", &["id", "name", "word_count"]),
    ("word_book", &["word_id", "book_id"]),
    ("root", &["key", "meaning", "origin", "class"]),
    ("word_root", &["word_id", "root_key"]),
    ("sentence", &["id", "english", "chinese"]),
    ("word_sentence", &["word_id", "sentence_id"]),
];

const PROGRESS_REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("meta", &["key", "value"]),
    ("setting", &["key", "value"]),
    ("enabled_book", &["book_id"]),
    ("custom_word", &["spelling", "added_day"]),
    (
        "learning_state",
        &[
            "spelling",
            "ef",
            "interval_days",
            "repetitions",
            "due_day",
            "started_day",
        ],
    ),
    (
        "review_event",
        &[
            "id",
            "spelling",
            "day",
            "grade",
            "reviewed_at",
            "interval_days",
        ],
    ),
];

/// 旧版单库的必要表列；只用于识别与迁移，不再作为运行库 schema。
const LEGACY_REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    (
        "word",
        &["id", "spelling", "phonetic", "translation", "definition"],
    ),
    ("book", &["id", "name", "word_count"]),
    ("word_book", &["word_id", "book_id"]),
    ("enabled_book", &["book_id"]),
    ("root", &["key", "meaning", "origin", "class"]),
    ("word_root", &["word_id", "root_key"]),
    ("sentence", &["id", "english", "chinese"]),
    ("word_sentence", &["word_id", "sentence_id"]),
    ("setting", &["key", "value"]),
    (
        "learning_state",
        &[
            "word_id",
            "ef",
            "interval_days",
            "repetitions",
            "due_day",
            "started_day",
        ],
    ),
    (
        "review_event",
        &[
            "id",
            "word_id",
            "day",
            "grade",
            "reviewed_at",
            "interval_days",
        ],
    ),
];

/// 每个连接都要显式开启外键约束（DW-012）：SQLite 默认不执行声明出来的外键。
fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn integrity_ok(conn: &Connection) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut count = 0usize;
    for row in rows {
        count += 1;
        if row? != "ok" {
            return Ok(false);
        }
    }
    if count == 0 {
        return Ok(false);
    }
    // integrity_check 不检查外键；必须单独执行 foreign_key_check（DW-001 复审）。
    let mut fk = conn.prepare("PRAGMA foreign_key_check")?;
    let mut violations = fk.query([])?;
    Ok(violations.next()?.is_none())
}

fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn version_supported(conn: &Connection, max: i64) -> rusqlite::Result<bool> {
    Ok((0..=max).contains(&user_version(conn)?))
}

fn unsupported_version(version: i64, supported: i64) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(format!(
            "unsupported database schema version {version} (this build supports 0..={supported})"
        )),
    )
}

fn schema_complete(conn: &Connection, required: &[(&str, &[&str])]) -> rusqlite::Result<bool> {
    for (table, columns) in required {
        let existing = table_columns(conn, table)?;
        if existing.is_empty() {
            return Ok(false);
        }
        for column in *columns {
            if !existing
                .iter()
                .any(|name| name.eq_ignore_ascii_case(column))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn meta_value(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 只读校验内容库：SQLite 完整、外键无违例、结构与元数据齐全。
pub fn verify_content_file(path: &Path) -> rusqlite::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    if !version_supported(&conn, CONTENT_SCHEMA_VERSION)? || !integrity_ok(&conn)? {
        return Ok(false);
    }
    if !schema_complete(&conn, CONTENT_REQUIRED_COLUMNS)? {
        return Ok(false);
    }
    let identity_ok = meta_value(&conn, "content_id")?.is_some_and(|v| !v.is_empty())
        && meta_value(&conn, "content_version")?.is_some_and(|v| !v.is_empty());
    if !identity_ok {
        return Ok(false);
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM word", [], |row| row.get(0))?;
    Ok(count > 0)
}

/// 只读校验进度库：SQLite 完整、结构与元数据（content_id）齐全。
///
/// `content_version` 允许与当前内容库不同（进度以 spelling 为键，内容更新不需要重映射）。
pub fn verify_progress_file(path: &Path) -> rusqlite::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    if !version_supported(&conn, SCHEMA_VERSION)? || !integrity_ok(&conn)? {
        return Ok(false);
    }
    if !schema_complete(&conn, PROGRESS_REQUIRED_COLUMNS)? {
        return Ok(false);
    }
    Ok(meta_value(&conn, "content_id")?.is_some_and(|v| !v.is_empty()))
}

/// 识别旧版单库（内容 + 进度同文件），用于一次性拆分与旧备份转换。
pub fn is_legacy_database(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(path, flags) else {
        return false;
    };
    let version_ok = version_supported(&conn, LEGACY_SCHEMA_VERSION).unwrap_or(false);
    version_ok
        && integrity_ok(&conn).unwrap_or(false)
        && schema_complete(&conn, LEGACY_REQUIRED_COLUMNS).unwrap_or(false)
}

/// 兼容旧调用的整库校验：仅接受旧版单库（新备份请用 `verify_progress_file`）。
pub fn verify_database_file(path: &Path) -> rusqlite::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    if !version_supported(&conn, LEGACY_SCHEMA_VERSION)? || !integrity_ok(&conn)? {
        return Ok(false);
    }
    schema_complete(&conn, LEGACY_REQUIRED_COLUMNS)
}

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

/// 设置窗口一次保存的全部字段；整体在单个事务中落库（DW-003）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsUpdate {
    pub enabled_books: Vec<String>,
    pub daily_new_limit: i64,
    pub hotkey_scheme: i64,
    pub opacity: i64,
    pub accent: i64,
}

/// 只读内容库。构建期可写（`create`），运行期只读（`open_read_only`）。
pub struct ContentStore {
    conn: Connection,
}

impl ContentStore {
    /// 创建或打开一个内容库用于构建（写入 schema 与元数据）。
    pub fn create(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        configure(&conn)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// 运行期只读打开内容库；结构或元数据不完整时拒绝。
    pub fn open_read_only(path: &Path) -> rusqlite::Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        configure(&conn)?;
        let store = Self { conn };
        store.ensure_readable()?;
        Ok(store)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        configure(&conn)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        let version = user_version(&self.conn)?;
        if !(0..=CONTENT_SCHEMA_VERSION).contains(&version) {
            return Err(unsupported_version(version, CONTENT_SCHEMA_VERSION));
        }
        self.conn.execute_batch(CONTENT_SCHEMA)?;
        if version < CONTENT_SCHEMA_VERSION {
            self.conn
                .pragma_update(None, "user_version", CONTENT_SCHEMA_VERSION)?;
        }
        if self.word_count()? == 0 {
            // 空内容库尚未定型；构建完成时由 `refresh_meta` 写入身份。
            let _ = set_meta(&self.conn, "content_id", CONTENT_ID);
            if meta_value(&self.conn, "content_version")?.is_none() {
                let _ = set_meta(&self.conn, "content_version", "0");
            }
        }
        Ok(())
    }

    fn ensure_readable(&self) -> rusqlite::Result<()> {
        let version = user_version(&self.conn)?;
        if !(0..=CONTENT_SCHEMA_VERSION).contains(&version) {
            return Err(unsupported_version(version, CONTENT_SCHEMA_VERSION));
        }
        if !schema_complete(&self.conn, CONTENT_REQUIRED_COLUMNS)? {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some("content database schema is incomplete".to_string()),
            ));
        }
        let _ = self.identity()?;
        Ok(())
    }

    pub fn integrity_check(&self) -> rusqlite::Result<bool> {
        if !version_supported(&self.conn, CONTENT_SCHEMA_VERSION)?
            || !integrity_ok(&self.conn)?
            || !schema_complete(&self.conn, CONTENT_REQUIRED_COLUMNS)?
        {
            return Ok(false);
        }
        Ok(self.word_count()? > 0 && self.identity().is_ok())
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
                "INSERT INTO root(key, meaning, origin, class) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET
                    meaning = excluded.meaning,
                    origin = excluded.origin,
                    class = excluded.class",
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

    /// 按 id 取单张词卡。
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

    /// 列出全部词书及词数，按词书 id 排序。
    pub fn books(&self) -> rusqlite::Result<Vec<(String, String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, word_count FROM book ORDER BY id")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    pub fn root_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM root", [], |row| row.get(0))
    }

    pub fn root_link_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM word_root", [], |row| row.get(0))
    }

    /// 批量写入词条，重复单词忽略（仅测试/开发引导使用）。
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

    pub fn identity(&self) -> rusqlite::Result<(String, String)> {
        let id = meta_value(&self.conn, "content_id")?.unwrap_or_default();
        let version = meta_value(&self.conn, "content_version")?.unwrap_or_default();
        if id.is_empty() || version.is_empty() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some("content database has no identity metadata".to_string()),
            ));
        }
        Ok((id, version))
    }

    /// 根据内容重算 `content_version` 并写回 meta；构建结束时调用。
    ///
    /// 使用 FNV-1a 覆盖词条、词书关联、词根与例句数量：内容变化即换版本，
    /// 进度库无需重映射（以 spelling 为键），只需记录新版本号。
    pub fn refresh_meta(&self) -> rusqlite::Result<String> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        {
            let mut stmt = self.conn.prepare(
                "SELECT w.id, w.spelling,
                        (SELECT GROUP_CONCAT(book_id, ',') FROM
                            (SELECT book_id FROM word_book WHERE word_id = w.id ORDER BY book_id))
                 FROM word w ORDER BY w.id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (id, spelling, books) = row?;
                for byte in id.to_string().bytes().chain(spelling.bytes()) {
                    hash ^= byte as u64;
                    hash = hash.wrapping_mul(0x100_0000_01b3);
                }
                if let Some(books) = books {
                    for byte in books.bytes() {
                        hash ^= byte as u64;
                        hash = hash.wrapping_mul(0x100_0000_01b3);
                    }
                }
                hash ^= 0xff;
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        for count in [self.root_count()?, self.root_link_count()?] {
            for byte in count.to_string().bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        let sentences: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sentence", [], |row| row.get(0))?;
        for byte in sentences.to_string().bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        let version = format!("{hash:016x}");
        set_meta(&self.conn, "content_id", CONTENT_ID)?;
        set_meta(&self.conn, "content_version", &version)?;
        Ok(version)
    }

    /// 指定词书（及生词本）下的全部候选拼写，按内容库 id 顺序稳定输出。
    ///
    /// `books` 与 `custom` 同时为空表示“未启用任何词书过滤”，返回全部词条。
    pub fn spellings_for_books(
        &self,
        books: &[String],
        custom: &[String],
    ) -> rusqlite::Result<Vec<String>> {
        if books.is_empty() && custom.is_empty() {
            let mut stmt = self.conn.prepare("SELECT spelling FROM word ORDER BY id")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            return rows.collect();
        }
        let mut picked: BTreeMap<i64, String> = BTreeMap::new();
        if !books.is_empty() {
            let placeholders = vec!["?"; books.len()].join(",");
            let sql = format!(
                "SELECT w.id, w.spelling FROM word w
                 JOIN word_book wb ON wb.word_id = w.id
                 WHERE wb.book_id IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(books.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, spelling) = row?;
                picked.insert(id, spelling);
            }
        }
        if !custom.is_empty() {
            let placeholders = vec!["?"; custom.len()].join(",");
            let sql = format!("SELECT id, spelling FROM word WHERE spelling IN ({placeholders})");
            let values: Vec<Value> = custom
                .iter()
                .map(|value| Value::Text(value.clone()))
                .collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(values), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, spelling) = row?;
                picked.insert(id, spelling);
            }
        }
        Ok(picked.into_values().collect())
    }
}

/// 本地双库门面：只读内容 + 可写进度。
pub struct Store {
    content: ContentStore,
    progress: Connection,
}

impl Store {
    /// 打开双库布局。`content_path` 必须存在且可读；`progress_path` 不存在时创建。
    pub fn open(progress_path: &Path, content_path: &Path) -> rusqlite::Result<Self> {
        let content = ContentStore::open_read_only(content_path)?;
        let progress = Connection::open(progress_path)?;
        configure(&progress)?;
        let store = Self { content, progress };
        store.migrate_progress()?;
        store.register_content_identity()?;
        Ok(store)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let content = ContentStore::open_in_memory()?;
        let progress = Connection::open_in_memory()?;
        configure(&progress)?;
        let store = Self { content, progress };
        store.migrate_progress()?;
        let _ = set_meta(&store.progress, "content_id", CONTENT_ID);
        let _ = set_meta(&store.progress, "content_version", "memory");
        Ok(store)
    }

    fn migrate_progress(&self) -> rusqlite::Result<()> {
        let version = user_version(&self.progress)?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(unsupported_version(version, SCHEMA_VERSION));
        }
        self.progress.execute_batch(PROGRESS_SCHEMA)?;
        if !schema_complete(&self.progress, PROGRESS_REQUIRED_COLUMNS)? {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(
                    "progress database schema is incomplete (legacy single-file database? run the split migration)"
                        .to_string(),
                ),
            ));
        }
        if version < SCHEMA_VERSION {
            self.progress
                .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    /// 记录/校验内容身份。内容版本变化允许（进度以 spelling 为键）；语料 id 变化拒绝。
    fn register_content_identity(&self) -> rusqlite::Result<()> {
        let (id, version) = self.content.identity()?;
        match meta_value(&self.progress, "content_id")? {
            Some(existing) if !existing.is_empty() && existing != id => {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                    Some(format!(
                        "progress belongs to content '{existing}', but current content is '{id}'"
                    )),
                ));
            }
            Some(_) => {}
            None => set_meta(&self.progress, "content_id", &id)?,
        }
        set_meta(&self.progress, "content_version", &version)?;
        Ok(())
    }

    pub fn content_identity(&self) -> rusqlite::Result<(String, String)> {
        self.content.identity()
    }

    /// 进度库完整性 + 内容库完整性 + 语料 id 一致。
    pub fn integrity_check(&self) -> rusqlite::Result<bool> {
        if !version_supported(&self.progress, SCHEMA_VERSION)?
            || !integrity_ok(&self.progress)?
            || !schema_complete(&self.progress, PROGRESS_REQUIRED_COLUMNS)?
            || !self.content.integrity_check()?
        {
            return Ok(false);
        }
        let (content_id, _) = self.content.identity()?;
        Ok(meta_value(&self.progress, "content_id")?.as_deref() == Some(content_id.as_str()))
    }

    pub fn word_count(&self) -> rusqlite::Result<i64> {
        self.content.word_count()
    }

    pub fn find_word(&self, spelling: &str) -> rusqlite::Result<Option<WordCard>> {
        self.content.find_word(spelling)
    }

    pub fn word_by_id(&self, id: i64) -> rusqlite::Result<Option<WordCard>> {
        self.content.word_by_id(id)
    }

    pub fn all_words(&self) -> rusqlite::Result<Vec<(i64, String)>> {
        self.content.all_words()
    }

    pub fn card_details(&self, word_id: i64) -> rusqlite::Result<CardDetails> {
        self.content.card_details(word_id)
    }

    pub fn books(&self) -> rusqlite::Result<Vec<(String, String, i64)>> {
        let mut books = self.content.books()?;
        let custom_words = self.custom_spellings()?;
        let custom = if custom_words.is_empty() {
            0
        } else {
            self.content.spellings_for_books(&[], &custom_words)?.len() as i64
        };
        if custom > 0 {
            books.push((
                CUSTOM_BOOK_ID.to_string(),
                CUSTOM_BOOK_NAME.to_string(),
                custom,
            ));
            books.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(books)
    }

    fn custom_spellings(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .progress
            .prepare("SELECT spelling FROM custom_word ORDER BY spelling")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    }

    pub fn root_count(&self) -> rusqlite::Result<i64> {
        self.content.root_count()
    }

    pub fn root_link_count(&self) -> rusqlite::Result<i64> {
        self.content.root_link_count()
    }

    /// 批量写入词条，重复单词忽略（仅测试/开发引导使用）。
    pub fn seed(&mut self, words: &[(&str, &str, &str)]) -> rusqlite::Result<()> {
        self.content.seed(words)
    }

    /// 构建期导入入口；运行期内容库只读，调用会返回只读错误。
    pub fn import_entries(&mut self, entries: &[ImportEntry]) -> rusqlite::Result<()> {
        self.content.import_entries(entries)
    }

    pub fn import_roots(&mut self, roots: &[RootEntry]) -> rusqlite::Result<()> {
        self.content.import_roots(roots)
    }

    pub fn import_sentences(
        &mut self,
        rows: &[(i64, String, String, Vec<i64>)],
    ) -> rusqlite::Result<()> {
        self.content.import_sentences(rows)
    }

    #[cfg(test)]
    fn content_conn(&self) -> &Connection {
        &self.content.conn
    }

    #[cfg(test)]
    fn progress_conn(&self) -> &Connection {
        &self.progress
    }

    /// 把词加入生词本（用户数据，仅写进度库），并自动启用生词本。
    pub fn add_to_custom_book(&mut self, spelling: &str, added_day: i64) -> rusqlite::Result<()> {
        if self.content.find_word(spelling)?.is_none() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let tx = self.progress.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO custom_word(spelling, added_day) VALUES(?1, ?2)",
            params![spelling, added_day],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
            params![CUSTOM_BOOK_ID],
        )?;
        tx.commit()
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.progress
            .query_row(
                "SELECT value FROM setting WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.progress.execute(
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
        self.progress.query_row(
            "SELECT COUNT(*) FROM learning_state WHERE started_day = ?1",
            params![today],
            |row| row.get(0),
        )
    }

    pub fn enabled_book_ids(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .progress
            .prepare("SELECT book_id FROM enabled_book ORDER BY book_id")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub fn set_enabled_books(&mut self, ids: &[String]) -> rusqlite::Result<()> {
        let tx = self.progress.transaction()?;
        tx.execute("DELETE FROM enabled_book", [])?;
        for id in ids {
            tx.execute(
                "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
                params![id],
            )?;
        }
        tx.commit()
    }

    /// 单个事务写入设置窗口的全部字段；任一项失败则整体回滚（DW-003）。
    pub fn save_settings(&mut self, update: &SettingsUpdate) -> rusqlite::Result<()> {
        let tx = self.progress.transaction()?;
        tx.execute("DELETE FROM enabled_book", [])?;
        for id in &update.enabled_books {
            tx.execute(
                "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
                params![id],
            )?;
        }
        let upsert = "INSERT INTO setting(key, value) VALUES(?1, ?2)
                      ON CONFLICT(key) DO UPDATE SET value = excluded.value";
        tx.execute(
            upsert,
            params![
                "daily_new",
                update.daily_new_limit.clamp(5, 100).to_string()
            ],
        )?;
        tx.execute(
            upsert,
            params!["hotkey_scheme", update.hotkey_scheme.to_string()],
        )?;
        tx.execute(upsert, params!["opacity", update.opacity.to_string()])?;
        tx.execute(upsert, params!["accent", update.accent.to_string()])?;
        tx.commit()
    }

    /// 首次启动时默认启用全部内容词书；已有选择则不动。
    pub fn ensure_enabled_books(&mut self) -> rusqlite::Result<()> {
        let count: i64 =
            self.progress
                .query_row("SELECT COUNT(*) FROM enabled_book", [], |row| row.get(0))?;
        if count == 0 {
            let books = self.content.books()?;
            let tx = self.progress.transaction()?;
            for (id, _, _) in books {
                tx.execute(
                    "INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)",
                    params![id],
                )?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// 取出下一个该学的词：到期复习词优先；新词受每日额度与词书选择限制。
    pub fn next_card(&self, today: i64) -> rusqlite::Result<Option<WordCard>> {
        let Some(spelling) = self.session_words(today)?.into_iter().next() else {
            return Ok(None);
        };
        self.find_word(&spelling)
    }

    /// 构建当日会话队列：到期复习词优先，新词受每日额度与词书限制。
    ///
    /// 返回 spelling（跨内容版本稳定）；应用层按三态作答重排
    /// （不认识回炉、模糊巩固、认识移出）。
    pub fn session_words(&self, today: i64) -> rusqlite::Result<Vec<String>> {
        let limit = self.daily_new_limit()?;
        let started_today = self.new_words_today(today)?;
        let remaining_new = (limit - started_today).max(0) as usize;

        let learned: HashSet<String> = {
            let mut stmt = self
                .progress
                .prepare("SELECT spelling FROM learning_state")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let content_spellings: HashSet<String> = self
            .content
            .all_words()?
            .into_iter()
            .map(|(_, spelling)| spelling)
            .collect();

        let mut due = Vec::new();
        {
            let mut stmt = self.progress.prepare(
                "SELECT spelling FROM learning_state
                 WHERE due_day <= ?1 ORDER BY due_day, spelling",
            )?;
            let rows = stmt.query_map(params![today], |row| row.get::<_, String>(0))?;
            for row in rows {
                let spelling = row?;
                if content_spellings.contains(&spelling) {
                    due.push(spelling);
                }
            }
        }

        let mut queue = due;
        if remaining_new > 0 {
            let enabled = self.enabled_book_ids()?;
            let custom_enabled = enabled.iter().any(|id| id == CUSTOM_BOOK_ID);
            let book_ids: Vec<String> = enabled
                .iter()
                .filter(|id| id.as_str() != CUSTOM_BOOK_ID)
                .cloned()
                .collect();
            let custom: Vec<String> = if custom_enabled {
                self.custom_spellings()?
            } else {
                Vec::new()
            };
            let mut added = 0usize;
            for spelling in self.content.spellings_for_books(&book_ids, &custom)? {
                if added >= remaining_new {
                    break;
                }
                if learned.contains(&spelling) {
                    continue;
                }
                queue.push(spelling);
                added += 1;
            }
        }
        Ok(queue)
    }

    /// 记录一次作答并推进调度。
    ///
    /// 学习状态与作答事件必须在同一事务里提交，避免出现“状态已改、事件缺失”（DW-002）。
    pub fn answer(
        &mut self,
        spelling: &str,
        grade: Grade,
        today: i64,
        reviewed_at: i64,
    ) -> rusqlite::Result<()> {
        if self.content.find_word(spelling)?.is_none() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let tx = self.progress.transaction()?;
        let state = load_state_from(&tx, spelling)?;
        let outcome = review(state, grade);
        let due_day = if outcome.requeue_today {
            today
        } else {
            today + outcome.next.interval_days as i64
        };

        tx.execute(
            "INSERT INTO learning_state(spelling, ef, interval_days, repetitions, due_day, started_day)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(spelling) DO UPDATE SET
                ef = excluded.ef,
                interval_days = excluded.interval_days,
                repetitions = excluded.repetitions,
                due_day = excluded.due_day,
                started_day = learning_state.started_day",
            params![
                spelling,
                outcome.next.ef,
                outcome.next.interval_days as i64,
                outcome.next.repetitions as i64,
                due_day,
                today
            ],
        )?;

        tx.execute(
            "INSERT INTO review_event(spelling, day, grade, reviewed_at, interval_days)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                spelling,
                today,
                grade_text(grade),
                reviewed_at,
                state.interval_days as i64
            ],
        )?;

        tx.commit()
    }

    /// 统计面板数据（今日完成、待复习、连续天数、正确率、遗忘曲线）。
    pub fn stats(&self, today: i64) -> rusqlite::Result<Stats> {
        let today_done: i64 = self.progress.query_row(
            "SELECT COUNT(*) FROM review_event WHERE day = ?1",
            params![today],
            |row| row.get(0),
        )?;
        let total_events: i64 =
            self.progress
                .query_row("SELECT COUNT(*) FROM review_event", [], |row| row.get(0))?;
        let know_count: i64 = self.progress.query_row(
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
            .progress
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

        let mut stmt = self.progress.prepare(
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
        self.progress.query_row(
            "SELECT COUNT(*) FROM learning_state WHERE due_day <= ?1",
            params![today],
            |row| row.get(0),
        )
    }

    pub fn event_count(&self) -> rusqlite::Result<i64> {
        self.progress
            .query_row("SELECT COUNT(*) FROM review_event", [], |row| row.get(0))
    }

    #[cfg(test)]
    fn load_state(&self, spelling: &str) -> rusqlite::Result<CardState> {
        load_state_from(&self.progress, spelling)
    }
}

fn load_state_from(conn: &Connection, spelling: &str) -> rusqlite::Result<CardState> {
    conn.query_row(
        "SELECT ef, interval_days, repetitions FROM learning_state WHERE spelling = ?1",
        params![spelling],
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

fn grade_text(grade: Grade) -> &'static str {
    match grade {
        Grade::Unknown => "unknown",
        Grade::Fuzzy => "fuzzy",
        Grade::Know => "know",
    }
}

/* ---------- 旧版单库拆分 / 旧备份转换 ---------- */

fn init_progress(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    configure(&conn)?;
    conn.execute_batch(PROGRESS_SCHEMA)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(conn)
}

fn copy_content_from_legacy(src: &Connection, dst: &Connection) -> rusqlite::Result<()> {
    {
        let mut stmt = src.prepare(
            "SELECT id, spelling, phonetic, translation, definition FROM word ORDER BY id",
        )?;
        let mut insert =
            dst.prepare("INSERT INTO word(id, spelling, phonetic, translation, definition) VALUES(?1,?2,?3,?4,?5)")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, spelling, phonetic, translation, definition) = row?;
            insert.execute(params![id, spelling, phonetic, translation, definition])?;
        }
    }
    {
        let mut stmt =
            src.prepare("SELECT id, name, word_count FROM book WHERE id != ?1 ORDER BY id")?;
        let mut insert =
            dst.prepare("INSERT INTO book(id, name, word_count) VALUES(?1, ?2, ?3)")?;
        let rows = stmt.query_map(params![CUSTOM_BOOK_ID], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (id, name, count) = row?;
            insert.execute(params![id, name, count])?;
        }
    }
    {
        let mut stmt =
            src.prepare("SELECT wb.word_id, wb.book_id FROM word_book wb WHERE wb.book_id != ?1")?;
        let mut insert = dst.prepare("INSERT INTO word_book(word_id, book_id) VALUES(?1, ?2)")?;
        let rows = stmt.query_map(params![CUSTOM_BOOK_ID], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (word_id, book_id) = row?;
            insert.execute(params![word_id, book_id])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT key, meaning, origin, class FROM root ORDER BY key")?;
        let mut insert =
            dst.prepare("INSERT INTO root(key, meaning, origin, class) VALUES(?1, ?2, ?3, ?4)")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (key, meaning, origin, class) = row?;
            insert.execute(params![key, meaning, origin, class])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT word_id, root_key FROM word_root")?;
        let mut insert = dst.prepare("INSERT INTO word_root(word_id, root_key) VALUES(?1, ?2)")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (word_id, root_key) = row?;
            insert.execute(params![word_id, root_key])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT id, english, chinese FROM sentence ORDER BY id")?;
        let mut insert =
            dst.prepare("INSERT INTO sentence(id, english, chinese) VALUES(?1, ?2, ?3)")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, english, chinese) = row?;
            insert.execute(params![id, english, chinese])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT word_id, sentence_id FROM word_sentence")?;
        let mut insert =
            dst.prepare("INSERT INTO word_sentence(word_id, sentence_id) VALUES(?1, ?2)")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
        for row in rows {
            let (word_id, sentence_id) = row?;
            insert.execute(params![word_id, sentence_id])?;
        }
    }
    dst.execute(
        "UPDATE book SET word_count =
            (SELECT COUNT(*) FROM word_book wb WHERE wb.book_id = book.id)",
        [],
    )?;
    Ok(())
}

fn copy_progress_from_legacy(
    src: &Connection,
    dst: &Connection,
    identity: &(String, String),
) -> rusqlite::Result<()> {
    {
        let mut stmt = src.prepare("SELECT key, value FROM setting")?;
        let mut insert =
            dst.prepare("INSERT OR REPLACE INTO setting(key, value) VALUES(?1, ?2)")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, value) = row?;
            insert.execute(params![key, value])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT word_id, ef, interval_days, repetitions, due_day, started_day FROM learning_state")?;
        let mut insert = dst.prepare(
            "INSERT INTO learning_state(spelling, ef, interval_days, repetitions, due_day, started_day)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut find = src.prepare("SELECT spelling FROM word WHERE id = ?1")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (word_id, ef, interval, repetitions, due_day, started_day) = row?;
            if let Ok(spelling) = find.query_row(params![word_id], |row| row.get::<_, String>(0)) {
                insert.execute(params![
                    spelling,
                    ef,
                    interval,
                    repetitions,
                    due_day,
                    started_day
                ])?;
            }
        }
    }
    {
        let mut stmt = src.prepare(
            "SELECT word_id, day, grade, reviewed_at, interval_days FROM review_event ORDER BY id",
        )?;
        let mut insert = dst.prepare(
            "INSERT INTO review_event(spelling, day, grade, reviewed_at, interval_days)
             VALUES(?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut find = src.prepare("SELECT spelling FROM word WHERE id = ?1")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (word_id, day, grade, reviewed_at, interval) = row?;
            if let Ok(spelling) = find.query_row(params![word_id], |row| row.get::<_, String>(0)) {
                insert.execute(params![spelling, day, grade, reviewed_at, interval])?;
            }
        }
    }
    {
        let mut stmt = src.prepare(
            "SELECT w.spelling FROM word_book wb JOIN word w ON w.id = wb.word_id
             WHERE wb.book_id = ?1",
        )?;
        let mut insert =
            dst.prepare("INSERT OR IGNORE INTO custom_word(spelling, added_day) VALUES(?1, 0)")?;
        let rows = stmt.query_map(params![CUSTOM_BOOK_ID], |row| row.get::<_, String>(0))?;
        for row in rows {
            insert.execute(params![row?])?;
        }
    }
    {
        let mut stmt = src.prepare("SELECT book_id FROM enabled_book")?;
        let mut insert = dst.prepare("INSERT OR IGNORE INTO enabled_book(book_id) VALUES(?1)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            insert.execute(params![row?])?;
        }
        let custom: i64 =
            dst.query_row("SELECT COUNT(*) FROM custom_word", [], |row| row.get(0))?;
        if custom == 0 {
            dst.execute(
                "DELETE FROM enabled_book WHERE book_id = ?1",
                params![CUSTOM_BOOK_ID],
            )?;
        }
    }
    set_meta(dst, "content_id", &identity.0)?;
    set_meta(dst, "content_version", &identity.1)?;
    Ok(())
}

/// 从旧版单库只提取内容库（供构建期从历史种子库生成 `content.db`）。
pub fn migrate_legacy_content(legacy: &Path, content_out: &Path) -> rusqlite::Result<()> {
    if !is_legacy_database(legacy) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("legacy database is missing, corrupt or has an unsupported schema".to_string()),
        ));
    }
    let _ = std::fs::remove_file(content_out);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(legacy, flags)?;
    {
        let mut content = ContentStore::create(content_out)?;
        let tx = content.conn.transaction()?;
        copy_content_from_legacy(&src, &tx)?;
        tx.commit()?;
        content.refresh_meta()?;
        // 构建期压缩，去掉复制产生的空闲页；运行期迁移同样受益。
        content.conn.execute_batch("VACUUM")?;
    }
    if !verify_content_file(content_out)? {
        let _ = std::fs::remove_file(content_out);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("content extraction produced an invalid database".to_string()),
        ));
    }
    Ok(())
}

/// 把旧版单库拆成 `content_out` 与 `progress_out` 两个新文件。
///
/// 调用方负责原子发布：通常先写 `.part`，校验通过后再改名。
/// 旧库本身不被修改。
pub fn migrate_legacy_database(
    legacy: &Path,
    content_out: &Path,
    progress_out: &Path,
) -> rusqlite::Result<()> {
    migrate_legacy_content(legacy, content_out)?;
    let _ = std::fs::remove_file(progress_out);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(legacy, flags)?;
    {
        let mut progress = init_progress(progress_out)?;
        let tx = progress.transaction()?;
        let identity = {
            let content = ContentStore::open_read_only(content_out)?;
            content.identity()?
        };
        copy_progress_from_legacy(&src, &tx, &identity)?;
        tx.commit()?;
        progress.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    let content_ok = verify_content_file(content_out)?;
    let progress_ok = verify_progress_file(progress_out)?;
    if !content_ok || !progress_ok {
        let _ = std::fs::remove_file(content_out);
        let _ = std::fs::remove_file(progress_out);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("split migration produced an invalid database".to_string()),
        ));
    }
    Ok(())
}

/// 从旧版整库备份中提取进度库（用于恢复升级前生成的备份）。
pub fn extract_legacy_progress(
    legacy: &Path,
    identity: &(String, String),
    progress_out: &Path,
) -> rusqlite::Result<()> {
    if !is_legacy_database(legacy) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("not a supported legacy backup".to_string()),
        ));
    }
    let _ = std::fs::remove_file(progress_out);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(legacy, flags)?;
    {
        let mut progress = init_progress(progress_out)?;
        let tx = progress.transaction()?;
        copy_progress_from_legacy(&src, &tx, identity)?;
        tx.commit()?;
    }
    if !verify_progress_file(progress_out)? {
        let _ = std::fs::remove_file(progress_out);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("legacy backup conversion produced an invalid progress database".to_string()),
        ));
    }
    Ok(())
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
        store.answer(&card.spelling, Grade::Know, 0, 1000).unwrap();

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
        store.answer(&card.spelling, Grade::Fuzzy, 0, 1000).unwrap();

        assert_eq!(store.due_count(0).unwrap(), 1);
        assert_eq!(store.next_card(0).unwrap().unwrap().spelling, "alpha");
    }

    #[test]
    fn every_answer_writes_an_event() {
        let mut store = seeded();
        let card = store.next_card(0).unwrap().unwrap();
        store.answer(&card.spelling, Grade::Know, 0, 1000).unwrap();
        store.answer(&card.spelling, Grade::Fuzzy, 0, 1001).unwrap();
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
            store.answer(&card.spelling, Grade::Know, 0, 0).unwrap();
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
        store.answer(&first.spelling, Grade::Know, 0, 0).unwrap();
        let second = store.next_card(0).unwrap().unwrap();
        store.answer(&second.spelling, Grade::Fuzzy, 0, 0).unwrap();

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

        store.add_to_custom_book(&card.spelling, 0).unwrap();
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

        let spellings = store.session_words(10).unwrap();
        assert_eq!(spellings.len(), 5);
        let card = store.find_word(&spellings[0]).unwrap().unwrap();
        assert_eq!(card.spelling, "alpha");
    }

    #[test]
    fn unknown_answer_records_event_and_due_today() {
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("alpha", "", "")]).unwrap();
        let card = store.next_card(5).unwrap().unwrap();

        store
            .answer(&card.spelling, Grade::Unknown, 5, 1000)
            .unwrap();
        let state = store.load_state(&card.spelling).unwrap();
        assert_eq!(state.repetitions, 0);
        assert_eq!(state.interval_days, 1);
        assert_eq!(store.due_count(5).unwrap(), 1);
        assert_eq!(store.stats(5).unwrap().today_done, 1);
    }

    // ---- 审查修复回归测试（DW-001 / DW-002 / DW-003 / DW-012 / DW-013） ----

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("deskwords-test-{tag}-{}.db", std::process::id()))
    }

    fn cleanup(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn answer_rolls_back_when_review_event_insert_fails() {
        // DW-002：作答事件写入失败时，learning_state 不得被改动
        let mut store = seeded();
        let card = store.next_card(0).unwrap().unwrap();
        store
            .progress_conn()
            .execute_batch(
                "CREATE TRIGGER fail_review_event BEFORE INSERT ON review_event
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();

        assert!(store.answer(&card.spelling, Grade::Know, 0, 1000).is_err());
        assert_eq!(store.event_count().unwrap(), 0);
        let state_rows: i64 = store
            .progress_conn()
            .query_row("SELECT COUNT(*) FROM learning_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(state_rows, 0);
    }

    #[test]
    fn foreign_keys_are_enforced() {
        // DW-012：声明过的外键必须真正生效
        let store = seeded();
        assert!(store
            .content_conn()
            .execute(
                "INSERT INTO word_book(word_id, book_id) VALUES(99999, 'missing')",
                [],
            )
            .is_err());
        store
            .content_conn()
            .execute(
                "INSERT INTO root(key, meaning, origin, class) VALUES('r', '', '', '')",
                [],
            )
            .unwrap();
        assert!(store
            .content_conn()
            .execute(
                "INSERT INTO word_root(word_id, root_key) VALUES(99999, 'r')",
                [],
            )
            .is_err());
        assert!(store
            .content_conn()
            .execute(
                "INSERT INTO word_root(word_id, root_key) VALUES(1, 'missing-root')",
                [],
            )
            .is_err());
    }

    #[test]
    fn reimporting_roots_keeps_links() {
        // 外键生效后，重复导入词根不能因 REPLACE 删父行而失败
        let mut store = Store::open_in_memory().unwrap();
        store.seed(&[("perceive", "", "")]).unwrap();
        let root = RootEntry {
            key: "-ceive".to_string(),
            meaning: "to take".to_string(),
            origin: String::new(),
            class: "root".to_string(),
            examples: vec!["perceive".to_string()],
        };
        store.import_roots(std::slice::from_ref(&root)).unwrap();
        store.import_roots(&[root]).unwrap();
        assert_eq!(store.root_count().unwrap(), 1);
        assert_eq!(store.root_link_count().unwrap(), 1);
    }

    fn legacy_fixture(path: &std::path::Path) {
        cleanup(path);
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE word (
                id INTEGER PRIMARY KEY,
                spelling TEXT NOT NULL UNIQUE,
                phonetic TEXT NOT NULL DEFAULT '',
                translation TEXT NOT NULL DEFAULT '',
                definition TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE book (id TEXT PRIMARY KEY, name TEXT NOT NULL, word_count INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE word_book (word_id INTEGER NOT NULL REFERENCES word(id), book_id TEXT NOT NULL REFERENCES book(id), PRIMARY KEY(word_id, book_id));
             CREATE TABLE enabled_book (book_id TEXT PRIMARY KEY);
             CREATE TABLE root (key TEXT PRIMARY KEY, meaning TEXT NOT NULL DEFAULT '', origin TEXT NOT NULL DEFAULT '', class TEXT NOT NULL DEFAULT '');
             CREATE TABLE word_root (word_id INTEGER NOT NULL REFERENCES word(id), root_key TEXT NOT NULL REFERENCES root(key), PRIMARY KEY(word_id, root_key));
             CREATE TABLE sentence (id INTEGER PRIMARY KEY, english TEXT NOT NULL, chinese TEXT NOT NULL DEFAULT '');
             CREATE TABLE word_sentence (word_id INTEGER NOT NULL REFERENCES word(id), sentence_id INTEGER NOT NULL REFERENCES sentence(id), PRIMARY KEY(word_id, sentence_id));
             CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE learning_state (
                word_id INTEGER PRIMARY KEY REFERENCES word(id),
                ef REAL NOT NULL DEFAULT 2.5,
                interval_days INTEGER NOT NULL DEFAULT 0,
                repetitions INTEGER NOT NULL DEFAULT 0,
                due_day INTEGER NOT NULL,
                started_day INTEGER NOT NULL DEFAULT -1
             );
             CREATE TABLE review_event (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                word_id INTEGER NOT NULL,
                day INTEGER NOT NULL,
                grade TEXT NOT NULL,
                reviewed_at INTEGER NOT NULL,
                interval_days INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO word(id, spelling, phonetic, translation, definition) VALUES
                (1, 'alpha', '/a/', '第一个', 'first'),
                (2, 'beta', '/b/', '第二个', '');
             INSERT INTO book(id, name, word_count) VALUES('cet4', '四级', 2), ('custom', '生词本', 1);
             INSERT INTO word_book(word_id, book_id) VALUES(1, 'cet4'), (2, 'cet4'), (2, 'custom');
             INSERT INTO enabled_book(book_id) VALUES('cet4'), ('custom');
             INSERT INTO setting(key, value) VALUES('daily_new', '10'), ('accent', '1');
             INSERT INTO learning_state(word_id, ef, interval_days, repetitions, due_day, started_day)
                VALUES(1, 2.5, 3, 2, 0, 7);
             INSERT INTO review_event(word_id, day, grade, reviewed_at, interval_days)
                VALUES(1, 7, 'know', 1000, 3);
             PRAGMA user_version = 2;",
        )
        .unwrap();
    }

    #[test]
    fn split_migration_moves_content_and_progress_to_separate_files() {
        let legacy = temp_db_path("legacy-split");
        let content = temp_db_path("legacy-split-content");
        let progress = temp_db_path("legacy-split-progress");
        cleanup(&content);
        cleanup(&progress);
        legacy_fixture(&legacy);
        assert!(is_legacy_database(&legacy));

        migrate_legacy_database(&legacy, &content, &progress).unwrap();
        assert!(verify_content_file(&content).unwrap());
        assert!(verify_progress_file(&progress).unwrap());

        // 进度库不再包含内容表；内容库不包含用户状态。
        {
            let conn = Connection::open(&progress).unwrap();
            let tables: HashSet<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            assert!(!tables.contains("word"));
            assert!(tables.contains("learning_state"));
        }
        {
            let conn = Connection::open(&content).unwrap();
            let tables: HashSet<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            assert!(tables.contains("word"));
            assert!(!tables.contains("learning_state"));
            let custom: i64 = conn
                .query_row("SELECT COUNT(*) FROM book WHERE id='custom'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(
                custom, 0,
                "custom book is user data and must not enter content"
            );
        }

        let mut store = Store::open(&progress, &content).unwrap();
        assert!(store.integrity_check().unwrap());
        assert_eq!(store.find_word("alpha").unwrap().unwrap().spelling, "alpha");
        assert_eq!(store.setting("accent").unwrap().as_deref(), Some("1"));
        assert_eq!(store.due_count(0).unwrap(), 1);
        assert_eq!(store.stats(7).unwrap().total_events, 1);
        assert!(store
            .enabled_book_ids()
            .unwrap()
            .contains(&"custom".to_string()));
        assert_eq!(
            store
                .books()
                .unwrap()
                .iter()
                .find(|b| b.0 == "custom")
                .unwrap()
                .2,
            1
        );
        // alpha 到期复习；beta 在生词本中，作为新词候选出现。
        let queue = store.session_words(7).unwrap();
        assert!(queue.contains(&"alpha".to_string()));
        assert!(queue.contains(&"beta".to_string()));
        store.answer("alpha", Grade::Know, 7, 2000).unwrap();

        cleanup(&legacy);
        cleanup(&content);
        cleanup(&progress);
    }

    #[test]
    fn legacy_backup_extracts_progress_for_current_content() {
        let legacy = temp_db_path("legacy-backup");
        let content = temp_db_path("legacy-backup-content");
        let progress = temp_db_path("legacy-backup-progress");
        cleanup(&content);
        cleanup(&progress);
        legacy_fixture(&legacy);

        let content_store = ContentStore::create(&content).unwrap();
        drop(content_store);
        // 内容为空不能定型，先复制迁移得到同源内容，再用它转换旧备份。
        let seed_content = temp_db_path("legacy-backup-seed");
        let seed_progress = temp_db_path("legacy-backup-seed-progress");
        cleanup(&seed_content);
        cleanup(&seed_progress);
        migrate_legacy_database(&legacy, &seed_content, &seed_progress).unwrap();
        cleanup(&seed_progress);
        let identity = ContentStore::open_read_only(&seed_content)
            .unwrap()
            .identity()
            .unwrap();
        std::fs::remove_file(&content).unwrap();
        std::fs::copy(&seed_content, &content).unwrap();

        extract_legacy_progress(&legacy, &identity, &progress).unwrap();
        assert!(verify_progress_file(&progress).unwrap());
        let store = Store::open(&progress, &content).unwrap();
        assert!(store.integrity_check().unwrap());
        assert_eq!(store.stats(7).unwrap().total_events, 1);
        assert_eq!(
            store
                .books()
                .unwrap()
                .iter()
                .find(|b| b.0 == "custom")
                .unwrap()
                .2,
            1
        );

        for path in [&legacy, &content, &progress, &seed_content] {
            cleanup(path);
        }
    }

    #[test]
    fn verify_progress_file_rejects_broken_and_future_versions() {
        let content = temp_db_path("verify-content");
        let progress = temp_db_path("verify-progress");
        cleanup(&content);
        cleanup(&progress);
        {
            let mut c = ContentStore::create(&content).unwrap();
            c.seed(&[("alpha", "", "")]).unwrap();
            c.refresh_meta().unwrap();
        }
        {
            let mut store = Store::open(&progress, &content).unwrap();
            store.answer("alpha", Grade::Know, 0, 1).unwrap();
            assert!(store.integrity_check().unwrap());
        }
        assert!(verify_progress_file(&progress).unwrap());

        let empty = temp_db_path("verify-empty");
        std::fs::write(&empty, b"").unwrap();
        assert!(!matches!(verify_progress_file(&empty), Ok(true)));

        {
            let conn = Connection::open(&progress).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
                .unwrap();
        }
        assert!(!verify_progress_file(&progress).unwrap());
        assert!(Store::open(&progress, &content).is_err());

        {
            let conn = Connection::open(&progress).unwrap();
            conn.execute_batch("PRAGMA user_version = -1").unwrap();
        }
        assert!(!verify_progress_file(&progress).unwrap());
        assert!(Store::open(&progress, &content).is_err());

        cleanup(&content);
        cleanup(&progress);
        cleanup(&empty);
    }

    #[test]
    fn verify_content_file_rejects_fk_violations() {
        let content = temp_db_path("content-fk");
        cleanup(&content);
        {
            let mut c = ContentStore::create(&content).unwrap();
            c.seed(&[("alpha", "", "")]).unwrap();
            c.refresh_meta().unwrap();
        }
        assert!(verify_content_file(&content).unwrap());
        {
            let conn = Connection::open(&content).unwrap();
            conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
            conn.execute(
                "INSERT INTO word_book(word_id, book_id) VALUES(99999, 'missing')",
                [],
            )
            .unwrap();
        }
        assert!(!verify_content_file(&content).unwrap());
        cleanup(&content);
    }

    #[test]
    fn content_version_change_keeps_progress_valid() {
        // 进度以 spelling 为键：内容版本升级不需要重映射，只需更新 meta。
        let content_v1 = temp_db_path("content-v1");
        let content_v2 = temp_db_path("content-v2");
        let progress = temp_db_path("content-version-progress");
        for path in [&content_v1, &content_v2, &progress] {
            cleanup(path);
        }
        {
            let mut c = ContentStore::create(&content_v1).unwrap();
            c.seed(&[("alpha", "", "")]).unwrap();
            c.refresh_meta().unwrap();
        }
        {
            let mut store = Store::open(&progress, &content_v1).unwrap();
            store.answer("alpha", Grade::Know, 0, 1).unwrap();
        }
        {
            let mut c = ContentStore::create(&content_v2).unwrap();
            c.seed(&[("alpha", "", ""), ("beta", "", "")]).unwrap();
            c.refresh_meta().unwrap();
        }
        let store = Store::open(&progress, &content_v2).unwrap();
        assert!(store.integrity_check().unwrap());
        assert_eq!(store.due_count(1).unwrap(), 1);
        let version = store
            .progress_conn()
            .query_row(
                "SELECT value FROM meta WHERE key='content_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let (_, current) = store.content_identity().unwrap();
        assert_eq!(version, current);

        for path in [&content_v1, &content_v2, &progress] {
            cleanup(path);
        }
    }

    #[test]
    fn save_settings_is_atomic() {
        // DW-003：任一项写入失败时全部设置保持原值
        let mut store = Store::open_in_memory().unwrap();
        store
            .import_entries(&[sample_entry("alpha", "cet4"), sample_entry("beta", "cet6")])
            .unwrap();
        store.set_enabled_books(&["cet4".to_string()]).unwrap();
        store.set_daily_new_limit(10).unwrap();
        store
            .progress_conn()
            .execute_batch(
                "CREATE TRIGGER fail_accent BEFORE INSERT ON setting
                 WHEN NEW.key = 'accent' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();

        let update = SettingsUpdate {
            enabled_books: vec!["cet6".to_string()],
            daily_new_limit: 30,
            hotkey_scheme: 2,
            opacity: 80,
            accent: 1,
        };
        assert!(store.save_settings(&update).is_err());
        assert_eq!(store.enabled_book_ids().unwrap(), vec!["cet4".to_string()]);
        assert_eq!(store.daily_new_limit().unwrap(), 10);
        assert_eq!(store.setting("hotkey_scheme").unwrap(), None);
        assert_eq!(store.setting("opacity").unwrap(), None);
        assert_eq!(store.setting("accent").unwrap(), None);
    }

    #[test]
    fn save_settings_persists_all_fields() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .import_entries(&[sample_entry("alpha", "cet4"), sample_entry("beta", "cet6")])
            .unwrap();
        let update = SettingsUpdate {
            enabled_books: vec!["cet6".to_string()],
            daily_new_limit: 30,
            hotkey_scheme: 2,
            opacity: 85,
            accent: 1,
        };
        store.save_settings(&update).unwrap();
        assert_eq!(store.enabled_book_ids().unwrap(), vec!["cet6".to_string()]);
        assert_eq!(store.daily_new_limit().unwrap(), 30);
        assert_eq!(
            store.setting("hotkey_scheme").unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(store.setting("opacity").unwrap().as_deref(), Some("85"));
        assert_eq!(store.setting("accent").unwrap().as_deref(), Some("1"));
    }
}
