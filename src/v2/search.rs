//! Finding a question or a theory from a sentence (`search_research`), by keyword only: the words, where they were found
//! and the order are those of the sim's search (searchLedger in emcp-results.sim.js).
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use emcp::http::StatusCode;
use emcp::{AppError, AppResult, Handler, JsonSchema, Method, RequestContext, SessionUse, Value, json};
use serde::Deserialize;

use super::Shared;
use super::handlers::{OK, Reg, caller_of, remember_caller, signed_in_name, sync_handler};
use super::question::{PAGE, Page, theory_owner};
use super::refusal::lift;
use crate::models::{LedgerResult, QuestionRecord, TheoryRecord, refused};
use crate::service::LedgerService;

pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    reg.both(SearchResearch(sh.clone()), Method::GET, "/api/v1/search")
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchIn {
    /// What to look for, in the person's own words: the sentence as they said it, or the part of it that names the topic.
    query: String,
    /// Where the page starts. Default 0.
    offset: Option<i64>,
    /// How many results. Default 10.
    limit: Option<i64>,
}

sync_handler!(SearchResearch, "search_research", "Use this for \"has anyone looked into X?\", \"is there a question or a theory about X?\" and \"what is known about X?\", and before starting a question or a theory of your own. Give it the person's own words; words you add yourself match other things. It answers with the research questions and theories that use those words, in one list, best match first, ten at a time. A question is found by its own words and also through its theories and its benchmarks. Each row says which words were found and where, a theory's row says what it claims, and more is the call that opens it. Words nobody uses are listed in not_found: a row that shares only a passing word with the sentence may be about something else. It matches words, not meaning, so when nothing fits, search once more with other words for the same thing, and if that finds nothing either, nobody has a question or a theory on it yet. For one theory (whether it holds up, where it still needs runs), open the theory: its question only covers the question's own benchmarks. For where a question has got to, open the question. Archived questions are left out. (REST: GET /api/v1/search)", OK, SearchIn,
    |s, i| search(s, i));

/// Words that say nothing about the topic: grammar, small talk, and the words every record here shares.
const SKIP: &str = "
    a about across after again agent agents all already also always am an and another answer answered answers any anybody
    anyone anything are aren around as ask asked asking at away be because been before being big bigger benchmark
    benchmarks better best between both but by came can cannot check checked checking claim come could couldn day did didn
    different do does doesn doing don done down each effect effects effective either else even ever every everyone
    everything far figure few find finding for found from get gets getting give given go goes going good got great had has
    hasn have haven having he heard help helped helps her here him his hold holds how i idea ideas if improve improved
    improves improving in instead into is isn it its just keep keeps kind know known last let like little ll look looked
    looking looks lot lots made make makes making many matter may maybe me mean measured might mine more most much must my
    need needs never new no nobody not nothing now of off on once one ones only or other others our ours out over people
    person please put question questions quite rather re really research researched researching right run running runs
    said same say says see seem seems seen she should show since so some somebody someone something somewhere start
    started still studied study studying such sure swear take tell tested testing than that the their them then there
    these they thing things think this those though thought through to today together told too tried tries try trying up
    us use used uses using ve very want wants was wasn way ways we well went were weren what when where whether which
    while who whole why will with without won wonder wondering work worked working works worth would wouldn yes yet you
    your theorycraft theories theory
";

/// The words of a text worth looking for, each once: 3 letters or more, or with a digit.
fn topic_words(text: &str, skip: &HashSet<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()) {
        if (w.len() >= 3 || w.bytes().any(|b| b.is_ascii_digit())) && !skip.contains(w) && !out.iter().any(|x| x == w) {
            out.push(w.to_string());
        }
    }
    out
}

/// A word without its ending, so that invoices finds invoice.
fn stem(word: &str) -> String {
    let mut x = match word.strip_suffix("ies") {
        Some(start) => format!("{start}y"),
        None => word.to_string(),
    };
    let ending = ["ing", "ed", "es"].into_iter().find(|e| x.ends_with(e)).map(str::len);
    let ending = ending.or((x.ends_with('s') && !x.ends_with("ss")).then_some(1));
    if let Some(at) = ending.map(|n| x.len() - n).filter(|at| *at >= 3) {
        x.truncate(at);
    }
    if x.len() > 3 {
        let b = x.as_bytes();
        if b[b.len() - 1] == b[b.len() - 2] && !b"aeiouls".contains(&b[b.len() - 1]) {
            x.pop();
        }
        if x.ends_with('e') {
            x.pop();
        }
    }
    x
}

/// Somewhere a record's words are, and how much a word found there counts.
struct Place {
    name: String,
    weight: f64,
    stems: HashSet<String>,
}

impl Place {
    /// The weight of a word here: half when only the beginning is the same (spec, specification).
    fn worth(&self, stem: &str) -> f64 {
        let begins = |x: &String| {
            let (short, long) = if x.len() < stem.len() { (x.as_str(), stem) } else { (stem, x.as_str()) };
            short.len() >= 4 && long.starts_with(short)
        };
        if self.stems.contains(stem) {
            self.weight
        } else if self.stems.iter().any(begins) {
            self.weight * 0.5
        } else {
            0.0
        }
    }
}

enum Found {
    Question(QuestionRecord),
    Theory(TheoryRecord),
}

struct Hit {
    record: Found,
    score: f64,
    found_in: Vec<String>,
}

/// The question's and theories' texts, by place. A record's own name counts most, its description next. A question is also
/// found through its theories and its benchmarks, which count least, so the theory ranks above the question it belongs to.
/// Also answers which questions each theory is on. Archived questions are left out of both.
fn records(s: &LedgerService, skip: &HashSet<&str>) -> LedgerResult<(Vec<(Found, Vec<Place>)>, BTreeMap<String, Vec<String>>)> {
    let place = |name: String, weight: f64, text: String| Place { name, weight, stems: topic_words(&text, skip).iter().map(|w| stem(w)).collect() };
    let mut theories = s.db.list_theories(None)?;
    theories.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.theory_id.cmp(&b.theory_id)));
    let benchmarks: BTreeMap<String, _> = s.db.list_benchmarks(None, None)?.into_iter().map(|b| (b.benchmark_id.clone(), b)).collect();
    let mut on: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut out = Vec::new();
    for q in s.db.list_questions(None)? {
        if q.status.eq_ignore_ascii_case("archived") {
            continue;
        }
        let mut places = vec![place("title".into(), 3.0, format!("{} {}", q.question_id, q.title)), place("description".into(), 2.0, q.question.clone())];
        let own: HashSet<String> = s.db.ranked_theories(&q.question_id)?.into_iter().collect();
        for t in theories.iter().filter(|t| own.contains(&t.theory_id)) {
            on.entry(t.theory_id.clone()).or_default().push(q.question_id.clone());
            places.push(place(format!("theory {} ({})", t.theory_id, t.name), 1.0, format!("{} {} {}", t.theory_id, t.name, t.hypothesis)));
        }
        for id in s.db.list_question_benchmarks(&q.question_id)? {
            let (kind, description) = benchmarks.get(&id).map_or(("", ""), |b| (b.bench_type.as_str(), b.description.as_str()));
            let name = match description.chars().count() {
                0 => format!("benchmark {id}"),
                n if n > 120 => format!("benchmark {id} ({}...)", description.chars().take(117).collect::<String>()),
                _ => format!("benchmark {id} ({description})"),
            };
            places.push(place(name, 1.0, format!("{id} {kind} {description}")));
        }
        out.push((Found::Question(q), places));
    }
    for t in theories {
        let places = vec![place("name".into(), 3.0, format!("{} {}", t.theory_id, t.name)), place("hypothesis".into(), 2.0, t.hypothesis.clone())];
        out.push((Found::Theory(t), places));
    }
    Ok((out, on))
}

/// The records that use the words, best match first, and the words none uses. Each word counts once per record, at the best
/// place it was found: that place's weight, times how rare the word is in the ledger.
fn rank(words: &[(String, String)], records: Vec<(Found, Vec<Place>)>) -> (Vec<Hit>, Vec<String>) {
    let total = records.len() as f64;
    let best = |places: &[Place], stem: &str| {
        places.iter().enumerate().fold((0.0, 0), |best, (at, p)| {
            let worth = p.worth(stem);
            if worth > best.0 { (worth, at) } else { best }
        })
    };
    let found: Vec<Vec<(f64, usize)>> = records.iter().map(|(_, places)| words.iter().map(|(stem, _)| best(places, stem)).collect()).collect();
    let used = |i: usize| found.iter().filter(|f| f[i].0 > 0.0).count();
    let rarity: Vec<f64> = (0..words.len()).map(|i| if used(i) == 0 { 0.0 } else { (1.0 + total / used(i) as f64).ln() }).collect();
    let missing = words.iter().zip(&rarity).filter(|(_, r)| **r == 0.0).map(|((_, word), _)| word.clone()).collect();

    let mut hits = Vec::new();
    for ((record, places), found) in records.into_iter().zip(&found) {
        let score: f64 = found.iter().zip(&rarity).map(|((worth, _), rarity)| worth * rarity).sum();
        if score <= 0.0 {
            continue;
        }
        let mut at: Vec<(usize, Vec<&str>)> = Vec::new();
        for ((_, word), (_, place)) in words.iter().zip(found).filter(|(_, (worth, _))| *worth > 0.0) {
            match at.iter_mut().find(|(p, _)| p == place) {
                Some((_, here)) => here.push(word),
                None => at.push((*place, vec![word])),
            }
        }
        let found_in = at.into_iter().map(|(p, here)| format!("{}: {}", places[p].name, here.join(", "))).collect();
        hits.push(Hit { record, score, found_in });
    }
    // stable: ties keep the ledger's order, questions first
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal));
    (hits, missing)
}

fn search(s: &LedgerService, i: SearchIn) -> LedgerResult<Value> {
    let skip: HashSet<&str> = SKIP.split_whitespace().collect();
    // two words with one stem are one: it keeps its place and the later spelling
    let mut words: Vec<(String, String)> = Vec::new();
    for word in topic_words(&i.query, &skip) {
        let stem = stem(&word);
        match words.iter_mut().find(|(x, _)| *x == stem) {
            Some(same) => same.1 = word,
            None => words.push((stem, word)),
        }
    }
    if words.is_empty() {
        return Ok(refused(
            "FIELD_REQUIRED",
            "query needs at least one word of the topic to look for. To see every question, call list_research_questions {}; for every theory, \
             list_theories {}.",
            json!({"field": "query"}),
        ));
    }
    let (records, on) = records(s, &skip)?;
    let (hits, not_found) = rank(&words, records);
    let page = Page::of(i.offset, i.limit);
    let total = hits.len();
    let mut results = Vec::new();
    for h in page.cut(hits) {
        results.push(match h.record {
            Found::Theory(t) => json!({
                "kind": "theory",
                "theory_id": t.theory_id,
                "name": t.name,
                "claims": Some(&t.hypothesis).filter(|h| !h.is_empty()),
                "status": t.status,
                "owner": theory_owner(s, &t.theory_id)?.0,
                "question_ids": on.get(&t.theory_id).cloned().unwrap_or_default(),
                "found_in": h.found_in,
                "more": format!(
                    "Call get_theory {{ theory_id: \"{}\" }} for this theory on its own: whether it holds up, its result on every benchmark on the \
                     ledger, the ones where it still needs runs, and its runs.",
                    t.theory_id
                ),
            }),
            Found::Question(q) => json!({
                "kind": "question",
                "question_id": q.question_id,
                "title": q.title,
                "status": q.status,
                "owner": s.db.question_owner(&q.question_id)?.flatten(),
                "found_in": h.found_in,
                "more": format!(
                    "Call get_research_question {{ question_id: \"{}\" }} for the question as a whole: its answer so far and how its theories \
                     compare on its own benchmarks.",
                    q.question_id
                ),
            }),
        });
    }
    let mut out = json!({
        "query": i.query,
        "sorted_by": "best match first",
        "total": total,
        "offset": page.offset,
        "next": page.next(total),
        "results": results,
        "not_found": not_found,
    });
    if total == 0 {
        let looked_for: Vec<&str> = words.iter().map(|(_, w)| w.as_str()).collect();
        out["nothing_found"] = json!(format!(
            "No question or theory uses any of these words: {}. This matches words, not meaning, so search once more with other words for the same \
             thing. If that finds nothing either, nobody has a question or a theory on it yet: say so. create_research_question opens one.",
            looked_for.join(", ")
        ));
    }
    let quoted = json!(i.query);
    if let Some(more) = page.more(total, "", |next| format!(". Call search_research {{ query: {quoted}, offset: {next} }} for the next {PAGE}.")) {
        out["more"] = json!(more);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_left_out_are_the_sims() {
        let sim = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/emcp-results.sim.js")).unwrap();
        let list = sim.split_once("const SEARCH_SKIP = new Set(('").unwrap().1.split_once('\'').unwrap().0;
        assert_eq!(SKIP.split_whitespace().collect::<Vec<_>>(), list.split(' ').collect::<Vec<_>>());
    }

    /// Expected values: what the sim's stemOf gives.
    #[test]
    fn endings_are_dropped_as_in_the_sim() {
        for (word, expected) in [
            ("invoices", "invoic"), ("queries", "query"), ("dies", "dy"), ("tools", "tool"), ("class", "class"),
            ("passes", "pass"), ("yes", "yes"), ("running", "run"), ("planned", "plan"), ("used", "used"),
            ("needs", "need"), ("boxes", "box"), ("selling", "sell"), ("added", "add"), ("typed", "typ"),
            ("thing", "thing"), ("bees", "bees"), ("tree", "tre"), ("100", "100"), ("2000", "200"),
            ("specification", "specification"), ("notes", "not"), ("note", "not"), ("caching", "cach"),
            ("cached", "cach"), ("less", "less"), ("miss", "miss"), ("string", "str"), ("red", "red"),
            ("ing", "ing"), ("tomatoes", "tomato"), ("free", "fre"),
        ] {
            assert_eq!(stem(word), expected, "{word}");
        }
    }

    #[test]
    fn a_word_is_looked_for_once_and_needs_three_letters_or_a_digit() {
        let skip = SKIP.split_whitespace().collect();
        assert_eq!(topic_words("Does an agent on v2 use Typed-specs, typed UI or \u{e9}t\u{e9}s?", &skip), ["v2", "typed", "specs"]);
    }
}
