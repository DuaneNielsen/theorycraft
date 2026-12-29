//! The benchmark write-up's lint: a title, then five sections in order. submit_writeup files only a file that passes.
use serde_json::{Map, Value, json};

const GENERALITY: [&str; 4] = ["distribution", "task", "domain", "general"];
const SECTIONS: [&str; 5] =
    ["What it measures", "Two examples", "How far the claim goes", "How to read a score", "Sources"];

/// A section's heading line, counted from 1, and the text under it.
struct Section {
    line: usize,
    body: String,
}

/// The write-up's fields, or every problem as {line, rule, message}.
pub fn lint(markdown: &str, benchmark_id: &str) -> Result<Map<String, Value>, Vec<Value>> {
    let lines: Vec<&str> = markdown.split('\n').collect();
    let mut problems = Vec::new();
    let mut add = |line: usize, rule: &str, message: String| problems.push(json!({"line": line, "rule": rule, "message": message}));
    if !lines[0].strip_prefix("# ").is_some_and(|t| t.starts_with(|c: char| !c.is_whitespace())) {
        add(1, "title", format!("The first line must be a title: \"# {benchmark_id}\"."));
    }
    let heads: Vec<(usize, &str)> = lines.iter().enumerate().filter_map(|(i, l)| Some((i, l.strip_prefix("## ")?.trim()))).collect();
    let all = SECTIONS.join(", ");
    for (i, name) in &heads {
        if !SECTIONS.contains(name) {
            add(i + 1, "unknown-section", format!("\"## {name}\" is not one of the five sections: {all}."));
        }
    }
    let sections = SECTIONS.map(|name| {
        let Some(at) = heads.iter().position(|(_, n)| *n == name) else {
            add(lines.len(), "missing-section", format!("Section \"## {name}\" is missing."));
            return None;
        };
        let end = heads.get(at + 1).map_or(lines.len(), |(i, _)| *i);
        Some(Section { line: heads[at].0 + 1, body: lines[heads[at].0 + 1..end].join("\n").trim().to_string() })
    });
    let order: Vec<&str> = heads.iter().map(|(_, n)| *n).filter(|n| SECTIONS.contains(n)).collect();
    if order.len() == SECTIONS.len() && order != SECTIONS {
        add(heads[0].0 + 1, "section-order", format!("Sections must come in this order: {all}."));
    }
    for (name, s) in SECTIONS.iter().zip(&sections) {
        let Some(s) = s else { continue };
        if s.body.is_empty() {
            add(s.line, "empty-section", format!("\"## {name}\" has nothing under it."));
        } else if has_placeholder(&s.body) {
            add(s.line, "placeholder", format!("\"## {name}\" still has a placeholder in it."));
        } else if has_word(&s.body, "EXAMPLE") {
            add(s.line, "example-text", format!("\"## {name}\" still holds text from the example. Write your own."));
        }
    }
    let written = |n: usize| sections[n].as_ref().filter(|s| !s.body.is_empty());
    if let Some(s) = written(0).filter(|s| s.body.split_whitespace().count() < 8) {
        let text = format!("Say what skill is tested and under what conditions, in a sentence or two. \"{}\" could describe many benchmarks.", s.body);
        add(s.line, "definition-too-thin", text);
    }
    if let Some(s) = written(1).filter(|s| !two_examples(&s.body)) {
        add(s.line, "not-two-examples", "Give exactly two examples, each under its own \"### \" heading with text below it.".into());
    }
    let mut generality = None;
    if let Some(s) = written(2) {
        let levels = GENERALITY.join(", ");
        match s.body.lines().find_map(|l| l.strip_prefix("Generality:")?.trim_start_matches(' ').split(char::is_whitespace).next().filter(|w| !w.is_empty())) {
            None => add(s.line, "generality-missing", format!("Start the section with a line \"Generality: \" followed by one of {levels}.")),
            Some(level) if !GENERALITY.contains(&level) => add(s.line, "generality-unknown", format!("\"{level}\" is not one of {levels}.")),
            level => generality = level,
        }
    }
    if let Some(s) = written(4).filter(|s| bullets(&s.body).is_empty()) {
        add(s.line, "sources-not-a-list", "List each file you read as its own \"- \" line, with the commit.".into());
    }
    let (true, [Some(measures), Some(examples), _, Some(reading), Some(sources)]) = (problems.is_empty(), &sections) else {
        return Err(problems);
    };
    let fields = json!({
        "definition": measures.body,
        "examples": examples.body,
        "claimed_generality": generality,
        "interpretation": reading.body,
        "ref": bullets(&sources.body).join("; "),
    });
    Ok(fields.as_object().cloned().unwrap_or_default())
}

/// Whether the text is two "### " headings, each with something said under it.
fn two_examples(body: &str) -> bool {
    let body = format!("\n{body}");
    let examples: Vec<&str> = body.split("\n### ").skip(1).collect();
    examples.len() == 2 && examples.iter().all(|e| e.split_once('\n').is_some_and(|(title, text)| !title.trim().is_empty() && !text.trim().is_empty()))
}

/// The "- " lines of a section, without the dash.
fn bullets(body: &str) -> Vec<&str> {
    body.split('\n').filter_map(|l| l.strip_prefix("- ")).filter(|l| l.starts_with(|c: char| !c.is_whitespace())).map(str::trim).collect()
}

/// Whether `word` stands on its own in the text.
fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, w)| !text[..i].ends_with(part) && !text[i + w.len()..].starts_with(part))
}

/// TODO, TBD, <something>, a line of dots or [...], outside code.
fn has_placeholder(body: &str) -> bool {
    let text = without_code(body);
    let angle = text.match_indices('<').any(|(i, _)| text[i + 1..].find('>').is_some_and(|n| n > 0));
    let dots = text.split('\n').any(|l| matches!(l.trim(), "..." | "…"));
    has_word(&text, "TODO") || has_word(&text, "TBD") || angle || dots || text.contains("[...]") || text.contains("[…]")
}

/// The text without fenced blocks and inline code.
fn without_code(body: &str) -> String {
    fn cut(text: &str, mark: &str, multiline: bool) -> String {
        let (mut out, mut rest) = (String::new(), text);
        while let Some(start) = rest.find(mark) {
            let inside = &rest[start + mark.len()..];
            match inside.find(mark).filter(|end| multiline || !inside[..*end].contains('\n')) {
                Some(end) => {
                    out += &rest[..start];
                    rest = &inside[end + mark.len()..];
                }
                None => {
                    out += &rest[..start + mark.len()];
                    rest = inside;
                }
            }
        }
        out + rest
    }
    cut(&cut(body, "```", true), "`", false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "# dates\n\n## What it measures\n\nTurn a date written any way a person types it into ISO 8601.\n\n\
        ## Two examples\n\n### Plain\n\n3 March 2024.\n\n### By country\n\n03/04/24, typed in Ireland.\n\n## How far the claim goes\n\nGenerality: task\n\nMany sources.\n\n\
        ## How to read a score\n\nThe share converted, for `<country>` too.\n\n## Sources\n\n- README.md at aaa1110\n";

    fn rules(markdown: &str) -> Vec<(i64, String)> {
        let problems = lint(markdown, "dates").err().unwrap_or_default();
        problems.iter().map(|p| (p["line"].as_i64().unwrap(), p["rule"].as_str().unwrap().to_string())).collect()
    }

    fn one(line: i64, rule: &str) -> Vec<(i64, String)> {
        vec![(line, rule.to_string())]
    }

    #[test]
    fn a_whole_write_up_passes_and_gives_its_fields() {
        let fields = lint(GOOD, "dates").unwrap();
        assert_eq!((&fields["examples"], &fields["claimed_generality"], &fields["ref"]),
            (&json!("### Plain\n\n3 March 2024.\n\n### By country\n\n03/04/24, typed in Ireland."), &json!("task"), &json!("README.md at aaa1110")));
    }

    /// What the write-up task asks for under the claim: the nearest published benchmarks, with links.
    #[test]
    fn related_benchmarks_with_links_pass_under_how_far_the_claim_goes() {
        let related = "Many sources. The closest is [Spider](https://arxiv.org/abs/1809.08887), which asks for a new query; this one repairs one.";
        lint(&GOOD.replace("Many sources.", related), "dates").unwrap();
    }

    #[test]
    fn each_problem_is_named_with_its_line() {
        assert_eq!(rules(&GOOD.replace("# dates\n", "dates\n")), one(1, "title"));
        assert_eq!(rules(&GOOD.replace("## Sources", "## Notes")), [(27, "unknown-section".into()), (30, "missing-section".into())]);
        assert_eq!(rules(&GOOD.replace("Many sources.", "TBD")), one(17, "placeholder"));
        assert_eq!(rules(&GOOD.replace("Many sources.", "From <where>.")), one(17, "placeholder"));
        assert_eq!(rules(&GOOD.replace("Many sources.", "...")), one(17, "placeholder"));
        assert_eq!(rules(&GOOD.replace("Many sources.", "EXAMPLE: many.")), one(17, "example-text"));
        assert_eq!(rules(&GOOD.replace("Generality: task", "It is wide.")), one(17, "generality-missing"));
        assert_eq!(rules(&GOOD.replace("Generality: task", "Generality: all")), one(17, "generality-unknown"));
        for (from, to) in [("### Plain", "Plain"), ("### Plain", "### Another\n\nMore.\n\n### Plain"), ("03/04/24, typed in Ireland.\n", "")] {
            assert!(rules(&GOOD.replace(from, to)).iter().any(|r| *r == (7, "not-two-examples".into())), "{to}");
        }
        assert_eq!(rules(&GOOD.replace("- README.md", "README.md")), one(27, "sources-not-a-list"));
        assert_eq!(rules(&GOOD.replace("Turn a date written any way a person types it into ISO 8601.", "Dates.")), one(3, "definition-too-thin"));
        assert_eq!(rules(&GOOD.replace("Turn a date written any way a person types it into ISO 8601.", "")), one(3, "empty-section"));
    }

    #[test]
    fn sections_out_of_order_are_refused() {
        let swapped = GOOD.replace("## Sources", "## X").replace("## How to read a score", "## Sources").replace("## X", "## How to read a score");
        assert!(rules(&swapped).contains(&(3, "section-order".to_string())), "{:?}", rules(&swapped));
    }
}