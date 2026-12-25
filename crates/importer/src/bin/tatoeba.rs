// 构建期工具：Tatoeba 中英句对 -> DeskWords 例句表。
//
// 输入（先用 tar 解压 .bz2/.tar.bz2）：
//   --eng   eng_sentences.tsv   (id \t lang \t text)
//   --cmn   cmn_sentences.tsv   (id \t lang \t text)
//   --links links.csv           (英文句子 id \t 中文句子 id，双向都有)
//   --db    deskwords.db
//
// 只保留包含目标词、长度 3–20 词的英文句子；每个词最多 3 条。

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use bzip2::read::BzDecoder;
use deskwords_store::ContentStore;

const MAX_WORDS_PER_ENTRY: usize = 3;
const MAX_CANDIDATES_PER_WORD: usize = 40;

struct Args {
    eng: PathBuf,
    cmn: PathBuf,
    links: PathBuf,
    db: PathBuf,
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut eng = None;
    let mut cmn = None;
    let mut links = None;
    let mut db = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--eng" => eng = args.next().map(PathBuf::from),
            "--cmn" => cmn = args.next().map(PathBuf::from),
            "--links" => links = args.next().map(PathBuf::from),
            "--db" => db = args.next().map(PathBuf::from),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    Ok(Args {
        eng: eng.ok_or("missing --eng")?,
        cmn: cmn.ok_or("missing --cmn")?,
        links: links.ok_or("missing --links")?,
        db: db.ok_or("missing --db")?,
    })
}

fn open_reader(path: &Path) -> Result<Box<dyn BufRead>, Box<dyn Error>> {
    let file = File::open(path)?;
    if path.extension().and_then(|value| value.to_str()) == Some("bz2") {
        Ok(Box::new(BufReader::new(BzDecoder::new(file))))
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphabetic() && c != '\'')
        .filter(|part| part.len() > 1)
        .map(|part| part.to_lowercase())
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;

    let mut store = ContentStore::create(&args.db)?;
    let vocabulary: HashMap<String, i64> = store
        .all_words()?
        .into_iter()
        .map(|(id, spelling)| (spelling.to_lowercase(), id))
        .collect();
    println!("vocabulary: {} words", vocabulary.len());

    // 1. 中文句子 id -> 文本
    let mut chinese: HashMap<i64, String> = HashMap::new();
    for line in open_reader(&args.cmn)?.lines() {
        let line = line?;
        let mut parts = line.splitn(3, '\t');
        let (Some(id), Some(_lang), Some(text)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let Ok(id) = id.parse::<i64>() {
            chinese.insert(id, text.to_string());
        }
    }
    println!("chinese sentences: {}", chinese.len());

    // 2. 英文 → 中文关联：只保留有中文译文的英文句（DW-017：先筛译文，再消耗候选配额）
    let mut translations: HashMap<i64, i64> = HashMap::new();
    for line in BufReader::new(File::open(&args.links)?).lines() {
        let line = line?;
        let mut parts = line.split('\t');
        let (Some(english), Some(translated)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(english), Ok(translated)) = (english.parse::<i64>(), translated.parse::<i64>()) {
            if chinese.contains_key(&translated) {
                translations.entry(english).or_insert(translated);
            }
        }
    }
    println!("english sentences with translation: {}", translations.len());

    // 3. 英文候选句：包含至少一个目标词；每词候选上限只被有译文的句子消耗
    let mut candidates: HashMap<i64, (String, Vec<i64>)> = HashMap::new();
    let mut per_word: HashMap<i64, usize> = HashMap::new();

    for line in open_reader(&args.eng)?.lines() {
        let line = line?;
        let mut parts = line.splitn(3, '\t');
        let (Some(id), Some(_lang), Some(text)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(id) = id.parse::<i64>() else { continue };
        if !translations.contains_key(&id) {
            continue;
        }

        let words = tokens(text);
        if words.len() < 3 || words.len() > 20 {
            continue;
        }

        let mut hits: Vec<i64> = Vec::new();
        let mut seen = HashSet::new();
        for word in &words {
            if let Some(&word_id) = vocabulary.get(word) {
                if seen.insert(word_id) {
                    let count = per_word.entry(word_id).or_insert(0);
                    if *count < MAX_CANDIDATES_PER_WORD {
                        *count += 1;
                        hits.push(word_id);
                    }
                }
            }
        }
        if !hits.is_empty() {
            candidates.insert(id, (text.to_string(), hits));
        }
    }
    println!("english candidates: {}", candidates.len());

    // 4. 每词最多 3 条，按句子 id 顺序挑选
    let mut used_per_word: HashMap<i64, usize> = HashMap::new();
    let mut rows: Vec<(i64, String, String, Vec<i64>)> = Vec::new();
    let mut sorted: Vec<&i64> = translations.keys().collect();
    sorted.sort();

    for sentence_id in sorted {
        let Some((english, word_ids)) = candidates.get(sentence_id) else {
            continue;
        };
        let chinese_text = chinese
            .get(translations.get(sentence_id).unwrap())
            .cloned()
            .unwrap_or_default();

        let mut accepted = Vec::new();
        for word_id in word_ids {
            let count = used_per_word.entry(*word_id).or_insert(0);
            if *count < MAX_WORDS_PER_ENTRY {
                *count += 1;
                accepted.push(*word_id);
            }
        }
        if accepted.is_empty() {
            continue;
        }
        rows.push((*sentence_id, english.clone(), chinese_text, accepted));
    }

    let words_with_examples = used_per_word.len();
    store.import_sentences(&rows)?;
    let content_version = store.refresh_meta()?;
    println!("content version: {content_version}");
    println!(
        "imported {} sentences, {} words now have examples",
        rows.len(),
        words_with_examples
    );

    Ok(())
}
