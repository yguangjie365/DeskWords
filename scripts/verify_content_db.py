#!/usr/bin/env python3
"""内容库验收脚本。

检查 dist 种子库与运行库的结构、计数、引用完整性、例句繁转简结果，
以及 app 取卡 SQL 是否可用。全部通过时退出码为 0。

用法：
    python scripts/verify_content_db.py
    python scripts/verify_content_db.py --seed dist/deskwords.db --runtime target/release/data/deskwords.db
    python scripts/verify_content_db.py --seed dist/deskwords.db --skip-runtime   # 打包构建阶段
"""

import argparse
import os
import sqlite3
import sys

EXPECTED_WORDS = 14198
EXPECTED_BOOKS = 6
EXPECTED_WORD_BOOK = 33575
EXPECTED_ROOTS = 611
EXPECTED_WORD_ROOTS = 5044
EXPECTED_SENTENCES = 10343
EXPECTED_WORD_SENTENCES = 13077
EXPECTED_WORDS_WITH_EXAMPLES = 6003

SEED_TABLES = {
    "word", "book", "word_book", "enabled_book", "root", "word_root",
    "sentence", "word_sentence", "setting", "learning_state", "review_event",
}
SEED_INDEXES = {"idx_state_due", "idx_event_day"}

# 高频繁体字；转换后不应出现在任何中文例句中。
COMMON_TRADITIONAL = set(
    "們這個說時會來對國學點還發現實東車長門問間樣麼應該讓給別無關頭經過開動聽寫讀"
    "話語與專業兒裡臺妳牠祂祢"
)

failures = []
checks = 0


def check(name, condition, detail=""):
    global checks
    checks += 1
    if condition:
        print(f"PASS  {name}")
    else:
        print(f"FAIL  {name}  {detail}")
        failures.append(name)


def connect(path):
    if not os.path.exists(path):
        raise SystemExit(f"database not found: {path}")
    # SQLite URI 在 Windows 上使用正斜杠更稳妥。
    uri_path = path.replace("\\", "/")
    con = sqlite3.connect(f"file:{uri_path}?mode=ro", uri=True)
    con.row_factory = sqlite3.Row
    return con


def table_names(con):
    return {
        row[0]
        for row in con.execute(
            "select name from sqlite_master where type='table' and name not like 'sqlite_%'"
        )
    }


def index_names(con):
    return {
        row[0]
        for row in con.execute(
            "select name from sqlite_master where type='index' and name not like 'sqlite_%'"
        )
    }


def count(con, table):
    return con.execute(f"select count(*) from {table}").fetchone()[0]


def test_integrity(con, label):
    check(f"{label}: integrity_check", con.execute("pragma integrity_check").fetchone()[0] == "ok")
    check(f"{label}: foreign_key_check", con.execute("pragma foreign_key_check").fetchall() == [])


def test_schema(con, label):
    names = table_names(con)
    check(f"{label}: all tables present", SEED_TABLES <= names, sorted(SEED_TABLES - names))
    check(f"{label}: indexes present", SEED_INDEXES <= index_names(con), sorted(SEED_INDEXES - index_names(con)))
    for table in ("learning_state", "review_event"):
        cols = {row[1] for row in con.execute(f"pragma table_info({table})")}
        required = {"started_day"} if table == "learning_state" else {"interval_days"}
        check(f"{label}: {table} has migrated columns", required <= cols, sorted(required - cols))


def test_core_counts(con, label):
    check(f"{label}: word count", count(con, "word") == EXPECTED_WORDS, count(con, "word"))
    check(f"{label}: root count", count(con, "root") == EXPECTED_ROOTS, count(con, "root"))
    check(f"{label}: word_root count", count(con, "word_root") == EXPECTED_WORD_ROOTS, count(con, "word_root"))
    check(f"{label}: sentence count", count(con, "sentence") == EXPECTED_SENTENCES, count(con, "sentence"))
    check(
        f"{label}: word_sentence count",
        count(con, "word_sentence") == EXPECTED_WORD_SENTENCES,
        count(con, "word_sentence"),
    )
    covered = con.execute("select count(distinct word_id) from word_sentence").fetchone()[0]
    check(f"{label}: words with examples", covered == EXPECTED_WORDS_WITH_EXAMPLES, covered)


def test_books(con, label):
    books = con.execute("select id, name, word_count from book order by id").fetchall()
    check(f"{label}: book count", len(books) == EXPECTED_BOOKS, len(books))
    check(f"{label}: expected book ids",
          {row["id"] for row in books} == {"cet4", "cet6", "ky", "ielts", "toefl", "gre"},
          sorted(row["id"] for row in books))
    bad = []
    for row in books:
        actual = con.execute(
            "select count(*) from word_book where book_id = ?", (row["id"],)
        ).fetchone()[0]
        if actual != row["word_count"]:
            bad.append((row["id"], row["word_count"], actual))
    check(f"{label}: book word_count matches links", bad == [], bad)


def test_seed_only(con):
    check("seed: word_book count", count(con, "word_book") == EXPECTED_WORD_BOOK, count(con, "word_book"))
    check("seed: no custom book", con.execute("select count(*) from book where id='custom'").fetchone()[0] == 0)
    for table in ("learning_state", "review_event", "setting", "enabled_book"):
        check(f"seed: {table} empty", count(con, table) == 0, count(con, table))


def test_references(con, label):
    orphan_ws = con.execute(
        """select count(*) from word_sentence ws
           left join word w on w.id = ws.word_id
           left join sentence s on s.id = ws.sentence_id
           where w.id is null or s.id is null"""
    ).fetchone()[0]
    check(f"{label}: word_sentence references valid", orphan_ws == 0, orphan_ws)

    orphan_wr = con.execute(
        """select count(*) from word_root wr
           left join word w on w.id = wr.word_id
           left join root r on r.key = wr.root_key
           where w.id is null or r.key is null"""
    ).fetchone()[0]
    check(f"{label}: word_root references valid", orphan_wr == 0, orphan_wr)

    orphan_wb = con.execute(
        """select count(*) from word_book wb
           left join word w on w.id = wb.word_id
           left join book b on b.id = wb.book_id
           where w.id is null or b.id is null"""
    ).fetchone()[0]
    check(f"{label}: word_book references valid", orphan_wb == 0, orphan_wb)


def test_examples(con, label):
    empty = con.execute(
        "select count(*) from sentence where english='' or chinese=''"
    ).fetchone()[0]
    check(f"{label}: no empty sentences", empty == 0, empty)

    over = con.execute(
        "select count(*) from (select word_id from word_sentence group by word_id having count(*) > 3)"
    ).fetchone()[0]
    check(f"{label}: at most 3 examples per word", over == 0, over)

    unlinked = con.execute(
        "select count(*) from sentence where id not in (select sentence_id from word_sentence)"
    ).fetchone()[0]
    check(f"{label}: every sentence used by a word", unlinked == 0, unlinked)

    rows = con.execute(
        """select s.english, s.chinese from word w
           join word_sentence ws on ws.word_id = w.id
           join sentence s on s.id = ws.sentence_id
           where w.spelling = 'abandon' order by s.id limit 3"""
    ).fetchall()
    check(
        f"{label}: abandon examples simplified",
        len(rows) == 3 and "别放弃我!" in rows[0]["chinese"] and "我们必须放弃这个计划。" in rows[1]["chinese"],
        rows,
    )


def test_simplified(con, label):
    text = "\n".join(row[0] for row in con.execute("select chinese from sentence"))
    present = sorted(COMMON_TRADITIONAL & set(text))
    check(f"{label}: no common traditional characters", present == [], present)

    for word in ("妳", "牠", "祂", "祢"):
        check(f"{label}: no {word}", word not in text)

    good = con.execute(
        "select chinese from sentence where english='I will be back soon.'"
    ).fetchone()
    check(f"{label}: 很快 conversion", good is not None and "我很快就会回来。" == good[0], good[0] if good else None)

    mixed = con.execute(
        "select english, chinese from sentence where chinese like '%著名%' limit 1"
    ).fetchone()
    check(f"{label}: 著名 preserved", mixed is not None, None)

    leftover = con.execute(
        "select count(*) from sentence where chinese like '%瞭解%' or chinese like '%忙著%' or chinese like '%睡著%'"
    ).fetchone()[0]
    check(f"{label}: 著 disambiguated", leftover == 0, leftover)


def test_app_query(con, label):
    today = 20810
    row = con.execute(
        """SELECT w.id, w.spelling, w.phonetic, w.translation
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
           LIMIT 1""",
        (today, 20, 0),
    ).fetchone()
    check(f"{label}: next_card returns a word", row is not None)
    if row is None:
        return
    details = con.execute(
        """select s.english, s.chinese from sentence s
           join word_sentence ws on ws.sentence_id = s.id
           where ws.word_id = ? order by s.id limit 3""",
        (row["id"],),
    ).fetchall()
    check(f"{label}: first card details load", isinstance(details, list), details)


def test_seed_size(path):
    size = os.path.getsize(path)
    check("seed: size between 5.5 and 5.9 MiB", 5.5 <= size / 1048576 <= 5.9, f"{size/1048576:.2f} MiB")


def test_no_journal(path):
    check(f"{os.path.basename(path)}: no hot journal", not os.path.exists(path + "-journal"))


def verify_seed(path):
    print(f"\n== seed: {path}")
    con = connect(path)
    test_integrity(con, "seed")
    test_schema(con, "seed")
    test_core_counts(con, "seed")
    test_books(con, "seed")
    test_seed_only(con)
    test_references(con, "seed")
    test_examples(con, "seed")
    test_simplified(con, "seed")
    test_app_query(con, "seed")
    test_seed_size(path)
    test_no_journal(path)
    con.close()


def verify_runtime(path):
    print(f"\n== runtime: {path}")
    con = connect(path)
    test_integrity(con, "runtime")
    test_schema(con, "runtime")
    test_core_counts(con, "runtime")
    test_references(con, "runtime")
    test_examples(con, "runtime")
    test_simplified(con, "runtime")
    test_app_query(con, "runtime")
    check("runtime: no pending journal", not os.path.exists(path + "-journal"))
    con.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", default="dist/deskwords.db")
    parser.add_argument("--runtime", default="target/release/data/deskwords.db")
    parser.add_argument(
        "--skip-runtime",
        action="store_true",
        help="跳过运行库检查（打包阶段只验证种子库，运行库由本机运行或 measure.ps1 产生）",
    )
    args = parser.parse_args()

    verify_seed(args.seed)
    if args.skip_runtime:
        print("\n== runtime: skipped (--skip-runtime)")
    else:
        verify_runtime(args.runtime)

    print(f"\n{checks} checks, {len(failures)} failed")
    if failures:
        for name in failures:
            print("  -", name)
        sys.exit(1)
    print("ALL OK")


if __name__ == "__main__":
    main()
