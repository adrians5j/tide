//! Where TIDE's own tokens went, by the thing in the window that spent them.
//!
//! `tokens.rs` answers "which workspace, which session, which hour". It cannot
//! answer "which part of TIDE", because a question typed in the agent pane, a
//! question asked under a code tour stop and a brief TIDE requested all land in
//! the same session log, in the same hour, under the same workspace. The log
//! has no idea which button was pressed.
//!
//! TIDE does. So every prompt it sends is written down as it goes out, with the
//! name of the thing that sent it and the byte the session log had reached at
//! that moment. When the turn ends, everything appended to the log after that
//! byte is the turn, and the usage lines in it are what the turn cost. One line
//! of JSON per turn goes to `~/.config/tide/spend.jsonl`:
//!
//! ```json
//! {"at":1794512345,"secs":42,"kind":"stop-ask","job":"","tide":false,
//!  "root":"/Users/you/dev/app","sid":"fc9eec45","in":2,"cw":27756,"cr":13398,
//!  "out":174,"calls":9}
//! ```
//!
//! The byte offset is what makes this exact and cheap: a turn's reading is the
//! few kilobytes it appended, not a scan of a log that runs to megabytes. A
//! measurement that misses costs one line of a report and nothing else.

use crate::tokens::{self, Use};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Typed in the agent pane.
pub const PANE: &str = "pane";
/// Asked under a stop on a code tour.
pub const STOP_ASK: &str = "stop-ask";
/// Asked in a review comment thread, in the editor.
pub const COMMENT: &str = "comment";
/// Asked under a slide of a brief.
pub const SLIDE_ASK: &str = "slide-ask";
/// Asked from the phone.
pub const PHONE: &str = "phone";
/// A to-do sent to the agent.
pub const TODO: &str = "todo";
/// Something TIDE sent on its own: a brief, a tour, a merge note, a review
/// round. `job` says which, when the send named one.
pub const JOB: &str = "job";

/// How big the log gets before the older half of it is dropped. A turn is
/// about 200 bytes, so this is tens of thousands of them.
const MAX_BYTES: u64 = 4 << 20;

/// A prompt on its way out: what the turn it starts will need to measure
/// itself when it ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// The part of TIDE that sent it, one of the constants above.
    pub kind: String,
    /// The job it belongs to, when TIDE started it as one ("Brief of #6176").
    pub job: String,
    /// What on screen this turn belongs to, when something does: `brief:6236`,
    /// `slide:6236:4`, `stop:6200:7`. The thing itself then asks what it cost
    /// without having to guess which turn was its own. Empty for a turn that
    /// belongs to the pane and nothing else.
    pub tag: String,
    /// `true` when TIDE sent it rather than you typing it.
    pub by_tide: bool,
    pub root: PathBuf,
    pub sid: String,
    /// Bytes the session log had reached when the prompt went out. Everything
    /// after this is the turn.
    pub from: u64,
    /// The same for each subagent log the session already had. A subagent
    /// writes to a file of its own, beside the session's, so a turn that hands
    /// work to one would read as cheap from the session log alone.
    pub subs: Vec<(PathBuf, u64)>,
    /// Unix seconds.
    pub at: i64,
}

/// One measured turn, as a line of the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub at: i64,
    /// Wall clock the turn took.
    pub secs: i64,
    pub kind: String,
    pub job: String,
    pub tag: String,
    pub by_tide: bool,
    pub root: String,
    pub sid: String,
    pub used: Use,
    /// What the turn's subagents spent, kept apart from `used` so a report can
    /// show how much of the work went to them.
    pub sub: Use,
    /// `sub` weighted, and priced by the model each reply came from, in Opus
    /// 5.5 units. A subagent is often on a cheaper model, and at Opus weights
    /// its work would read as costing what it saves.
    pub sub_w: u64,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".config/tide/spend.jsonl"))
}

/// Where the log of the session being prompted is, and how far it has got.
pub fn open(root: &Path, sid: &str, kind: &str, job: &str, tag: &str, by_tide: bool) -> Mark {
    let log = tokens::session_log(root, sid);
    let from = log
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let subs = log.as_deref().map(sub_logs).unwrap_or_default();
    Mark {
        kind: kind.to_string(),
        job: job.to_string(),
        tag: tag.to_string(),
        by_tide,
        root: root.to_path_buf(),
        sid: sid.to_string(),
        from,
        subs,
        at: now(),
    }
}

/// The subagent logs of a session, with their sizes. Claude Code keeps them in
/// `<session id>/subagents/`, next to `<session id>.jsonl`.
fn sub_logs(log: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(dir) = std::fs::read_dir(log.with_extension("").join("subagents")) else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| std::fs::metadata(&p).ok().map(|m| (p, m.len())))
        .collect()
}

/// What one token of a model costs next to the same token of Opus 5.5, as a
/// fraction. Every rate moves together within a model, so one number covers
/// input, cache and output. Longest name first: `claude-opus-5` is the start of
/// `claude-opus-5-5`. A model not listed counts as Opus 5.5.
fn price(model: &str) -> (u64, u64) {
    const TABLE: [(&str, u64, u64); 9] = [
        ("claude-haiku-5-5", 1, 40),
        ("claude-haiku-4-5", 1, 4),
        ("claude-sonnet-5-5", 1, 2),
        ("claude-sonnet-5", 1, 2),
        ("claude-sonnet-4", 3, 4),
        ("claude-opus-5-5", 1, 1),
        ("claude-opus-", 5, 4),
        ("claude-fable-5-2", 2, 1),
        ("claude-fable-", 5, 2),
    ];
    TABLE
        .iter()
        .find(|(name, ..)| model.starts_with(name))
        .map_or((1, 1), |(_, n, d)| (*n, *d))
}

/// The model a log line's reply came from, without parsing the line again.
fn model_of(line: &str) -> &str {
    const KEY: &str = "\"model\":\"";
    match line.find(KEY) {
        Some(i) => {
            let rest = &line[i + KEY.len()..];
            &rest[..rest.find('"').unwrap_or(0)]
        }
        None => "",
    }
}

/// The usage lines a log grew by after byte `from`.
fn read_from(p: &Path, from: u64) -> Use {
    read_priced(p, from).0
}

/// The same, and what it cost weighted and priced by each reply's model.
fn read_priced(p: &Path, from: u64) -> (Use, u64) {
    let mut u = Use::default();
    let mut cost = 0;
    let Ok(mut f) = std::fs::File::open(p) else {
        return (u, cost);
    };
    if from > 0 && f.seek(SeekFrom::Start(from)).is_err() {
        return (u, cost);
    }
    // one reply is written as one line per content block, each repeating the
    // reply's usage: count the first and skip the rest
    let mut last = String::new();
    for line in BufReader::with_capacity(1 << 16, f)
        .lines()
        .map_while(Result::ok)
    {
        if let Some((_, _, id, used)) = tokens::read_line(&line) {
            if !id.is_empty() && id == last {
                continue;
            }
            last = id;
            u.add(&used);
            let (n, d) = price(model_of(&line));
            cost += used.weighted() * n / d;
        }
    }
    (u, cost)
}

/// What the turn's subagents spent: every subagent log the session has now,
/// read from where it stood when the prompt went out. A log that wasn't there
/// then is the turn's from its first byte.
pub fn measure_subs(mark: &Mark) -> (Use, u64) {
    let mut u = Use::default();
    let mut cost = 0;
    let Some(log) = tokens::session_log(&mark.root, &mark.sid) else {
        return (u, cost);
    };
    for (p, _) in sub_logs(&log) {
        let from = mark
            .subs
            .iter()
            .find(|(q, _)| *q == p)
            .map_or(0, |(_, n)| *n);
        let (got, c) = read_priced(&p, from);
        u.add(&got);
        cost += c;
    }
    (u, cost)
}

/// What the turn this mark opened cost: the usage lines the session log has
/// grown since the prompt went out.
pub fn measure(mark: &Mark) -> Use {
    match tokens::session_log(&mark.root, &mark.sid) {
        Some(p) => read_from(&p, mark.from),
        None => Use::default(),
    }
}

/// Write the turn down. A turn that spent nothing is still a line: a feature
/// that asks a lot and is answered from cache is worth seeing as that, rather
/// than as nothing at all.
pub fn record(mark: &Mark, used: &Use, (sub, sub_w): (Use, u64), secs: i64) {
    let row = Row {
        at: mark.at,
        secs,
        kind: mark.kind.clone(),
        job: mark.job.clone(),
        tag: mark.tag.clone(),
        by_tide: mark.by_tide,
        root: mark.root.to_string_lossy().to_string(),
        sid: mark.sid.clone(),
        used: *used,
        sub,
        sub_w,
    };
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    trim(&p);
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    else {
        return;
    };
    let _ = writeln!(f, "{}", to_line(&row));
}

/// Drop the older half when the file gets long. Append-only files that nothing
/// ever deletes from are how a config directory ends up with a gigabyte in it.
fn trim(p: &Path) {
    let Ok(m) = std::fs::metadata(p) else { return };
    if m.len() <= MAX_BYTES {
        return;
    }
    let Ok(body) = std::fs::read_to_string(p) else {
        return;
    };
    let lines: Vec<&str> = body.lines().collect();
    let keep = lines.split_at(lines.len() / 2).1.join("\n");
    let _ = std::fs::write(p, format!("{keep}\n"));
}

/// The rows written since byte `from`, and where the file now ends.
///
/// The log only ever grows, so a reader that remembers its offset reads the
/// turns it hasn't seen and nothing else. That is what lets the window ask
/// "what did this brief cost" without parsing megabytes on every frame.
pub fn tail(from: u64) -> (Vec<Row>, u64) {
    let Some(p) = path() else {
        return (Vec::new(), from);
    };
    let Ok(m) = std::fs::metadata(&p) else {
        return (Vec::new(), 0);
    };
    // trimmed, or a different file than the one that offset was for: start over
    let from = if m.len() < from { 0 } else { from };
    let Ok(mut f) = std::fs::File::open(&p) else {
        return (Vec::new(), from);
    };
    if from > 0 && f.seek(SeekFrom::Start(from)).is_err() {
        return (Vec::new(), from);
    }
    let mut body = String::new();
    if std::io::Read::read_to_string(&mut f, &mut body).is_err() {
        return (Vec::new(), from);
    }
    (body.lines().filter_map(from_line).collect(), m.len())
}

pub fn load() -> Vec<Row> {
    let Some(p) = path() else { return Vec::new() };
    let Ok(body) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    body.lines().filter_map(from_line).collect()
}

/// The rows of one stretch, newest end of the log first in the file order they
/// were written in.
pub fn since(rows: &[Row], from: i64, to: i64) -> Vec<Row> {
    rows.iter()
        .filter(|r| r.at >= from && r.at < to)
        .cloned()
        .collect()
}

/// What one group of turns spent, and how the context those turns carried was
/// spread.
///
/// The spread is the half a sum cannot show. Adding every turn together and
/// dividing by the requests gives a mean, and a mean is what hid the reviewer
/// run on 2026-11-20: it read 177k per request, mid-table, while its two
/// biggest turns carried 387k and 341k. The turns that cost the money are the
/// ones at the top of the group, so the group has to keep them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub turns: u64,
    pub used: Use,
    /// What the group's subagents spent. Not in `used`, and not in `each`: a
    /// subagent's context is its own, and mixing it in would hide the main one.
    pub sub: Use,
    /// `sub` priced by model, as `Row::sub_w`.
    pub sub_w: u64,
    /// Turns that made `LONG` requests or more in the main session. These are
    /// the few turns that cost the most, and the ones subagents exist for.
    pub long: usize,
    /// What each turn carried per request, smallest first. One entry per turn
    /// that made a request at all.
    pub each: Vec<u64>,
}

/// Requests in one turn from which it counts as long. On the log from
/// 2026-11-12 to 2026-12-16, turns this long were 7% of turns and 48% of the
/// weighted spend.
pub const LONG: u64 = 50;

impl Group {
    /// The middle turn's context per request: half the turns carried less than
    /// this, half carried more.
    pub fn median(&self) -> u64 {
        match self.each.len() {
            0 => 0,
            n => self.each[n / 2],
        }
    }

    /// The heaviest turn in the group.
    pub fn worst(&self) -> u64 {
        self.each.last().copied().unwrap_or(0)
    }

    /// How many turns carried more than `line` per request. With `line` at
    /// `FRESH_AT` this is how often the group was in the range the fresh
    /// session exists for.
    pub fn over(&self, line: u64) -> usize {
        self.each.iter().filter(|c| **c > line).count()
    }
}

/// What each kind spent, biggest first: the turns it took, and their usage.
pub fn by_kind(rows: &[Row]) -> Vec<Group> {
    fold(rows, |r| r.kind.clone())
}

/// The same by job, which names the TIDE sends the way the pane does.
pub fn by_job(rows: &[Row]) -> Vec<Group> {
    fold(rows, |r| match r.job.is_empty() {
        true => r.kind.clone(),
        false => r.job.clone(),
    })
}

/// The same by workspace.
pub fn by_root(rows: &[Row]) -> Vec<Group> {
    fold(rows, |r| r.root.clone())
}

fn fold(rows: &[Row], key: impl Fn(&Row) -> String) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    for r in rows {
        let k = key(r);
        let ctx = r.used.per_call();
        match out.iter_mut().find(|g| g.name == k) {
            Some(g) => {
                g.turns += 1;
                g.used.add(&r.used);
                g.sub.add(&r.sub);
                g.sub_w += r.sub_w;
                g.long += usize::from(r.used.calls >= LONG);
                if r.used.calls > 0 {
                    g.each.push(ctx);
                }
            }
            None => out.push(Group {
                name: k,
                turns: 1,
                used: r.used,
                sub: r.sub,
                sub_w: r.sub_w,
                long: usize::from(r.used.calls >= LONG),
                each: match r.used.calls > 0 {
                    true => vec![ctx],
                    false => Vec::new(),
                },
            }),
        }
    }
    for g in &mut out {
        g.each.sort_unstable();
    }
    out.sort_by(|a, b| {
        (b.used.weighted() + b.sub_w)
            .cmp(&(a.used.weighted() + a.sub_w))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

pub fn to_line(r: &Row) -> String {
    let mut v = serde_json::json!({
        "at": r.at,
        "secs": r.secs,
        "kind": r.kind,
        "job": r.job,
        "tag": r.tag,
        "tide": r.by_tide,
        "root": r.root,
        "sid": r.sid,
        "in": r.used.input,
        "cw": r.used.cache_write,
        "cr": r.used.cache_read,
        "out": r.used.output,
        "calls": r.used.calls,
    });
    // only on the turns that had any, so the common line stays as short as it was
    if r.sub.calls > 0 {
        v["sub_in"] = r.sub.input.into();
        v["sub_cw"] = r.sub.cache_write.into();
        v["sub_cr"] = r.sub.cache_read.into();
        v["sub_out"] = r.sub.output.into();
        v["sub_calls"] = r.sub.calls.into();
        v["sub_w"] = r.sub_w.into();
    }
    v.to_string()
}

pub fn from_line(line: &str) -> Option<Row> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
    let s = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Some(Row {
        at: v.get("at")?.as_i64()?,
        secs: v
            .get("secs")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        kind: s("kind"),
        job: s("job"),
        tag: s("tag"),
        by_tide: v
            .get("tide")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        root: s("root"),
        sid: s("sid"),
        used: Use {
            input: n("in"),
            cache_write: n("cw"),
            cache_read: n("cr"),
            output: n("out"),
            calls: n("calls"),
        },
        sub: Use {
            input: n("sub_in"),
            cache_write: n("sub_cw"),
            cache_read: n("sub_cr"),
            output: n("sub_out"),
            calls: n("sub_calls"),
        },
        sub_w: 0,
    })
    .map(|mut r| {
        // a line from before the price was written: Opus weights are all it has
        r.sub_w = match v.get("sub_w").and_then(serde_json::Value::as_u64) {
            Some(w) => w,
            None => r.sub.weighted(),
        };
        r
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, w: u64) -> Row {
        Row {
            at: 1_794_500_000,
            secs: 12,
            kind: kind.into(),
            job: String::new(),
            tag: String::new(),
            by_tide: false,
            root: "/w".into(),
            sid: "abc".into(),
            used: Use {
                input: w,
                cache_write: 0,
                cache_read: 0,
                output: 0,
                calls: 1,
            },
            sub: Use::default(),
            sub_w: 0,
        }
    }

    #[test]
    fn a_row_survives_the_round_trip() {
        let mut r = row(STOP_ASK, 120);
        r.job = "Brief of #6176".into();
        // the key the brief on screen looks itself up by
        r.tag = "brief:6176".into();
        r.by_tide = true;
        assert_eq!(from_line(&to_line(&r)), Some(r.clone()));
        // a turn with subagents keeps what they spent apart from its own
        r.sub = Use {
            input: 3,
            cache_write: 40_000,
            cache_read: 900_000,
            output: 2_000,
            calls: 18,
        };
        r.sub_w = r.sub.weighted() / 2;
        assert_eq!(from_line(&to_line(&r)), Some(r));
        assert_eq!(from_line("not json"), None);
        assert_eq!(from_line("{}"), None);
    }

    /// The point of the file: what each part of TIDE spent, biggest first.
    #[test]
    fn the_rollup_adds_up_by_kind() {
        let rows = vec![row(PANE, 100), row(STOP_ASK, 500), row(PANE, 50)];
        let by = by_kind(&rows);
        assert_eq!(by[0].name, STOP_ASK);
        assert_eq!(by[0].turns, 1);
        assert_eq!(by[1].name, PANE);
        assert_eq!(by[1].turns, 2, "two turns in the pane");
        assert_eq!(by[1].used.input, 150);
    }

    /// The reading the mean could not give. A group of light turns with two
    /// heavy ones in it has to report the heavy ones, because they are what
    /// the fresh session is for.
    #[test]
    fn a_group_keeps_the_spread_the_sum_hides() {
        let turn = |ctx: u64| {
            let mut r = row(JOB, 0);
            r.job = "Reviewers".into();
            // one request carrying `ctx`, so per_call is ctx
            r.used = Use {
                input: 0,
                cache_write: 0,
                cache_read: ctx,
                output: 0,
                calls: 1,
            };
            r
        };
        let rows: Vec<Row> = [120_000, 130_000, 140_000, 390_000, 410_000]
            .iter()
            .map(|c| turn(*c))
            .collect();
        let g = &by_job(&rows)[0];
        assert_eq!(g.turns, 5);
        // the mean is dragged up by the two heavy turns and describes none of them
        assert_eq!(g.used.per_call(), 238_000);
        assert_eq!(g.median(), 140_000, "the middle turn, not the average");
        assert_eq!(g.worst(), 410_000);
        assert_eq!(g.over(400_000), 1);
        assert_eq!(g.over(250_000), 2);
        assert_eq!(g.over(1_000_000), 0);
        // a turn that never reached the model is not a sample of anything
        let mut quiet = turn(0);
        quiet.used.calls = 0;
        let g = &by_job(&[quiet]).clone()[0];
        assert!(g.each.is_empty());
        assert_eq!(g.median(), 0);
    }

    /// A job names itself; a turn with no job falls back to the kind, so the
    /// view has no blank row in it.
    #[test]
    fn the_job_view_falls_back_to_the_kind() {
        let mut j = row(JOB, 900);
        j.job = "Brief of #6176".into();
        let rows = vec![j, row(PANE, 100)];
        let by = by_job(&rows);
        assert_eq!(by[0].name, "Brief of #6176");
        assert_eq!(by[1].name, PANE);
    }

    #[test]
    fn a_window_takes_the_rows_inside_it() {
        let mut early = row(PANE, 10);
        early.at = 1_794_000_000;
        let rows = vec![early, row(PANE, 20)];
        let got = since(&rows, 1_794_400_000, 1_794_600_000);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].used.input, 20);
    }

    /// A subagent writes beside the session, in `<id>/subagents/`. The turn
    /// gets what a log grew by since the prompt went out, and all of a log
    /// that wasn't there yet.
    #[test]
    fn a_turn_counts_its_subagents_from_where_they_stood() {
        let dir = std::env::temp_dir().join(format!("tide-subs-{}", std::process::id()));
        let subs = dir.join("sess").join("subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let log = dir.join("sess.jsonl");
        std::fs::write(&log, "").unwrap();
        let line = |out: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-12-16T11:16:01.291Z","cwd":"/w","message":{{"usage":{{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":{out}}}}}}}"#
            )
        };
        let old = subs.join("agent-a.jsonl");
        std::fs::write(
            &old,
            format!(
                "{}
",
                line(1000)
            ),
        )
        .unwrap();
        let before = sub_logs(&log);
        assert_eq!(before.len(), 1);

        std::fs::write(
            &old,
            format!(
                "{}
{}
",
                line(1000),
                line(7)
            ),
        )
        .unwrap();
        std::fs::write(
            subs.join("agent-b.jsonl"),
            format!(
                "{}
",
                line(5)
            ),
        )
        .unwrap();
        let mut u = Use::default();
        for (p, _) in sub_logs(&log) {
            let from = before.iter().find(|(q, _)| *q == p).map_or(0, |(_, n)| *n);
            u.add(&read_from(&p, from));
        }
        assert_eq!(u.output, 12, "the new line in a, and all of b");
        assert_eq!(u.calls, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Sonnet reply costs half an Opus one and a Haiku reply a fortieth, so a
    /// subagent's work is priced by the model it ran on.
    #[test]
    fn a_reply_is_priced_by_its_model() {
        let line = |model: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-12-17T11:16:01.291Z","cwd":"/w","message":{{"id":"{model}","model":"{model}","usage":{{"input_tokens":4000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}}}}"#
            )
        };
        let dir = std::env::temp_dir().join(format!("tide-price-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("agent.jsonl");
        let body = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]
            .map(line)
            .join("\n");
        std::fs::write(&p, body).unwrap();
        let (u, cost) = read_priced(&p, 0);
        assert_eq!(u.input, 12_000);
        assert_eq!(cost, 4000 + 2000 + 100);
        assert_eq!(price("claude-opus-5"), (5, 4), "not caught by opus-5-5");
        assert_eq!(price("something-new"), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The turn is what the log grew by, not the whole log: a session with a
    /// day of requests in it must not be billed to one question.
    #[test]
    fn a_turn_is_measured_from_the_byte_the_prompt_went_out_at() {
        let dir = std::env::temp_dir().join(format!("tide-spend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sess.jsonl");
        let line = |out: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-12T11:16:01.291Z","cwd":"/w","message":{{"usage":{{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":{out}}}}}}}"#
            )
        };
        let before = format!("{}\n", line(1000));
        std::fs::write(&path, &before).unwrap();
        let from = before.len() as u64;
        std::fs::write(&path, format!("{before}{}\n{}\n", line(7), line(5))).unwrap();

        let mut u = Use::default();
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(from)).unwrap();
        for l in BufReader::new(f).lines().map_while(Result::ok) {
            if let Some((_, _, _, used)) = tokens::read_line(&l) {
                u.add(&used);
            }
        }
        assert_eq!(u.output, 12, "only the two lines the turn added");
        assert_eq!(u.calls, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
