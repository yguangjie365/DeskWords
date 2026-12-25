// 构建期工具：ECDICT CSV -> DeskWords SQLite 内容库。
//
// 用法：
//   cargo run --release -p deskwords-import -- --csv <ecdict.csv> --out <deskwords.db>
//
// 只保留带考试标签的词条，控制包体；标签来自 ECDICT 的 tag 列
// （cet4/cet6/ky/ielts/toefl/gre 等）。

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::path::PathBuf;

use deskwords_store::{ContentStore, ImportEntry, RootEntry};

/// (ECDICT 标签, 词书 id, 显示名)
const BOOKS: &[(&str, &str, &str)] = &[
    ("cet4", "cet4", "四级"),
    ("cet6", "cet6", "六级"),
    ("ky", "ky", "考研"),
    ("ielts", "ielts", "雅思"),
    ("toefl", "toefl", "托福"),
    ("gre", "gre", "GRE"),
];

fn books_for(tags: &str) -> Vec<(String, String)> {
    BOOKS
        .iter()
        .filter(|(tag, _, _)| tags.split_whitespace().any(|t| t == *tag))
        .map(|(_, id, name)| (id.to_string(), name.to_string()))
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut csv_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut roots_path: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--csv" => csv_path = args.next().map(PathBuf::from),
            "--out" => out_path = args.next().map(PathBuf::from),
            "--roots" => roots_path = args.next().map(PathBuf::from),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    let csv_path = csv_path.ok_or("missing --csv <ecdict.csv>")?;
    let out_path = out_path.ok_or("missing --out <deskwords.db>")?;

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(&csv_path)?;
    let headers = reader.headers()?.clone();
    let column = |name: &str| headers.iter().position(|h| h == name);

    let word_col = column("word").ok_or("missing column: word")?;
    let phonetic_col = column("phonetic");
    let translation_col = column("translation");
    let definition_col = column("definition");
    let tag_col = column("tag").ok_or("missing column: tag")?;

    let mut entries = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();

    for record in reader.records() {
        let record = record?;
        let get = |col: Option<usize>| {
            col.and_then(|i| record.get(i))
                .unwrap_or("")
                .trim()
                .to_string()
        };

        let spelling = get(Some(word_col));
        if spelling.is_empty() {
            continue;
        }

        let books = books_for(&get(Some(tag_col)));
        if books.is_empty() {
            continue;
        }
        for (book_id, _) in &books {
            *counts.entry(book_id.clone()).or_insert(0) += 1;
        }

        entries.push(ImportEntry {
            spelling,
            phonetic: get(phonetic_col),
            translation: get(translation_col),
            definition: get(definition_col),
            books,
        });
    }

    let mut store = ContentStore::create(&out_path)?;
    store.import_entries(&entries)?;

    if let Some(roots_path) = roots_path {
        import_roots(&roots_path, &mut store)?;
    }
    let content_version = store.refresh_meta()?;
    println!("content version: {content_version}");

    println!(
        "imported {} entries -> {}",
        entries.len(),
        out_path.display()
    );
    for (_, id, name) in BOOKS {
        println!("  {name}: {}", counts.get(*id).copied().unwrap_or(0));
    }
    println!("total words in db: {}", store.word_count()?);

    Ok(())
}

fn import_roots(path: &std::path::Path, store: &mut ContentStore) -> Result<(), Box<dyn Error>> {
    let text = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&text)?;
    let object = value
        .as_object()
        .ok_or("wordroot file is not a JSON object")?;

    let mut roots = Vec::with_capacity(object.len());
    for (key, item) in object {
        let examples = item
            .get("example")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|value| value.as_str())
                    .map(|word| word.to_string())
                    .collect()
            })
            .unwrap_or_default();

        roots.push(RootEntry {
            key: key.clone(),
            meaning: item
                .get("meaning")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            origin: item
                .get("origin")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            class: item
                .get("class")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            examples,
        });
    }

    store.import_roots(&roots)?;
    println!(
        "roots: {} linked pairs: {}",
        store.root_count()?,
        store.root_link_count()?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_known_tags_only() {
        let books = books_for("zk gk cet4 ky");
        let ids: Vec<&str> = books.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["cet4", "ky"]);
    }

    #[test]
    fn ignores_unknown_and_empty_tags() {
        assert!(books_for("").is_empty());
        assert!(books_for("zk gk bnc").is_empty());
    }
}
