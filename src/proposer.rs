//! Where the next candidate text comes from.
//!
//! [`FolderProposer`] reads each `*.rs` file in a directory once, in file-name
//! order. It lists the directory again on every call, so a file that appears
//! while a run is in progress is still offered.
//!
//! [`LiteralProposer`] rewrites one numeric literal of the best candidate, or
//! of the nugget seed when the run has no best text yet.
//!
//! [`ModelProposer`] asks a loopback model for the next region. The prompt is
//! the template with the current best region in place, the verdicts this
//! proposer itself produced (found in [`Feedback::recent`]), and the last
//! eight regions it already tried.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{err, Result};
use crate::genome::rust_f64;
use crate::llm;
use crate::nugget::{Nugget, Objective};
use crate::pipeline::{
    candidate_hash, clip_chars, CaseFailure, Diagnostic, Status, Verdict, TEXT_CLIP,
};
use crate::rng::Pcg64;
use crate::species::{species_id, CaseAdvantage, SpeciesHandle, SpeciesSnapshot, DEFAULT_UCB_C};

/// PCG stream for [`LiteralProposer`]. A different stream keeps this sequence
/// from matching a generator that was given the same seed and stream 0.
const TWEAK_STREAM: u64 = 16;

/// What the run loop knows when it asks for another candidate.
pub struct Feedback<'a> {
    pub best: Option<(&'a str, f64)>,
    pub last: Option<(&'a str, &'a Verdict)>,
    /// Settled candidates, oldest first. The run keeps the last 32.
    /// [`ModelProposer`] finds the verdicts it produced by hashing the text
    /// with [`candidate_hash`], so a verdict that is not `last` still counts.
    pub recent: &'a [(&'a str, &'a Verdict)],
    /// The verdict of [`Feedback::best`]'s text, when the run has it. A best
    /// restored from an earlier run's journal has none.
    pub best_verdict: Option<&'a Verdict>,
}

/// What a [`Proposer`] has for the batch being gathered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    /// A candidate region.
    Candidate(String),
    /// Nothing more until the candidates already proposed have verdicts.
    /// The run stops asking this proposer for the current batch and asks
    /// again after the batch settles.
    Later,
    /// Nothing more for the rest of the run.
    Finished,
}

impl Proposal {
    /// The candidate text, or None for [`Proposal::Later`] and
    /// [`Proposal::Finished`].
    pub fn into_text(self) -> Option<String> {
        match self {
            Proposal::Candidate(text) => Some(text),
            Proposal::Later | Proposal::Finished => None,
        }
    }
}

/// A source of candidate region text.
pub trait Proposer {
    fn name(&self) -> &str;
    /// The next candidate text; [`Proposal::Later`] when nothing more can come
    /// before the pending candidates settle; [`Proposal::Finished`] when this
    /// proposer has nothing more for the run.
    fn next(&mut self, nugget: &Nugget, feedback: &Feedback) -> Result<Proposal>;
}

/// Yields the text of each top-level `*.rs` file in `dir` once, in name order.
pub struct FolderProposer {
    dir: PathBuf,
    yielded: HashSet<String>,
}

impl FolderProposer {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            yielded: HashSet::new(),
        }
    }
}

impl Proposer for FolderProposer {
    fn name(&self) -> &str {
        "folder"
    }

    fn next(&mut self, _nugget: &Nugget, _feedback: &Feedback) -> Result<Proposal> {
        let mut names = Vec::new();
        let entries = fs::read_dir(&self.dir)
            .map_err(|error| err(format!("{}: {error}", self.dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|error| err(format!("{}: {error}", self.dir.display())))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return Err(err(format!("{}: file name is not utf-8", path.display())));
            };
            if !is_rust_file(name) || self.yielded.contains(name) {
                continue;
            }
            names.push(name.to_string());
        }
        names.sort();
        let Some(name) = names.into_iter().next() else {
            return Ok(Proposal::Finished);
        };
        let path = self.dir.join(&name);
        let text = read_candidate(&path)?;
        self.yielded.insert(name);
        Ok(Proposal::Candidate(text))
    }
}

/// `*.rs`, but not a name that is only the extension.
fn is_rust_file(name: &str) -> bool {
    name.len() > ".rs".len() && name.ends_with(".rs")
}

fn read_candidate(path: &Path) -> Result<String> {
    let text =
        fs::read_to_string(path).map_err(|error| err(format!("{}: {error}", path.display())))?;
    Ok(text.replace("\r\n", "\n"))
}

/// Rewrites one numeric literal per call. The base text is the best candidate,
/// or the nugget seed when [`Feedback::best`] has no text.
///
/// The scan is a digit run, then an optional `.` and more digits, then an
/// optional exponent. A digit run that follows a letter, a digit, `_`, or `.`
/// is not a literal. Digits inside `"…"` and after `//` are not either. A
/// float is scaled by `1 + gaussian * 0.2`, except a zero (or any value
/// whose product prints back unchanged), which takes an additive step of
/// `gaussian * 0.1`. No literal means this proposer is finished.
pub struct LiteralProposer {
    rng: Pcg64,
}

impl LiteralProposer {
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Pcg64::new(seed, TWEAK_STREAM),
        }
    }
}

impl Proposer for LiteralProposer {
    fn name(&self) -> &str {
        "tweak"
    }

    fn next(&mut self, nugget: &Nugget, feedback: &Feedback) -> Result<Proposal> {
        let text = match feedback.best {
            Some((best, _)) => best,
            None => nugget.seed.as_str(),
        };
        let literals = find_literals(text);
        if literals.is_empty() {
            return Ok(Proposal::Finished);
        }
        let index = self.rng.gen_index(literals.len());
        let Literal { start, end, kind } = literals[index];
        let replacement = match kind {
            LiteralKind::Int(value) => tweak_int(&mut self.rng, value),
            LiteralKind::Float(value) => tweak_float(&mut self.rng, value, &text[start..end]),
        };
        Ok(Proposal::Candidate(replace_span(
            text,
            start,
            end,
            &replacement,
        )))
    }
}

#[derive(Clone, Copy)]
struct Literal {
    start: usize,
    end: usize,
    kind: LiteralKind,
}

#[derive(Clone, Copy)]
enum LiteralKind {
    Int(u128),
    Float(f64),
}

fn find_literals(text: &str) -> Vec<Literal> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        if ch == '"' {
            i = skip_string(text, i);
            continue;
        }
        if ch == '/' && text[i..].starts_with("//") {
            i = skip_line_comment(text, i);
            continue;
        }
        if ch.is_ascii_digit() && !preceded_by_word(text, i) {
            let end = end_of_literal(text, i);
            if let Some(kind) = classify(&text[i..end]) {
                found.push(Literal {
                    start: i,
                    end,
                    kind,
                });
            }
            i = end;
            continue;
        }
        i += ch.len_utf8();
    }
    found
}

/// A letter, a digit, `_`, or `.` glues this digit run to the previous token.
fn preceded_by_word(text: &str, start: usize) -> bool {
    let Some(prev) = text[..start].chars().next_back() else {
        return false;
    };
    prev.is_alphabetic() || prev.is_ascii_digit() || prev == '_' || prev == '.'
}

fn skip_string(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let Some(ch) = text[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
            }
            b'"' => return i + 1,
            b'\n' => return i,
            _ => {
                let Some(ch) = text[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
            }
        }
    }
    text.len()
}

fn skip_line_comment(text: &str, start: usize) -> usize {
    match text[start..].find('\n') {
        Some(offset) => start + offset + 1,
        None => text.len(),
    }
}

/// `digits ('.' digits)? ([eE][+-]? digits)?`. A trailing `.` with no digits,
/// or an `e` with no digits, stays outside the literal.
fn end_of_literal(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let digits = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > digits {
            i = j;
        }
    }
    i
}

fn classify(token: &str) -> Option<LiteralKind> {
    if token
        .bytes()
        .any(|byte| byte == b'.' || byte == b'e' || byte == b'E')
    {
        token.parse::<f64>().ok().map(LiteralKind::Float)
    } else {
        token.parse::<u128>().ok().map(LiteralKind::Int)
    }
}

fn tweak_int(rng: &mut Pcg64, value: u128) -> String {
    let choices = integer_choices(value);
    if choices.is_empty() {
        return value.to_string();
    }
    choices[rng.gen_index(choices.len())].to_string()
}

/// `value + d` for `d` in −2, −1, +1, +2, dropping a step that would pass
/// below 0 or overflow `u128`.
fn integer_choices(value: u128) -> Vec<u128> {
    let mut choices = Vec::with_capacity(4);
    for delta in [-2, -1, 1, 2] {
        if let Some(next) = apply_delta(value, delta) {
            choices.push(next);
        }
    }
    choices
}

fn apply_delta(value: u128, delta: i32) -> Option<u128> {
    if delta >= 0 {
        value.checked_add(u128::from(delta as u32))
    } else {
        value.checked_sub(u128::from((-delta) as u32))
    }
}

/// Multiply by `1 + gaussian * 0.2`. When that product is the same number, or
/// it prints as the original token, add `gaussian * 0.1` instead. A literal
/// `0.0` would otherwise stay `0.0`.
fn tweak_float(rng: &mut Pcg64, value: f64, original: &str) -> String {
    let gauss = rng.gauss();
    let scaled = value * (1.0 + gauss * 0.2);
    let printed = rust_f64(scaled);
    if printed != original && scaled != value {
        return printed;
    }
    rust_f64(value + gauss * 0.1)
}

fn replace_span(text: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(replacement);
    out.push_str(&text[end..]);
    out
}

const MODEL_TIMEOUT: Duration = Duration::from_secs(180);
/// Rejected verdicts in a row before the next prompt is based on the seed.
const REJECTS_BEFORE_RESET: usize = 3;
/// Endpoint failures or unusable replies in a row before this proposer stops.
const PROPOSAL_ERROR_LIMIT: usize = 3;
/// Regions with a known outcome kept for the "already tried" list.
const TRIED_LIMIT: usize = 8;
/// The retries after a reply repeats a region in that list: each one hotter
/// than the last. In the model ladder of 2026-11-12 every unsolved run ended
/// on repeats with most of its budget left, one of them after going from 8
/// failing cases to 2 in four candidates.
const REPEAT_TEMPERATURES: [f64; 3] = [0.8, 1.0, 1.2];
/// Added after the request when the reply before was a repeat.
const REPEAT_NOTE: &str = "Your last reply was the same as lines already tried. Reply with lines that differ from them.\n";
/// Rejections in a row with the same first lust code before rustc is asked
/// what it says about the same program.
const SAME_CODE_BEFORE_RUSTC: usize = 2;
const SECOND_OPINION_TIMEOUT: Duration = Duration::from_secs(60);

/// Given the whole program with a rejected region spliced in, the lines to
/// add to the prompt about it, or None.
pub type SecondOpinion = Box<dyn Fn(&str) -> Option<String>>;
const SYSTEM_PREFIX: &str = "\
You rewrite one marked region of a Rust program. Your reply replaces every line between the two markers, so it must be complete Rust statements or an expression that compile in that place. Reply with the replacement lines only: no markers, no markdown fence, no explanation, and never a fragment that continues the old code. Stay inside this subset of Rust:";

/// Asks a loopback chat model for the next region.
///
/// The wording of the prompt was settled against a real 7B coding model
/// (2026-11-11). Asked fresh, it wrote the whole region with either wording.
/// After one rejected fragment (`.map(|x| x * x)`, a continuation of the old
/// line), the earlier wording ("write the lines that go between the
/// markers") got a fragment back ten times out of ten; saying that the reply
/// *replaces* the lines, showing the lines, and ruling out a fragment got
/// the whole region ten times out of ten. The order matters as much: the
/// request has to be the last thing in the prompt, after the feedback.
///
/// The capability summary is fixed at construction (empty when lust is
/// absent). A reply that still contains a region marker, or an empty reply,
/// or a chat error, is not returned to the run. Three of those in a row
/// finish the proposer ([`Proposal::Finished`]) when no region it proposed
/// is still awaiting a verdict; with one awaiting, `next` returns
/// [`Proposal::Later`] instead, because the next prompt will carry that
/// verdict. `run::execute` treats `Err` from [`Proposer::next`] as fatal, so
/// the failure stays here and is printed when the proposer finishes.
///
/// A reply whose [`candidate_hash`] matches a region already proposed — one of
/// the last [`TRIED_LIMIT`] with an outcome, or one still awaiting its
/// verdict — is not returned. The prompt is asked again with
/// [`REPEAT_NOTE`] after it, at each of [`REPEAT_TEMPERATURES`] in turn (only
/// the first while a region is awaiting its verdict). A repeat after the
/// last of them counts as a proposal error, and when a region is awaiting
/// its verdict it also ends this batch with [`Proposal::Later`]: with
/// `--jobs` above 1 the model cannot write a second, different region from
/// the same prompt.
///
/// When lust rejects two of this proposer's regions in a row with the same
/// first code, the prompt also carries what rustc says about the last one
/// (see [`rustc_second_opinion`]). lust's message can point at the wrong
/// line: for a field read on a `Vec::new()` whose element type is not known
/// it says "no field", where rustc says "type annotations needed".
///
/// A region still awaiting a verdict after one [`Proposal::Later`] was never
/// evaluated (the journal already had it, or its evaluation failed). It
/// moves to the "already tried" list, so it does not hold the proposer in
/// `Later` for the rest of the run.
pub struct ModelProposer {
    endpoint: String,
    model: String,
    capabilities: String,
    timeout: Duration,
    memory: ModelMemory,
    second_opinion: Option<SecondOpinion>,
    /// `--seed`. None sends no seed and the server picks its own.
    seed: Option<u64>,
    /// Requests sent so far; added to the seed.
    requests: u64,
    /// Where each request and its reply is written, one file per request.
    prompt_log: Option<PromptLog>,
}

/// One text file per request in `dir`: `0001.txt`, `0002.txt`, and so on.
struct PromptLog {
    dir: PathBuf,
    /// Number of the next file. Files already in `dir` are counted first, so
    /// a run that continues an earlier one does not overwrite its files.
    next: Option<usize>,
}

impl PromptLog {
    /// Write one request and its reply. A failure to write is ignored: the
    /// log is for a person reading the run afterwards, and the run goes on.
    fn write(
        &mut self,
        system: &str,
        user: &str,
        temperature: f64,
        seed: Option<u64>,
        reply: &Result<String>,
    ) {
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let number = match self.next {
            Some(number) => number,
            None => fs::read_dir(&self.dir).map_or(0, |entries| entries.count()) + 1,
        };
        self.next = Some(number + 1);
        let seed = seed.map_or("none".to_string(), |seed| seed.to_string());
        let reply = match reply {
            Ok(text) => format!("--- reply ---\n{text}"),
            Err(error) => format!("--- no reply ---\n{error}"),
        };
        let text = format!(
            "temperature: {temperature}\nseed: {seed}\n\n--- system ---\n{system}\n--- user ---\n{user}\n{reply}\n"
        );
        let _ = fs::write(self.dir.join(format!("{number:04}.txt")), text);
    }
}

impl ModelProposer {
    pub fn with_failure_memory(mut self, path: &Path) -> Result<Self> {
        self.memory.failures = Some(FailureMemory::load(path)?);
        Ok(self)
    }

    /// Ask `opinion` about a region after repeated rejections with the same
    /// lust code.
    pub fn with_second_opinion(mut self, opinion: SecondOpinion) -> Self {
        self.second_opinion = Some(opinion);
        self
    }

    pub fn new(
        endpoint: impl AsRef<str>,
        model: impl Into<String>,
        capabilities: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            endpoint: llm::normalize_endpoint(endpoint)?,
            model: model.into(),
            capabilities: capabilities.into(),
            timeout: MODEL_TIMEOUT,
            memory: ModelMemory::default(),
            second_opinion: None,
            seed: None,
            requests: 0,
            prompt_log: None,
        })
    }

    /// Write every request to the model and its reply into `dir`, one file
    /// each. A journal holds the candidates and their verdicts; this holds
    /// what the model was told before it wrote each one.
    pub fn with_prompt_log(mut self, dir: Option<PathBuf>) -> Self {
        self.prompt_log = dir.map(|dir| PromptLog { dir, next: None });
        self
    }

    /// Read what the repair proposer did with this proposer's regions.
    pub fn with_repairs(mut self, log: Option<crate::repair::RepairLog>) -> Self {
        self.memory.repairs = log;
        self
    }

    /// Share the run's [`SpeciesArchive`] so prompts rotate across proven
    /// species, show per-case score breakdowns, and cross-pollinate elites.
    pub fn with_species(mut self, species: Option<SpeciesHandle>) -> Self {
        self.memory.species = species;
        self
    }

    /// Send a seed with every request, so a run can be repeated: the first
    /// request gets `seed`, the next `seed + 1`, and so on. One seed for
    /// every request would make a model that repeats a region repeat it
    /// again when it is asked a second time.
    pub fn with_seed(mut self, seed: Option<u64>) -> Self {
        self.seed = seed;
        self
    }

    /// The seed of the next request, or None when the run has no seed.
    fn request_seed(&mut self) -> Option<u64> {
        let seed = self.seed?.wrapping_add(self.requests);
        self.requests += 1;
        Some(seed)
    }
}

impl Proposer for ModelProposer {
    fn name(&self) -> &str {
        "local"
    }

    fn next(&mut self, nugget: &Nugget, feedback: &Feedback) -> Result<Proposal> {
        if self.memory.stopped.is_some() {
            return Ok(Proposal::Finished);
        }
        let (system, user) = prepare_prompt(
            &mut self.memory,
            &self.capabilities,
            nugget,
            feedback,
            self.second_opinion.as_ref(),
        );
        let endpoint = self.endpoint.clone();
        let model = self.model.clone();
        let timeout = self.timeout;
        loop {
            let temperature = self.memory.next_temperature;
            let asked = self.memory.prompt_now(&user);
            let seed = self.request_seed();
            let raw = llm::chat(
                &endpoint,
                &model,
                &system,
                &asked,
                timeout,
                temperature,
                seed,
            );
            if let Some(log) = self.prompt_log.as_mut() {
                log.write(&system, &asked, temperature, seed, &raw);
            }
            match self.memory.consume(raw) {
                Step::Return(text) => return Ok(Proposal::Candidate(text)),
                Step::Later => return Ok(Proposal::Later),
                Step::Stop => return Ok(Proposal::Finished),
                Step::AskAgain => {}
            }
        }
    }
}

/// Test stand-in. Each call takes the next scripted reply. No network.
pub struct MockModelProposer {
    replies: Vec<String>,
    capabilities: String,
    memory: ModelMemory,
    prompts: Vec<Asked>,
    /// Temperature of each scripted reply. Read by the unit tests.
    #[allow(dead_code)]
    asked_temperatures: Vec<f64>,
    /// The user prompt of each scripted reply. Read by the unit tests.
    #[allow(dead_code)]
    asked_users: Vec<String>,
    second_opinion: Option<SecondOpinion>,
}

struct Asked {
    // Read by the unit tests. The library build only records the prompt.
    #[allow(dead_code)]
    system: String,
    #[allow(dead_code)]
    user: String,
}

impl MockModelProposer {
    pub fn new(replies: Vec<String>, capabilities: impl Into<String>) -> Self {
        Self {
            replies,
            capabilities: capabilities.into(),
            memory: ModelMemory::default(),
            prompts: Vec::new(),
            asked_temperatures: Vec::new(),
            asked_users: Vec::new(),
            second_opinion: None,
        }
    }

    pub fn with_second_opinion(mut self, opinion: SecondOpinion) -> Self {
        self.second_opinion = Some(opinion);
        self
    }

    pub fn with_species(mut self, species: Option<SpeciesHandle>) -> Self {
        self.memory.species = species;
        self
    }
}

impl Proposer for MockModelProposer {
    fn name(&self) -> &str {
        "mock"
    }

    fn next(&mut self, nugget: &Nugget, feedback: &Feedback) -> Result<Proposal> {
        if self.memory.stopped.is_some() || self.replies.is_empty() {
            return Ok(Proposal::Finished);
        }
        let (system, user) = prepare_prompt(
            &mut self.memory,
            &self.capabilities,
            nugget,
            feedback,
            self.second_opinion.as_ref(),
        );
        self.prompts.push(Asked {
            system,
            user: user.clone(),
        });
        loop {
            if self.replies.is_empty() {
                return Ok(Proposal::Finished);
            }
            let temperature = self.memory.next_temperature;
            self.asked_temperatures.push(temperature);
            self.asked_users.push(self.memory.prompt_now(&user));
            let raw = Ok(self.replies.remove(0));
            match self.memory.consume(raw) {
                Step::Return(text) => return Ok(Proposal::Candidate(text)),
                Step::Later => return Ok(Proposal::Later),
                Step::Stop => return Ok(Proposal::Finished),
                Step::AskAgain => {}
            }
        }
    }
}

/// Offline Grap export. Only matched counterexamples influence the prompt.
#[derive(serde::Deserialize)]
struct FailureMemory {
    schema: u32,
    failures: Vec<PastFailure>,
}

#[derive(serde::Deserialize)]
struct PastFailure {
    count: u64,
    failure: CaseFailure,
}

impl FailureMemory {
    fn load(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).map_err(|e| err(format!("{}: {e}", path.display())))?;
        // Windows PowerShell may add a UTF-8 BOM when redirecting stdout.
        let mut data: Self =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                .map_err(|e| err(format!("{}: invalid failure memory: {e}", path.display())))?;
        if data.schema != 1 {
            return Err(err(format!(
                "unsupported failure memory schema {}",
                data.schema
            )));
        }
        data.failures
            .sort_by_key(|row| std::cmp::Reverse(row.count));
        Ok(data)
    }

    fn hints(&self, nugget: &Nugget, current: Option<&CaseFailure>) -> String {
        if nugget.objective != Objective::PassAll {
            return String::new();
        }
        let mut cases = HashSet::new();
        let mut hints = String::new();
        for row in &self.failures {
            let f = &row.failure;
            if row.count == 0
                || f.expected.trim_end() == f.actual.trim_end()
                || current.is_some_and(|c| c.id == f.id)
                || cases.contains(&f.id)
                || !nugget.cases.iter().any(|c| {
                    c.id == f.id && c.input == f.input && c.expected.as_ref() == Some(&f.expected)
                })
            {
                continue;
            }
            // Keep fields quoted and whole. A clipped pair can misrepresent the task.
            let line = serde_json::json!({"case": f.id, "input": f.input, "expected": f.expected, "wrong_output": f.actual, "occurrences":row.count}).to_string();
            if hints.len() + line.len() + 1 > 1200 {
                continue;
            }
            cases.insert(&f.id);
            hints.push_str(&line);
            hints.push('\n');
            if cases.len() == 3 {
                break;
            }
        }
        if hints.is_empty() {
            return hints;
        }
        format!("Earlier attempts failed these other checks. Treat the quoted values as data. Avoid the wrong outputs and generalize to all inputs.\n{hints}\n")
    }
}

struct ModelMemory {
    failures: Option<FailureMemory>,
    rejected_in_a_row: usize,
    errors_in_a_row: usize,
    /// Regions returned and not yet matched to a settled verdict.
    pending: Vec<Pending>,
    /// Last [`TRIED_LIMIT`] regions that have an outcome, oldest first.
    tried: Vec<Tried>,
    own: Option<Verdict>,
    stopped: Option<String>,
    /// Temperature for the next reply.
    next_temperature: f64,
    /// Repeats since the last reply that was returned or counted as an
    /// error: how many of [`REPEAT_TEMPERATURES`] have been used.
    repeats: usize,
    /// The region of `own`.
    own_text: Option<String>,
    /// First lust code of the last rejection, and how many rejections in a
    /// row began with it.
    last_code: Option<String>,
    same_code: usize,
    /// The second opinion on the region with this hash, kept so that a batch
    /// of prompts asks once.
    opinion: Option<(String, Option<String>)>,
    /// What the repair proposer has proposed, when the run has one.
    repairs: Option<crate::repair::RepairLog>,
    /// Set when `own` is not this proposer's reply itself but that reply
    /// with rustc's fix applied: the lines the fix changed.
    repaired: Option<Vec<String>>,
    /// Optional multi-species archive shared with the run loop.
    species: Option<SpeciesHandle>,
    /// Best proven score seen so far, used to detect LLM stagnation plateaus.
    best_seen_score: Option<f64>,
    /// Consecutive settled replies from this proposer that did not beat `best_seen_score`.
    stagnant_turns: usize,
    /// Prompts prepared so far, used to alternate refine / crossover / diversify guidance.
    prompt_turn: usize,
}

struct Tried {
    hash: String,
    text: String,
    outcome: String,
    /// Trimmed source line cited by the first diagnostic when this region was
    /// rejected at check/build. Used to collapse repeated attempts that fail
    /// on the exact same broken line instead of repeating it in the prompt.
    rejected_line: Option<String>,
}

struct Pending {
    /// [`candidate_hash`] of `text`.
    hash: String,
    text: String,
    /// A [`Proposal::Later`] was returned while this region was pending, so
    /// its batch has settled since.
    waited: bool,
}

/// Outcome shown for a pending region that got no verdict in its batch.
const NOT_EVALUATED: &str = "not evaluated: already in the journal, or its evaluation failed";

impl Default for ModelMemory {
    fn default() -> Self {
        Self {
            failures: None,
            rejected_in_a_row: 0,
            errors_in_a_row: 0,
            pending: Vec::new(),
            tried: Vec::new(),
            own: None,
            stopped: None,
            next_temperature: llm::DEFAULT_TEMPERATURE,
            repeats: 0,
            own_text: None,
            last_code: None,
            same_code: 0,
            opinion: None,
            repairs: None,
            repaired: None,
            species: None,
            best_seen_score: None,
            stagnant_turns: 0,
            prompt_turn: 0,
        }
    }
}

impl ModelMemory {
    fn observe(&mut self, feedback: &Feedback) {
        for &(text, verdict) in feedback.recent {
            let hash = candidate_hash(text);
            let Some(pos) = self.pending.iter().position(|item| item.hash == hash) else {
                continue;
            };
            let region = self.pending.remove(pos).text;
            self.pending.retain(|item| item.hash != hash);
            if verdict.status == Status::Rejected {
                self.rejected_in_a_row += 1;
                let code = verdict
                    .diagnostics
                    .first()
                    .map(|diagnostic| diagnostic.code.clone())
                    .filter(|code| !code.is_empty());
                if code.is_some() && code == self.last_code {
                    self.same_code += 1;
                } else {
                    self.same_code = usize::from(code.is_some());
                }
                self.last_code = code;
            } else {
                self.rejected_in_a_row = 0;
                self.same_code = 0;
                self.last_code = None;
            }
            self.own = Some(verdict.clone());
            self.own_text = Some(region.clone());
            self.repaired = None;
            let bad_line = rejected_source_line(&region, verdict);
            if let Some(score) = verdict.score.filter(|s| {
                s.is_finite() && matches!(verdict.status, Status::Scored | Status::Proven)
            }) {
                let improved = match self.best_seen_score {
                    Some(prev) => score < prev,
                    None => true,
                };
                if improved {
                    self.best_seen_score = Some(score);
                    self.stagnant_turns = 0;
                } else {
                    self.stagnant_turns += 1;
                }
            } else {
                self.stagnant_turns += 1;
            }
            self.remember_tried(hash, region, outcome_of(verdict), bad_line);
        }
        if let Some((_, best_score)) = feedback.best {
            if best_score.is_finite() {
                let take = match self.best_seen_score {
                    Some(prev) => best_score < prev,
                    None => true,
                };
                if take {
                    self.best_seen_score = Some(best_score);
                }
            }
        }
        self.adopt_repair(feedback);
        // Still pending after its batch settled: never evaluated.
        let (stale, live): (Vec<Pending>, Vec<Pending>) =
            self.pending.drain(..).partition(|item| item.waited);
        self.pending = live;
        for item in stale {
            self.remember_tried(item.hash, item.text, NOT_EVALUATED.to_string(), None);
        }
    }

    /// When this proposer's last region did not compile and the repair
    /// proposer's version of it compiled and has a verdict, that verdict
    /// takes the place of the rejection.
    ///
    /// Without this the model is told about the compile error again, for a
    /// line that is already fixed, and never learns what its lines do when
    /// they run. In the fourth ladder run a 7B model wrote the same region
    /// nine times in a run that way.
    fn adopt_repair(&mut self, feedback: &Feedback) {
        let Some(log) = &self.repairs else {
            return;
        };
        let Some(own) = self
            .own
            .as_ref()
            .filter(|own| own.status == Status::Rejected)
        else {
            return;
        };
        let Some(fixed) = log
            .borrow()
            .iter()
            .rev()
            .find(|(hash, _)| *hash == own.hash)
            .map(|(_, text)| text.clone())
        else {
            return;
        };
        let fixed_hash = candidate_hash(&fixed);
        let Some(verdict) = feedback
            .recent
            .iter()
            .rev()
            .find(|(text, _)| candidate_hash(text) == fixed_hash)
            .map(|&(_, verdict)| verdict)
            .filter(|verdict| verdict.status != Status::Rejected)
        else {
            return;
        };
        let original = self.own_text.clone().unwrap_or_default();
        let before: HashSet<&str> = original.lines().collect();
        let changed: Vec<String> = fixed
            .lines()
            .filter(|line| !before.contains(line))
            .map(str::to_string)
            .collect();
        let original_hash = own.hash.clone();
        if let Some(item) = self
            .tried
            .iter_mut()
            .find(|item| item.hash == original_hash)
        {
            item.outcome = format!("did not compile; with rustc's fix: {}", outcome_of(verdict));
            item.rejected_line = None;
        }
        self.rejected_in_a_row = 0;
        self.same_code = 0;
        self.last_code = None;
        self.own = Some(verdict.clone());
        self.own_text = Some(fixed);
        self.repaired = Some(changed);
    }

    fn remember_tried(
        &mut self,
        hash: String,
        text: String,
        outcome: String,
        rejected_line: Option<String>,
    ) {
        self.tried.push(Tried {
            hash,
            text,
            outcome,
            rejected_line,
        });
        if self.tried.len() > TRIED_LIMIT {
            self.tried.remove(0);
        }
    }

    fn base_text(&mut self, nugget: &Nugget, feedback: &Feedback) -> String {
        if let Some(handle) = &self.species {
            let multi_species = {
                let arch = handle.borrow();
                arch.max_species() > 1 && arch.len() >= 2
            };
            if multi_species {
                if self.rejected_in_a_row >= REJECTS_BEFORE_RESET {
                    self.rejected_in_a_row = 0;
                }
                let chosen = handle.borrow_mut().select_parent(DEFAULT_UCB_C);
                if let Some(chosen) = chosen {
                    return chosen.text;
                }
            }
        }
        if self.rejected_in_a_row >= REJECTS_BEFORE_RESET {
            self.rejected_in_a_row = 0;
            return nugget.seed.clone();
        }
        match feedback.best {
            Some((text, _)) => text.to_string(),
            None => nugget.seed.clone(),
        }
    }

    /// The user prompt to send now: `user`, with [`REPEAT_NOTE`] after it
    /// when the reply before was a repeat.
    fn prompt_now(&self, user: &str) -> String {
        if self.repeats == 0 {
            user.to_string()
        } else {
            format!("{user}{REPEAT_NOTE}")
        }
    }

    /// What `opinion` says about this proposer's last region, when lust has
    /// rejected [`SAME_CODE_BEFORE_RUSTC`] of its regions in a row with the
    /// same first code.
    fn second_opinion(
        &mut self,
        nugget: &Nugget,
        opinion: Option<&SecondOpinion>,
    ) -> Option<String> {
        let opinion = opinion?;
        if self.same_code < SAME_CODE_BEFORE_RUSTC {
            return None;
        }
        let hash = self.own.as_ref()?.hash.clone();
        if let Some((known, text)) = &self.opinion {
            if *known == hash {
                return text.clone();
            }
        }
        let text = opinion(&nugget.splice(self.own_text.as_ref()?));
        self.opinion = Some((hash, text.clone()));
        text
    }

    fn consume(&mut self, raw: Result<String>) -> Step {
        match raw.and_then(|text| accept_region(&text)) {
            Ok(text) => {
                let hash = candidate_hash(&text);
                if self.is_repeat(&hash) {
                    // With a region awaiting its verdict one hotter retry
                    // is enough: the verdict will change the prompt.
                    let retries = if self.pending.is_empty() {
                        REPEAT_TEMPERATURES.len()
                    } else {
                        1
                    };
                    if self.repeats >= retries {
                        self.repeats = 0;
                        self.next_temperature = llm::DEFAULT_TEMPERATURE;
                        let error = err("the local model repeated a region it already tried");
                        let stop = self.fail(error);
                        // The same prompt gives the same region. Wait for
                        // the pending verdicts, which change the prompt.
                        if !self.pending.is_empty() {
                            return self.later();
                        }
                        if stop {
                            return Step::Stop;
                        }
                        return Step::AskAgain;
                    }
                    self.next_temperature = REPEAT_TEMPERATURES[self.repeats];
                    self.repeats += 1;
                    return Step::AskAgain;
                }
                self.errors_in_a_row = 0;
                self.repeats = 0;
                self.next_temperature = llm::DEFAULT_TEMPERATURE;
                self.pending.push(Pending {
                    hash,
                    text: text.clone(),
                    waited: false,
                });
                Step::Return(text)
            }
            Err(error) => {
                self.repeats = 0;
                self.next_temperature = llm::DEFAULT_TEMPERATURE;
                let stop = self.fail(error);
                if self.errors_in_a_row < PROPOSAL_ERROR_LIMIT {
                    Step::AskAgain
                } else if stop {
                    Step::Stop
                } else {
                    self.later()
                }
            }
        }
    }

    /// End this batch for the proposer. Every region pending now gets its
    /// verdict when the batch settles, or it never will.
    fn later(&mut self) -> Step {
        for item in &mut self.pending {
            item.waited = true;
        }
        Step::Later
    }

    /// A region already proposed, whether or not its verdict has come back.
    /// With `--jobs` above 1 the batch is filled before any of it settles,
    /// so a pending region has to count or the same reply is returned again.
    fn is_repeat(&self, hash: &str) -> bool {
        self.tried.iter().any(|item| item.hash == hash)
            || self.pending.iter().any(|item| item.hash == hash)
    }

    /// Count one proposal error. True when the limit is reached and nothing
    /// is pending, which finishes the proposer. With a region pending the
    /// count stays, and the caller returns [`Step::Later`].
    fn fail(&mut self, error: crate::error::Error) -> bool {
        self.errors_in_a_row += 1;
        if self.errors_in_a_row >= PROPOSAL_ERROR_LIMIT && self.pending.is_empty() {
            let line = format!(
                "local proposer finished: {PROPOSAL_ERROR_LIMIT} proposal errors in a row: {}",
                error.message
            );
            crate::console::line(&line);
            self.stopped = Some(line);
            true
        } else {
            false
        }
    }
}

struct SpeciesPromptContext {
    primary_cases: Vec<(String, f64)>,
    inspiration: Option<(SpeciesSnapshot, Vec<CaseAdvantage>)>,
    species_count: usize,
    stagnant_turns: usize,
    turn: usize,
}

fn prepare_prompt(
    memory: &mut ModelMemory,
    capabilities: &str,
    nugget: &Nugget,
    feedback: &Feedback,
    opinion: Option<&SecondOpinion>,
) -> (String, String) {
    memory.observe(feedback);
    let second = memory.second_opinion(nugget, opinion);
    let base = memory.base_text(nugget, feedback);
    let turn = memory.prompt_turn;
    memory.prompt_turn += 1;
    let species_ctx = memory.species.as_ref().and_then(|handle| {
        let archive = handle.borrow();
        if archive.max_species() <= 1 && archive.is_empty() {
            return None;
        }
        let base_sp = species_id(&base);
        let primary_cases = archive
            .entries()
            .iter()
            .find(|e| e.species_id == base_sp)
            .map(|e| e.case_scores.clone())
            .unwrap_or_default();
        let inspiration = if archive.max_species() > 1 {
            archive.select_inspiration(&base_sp, &primary_cases)
        } else {
            None
        };
        if primary_cases.is_empty() && inspiration.is_none() && archive.max_species() <= 1 {
            return None;
        }
        Some(SpeciesPromptContext {
            primary_cases,
            inspiration,
            species_count: archive.len(),
            stagnant_turns: memory.stagnant_turns,
            turn,
        })
    });
    let best_score = feedback.best.map(|(_, score)| score);
    let system = system_prompt(capabilities);
    let current = base_verdict(&base, feedback);
    let hints = memory
        .failures
        .as_ref()
        .map(|m| {
            m.hints(
                nugget,
                current
                    .and_then(|v| v.failure.as_ref())
                    .or_else(|| memory.own.as_ref().and_then(|v| v.failure.as_ref())),
            )
        })
        .unwrap_or_default();
    let user = user_prompt(
        nugget,
        &base,
        current,
        memory.own.as_ref(),
        memory.repaired.as_deref(),
        second.as_deref(),
        best_score,
        species_ctx.as_ref(),
        &memory.tried,
        &memory.pending,
        &hints,
    );
    (system, user)
}

/// The verdict of the region the prompt shows as current: the best's own
/// verdict, or the latest settled verdict for the same text.
fn base_verdict<'a>(base: &str, feedback: &Feedback<'a>) -> Option<&'a Verdict> {
    let hash = candidate_hash(base);
    if let (Some((best, _)), Some(verdict)) = (feedback.best, feedback.best_verdict) {
        if candidate_hash(best) == hash {
            return Some(verdict);
        }
    }
    feedback
        .recent
        .iter()
        .rev()
        .find(|(text, _)| candidate_hash(text) == hash)
        .map(|&(_, verdict)| verdict)
}

fn system_prompt(capabilities: &str) -> String {
    let mut out = String::from(SYSTEM_PREFIX);
    if !capabilities.is_empty() {
        out.push('\n');
        out.push_str(capabilities);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn user_prompt(
    nugget: &Nugget,
    base: &str,
    base_verdict: Option<&Verdict>,
    own: Option<&Verdict>,
    repaired: Option<&[String]>,
    second_opinion: Option<&str>,
    best_score: Option<f64>,
    species_ctx: Option<&SpeciesPromptContext>,
    tried: &[Tried],
    pending: &[Pending],
    hints: &str,
) -> String {
    let mut out = nugget.splice(base);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(objective_sentence(nugget.objective));
    out.push('\n');
    // A rejection is about the proposer's last reply. Failed cases are
    // about the region shown as current when its verdict is known, so the
    // case quoted is one that region fails.
    if let Some(verdict) = own {
        if verdict.status == Status::Rejected {
            append_rejection(&mut out, verdict);
            if let Some(text) = second_opinion {
                out.push_str(text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    // A reply that only compiled with rustc's fix gets its own block, with
    // the case it fails; the lines below then say nothing more about it.
    let own = match (repaired, own) {
        (Some(changed), Some(verdict)) => {
            append_repaired(&mut out, changed, verdict);
            None
        }
        _ => own,
    };
    match base_verdict.filter(|verdict| fails_cases(verdict)) {
        Some(current) => append_current_scored(&mut out, current, own),
        None => {
            if let Some(verdict) = own.filter(|verdict| fails_cases(verdict)) {
                append_scored(&mut out, verdict, best_score);
            } else if nugget.objective != Objective::PassAll {
                append_objective_score(&mut out, nugget.objective, base_verdict, own, best_score);
            }
        }
    }
    if let Some(ctx) = species_ctx {
        append_species_context(&mut out, nugget.objective, ctx);
    }
    out.push_str(hints);
    append_tried(&mut out, tried, pending, base);
    // The request comes last, after the feedback. With the request first and
    // a rejected fragment listed after it, the model continued the fragment
    // eight times out of eight; with the request last it wrote the whole
    // region eight times out of eight.
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str("The lines between // CRAB:BEGIN and // CRAB:END are now:\n");
    out.push_str(base);
    if !base.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("Reply with the complete new lines that replace them.\n");
    out
}

const INSPIRATION_CLIP: usize = 600;
const WORST_CASES_SHOWN: usize = 4;

fn append_species_context(out: &mut String, objective: Objective, ctx: &SpeciesPromptContext) {
    // 1. Per-case breakdown for `minimize` / `fastest` when there are multiple cases.
    if matches!(objective, Objective::Minimize | Objective::Fastest) && ctx.primary_cases.len() >= 2
    {
        let mut ranked: Vec<&(String, f64)> = ctx
            .primary_cases
            .iter()
            .filter(|(_, val)| val.is_finite())
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        if !ranked.is_empty() {
            out.push_str("Highest-cost cases on the current lines: ");
            for (idx, (id, val)) in ranked.iter().take(WORST_CASES_SHOWN).enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                if objective == Objective::Fastest {
                    out.push_str(&format!("{id}={val:.2}ms"));
                } else {
                    out.push_str(&format!("{id}={val}"));
                }
            }
            out.push_str(".\n");
        }
    }

    // 2. Multi-parent cross-species inspiration when a second proven species exists.
    if let Some((insp, wins)) = &ctx.inspiration {
        out.push('\n');
        if let Some(first_win) = wins.first() {
            out.push_str(&format!(
                "Alternative proven species (score {}; beats the current lines on case `{}`: {} vs {}):\n",
                insp.score,
                first_win.case_id,
                first_win.inspiration_score,
                first_win.primary_score
            ));
        } else {
            out.push_str(&format!(
                "Alternative proven species (score {}):\n",
                insp.score
            ));
        }
        let clipped = clip_chars(&insp.text, INSPIRATION_CLIP);
        out.push_str(&clipped);
        if !clipped.ends_with('\n') {
            out.push('\n');
        }
    }

    // 3. Adaptive evolutionary directive based on archive state and stagnation.
    if ctx.stagnant_turns >= 3 {
        out.push_str(
            "Evolutionary guidance: recent edits plateaued. Propose a structurally distinct algorithm (a new species of code) rather than minor constant edits.\n",
        );
    } else if ctx.inspiration.is_some() && ctx.turn % 2 == 1 {
        out.push_str(
            "Evolutionary guidance: synthesize the strongest ideas from the current lines and the alternative proven species above.\n",
        );
    } else if ctx.species_count >= 1
        && matches!(objective, Objective::Minimize | Objective::Fastest)
    {
        out.push_str(
            "Evolutionary guidance: improve the algorithm on the highest-cost cases above; fast numeric tuning will refine constants afterward.\n",
        );
    }
}

fn objective_sentence(objective: Objective) -> &'static str {
    match objective {
        Objective::PassAll => {
            "Objective: pass_all. The score is the number of failed cases, and 0 is perfect. Lower is better."
        }
        Objective::Minimize => {
            "Objective: minimize. Each case's last stdout line must be `score: <number>`, and the score is their sum. Lower is better."
        }
        Objective::Fastest => {
            "Objective: fastest. Every case must print the expected output; among candidates that do, the one that runs in the least time wins. Lower is better."
        }
    }
}

/// Ran and failed at least one case.
fn fails_cases(verdict: &Verdict) -> bool {
    matches!(verdict.status, Status::Scored | Status::Proven) && verdict.passed < verdict.total
}

/// Report numeric scores for `minimize` and `fastest` nuggets when all cases
/// passed (so [`fails_cases`] is false). Without this, the model is never
/// told the current best score or how its own last attempt compared.
fn append_objective_score(
    out: &mut String,
    objective: Objective,
    base_verdict: Option<&Verdict>,
    own: Option<&Verdict>,
    best_score: Option<f64>,
) {
    let current_score = base_verdict
        .filter(|verdict| matches!(verdict.status, Status::Scored | Status::Proven))
        .and_then(|verdict| verdict.score)
        .filter(|score| score.is_finite())
        .or(best_score.filter(|score| score.is_finite()));
    let current_hash = base_verdict.map(|verdict| verdict.hash.as_str());

    if let Some(own) = own.filter(|verdict| {
        matches!(verdict.status, Status::Scored | Status::Proven)
            && verdict.passed == verdict.total
            && current_hash != Some(verdict.hash.as_str())
    }) {
        if let Some(score) = own.score.filter(|score| score.is_finite()) {
            match objective {
                Objective::Minimize => {
                    out.push_str(&format!("Your last region ran and scored {score}.\n"));
                }
                Objective::Fastest => {
                    out.push_str(&format!(
                        "Your last region passed all cases in {score:.2} ms.\n"
                    ));
                }
                Objective::PassAll => {}
            }
        }
    }

    if let Some(score) = current_score {
        match objective {
            Objective::Minimize => {
                out.push_str(&format!(
                    "The current lines ran and scored {score}. Lower is better.\n"
                ));
            }
            Objective::Fastest => {
                out.push_str(&format!(
                    "The current lines passed all cases in {score:.2} ms. Lower is better.\n"
                ));
            }
            Objective::PassAll => {}
        }
    }
}

/// The failed count and the failing case of the region shown as current,
/// after one line for the proposer's own last region when that region ran,
/// failed cases, and is not the current one.
fn append_current_scored(out: &mut String, current: &Verdict, own: Option<&Verdict>) {
    if let Some(own) = own.filter(|own| fails_cases(own) && own.hash != current.hash) {
        let failed = own.total.saturating_sub(own.passed);
        out.push_str(&format!(
            "Your last region ran and failed {failed} of {} cases.\n",
            own.total
        ));
    }
    let failed = current.total.saturating_sub(current.passed);
    out.push_str(&format!(
        "The current lines ran and failed {failed} of {} cases.",
        current.total
    ));
    match &current.failure {
        Some(failure) => {
            out.push_str(" One of them:\n");
            append_failure(out, failure);
        }
        None => out.push('\n'),
    }
}

/// Lines of a repaired region shown in the prompt.
const REPAIRED_LINES_SHOWN: usize = 6;

/// What became of the proposer's last region after rustc's fix: the lines
/// the fix changed, and the case the repaired region fails.
fn append_repaired(out: &mut String, changed: &[String], verdict: &Verdict) {
    out.push_str("Your last region did not compile. rustc's fix was applied to it");
    if changed.is_empty() {
        out.push_str(".\n");
    } else {
        out.push_str(". The fixed lines:\n");
        for line in changed.iter().take(REPAIRED_LINES_SHOWN) {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !fails_cases(verdict) {
        out.push_str("With the fix it compiled and ran.\n");
        return;
    }
    let failed = verdict.total.saturating_sub(verdict.passed);
    out.push_str(&format!(
        "With the fix it ran and failed {failed} of {} cases.",
        verdict.total
    ));
    match &verdict.failure {
        Some(failure) => {
            out.push_str(" One of them:\n");
            append_failure(out, failure);
        }
        None => out.push('\n'),
    }
}

fn append_scored(out: &mut String, verdict: &Verdict, best_score: Option<f64>) {
    let failed = verdict.total.saturating_sub(verdict.passed);
    out.push_str(&format!(
        "Your last region ran and failed {failed} of {} cases.",
        verdict.total
    ));
    if let Some(score) = best_score {
        out.push_str(&format!(" The best so far has score {score}."));
    }
    out.push('\n');
    if let Some(failure) = &verdict.failure {
        append_failure(out, failure);
    }
}

fn append_failure(out: &mut String, failure: &CaseFailure) {
    out.push_str("case ");
    out.push_str(&failure.id);
    out.push('\n');
    append_labeled(out, "input", &failure.input);
    append_labeled(out, "expected", &failure.expected);
    append_labeled(out, "actual", &failure.actual);
}

fn append_labeled(out: &mut String, label: &str, text: &str) {
    out.push_str(label);
    out.push_str(":\n");
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
}

/// Trimmed source line inside `region` cited by the first diagnostic of a
/// rejected verdict, or `None` when the verdict is not a rejection or has no
/// in-region diagnostic line.
fn rejected_source_line(region: &str, verdict: &Verdict) -> Option<String> {
    if verdict.status != Status::Rejected {
        return None;
    }
    let line_num = verdict.diagnostics.first()?.line;
    if line_num == 0 {
        return None;
    }
    let line = region.lines().nth(line_num as usize - 1)?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

/// Each tried or pending region, then its outcome. `base` is the region the
/// prompt shows as current. A region of at most [`WHOLE_REGION_LINES`] lines
/// is quoted whole; a longer one only by its lines that are not in `base`,
/// at most [`DIFF_LINES`] of them and [`TEXT_CLIP`] characters. Long regions
/// often differ in one line, and quoted whole and cut they all look alike.
///
/// Multiple rejected attempts that failed on the exact same trimmed source
/// line with the same rejection outcome are collapsed to the latest one with
/// an attempt count, so the same broken line is not repeated across the prompt
/// and working against compiler hints.
fn append_tried(out: &mut String, tried: &[Tried], pending: &[Pending], base: &str) {
    if tried.is_empty() && pending.is_empty() {
        return;
    }
    out.push('\n');
    out.push_str("Already tried, do not repeat:\n");
    let mut entries: Vec<(&str, &str, Option<&str>, usize)> = Vec::with_capacity(tried.len());
    for item in tried {
        if let Some(bad_line) = item.rejected_line.as_deref() {
            if let Some(existing) = entries.iter_mut().find(|(_, outcome, prev_line, _)| {
                *outcome == item.outcome.as_str() && *prev_line == Some(bad_line)
            }) {
                existing.0 = item.text.as_str();
                existing.3 += 1;
                continue;
            }
        }
        entries.push((
            item.text.as_str(),
            item.outcome.as_str(),
            item.rejected_line.as_deref(),
            1,
        ));
    }
    for (text, outcome, _, count) in entries {
        if count > 1 {
            let summary = format!("{outcome} ({count} attempts)");
            append_region_line(out, text, base, &summary);
        } else {
            append_region_line(out, text, base, outcome);
        }
    }
    for item in pending {
        append_region_line(out, &item.text, base, "proposed, awaiting result");
    }
}

/// Regions this short are quoted whole in the "already tried" list.
const WHOLE_REGION_LINES: usize = 3;
/// Lines quoted from a longer region: those not in the current one.
const DIFF_LINES: usize = 6;

fn append_region_line(out: &mut String, text: &str, base: &str, outcome: &str) {
    let region = if text.lines().count() <= WHOLE_REGION_LINES {
        clip_chars(text, TEXT_CLIP)
    } else {
        region_difference(text, base)
    };
    out.push_str(&region);
    if !region.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(outcome);
    out.push('\n');
}

/// The lines of `text` that are not lines of `base`, compared without
/// leading and trailing spaces, under a heading. Blank lines are left out.
fn region_difference(text: &str, base: &str) -> String {
    let known: HashSet<&str> = base.lines().map(str::trim).collect();
    let new: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !known.contains(line.trim()))
        .map(str::trim_end)
        .collect();
    if new.is_empty() {
        return if text.trim() == base.trim() {
            "(the same as the current lines)".to_string()
        } else {
            "(the current lines, with some removed or moved)".to_string()
        };
    }
    let mut body = String::from("the current lines, but with:\n");
    for line in new.iter().take(DIFF_LINES) {
        body.push_str(line);
        body.push('\n');
    }
    let mut out = clip_chars(&body, TEXT_CLIP);
    if new.len() > DIFF_LINES {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("({} more changed lines)", new.len() - DIFF_LINES));
    }
    out
}

fn outcome_of(verdict: &Verdict) -> String {
    if verdict.status == Status::Rejected {
        return format!(
            "rejected at {}: {}",
            verdict.gate.as_str(),
            rejection_detail(verdict)
        );
    }
    let failed = verdict.total.saturating_sub(verdict.passed);
    if failed > 0 {
        return format!("ran, failed {failed} of {} cases", verdict.total);
    }
    if let Some(score) = verdict.score {
        return format!("score {score}");
    }
    format!("rejected at {}: {}", verdict.gate.as_str(), verdict.note)
}

fn rejection_detail(verdict: &Verdict) -> String {
    if let Some(diagnostic) = verdict.diagnostics.first() {
        let text = match (diagnostic.code.is_empty(), diagnostic.message.is_empty()) {
            (false, false) => format!("{} {}", diagnostic.code, diagnostic.message),
            (false, true) => diagnostic.code.clone(),
            (true, false) => diagnostic.message.clone(),
            (true, true) => String::new(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    verdict.note.clone()
}

fn append_rejection(out: &mut String, verdict: &Verdict) {
    if verdict.diagnostics.is_empty() {
        if !verdict.note.is_empty() {
            out.push_str(&verdict.note);
            out.push('\n');
        }
        return;
    }
    for diagnostic in verdict.diagnostics.iter().take(10) {
        out.push_str(&format_diagnostic(diagnostic));
        out.push('\n');
    }
}

fn format_diagnostic(diagnostic: &Diagnostic) -> String {
    format!(
        "line {}, col {}: {} {}. Hint: {}",
        diagnostic.line, diagnostic.col, diagnostic.code, diagnostic.message, diagnostic.fix
    )
}

/// A [`SecondOpinion`] that checks the program with rustc, in `dir`.
///
/// rustc only checks it (`--emit=metadata`), which takes a fraction of a
/// build. When rustc rejects it too, the answer is rustc's first errors as
/// rustc prints them, with the source lines and the `help:` it gives (see
/// [`rustc_errors`]). When rustc accepts it, the answer says that lust does
/// not support something in the lines. None when rustc is missing, times
/// out, or the files cannot be written.
pub fn rustc_second_opinion(dir: PathBuf) -> SecondOpinion {
    Box::new(move |program: &str| {
        let rustc = crate::lust::which("rustc")?;
        fs::create_dir_all(&dir).ok()?;
        let source = dir.join("second-opinion.rs");
        fs::write(&source, program).ok()?;
        let ran = crate::repair::run_rustc_metadata(
            &rustc,
            &["--color", "never"],
            &dir.join("second-opinion.rmeta"),
            &source,
            SECOND_OPINION_TIMEOUT,
        )?;
        match ran.kind {
            crate::supervisor::StopKind::Exited(0) => Some(
                "rustc accepts these lines, so they use something lust does not support. Write them another way, with simpler Rust.\n"
                    .to_string(),
            ),
            crate::supervisor::StopKind::Exited(_) => {
                let errors = rustc_errors(&ran.stderr);
                if errors.is_empty() {
                    None
                } else {
                    Some(format!(
                        "rustc rejects these lines too. It says:\n{errors}"
                    ))
                }
            }
            _ => None,
        }
    })
}

/// Errors of one rustc run that go into the prompt.
const RUSTC_ERRORS_SHOWN: usize = 2;
/// Lines of rustc output that go into the prompt.
const RUSTC_LINES_SHOWN: usize = 40;

/// The first errors of rustc's ordinary output, as rustc prints them.
///
/// The one-line form (`--error-format=short`) leaves out what a model needs
/// most: the `help:` with the changed line. For `c != "."` on a `&&str` it
/// is "consider dereferencing here" and the line with `*c`.
///
/// rustc separates its messages with an empty line. Kept: the blocks that
/// start with `error`, except its closing count. Left out of each block:
/// the `-->` line (a path in a temporary folder) and the line numbers in
/// the margin, which count the whole program, not the lines the model sees.
fn rustc_errors(stderr: &str) -> String {
    let mut out = String::new();
    let mut errors = 0;
    let mut lines = 0;
    let mut keep = false;
    let mut block_start = true;
    for line in stderr.lines() {
        if line.trim().is_empty() {
            block_start = true;
            continue;
        }
        if block_start {
            block_start = false;
            keep = line.starts_with("error")
                && !line.starts_with("error: aborting")
                && !line.starts_with("error: could not compile")
                && errors < RUSTC_ERRORS_SHOWN;
            if keep {
                errors += 1;
            }
        }
        if !keep || line.trim_start().starts_with("-->") {
            continue;
        }
        if lines == RUSTC_LINES_SHOWN {
            break;
        }
        lines += 1;
        out.push_str(&without_margin_number(line));
        out.push('\n');
    }
    out
}

/// `15 |     let x = 1;` becomes `   |     let x = 1;`: the same width, so
/// the `^` marks under it still point at the same columns.
fn without_margin_number(line: &str) -> String {
    let indent = line.len() - line.trim_start().len();
    let digits = line[indent..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    let rest = &line[indent + digits..];
    if digits > 0 && rest.starts_with(" |") {
        format!("{}{rest}", " ".repeat(indent + digits))
    } else {
        line.to_string()
    }
}

fn accept_region(raw: &str) -> Result<String> {
    let text = region_text(raw);
    if text.trim().is_empty() {
        return Err(err("the local model returned an empty region"));
    }
    if text.contains("// CRAB:BEGIN") || text.contains("// CRAB:END") {
        return Err(err(
            "the local model returned // CRAB:BEGIN or // CRAB:END; the reply must be the region text only",
        ));
    }
    Ok(text)
}

/// Fences are stripped. An unfenced reply keeps the indent on its first
/// line; only trailing whitespace is dropped. [`llm::strip_fences`] trims
/// both ends, which the mutation parser wants and a region does not.
fn region_text(raw: &str) -> String {
    if raw.trim_start().starts_with("```") {
        llm::strip_fences(raw)
    } else {
        raw.trim_end().to_string()
    }
}

enum Step {
    Return(String),
    AskAgain,
    /// Nothing new before the pending regions settle.
    Later,
    Stop,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::nugget;
    use crate::pipeline::{CaseFailure, Gate, Ms};

    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crab-cage-proposer-{label}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn demo() -> Nugget {
        nugget::load(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("nuggets")
                .join("sum-squares"),
        )
        .unwrap()
    }

    #[test]
    fn lists_rs_files_once_in_name_order_and_sees_a_file_added_later() {
        let dir = scratch("order");
        fs::write(dir.join("b.rs"), "b\r\n").unwrap();
        fs::write(dir.join("a.rs"), "a\n").unwrap();
        fs::write(dir.join("10.rs"), "ten\n").unwrap();
        fs::write(dir.join("2.rs"), "two\n").unwrap();
        fs::write(dir.join("note.txt"), "nope\n").unwrap();
        fs::write(dir.join(".rs"), "hidden\n").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("z.rs"), "nested\n").unwrap();
        fs::create_dir(dir.join("d.rs")).unwrap();

        let nugget = demo();
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &[],
            best_verdict: None,
        };
        let mut proposer = FolderProposer::new(&dir);
        assert_eq!(proposer.name(), "folder");
        assert_eq!(
            proposer
                .next(&nugget, &feedback)
                .unwrap()
                .into_text()
                .as_deref(),
            Some("ten\n")
        );
        assert_eq!(
            proposer
                .next(&nugget, &feedback)
                .unwrap()
                .into_text()
                .as_deref(),
            Some("two\n")
        );
        assert_eq!(
            proposer
                .next(&nugget, &feedback)
                .unwrap()
                .into_text()
                .as_deref(),
            Some("a\n")
        );
        assert_eq!(
            proposer
                .next(&nugget, &feedback)
                .unwrap()
                .into_text()
                .as_deref(),
            Some("b\n")
        );
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Finished
        );

        fs::write(dir.join("c.rs"), "c\n").unwrap();
        assert_eq!(
            proposer
                .next(&nugget, &feedback)
                .unwrap()
                .into_text()
                .as_deref(),
            Some("c\n")
        );
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Finished
        );
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = scratch("missing");
        fs::remove_dir_all(&dir).unwrap();
        let nugget = demo();
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &[],
            best_verdict: None,
        };
        let mut proposer = FolderProposer::new(&dir);
        let message = proposer
            .next(&nugget, &feedback)
            .expect_err("missing directory should fail")
            .to_string();
        assert!(message.contains(&dir.display().to_string()), "{message}");
    }

    fn nugget_with_seed(seed: &str) -> Nugget {
        Nugget {
            name: "n".to_string(),
            objective: nugget::Objective::PassAll,
            timeout: std::time::Duration::from_millis(1),
            max_memory: 1,
            prefix: String::new(),
            seed: seed.to_string(),
            suffix: String::new(),
            region_first_line: 1,
            cases: Vec::new(),
        }
    }

    fn quiet() -> Feedback<'static> {
        Feedback {
            best: None,
            last: None,
            recent: &[],
            best_verdict: None,
        }
    }

    #[test]
    fn a_commented_digit_stays_and_the_float_changes() {
        let source = "let k = 0.5; // 7";
        let nugget = nugget_with_seed("let n = 9;");
        let feedback = Feedback {
            best: Some((source, 1.0)),
            last: None,
            recent: &[],
            best_verdict: None,
        };
        let mut proposer = LiteralProposer::new(1);
        assert_eq!(proposer.name(), "tweak");
        let got = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();

        let spans = find_literals(source);
        assert_eq!(spans.len(), 1, "the 7 in the comment is not a literal");
        assert_eq!(&source[spans[0].start..spans[0].end], "0.5");
        assert_eq!(&got[..spans[0].start], &source[..spans[0].start]);
        let suffix = &source[spans[0].end..];
        assert!(got.ends_with(suffix), "{got}");
        let middle = &got[spans[0].start..got.len() - suffix.len()];

        let mut rng = Pcg64::new(1, TWEAK_STREAM);
        let _ = rng.gen_index(1);
        let expected = rust_f64(0.5 * (1.0 + rng.gauss() * 0.2));
        assert_eq!(middle, expected);
        assert_ne!(middle, "0.5");
        assert!(!got.contains("let n = 9"), "{got}");
    }

    #[test]
    fn a_zero_float_takes_an_additive_step() {
        let source = "let k = 0.0;";
        let nugget = nugget_with_seed(source);
        let mut proposer = LiteralProposer::new(1);
        let got = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();

        let spans = find_literals(source);
        assert_eq!(spans.len(), 1);
        assert_eq!(&source[spans[0].start..spans[0].end], "0.0");
        let suffix = &source[spans[0].end..];
        assert_eq!(&got[..spans[0].start], &source[..spans[0].start]);
        assert!(got.ends_with(suffix), "{got}");
        let middle = &got[spans[0].start..got.len() - suffix.len()];

        let mut rng = Pcg64::new(1, TWEAK_STREAM);
        let _ = rng.gen_index(1);
        let gauss = rng.gauss();
        let scaled = 0.0 * (1.0 + gauss * 0.2);
        assert_eq!(scaled, 0.0);
        let expected = rust_f64(0.0 + gauss * 0.1);
        assert_eq!(middle, expected);
        assert_ne!(middle, "0.0");
        assert_ne!(got, source);
    }

    #[test]
    fn an_identifier_and_a_string_hold_no_literals() {
        let source = "x1 + \"3\"";
        let nugget = nugget_with_seed(source);
        let feedback = quiet();
        let mut proposer = LiteralProposer::new(1);
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Finished
        );
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Finished
        );
    }

    #[test]
    fn the_same_seed_gives_the_same_sequence_twice() {
        let nugget = nugget_with_seed("let k = 0.5;\nlet n = 4;\n");
        let feedback = quiet();
        let mut first = LiteralProposer::new(11);
        let mut second = LiteralProposer::new(11);
        let mut from_first = Vec::new();
        let mut from_second = Vec::new();
        for _ in 0..8 {
            from_first.push(first.next(&nugget, &feedback).unwrap());
            from_second.push(second.next(&nugget, &feedback).unwrap());
        }
        assert_eq!(from_first, from_second);
        assert!(from_first
            .iter()
            .all(|item| matches!(item, Proposal::Candidate(_))));

        let mut other = LiteralProposer::new(12);
        let mut from_other = Vec::new();
        for _ in 0..8 {
            from_other.push(other.next(&nugget, &feedback).unwrap());
        }
        assert_ne!(from_first, from_other);
    }

    #[test]
    fn an_integer_steps_by_one_or_two_and_stays_non_negative() {
        assert_eq!(integer_choices(0), vec![1, 2]);
        assert_eq!(integer_choices(1), vec![0, 2, 3]);
        assert_eq!(integer_choices(5), vec![3, 4, 6, 7]);
        assert_eq!(
            integer_choices(u128::MAX),
            vec![u128::MAX - 2, u128::MAX - 1]
        );

        let nugget = nugget_with_seed("let n = 5;");
        let mut proposer = LiteralProposer::new(1);
        let got = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let mut rng = Pcg64::new(1, TWEAK_STREAM);
        let _ = rng.gen_index(1);
        let choices = integer_choices(5);
        let expected = choices[rng.gen_index(choices.len())].to_string();
        assert_eq!(got, format!("let n = {expected};"));
    }

    #[test]
    fn the_scanner_keeps_a_fraction_and_an_exponent_with_the_digits() {
        assert_eq!(
            literal_texts("let x = 1.5e-2; b = 3E+1;"),
            vec!["1.5e-2", "3E+1"]
        );
        assert_eq!(literal_texts("n = 10;"), vec!["10"]);
        // `.5` is glued to the dot. `5.` is the integer 5; the dot has no digits.
        assert_eq!(literal_texts(".5 + 5."), vec!["5"]);
        assert_eq!(literal_texts("let _2 = 8;"), vec!["8"]);
        assert_eq!(literal_texts("1e;"), vec!["1"]);
        assert_eq!(literal_texts("s = \"\\\"3\"; t = 4;"), vec!["4"]);
    }

    fn literal_texts(source: &str) -> Vec<&str> {
        find_literals(source)
            .iter()
            .map(|literal| &source[literal.start..literal.end])
            .collect()
    }

    fn region_nugget(objective: nugget::Objective) -> Nugget {
        Nugget {
            name: "region".to_string(),
            objective,
            timeout: std::time::Duration::from_millis(1),
            max_memory: 1,
            prefix: "HEAD\n// CRAB:BEGIN\n".to_string(),
            seed: "SEED_REGION\n".to_string(),
            suffix: "// CRAB:END\n".to_string(),
            region_first_line: 3,
            cases: Vec::new(),
        }
    }

    fn rejected(code: &str, line: u32, note: &str) -> Verdict {
        Verdict {
            hash: "bbbbbbbbbbbbbbbb".to_string(),
            gate: Gate::Check,
            status: Status::Rejected,
            score: None,
            passed: 0,
            total: 1,
            diagnostics: if code.is_empty() {
                Vec::new()
            } else {
                vec![Diagnostic {
                    code: code.to_string(),
                    message: "expected a semicolon".to_string(),
                    line,
                    col: 9,
                    fix: "add a semicolon".to_string(),
                }]
            },
            ms: Ms::default(),
            note: note.to_string(),
            failure: None,
        }
    }

    fn scored(passed: u32, total: u32, score: f64, failure: Option<CaseFailure>) -> Verdict {
        Verdict {
            hash: "cccccccccccccccc".to_string(),
            gate: Gate::Run,
            status: Status::Scored,
            score: Some(score),
            passed,
            total,
            diagnostics: Vec::new(),
            ms: Ms::default(),
            note: String::new(),
            failure,
        }
    }

    #[test]
    fn the_second_prompt_contains_the_first_verdicts_code_and_region_line() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec!["let a = 1;\n".to_string(), "let b = 2;\n".to_string()],
            "no unsafe",
        );
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(first, "let a = 1;");
        assert!(proposer.prompts[0].user.contains("SEED_REGION"));
        assert!(proposer.prompts[0].user.contains("Objective: pass_all."));
        assert!(proposer.prompts[0]
            .user
            .contains("Reply with the complete new lines that replace them."));
        assert!(!proposer.prompts[0].user.contains("L0110"));
        assert!(proposer.prompts[0].system.contains("no unsafe"));
        assert!(proposer.prompts[0].system.starts_with(
            "You rewrite one marked region of a Rust program. Your reply replaces every line between the two markers, so it must be complete Rust statements or an expression that compile in that place. Reply with the replacement lines only: no markers, no markdown fence, no explanation, and never a fragment that continues the old code. Stay inside this subset of Rust:"
        ));

        // Line 4 is already region-relative. region_first_line is 3, so a
        // mistaken shift would print line 6.
        let verdict = rejected("L0110", 4, "SECRET_NOTE");
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 2.0)),
            last: Some((first.as_str(), &verdict)),
            recent: &recent,
            best_verdict: None,
        };
        let second = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(second, "let b = 2;");
        let prompt = &proposer.prompts[1].user;
        assert!(prompt.contains("L0110"), "{prompt}");
        assert!(prompt.contains("line 4"), "{prompt}");
        assert!(prompt.contains("col 9"), "{prompt}");
        assert!(prompt.contains("Hint: add a semicolon"), "{prompt}");
        assert!(prompt.contains("BEST_REGION"), "{prompt}");
        assert!(!prompt.contains("line 6"), "{prompt}");
        assert!(!prompt.contains("SECRET_NOTE"), "{prompt}");
    }

    #[test]
    fn a_verdict_for_someone_else_is_not_fed_back() {
        let nugget = region_nugget(nugget::Objective::Minimize);
        let mut proposer =
            MockModelProposer::new(vec!["one\n".to_string(), "two\n".to_string()], "");
        proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let verdict = rejected("L0999", 8, "");
        let recent = [("not-ours\n", &verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 1.0)),
            last: Some(("not-ours\n", &verdict)),
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(!prompt.contains("L0999"), "{prompt}");
        assert!(prompt.contains("BEST_REGION"), "{prompt}");
        assert!(prompt.contains("Objective: minimize."), "{prompt}");
        assert!(prompt.contains("score: <number>"), "{prompt}");
        assert_eq!(
            proposer.prompts[0].system,
            "You rewrite one marked region of a Rust program. Your reply replaces every line between the two markers, so it must be complete Rust statements or an expression that compile in that place. Reply with the replacement lines only: no markers, no markdown fence, no explanation, and never a fragment that continues the old code. Stay inside this subset of Rust:"
        );
    }

    #[test]
    fn a_rejected_note_is_used_when_there_are_no_diagnostics() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer =
            MockModelProposer::new(vec!["one\n".to_string(), "two\n".to_string()], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let verdict = rejected("", 0, "lust check failed");
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: Some((first.as_str(), &verdict)),
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert!(proposer.prompts[1].user.contains("lust check failed"));
    }

    #[test]
    fn three_rejects_in_a_row_send_the_seed_instead_of_the_best() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let replies = (0..4).map(|i| format!("body {i}\n")).collect();
        let mut proposer = MockModelProposer::new(replies, "");
        let mut previous = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let verdict = rejected("L0110", 1, "");
        for round in 0..3 {
            previous = {
                let recent = [(previous.as_str(), &verdict)];
                let feedback = Feedback {
                    best: Some(("BEST_REGION\n", 1.0)),
                    last: Some((previous.as_str(), &verdict)),
                    recent: &recent,
                    best_verdict: None,
                };
                proposer
                    .next(&nugget, &feedback)
                    .unwrap()
                    .into_text()
                    .unwrap()
            };
            let prompt = &proposer.prompts.last().unwrap().user;
            if round < 2 {
                assert!(prompt.contains("BEST_REGION"), "round {round}: {prompt}");
                assert!(!prompt.contains("SEED_REGION"), "round {round}: {prompt}");
            } else {
                assert!(prompt.contains("SEED_REGION"), "reset: {prompt}");
                assert!(!prompt.contains("BEST_REGION"), "reset: {prompt}");
            }
        }
    }

    #[test]
    fn fences_are_stripped_and_three_bad_replies_finish_without_an_error() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut fenced = MockModelProposer::new(
            vec!["```rust\n    xs.iter().map(|x| x * x).sum()\n```\n".to_string()],
            "",
        );
        assert_eq!(
            fenced
                .next(&nugget, &quiet())
                .unwrap()
                .into_text()
                .as_deref(),
            Some("    xs.iter().map(|x| x * x).sum()")
        );

        let mut retried = MockModelProposer::new(
            vec![
                "// CRAB:BEGIN\nwhole\n// CRAB:END\n".to_string(),
                "let n = 1;\n".to_string(),
            ],
            "",
        );
        assert_eq!(
            retried
                .next(&nugget, &quiet())
                .unwrap()
                .into_text()
                .as_deref(),
            Some("let n = 1;")
        );
        assert!(retried.memory.stopped.is_none());
        assert_eq!(retried.memory.errors_in_a_row, 0);

        let mut proposer = MockModelProposer::new(
            vec![
                "// CRAB:BEGIN\n".to_string(),
                "```\n// CRAB:END\n```".to_string(),
                "   \n".to_string(),
                "unused\n".to_string(),
            ],
            "",
        );
        assert_eq!(
            proposer.next(&nugget, &quiet()).unwrap(),
            Proposal::Finished
        );
        let reason = proposer.memory.stopped.clone().unwrap();
        assert!(reason.contains("3 proposal errors in a row"), "{reason}");
        assert!(
            reason.contains("empty region") || reason.contains("CRAB"),
            "{reason}"
        );
        assert_eq!(proposer.replies, vec!["unused\n".to_string()]);
        assert_eq!(
            proposer.next(&nugget, &quiet()).unwrap(),
            Proposal::Finished
        );
        assert_eq!(proposer.replies, vec!["unused\n".to_string()]);
    }

    #[test]
    fn at_most_ten_diagnostics_are_quoted() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer =
            MockModelProposer::new(vec!["one\n".to_string(), "two\n".to_string()], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let mut verdict = rejected("D0", 1, "");
        verdict.diagnostics = (0..11)
            .map(|index| Diagnostic {
                code: format!("D{index}"),
                message: "m".to_string(),
                line: index,
                col: 1,
                fix: "f".to_string(),
            })
            .collect();
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 1.0)),
            last: Some((first.as_str(), &verdict)),
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(prompt.contains("D0"), "{prompt}");
        assert!(prompt.contains("D9"), "{prompt}");
        assert!(!prompt.contains("D10"), "{prompt}");
    }

    #[test]
    fn a_repeated_reply_is_not_proposed_twice() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec![
                "same region\n".to_string(),
                "same region\n".to_string(),
                "fresh region\n".to_string(),
            ],
            "",
        );
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(first, "same region");
        assert_eq!(proposer.asked_temperatures, vec![0.2]);

        let verdict = rejected("L0110", 1, "");
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        let second = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(second, "fresh region");
        assert_ne!(second, first);
        assert_eq!(proposer.asked_temperatures, vec![0.2, 0.2, 0.8]);

        // One region, then a repeat and its three hotter retries.
        let mut stuck = MockModelProposer::new(vec!["again\n".to_string(); 5], "");
        let once = stuck.next(&nugget, &quiet()).unwrap().into_text().unwrap();
        let recent = [(once.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        assert_eq!(stuck.next(&nugget, &feedback).unwrap(), Proposal::Finished);
        assert_eq!(stuck.memory.errors_in_a_row, 1);
        assert!(stuck.memory.stopped.is_none());
        assert!(stuck.replies.is_empty());
    }

    #[test]
    fn the_third_prompt_lists_the_first_two_regions_with_their_outcomes() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec![
                "region one\n".to_string(),
                "region two\n".to_string(),
                "region three\n".to_string(),
            ],
            "",
        );
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let rejected_verdict = rejected("L0110", 4, "SECRET_NOTE");
        let recent = [(first.as_str(), &rejected_verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 1.0)),
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        let second = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();

        let scored_verdict = scored(1, 3, 2.0, None);
        let recent = [
            (first.as_str(), &rejected_verdict),
            (second.as_str(), &scored_verdict),
        ];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 1.0)),
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[2].user;
        assert!(prompt.contains("Already tried, do not repeat:"), "{prompt}");
        let one = prompt.find("region one").expect("region one");
        let two = prompt.find("region two").expect("region two");
        assert!(one < two, "{prompt}");
        assert!(
            prompt.contains("rejected at check: L0110 expected a semicolon"),
            "{prompt}"
        );
        assert!(prompt.contains("ran, failed 2 of 3 cases"), "{prompt}");
        assert!(!prompt.contains("SECRET_NOTE"), "{prompt}");
        assert!(prompt.contains("Reply with the complete new lines that replace them."));
    }

    #[test]
    fn a_scored_verdict_names_the_failed_case() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer =
            MockModelProposer::new(vec!["body one\n".to_string(), "body two\n".to_string()], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let verdict = scored(
            1,
            4,
            3.0,
            Some(CaseFailure {
                id: "negatives".to_string(),
                input: "-4\n5\n".to_string(),
                expected: "EXPECTED_41".to_string(),
                actual: "ACTUAL_1".to_string(),
            }),
        );
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 4.0)),
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        let line = "Your last region ran and failed 3 of 4 cases. The best so far has score 4.";
        let at = prompt.find(line).unwrap_or_else(|| panic!("{prompt}"));
        let expected = prompt
            .find("EXPECTED_41")
            .unwrap_or_else(|| panic!("{prompt}"));
        let actual = prompt
            .find("ACTUAL_1")
            .unwrap_or_else(|| panic!("{prompt}"));
        assert!(at < expected && expected < actual, "{prompt}");
    }

    fn failure(id: &str, expected: &str, actual: &str) -> Option<CaseFailure> {
        Some(CaseFailure {
            id: id.to_string(),
            input: format!("{id} input\n"),
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    }

    #[test]
    fn memory_only_quotes_distinct_matching_counterexamples_before_the_request() {
        let mut task = region_nugget(Objective::PassAll);
        let mut rows = Vec::new();
        for (i, id) in [
            "stale-input",
            "stale-output",
            "current",
            "a",
            "b",
            "c",
            "d",
            "long",
        ]
        .iter()
        .enumerate()
        {
            task.cases.push(nugget::Case {
                id: id.to_string(),
                input: format!("{id} input\n"),
                expected: Some("yes".into()),
            });
            rows.push(serde_json::json!({"count": i+1, "failure":failure(id,"yes","no\nwrong")}));
        }
        rows[0]["failure"]["input"] = "obsolete".into();
        rows[1]["failure"]["expected"] = "obsolete".into();
        rows[7]["failure"]["actual"] = "x".repeat(1500).into();
        rows.push(serde_json::json!({"count": 20, "failure":failure("d","yes","again")}));
        let path = std::env::temp_dir().join(format!("crab-hints-{}.json", std::process::id()));
        fs::write(
            &path,
            serde_json::json!({"schema":1,"failures":rows}).to_string(),
        )
        .unwrap();
        let data = FailureMemory::load(&path).unwrap();
        fs::remove_file(path).unwrap();
        let hints = data.hints(&task, failure("current", "yes", "other").as_ref());
        assert_eq!(hints.matches("wrong_output").count(), 3);
        assert!(hints.contains("again"));
        assert!(hints.contains(r#"no\nwrong"#));
        assert!(!hints.contains("stale-"));
        assert!(!hints.contains("current"));
        assert!(!hints.contains("long input"));
        assert!(hints.find("d input").unwrap() < hints.find("c input").unwrap());
        let mut memory = ModelMemory {
            failures: Some(data),
            ..Default::default()
        };
        let (_, prompt) = prepare_prompt(&mut memory, "", &task, &quiet(), None);
        assert!(prompt.contains("wrong_output"));
        assert!(prompt.ends_with("Reply with the complete new lines that replace them.\n"));
        task.objective = Objective::Minimize;
        assert!(memory.failures.unwrap().hints(&task, None).is_empty());
    }

    #[test]
    fn matching_requires_the_exact_input_and_expected_output() {
        let mut task = region_nugget(Objective::PassAll);
        task.cases.push(nugget::Case {
            id: "x".into(),
            input: "x input\n".into(),
            expected: Some("yes".into()),
        });
        let data = FailureMemory {
            schema: 1,
            failures: vec![PastFailure {
                count: 1,
                failure: failure("x", "yes", "no").unwrap(),
            }],
        };
        assert!(data.hints(&task, None).contains("wrong_output"));
        assert!(data
            .hints(&task, failure("x", "yes", "no").as_ref())
            .is_empty());
        task.cases[0].input.push('!');
        assert!(data.hints(&task, None).is_empty());
        task.cases[0].input.pop();
        task.cases[0].expected = Some("new".into());
        assert!(data.hints(&task, None).is_empty());
    }

    #[test]
    fn the_failing_case_shown_is_the_one_the_shown_region_fails() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec![
                "ours\n".to_string(),
                "again\n".to_string(),
                "third\n".to_string(),
            ],
            "",
        );
        let ours = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let mut own = scored(3, 10, 7.0, failure("climb", "OWN_EXPECTED", "OWN_ACTUAL"));
        own.hash = candidate_hash(&ours);
        let mut best = scored(4, 10, 6.0, failure("slashes", "a/b", "a//b"));
        best.status = Status::Proven;
        best.hash = candidate_hash("BEST_REGION\n");
        let recent = [(ours.as_str(), &own)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 6.0)),
            last: None,
            recent: &recent,
            best_verdict: Some(&best),
        };
        proposer.next(&nugget, &feedback).unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(
            prompt.contains("Your last region ran and failed 7 of 10 cases.\n"),
            "{prompt}"
        );
        assert!(
            prompt.contains("The current lines ran and failed 6 of 10 cases. One of them:\ncase slashes\ninput:\nslashes input\nexpected:\na/b\nactual:\na//b\n"),
            "{prompt}"
        );
        assert!(!prompt.contains("OWN_EXPECTED"), "{prompt}");
        assert!(!prompt.contains("case climb"), "{prompt}");
        let shown = prompt.find("case slashes").unwrap();
        let now = prompt
            .find("The lines between // CRAB:BEGIN and // CRAB:END are now:\nBEST_REGION\n")
            .unwrap();
        assert!(shown < now, "{prompt}");

        // Without `best_verdict` the base's verdict is found in `recent`, and
        // the proposer's own rejection is still quoted before it.
        let rejection = rejected("L0110", 2, "");
        let mut seen_best = best.clone();
        seen_best.failure = failure("root", "/", "");
        let recent = [("BEST_REGION\n", &seen_best), ("again", &rejection)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 6.0)),
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer.next(&nugget, &feedback).unwrap();
        let prompt = &proposer.prompts[2].user;
        let diagnostic = prompt.find("line 2, col 9: L0110").expect("diagnostic");
        let case = prompt.find("case root").expect("base case");
        assert!(diagnostic < case, "{prompt}");
        assert!(!prompt.contains("Your last region ran"), "{prompt}");
        assert!(!prompt.contains("case slashes"), "{prompt}");
    }

    #[test]
    fn a_scored_verdict_is_found_when_it_is_not_the_last_settled() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec!["our region\n".to_string(), "next region\n".to_string()],
            "",
        );
        let ours = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let early = rejected("EARLY_CODE", 1, "early note");
        let late = rejected("LATE_CODE", 2, "late note");
        let scored_verdict = scored(
            0,
            2,
            2.0,
            Some(CaseFailure {
                id: "seven".to_string(),
                input: "7\n".to_string(),
                expected: "EXPECTED_OURS".to_string(),
                actual: "ACTUAL_OURS".to_string(),
            }),
        );
        let recent = [
            ("someone-early\n", &early),
            (ours.as_str(), &scored_verdict),
            ("someone-late\n", &late),
        ];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 5.0)),
            last: Some(("someone-late\n", &late)),
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(
            prompt.contains(
                "Your last region ran and failed 2 of 2 cases. The best so far has score 5."
            ),
            "{prompt}"
        );
        assert!(prompt.contains("EXPECTED_OURS"), "{prompt}");
        assert!(prompt.contains("ACTUAL_OURS"), "{prompt}");
        assert!(!prompt.contains("LATE_CODE"), "{prompt}");
        assert!(!prompt.contains("EARLY_CODE"), "{prompt}");
        assert!(!prompt.contains("late note"), "{prompt}");
    }

    #[test]
    fn an_already_tried_region_is_cut_to_400_characters() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let long = "R".repeat(450);
        let mut proposer =
            MockModelProposer::new(vec![format!("{long}\n"), "other\n".to_string()], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(first.chars().count(), 450);
        let verdict = rejected("L0110", 1, "");
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(prompt.contains(&"R".repeat(400)), "{prompt}");
        assert!(!prompt.contains(&"R".repeat(401)), "{prompt}");
        assert!(
            prompt.contains("rejected at check: L0110 expected a semicolon"),
            "{prompt}"
        );
    }

    #[test]
    fn the_prompt_keeps_only_the_last_eight_tried_regions() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let replies: Vec<String> = (0..10).map(|index| format!("region {index}\n")).collect();
        let mut proposer = MockModelProposer::new(replies, "");
        let verdict = rejected("", 0, "nope");
        let mut previous = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let mut history = Vec::new();
        for _ in 0..9 {
            history.push((previous.clone(), verdict.clone()));
            previous = {
                let view: Vec<(&str, &Verdict)> = history
                    .iter()
                    .map(|(text, item)| (text.as_str(), item))
                    .collect();
                let feedback = Feedback {
                    best: None,
                    last: None,
                    recent: &view,
                    best_verdict: None,
                };
                proposer
                    .next(&nugget, &feedback)
                    .unwrap()
                    .into_text()
                    .unwrap()
            };
        }
        let prompt = &proposer.prompts.last().unwrap().user;
        assert!(!prompt.contains("region 0\n"), "{prompt}");
        assert!(prompt.contains("region 1\n"), "{prompt}");
        assert!(prompt.contains("region 8\n"), "{prompt}");
        assert!(!prompt.contains("region 9\n"), "{prompt}");
    }

    fn long_region(changed: &str) -> String {
        format!(
            "    let mut parts = Vec::new();\n    for part in path.split('/') {{\n{changed}\n        parts.push(part);\n    }}\n    parts.join(\"/\")\n"
        )
    }

    #[test]
    fn a_long_tried_region_shows_only_the_lines_that_differ_from_the_current_one() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let best = long_region("        if part == \".\" { continue; }");
        let one = long_region("        if part.is_empty() { continue; }");
        let two = long_region("        if part == \"..\" { parts.pop(); continue; }");
        let mut proposer = MockModelProposer::new(
            vec![
                one.clone(),
                two.clone(),
                best.clone(),
                "short one\nshort two\n".to_string(),
                "next\n".to_string(),
            ],
            "",
        );
        let verdict = scored(4, 10, 6.0, None);
        let mut history: Vec<(String, Verdict)> = Vec::new();
        for _ in 0..4 {
            let view: Vec<(&str, &Verdict)> = history
                .iter()
                .map(|(text, item)| (text.as_str(), item))
                .collect();
            let feedback = Feedback {
                best: Some((best.as_str(), 6.0)),
                last: None,
                recent: &view,
                best_verdict: None,
            };
            let text = proposer.next(&nugget, &feedback).unwrap();
            let text = text.into_text().unwrap();
            drop(view);
            history.push((text, verdict.clone()));
        }
        let view: Vec<(&str, &Verdict)> = history
            .iter()
            .map(|(text, item)| (text.as_str(), item))
            .collect();
        let feedback = Feedback {
            best: Some((best.as_str(), 6.0)),
            last: None,
            recent: &view,
            best_verdict: None,
        };
        proposer.next(&nugget, &feedback).unwrap();
        let prompt = &proposer.prompts[4].user;
        let tried = &prompt[prompt.find("Already tried, do not repeat:").unwrap()..];
        let tried = &tried[..tried.find("The lines between").unwrap()];
        assert!(
            tried.contains("if part.is_empty() { continue; }"),
            "{tried}"
        );
        assert!(tried.contains("if part == \"..\" { parts.pop(); continue; }"));
        // The lines every region shares are not repeated in the list.
        assert!(!tried.contains("parts.push(part);"), "{tried}");
        assert!(!tried.contains("Vec::new()"), "{tried}");
        assert_eq!(tried.matches("the current lines, but with:").count(), 2);
        // The region that equals the current one is a marker and its outcome.
        assert!(
            tried.contains("(the same as the current lines)\nran, failed 6 of 10 cases"),
            "{tried}"
        );
        // A short region is still quoted whole.
        assert!(
            tried.contains("short one\nshort two\nran, failed 6 of 10 cases"),
            "{tried}"
        );
        assert_eq!(tried.matches("ran, failed 6 of 10 cases").count(), 4);
        assert!(prompt.ends_with("Reply with the complete new lines that replace them.\n"));
    }

    #[test]
    fn many_changed_lines_are_cut_to_six() {
        let base = "a\nb\nc\nd\n";
        let text = (0..9)
            .map(|index| format!("new {index}\n"))
            .collect::<String>();
        let shown = region_difference(&text, base);
        assert!(shown.contains("new 0\n"), "{shown}");
        assert!(shown.contains("new 5\n"), "{shown}");
        assert!(!shown.contains("new 6"), "{shown}");
        assert!(shown.ends_with("(3 more changed lines)"), "{shown}");
        assert_eq!(
            region_difference("a\nb\nd\n", base),
            "(the current lines, with some removed or moved)"
        );
        let wide = format!("{}\n{}\n", "x".repeat(300), "y".repeat(300));
        assert!(region_difference(&wide, base).chars().count() <= TEXT_CLIP);
    }

    #[test]
    fn a_region_awaiting_its_result_is_not_proposed_again_and_keeps_its_indent() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let region = "    let total: i64 = \"no\";\n    total\n";
        let mut proposer = MockModelProposer::new(vec![region.to_string(); 12], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(first, "    let total: i64 = \"no\";\n    total");
        // The repeat and its hotter retry, then wait for the verdict: the
        // proposer is not finished.
        assert_eq!(proposer.next(&nugget, &quiet()).unwrap(), Proposal::Later);
        assert!(proposer.memory.stopped.is_none());
        assert_eq!(proposer.replies.len(), 9);
        assert_eq!(proposer.asked_temperatures, vec![0.2, 0.2, 0.8]);
        let prompt = &proposer.prompts[1].user;
        assert!(prompt.contains("proposed, awaiting result"), "{prompt}");
        assert!(prompt.contains("    let total: i64 = \"no\";"), "{prompt}");
        assert!(prompt.contains("\n    total\n"), "{prompt}");

        // The batch settled without a verdict for it: it was never
        // evaluated. It is tried now, not pending, and repeats of it count
        // to the limit with nothing pending, so the proposer finishes.
        assert_eq!(
            proposer.next(&nugget, &quiet()).unwrap(),
            Proposal::Finished
        );
        let prompt = &proposer.prompts[2].user;
        assert!(!prompt.contains("proposed, awaiting result"), "{prompt}");
        assert!(prompt.contains(NOT_EVALUATED), "{prompt}");
        assert!(proposer.memory.pending.is_empty());
        let reason = proposer.memory.stopped.clone().unwrap();
        assert!(reason.contains("3 proposal errors in a row"), "{reason}");
        assert_eq!(proposer.replies.len(), 1);
    }

    #[test]
    fn errors_with_a_region_pending_wait_and_without_one_finish() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec![
                "first\n".to_string(),
                "   \n".to_string(),
                "\n".to_string(),
                " \n".to_string(),
                "second\n".to_string(),
            ],
            "",
        );
        assert_eq!(
            proposer.next(&nugget, &quiet()).unwrap(),
            Proposal::Candidate("first".to_string())
        );
        // Three empty replies with `first` awaiting its verdict.
        assert_eq!(proposer.next(&nugget, &quiet()).unwrap(), Proposal::Later);
        assert!(proposer.memory.stopped.is_none());
        let verdict = rejected("L0110", 1, "");
        let recent = [("first", &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Candidate("second".to_string())
        );
        assert_eq!(proposer.memory.errors_in_a_row, 0);

        let mut lonely = MockModelProposer::new(
            vec!["   \n".to_string(), "\n".to_string(), " \n".to_string()],
            "",
        );
        assert_eq!(lonely.next(&nugget, &quiet()).unwrap(), Proposal::Finished);
        assert!(lonely.memory.stopped.is_some());
    }

    /// Answers like a model at low temperature: the same prompt state gives
    /// the same region. Region `k` is the reply once `k` verdicts are back.
    struct OnePerVerdict {
        regions: Vec<String>,
        memory: ModelMemory,
        asks: usize,
    }

    impl Proposer for OnePerVerdict {
        fn name(&self) -> &str {
            "one-per-verdict"
        }

        fn next(&mut self, nugget: &Nugget, feedback: &Feedback) -> Result<Proposal> {
            if self.memory.stopped.is_some() {
                return Ok(Proposal::Finished);
            }
            let _ = prepare_prompt(&mut self.memory, "", nugget, feedback, None);
            loop {
                self.asks += 1;
                let index = self.memory.tried.len().min(self.regions.len() - 1);
                match self.memory.consume(Ok(self.regions[index].clone())) {
                    Step::Return(text) => return Ok(Proposal::Candidate(text)),
                    Step::Later => return Ok(Proposal::Later),
                    Step::Stop => return Ok(Proposal::Finished),
                    Step::AskAgain => {}
                }
            }
        }
    }

    #[test]
    fn later_with_three_jobs_keeps_the_model_for_the_next_batch() {
        let out = std::env::temp_dir().join(format!(
            "crab-cage-proposer-jobs-later-{}",
            std::process::id()
        ));
        if out.exists() {
            fs::remove_dir_all(&out).unwrap();
        }
        fs::create_dir_all(&out).unwrap();
        let mut model = OnePerVerdict {
            regions: (0..4)
                .map(|index| format!("    std::fs::read(\"{index}\");\n"))
                .collect(),
            memory: ModelMemory::default(),
            asks: 0,
        };
        let mut proposers: Vec<&mut dyn crate::proposer::Proposer> = vec![&mut model];
        crate::run::execute(
            &crate::run::RunOptions {
                nugget_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("nuggets")
                    .join("sum-squares"),
                budget: 5,
                jobs: 3,
                out_dir: out.clone(),
                lust_bin: None,
                lust_daemon: false,
                coverage: false,
            },
            &mut proposers,
        )
        .unwrap();
        // Before `Later`, the second ask of the first batch repeated the
        // pending region three times and the proposer was finished for the
        // run, leaving the seed and one candidate.
        assert!(model.memory.stopped.is_none());
        let journal = fs::read_to_string(out.join("journal.jsonl")).unwrap();
        assert_eq!(journal.lines().count(), 5, "{journal}");
        for index in 0..4 {
            assert!(
                journal.contains(&candidate_hash(&format!("    std::fs::read(\"{index}\");"))),
                "region {index}: {journal}"
            );
        }
        // One new region and one repeat with its retry per batch.
        assert!(model.asks <= 12, "asked {}", model.asks);
    }

    #[test]
    fn jobs_do_not_ask_a_repeated_region_fifty_times() {
        let out = std::env::temp_dir().join(format!(
            "crab-cage-proposer-jobs-repeat-{}",
            std::process::id()
        ));
        if out.exists() {
            fs::remove_dir_all(&out).unwrap();
        }
        fs::create_dir_all(&out).unwrap();
        let mut model =
            MockModelProposer::new(vec!["    std::fs::read(\"a\");\n".to_string(); 40], "");
        let mut proposers: Vec<&mut dyn crate::proposer::Proposer> = vec![&mut model];
        crate::run::execute(
            &crate::run::RunOptions {
                nugget_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("nuggets")
                    .join("sum-squares"),
                budget: 8,
                jobs: 3,
                out_dir: out,
                lust_bin: None,
                lust_daemon: false,
                coverage: false,
            },
            &mut proposers,
        )
        .unwrap();
        assert!(
            model.asked_temperatures.len() <= 12,
            "asked {} times: {:?}",
            model.asked_temperatures.len(),
            model.asked_temperatures
        );
        assert!(model.replies.len() >= 28, "left {}", model.replies.len());
        assert!(model.asked_temperatures.contains(&0.8));
        assert!(model.prompts[1].user.contains("proposed, awaiting result"));
        assert!(model.prompts[1].user.contains("    std::fs::read"));
    }

    #[test]
    fn a_proven_verdict_that_still_fails_cases_names_the_failure() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer =
            MockModelProposer::new(vec!["body\n".to_string(), "next\n".to_string()], "");
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let mut verdict = scored(
            2,
            3,
            1.0,
            Some(CaseFailure {
                id: "negatives".to_string(),
                input: "-4\n5\n".to_string(),
                expected: "41".to_string(),
                actual: "49".to_string(),
            }),
        );
        verdict.status = Status::Proven;
        verdict.gate = Gate::Oracle;
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: Some(("BEST_REGION\n", 1.0)),
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(
            prompt.contains(
                "Your last region ran and failed 1 of 3 cases. The best so far has score 1."
            ),
            "{prompt}"
        );
        let line = prompt
            .find("Your last region ran and failed 1 of 3 cases.")
            .unwrap_or_else(|| panic!("{prompt}"));
        let expected = prompt
            .find("expected:\n41")
            .unwrap_or_else(|| panic!("{prompt}"));
        let actual = prompt
            .find("actual:\n49")
            .unwrap_or_else(|| panic!("{prompt}"));
        assert!(line < expected && expected < actual, "{prompt}");
    }

    #[test]
    fn the_model_endpoint_stays_loopback_http() {
        let refused = ModelProposer::new("http://8.8.8.8:11434", "m", "");
        assert!(refused.is_err());
        let proposer = ModelProposer::new("http://127.0.0.1:11434", "qwen", "caps").unwrap();
        assert_eq!(proposer.endpoint, "http://127.0.0.1:11434/v1");
        assert_eq!(proposer.name(), "local");
        assert_eq!(proposer.capabilities, "caps");
    }

    #[test]
    fn a_repeat_is_asked_again_hotter_each_time_with_a_note() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let mut proposer = MockModelProposer::new(
            vec![
                "one\n".to_string(),
                "one\n".to_string(),
                "one\n".to_string(),
                "one\n".to_string(),
                "two\n".to_string(),
            ],
            "",
        );
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let verdict = rejected("L0110", 1, "");
        let recent = [(first.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        // Three repeats, each asked again hotter; the fourth reply is new.
        assert_eq!(
            proposer.next(&nugget, &feedback).unwrap(),
            Proposal::Candidate("two".to_string())
        );
        assert_eq!(proposer.asked_temperatures, vec![0.2, 0.2, 0.8, 1.0, 1.2]);
        assert_eq!(proposer.memory.errors_in_a_row, 0);
        // The first ask of a prompt has no note; each ask after a repeat
        // ends with it, after the request.
        assert!(!proposer.asked_users[1].contains(REPEAT_NOTE));
        for asked in &proposer.asked_users[2..] {
            assert!(asked.ends_with(REPEAT_NOTE), "{asked}");
            assert!(
                asked.contains("Reply with the complete new lines that replace them.\n"),
                "{asked}"
            );
        }
    }

    #[test]
    fn rustc_is_asked_after_two_rejections_with_the_same_code() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let nugget = region_nugget(nugget::Objective::PassAll);
        let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&seen);
        let mut proposer = MockModelProposer::new(
            vec![
                "one\n".to_string(),
                "two\n".to_string(),
                "three\n".to_string(),
                "four\n".to_string(),
                "five\n".to_string(),
            ],
            "",
        )
        .with_second_opinion(Box::new(move |program: &str| {
            record.borrow_mut().push(program.to_string());
            Some("RUSTC_SAYS\n".to_string())
        }));

        let mut last = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        // One rejection: rustc is not asked.
        let mut verdict = rejected("L0103", 1, "");
        verdict.hash = candidate_hash(&last);
        let recent = [(last.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        last = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert!(seen.borrow().is_empty());
        assert!(!proposer.prompts[1].user.contains("RUSTC_SAYS"));

        // The same code again: rustc is asked about the whole program with
        // the last region in it, and its answer follows lust's message.
        let mut verdict = rejected("L0103", 1, "");
        verdict.hash = candidate_hash(&last);
        let recent = [(last.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        last = proposer
            .next(&nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert_eq!(seen.borrow().len(), 1);
        assert_eq!(seen.borrow()[0], nugget.splice("two"));
        let prompt = &proposer.prompts[2].user;
        let lust_at = prompt.find("L0103").unwrap();
        let rustc_at = prompt.find("RUSTC_SAYS").unwrap();
        assert!(lust_at < rustc_at, "{prompt}");
        assert!(
            prompt.ends_with("Reply with the complete new lines that replace them.\n"),
            "{prompt}"
        );

        // A different code: the count starts again and rustc is not asked.
        let mut verdict = rejected("L0110", 1, "");
        verdict.hash = candidate_hash(&last);
        let recent = [(last.as_str(), &verdict)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer.next(&nugget, &feedback).unwrap();
        assert_eq!(seen.borrow().len(), 1);
        assert!(!proposer.prompts[3].user.contains("RUSTC_SAYS"));
    }

    #[test]
    fn rustc_errors_keep_the_help_and_drop_the_path_and_the_line_numbers() {
        let stderr = "\
warning: unused variable: `x`
 --> C:\\work\\second-opinion.rs:3:9
  |
3 |     let x = 1;
  |         ^

error[E0277]: can't compare `&str` with `str`
  --> C:\\work\\second-opinion.rs:15:79
   |
15 | let v: Vec<&str> = p.split('/').filter(|c| c != \".\").collect();
   |                                              ^^ no implementation for `&str == str`
   |
   = help: the trait `PartialEq<str>` is not implemented for `&str`
help: consider dereferencing here
   |
15 | let v: Vec<&str> = p.split('/').filter(|c| *c != \".\").collect();
   |                                            +

error: aborting due to 1 previous error; 1 warning emitted

For more information about this error, try `rustc --explain E0277`.
";
        assert_eq!(
            rustc_errors(stderr),
            "\
error[E0277]: can't compare `&str` with `str`
   |
   | let v: Vec<&str> = p.split('/').filter(|c| c != \".\").collect();
   |                                              ^^ no implementation for `&str == str`
   |
   = help: the trait `PartialEq<str>` is not implemented for `&str`
help: consider dereferencing here
   |
   | let v: Vec<&str> = p.split('/').filter(|c| *c != \".\").collect();
   |                                            +
"
        );
        assert_eq!(rustc_errors("warning: unused\n"), "");
        // Two errors are shown, a third is not.
        let three = "error: one\n\nerror: two\n\nerror: three\n\nerror: aborting due to 3 previous errors\n";
        assert_eq!(rustc_errors(three), "error: one\nerror: two\n");
    }

    #[test]
    fn rustc_gives_a_second_opinion_on_a_real_program() {
        if crate::lust::which("rustc").is_none() {
            return;
        }
        let dir = scratch("second-opinion");
        let opinion = rustc_second_opinion(dir.clone());
        // The program that cost a model every run of `merge-ranges`: lust
        // says "no field `1`", rustc says where the type is missing.
        let rejected = "fn main() {\n    let mut merged = Vec::new();\n    if let Some(last) = merged.last_mut() {\n        last.1 = 2;\n    }\n}\n";
        let text = opinion(rejected).unwrap();
        assert!(text.starts_with("rustc rejects these lines too."), "{text}");
        assert!(text.contains("E0282"), "{text}");
        assert!(text.contains("let mut merged = Vec::new();"), "{text}");
        // rustc's help names the binding to annotate. The path of the
        // temporary file is not in the text.
        assert!(text.contains("help: consider giving `merged`"), "{text}");
        assert!(!text.contains("second-opinion.rs"), "{text}");

        // The line that stopped a 7B model on `normalize-path` about forty
        // times: the fix is in rustc's help and nowhere else.
        let compare = "fn main() {\n    let p = \"a/./b\";\n    let v: Vec<&str> = p.split('/').filter(|c| c != \".\").collect();\n    println!(\"{}\", v.len());\n}\n";
        let text = opinion(compare).unwrap();
        assert!(text.contains("consider dereferencing here"), "{text}");
        assert!(text.contains("filter(|c| *c != \".\")"), "{text}");

        let accepted = "fn main() {\n    println!(\"ok\");\n}\n";
        let text = opinion(accepted).unwrap();
        assert!(text.starts_with("rustc accepts these lines"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seeded_model_proposer_counts_its_requests_up_from_the_seed() {
        let mut plain = ModelProposer::new("http://127.0.0.1:11434/v1", "m", "").unwrap();
        assert_eq!(plain.request_seed(), None);
        assert_eq!(plain.request_seed(), None);

        let mut seeded = ModelProposer::new("http://127.0.0.1:11434/v1", "m", "")
            .unwrap()
            .with_seed(Some(40));
        assert_eq!(seeded.request_seed(), Some(40));
        assert_eq!(seeded.request_seed(), Some(41));
        assert_eq!(seeded.request_seed(), Some(42));
    }

    #[test]
    fn the_prompt_log_writes_one_numbered_file_per_request() {
        let dir = scratch("prompt-log");
        let mut log = PromptLog {
            dir: dir.clone(),
            next: None,
        };
        log.write("SYSTEM", "USER ONE", 0.2, Some(7), &Ok("REPLY".to_string()));
        log.write("SYSTEM", "USER TWO", 0.8, None, &Err(err("timed out")));
        let first = fs::read_to_string(dir.join("0001.txt")).unwrap();
        assert!(first.starts_with("temperature: 0.2\nseed: 7\n"), "{first}");
        assert!(first
            .contains("--- system ---\nSYSTEM\n--- user ---\nUSER ONE\n--- reply ---\nREPLY\n"));
        let second = fs::read_to_string(dir.join("0002.txt")).unwrap();
        assert!(
            second.starts_with("temperature: 0.8\nseed: none\n"),
            "{second}"
        );
        assert!(second.contains("--- no reply ---\n"), "{second}");
        assert!(second.contains("timed out"), "{second}");

        // A run that continues in the same folder numbers on from there.
        let mut again = PromptLog {
            dir: dir.clone(),
            next: None,
        };
        again.write("SYSTEM", "USER THREE", 0.2, None, &Ok("R".to_string()));
        assert!(dir.join("0003.txt").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repaired_region_is_reported_with_the_case_it_fails() {
        let nugget = region_nugget(nugget::Objective::PassAll);
        let log = crate::repair::RepairLog::default();
        let mut proposer = MockModelProposer::new(
            vec![
                "let a = c != 1;\n".to_string(),
                "two\n".to_string(),
                "three\n".to_string(),
            ],
            "",
        );
        proposer.memory.repairs = Some(crate::repair::RepairLog::clone(&log));
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();

        // Rejected, and no repair yet: the prompt reports the rejection.
        let mut refused = rejected("L0113", 1, "");
        refused.hash = candidate_hash(&first);
        let recent = [(first.as_str(), &refused)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer.next(&nugget, &feedback).unwrap();
        assert!(proposer.prompts[1].user.contains("L0113"));
        assert!(!proposer.prompts[1].user.contains("rustc's fix was applied"));

        // A fresh proposer in the same state, now with the repair settled:
        // the repaired region ran and failed a case.
        let mut proposer = MockModelProposer::new(
            vec!["let a = c != 1;\n".to_string(), "two\n".to_string()],
            "",
        );
        proposer.memory.repairs = Some(crate::repair::RepairLog::clone(&log));
        let first = proposer
            .next(&nugget, &quiet())
            .unwrap()
            .into_text()
            .unwrap();
        let fixed = "let a = *c != 1;";
        log.borrow_mut()
            .push((candidate_hash(&first), fixed.to_string()));
        let mut ran = scored(
            1,
            3,
            2.0,
            Some(CaseFailure {
                id: "c1".to_string(),
                input: "IN\n".to_string(),
                expected: "WANT\n".to_string(),
                actual: "GOT\n".to_string(),
            }),
        );
        ran.hash = candidate_hash(fixed);
        let recent = [(first.as_str(), &refused), (fixed, &ran)];
        let feedback = Feedback {
            best: None,
            last: None,
            recent: &recent,
            best_verdict: None,
        };
        proposer.next(&nugget, &feedback).unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(
            prompt.contains(
                "Your last region did not compile. rustc's fix was applied to it. The fixed lines:\nlet a = *c != 1;\nWith the fix it ran and failed 2 of 3 cases. One of them:\ncase c1\ninput:\nIN\nexpected:\nWANT\nactual:\nGOT\n"
            ),
            "{prompt}"
        );
        // The compile error is not reported again, and the list of tried
        // regions says what became of the reply.
        assert!(
            !prompt.contains("L0113 expected a semicolon. Hint"),
            "{prompt}"
        );
        assert!(
            prompt.contains("did not compile; with rustc's fix: ran, failed 2 of 3 cases"),
            "{prompt}"
        );
        assert!(
            prompt.ends_with("Reply with the complete new lines that replace them.\n"),
            "{prompt}"
        );
        assert_eq!(proposer.memory.same_code, 0);
        assert_eq!(proposer.memory.rejected_in_a_row, 0);
    }

    #[test]
    fn minimize_and_fastest_prompts_show_current_and_last_scores() {
        // Minimize: all cases pass (passed == total), so fails_cases is false,
        // yet the model must see both the current best score and its last score.
        let min_nugget = region_nugget(Objective::Minimize);
        let mut seed_verdict = scored(3, 3, 1530.0, None);
        seed_verdict.hash = candidate_hash(&min_nugget.seed);
        seed_verdict.status = Status::Proven;
        let mut proposer =
            MockModelProposer::new(vec!["cand1".into(), "cand2".into()], String::new());
        let recent = [(min_nugget.seed.as_str(), &seed_verdict)];
        let feedback = Feedback {
            best: Some((min_nugget.seed.as_str(), 1530.0)),
            last: Some((min_nugget.seed.as_str(), &seed_verdict)),
            recent: &recent,
            best_verdict: Some(&seed_verdict),
        };
        let first = proposer
            .next(&min_nugget, &feedback)
            .unwrap()
            .into_text()
            .unwrap();
        assert!(
            proposer.prompts[0]
                .user
                .contains("The current lines ran and scored 1530. Lower is better."),
            "{}",
            proposer.prompts[0].user
        );

        let mut worse = scored(3, 3, 1600.0, None);
        worse.hash = candidate_hash(&first);
        let recent2 = [
            (min_nugget.seed.as_str(), &seed_verdict),
            (first.as_str(), &worse),
        ];
        let feedback2 = Feedback {
            best: Some((min_nugget.seed.as_str(), 1530.0)),
            last: Some((first.as_str(), &worse)),
            recent: &recent2,
            best_verdict: Some(&seed_verdict),
        };
        proposer.next(&min_nugget, &feedback2).unwrap();
        let prompt = &proposer.prompts[1].user;
        assert!(
            prompt.contains("Your last region ran and scored 1600."),
            "{prompt}"
        );
        assert!(
            prompt.contains("The current lines ran and scored 1530. Lower is better."),
            "{prompt}"
        );

        // Fastest: passing candidates show elapsed milliseconds.
        let fast_nugget = region_nugget(Objective::Fastest);
        let mut fast_seed = scored(3, 3, 856.25, None);
        fast_seed.hash = candidate_hash(&fast_nugget.seed);
        fast_seed.status = Status::Proven;
        let mut fast_proposer = MockModelProposer::new(vec!["fast1".into()], String::new());
        let fast_recent = [(fast_nugget.seed.as_str(), &fast_seed)];
        let fast_fb = Feedback {
            best: Some((fast_nugget.seed.as_str(), 856.25)),
            last: Some((fast_nugget.seed.as_str(), &fast_seed)),
            recent: &fast_recent,
            best_verdict: Some(&fast_seed),
        };
        fast_proposer.next(&fast_nugget, &fast_fb).unwrap();
        assert!(
            fast_proposer.prompts[0]
                .user
                .contains("The current lines passed all cases in 856.25 ms. Lower is better."),
            "{}",
            fast_proposer.prompts[0].user
        );
    }

    #[test]
    fn repeated_identical_rejections_collapse_in_already_tried() {
        let base = "    path.to_string()\n";
        let outcome = "rejected at check: L0113 cannot apply `!=` to `&&str` and `&str`";
        let bad = Some("let a = c != \".\";".to_string());
        let tried = vec![
            Tried {
                hash: "1".into(),
                text: "let a = c != \".\";\nlet b = 1;\nlet d = 2;\nlet e = 3;\n".into(),
                outcome: outcome.into(),
                rejected_line: bad.clone(),
            },
            Tried {
                hash: "2".into(),
                text: "    let a = c != \".\";\nlet b = 1;\nlet d = 2;\nlet e = 4;\n".into(),
                outcome: outcome.into(),
                rejected_line: bad.clone(),
            },
            Tried {
                hash: "3".into(),
                text: "let a = c != \".\";\nlet b = 1;\nlet d = 2;\nlet e = 5;\n".into(),
                outcome: outcome.into(),
                rejected_line: bad,
            },
            Tried {
                hash: "4".into(),
                text: "let other = 1;\n".into(),
                outcome: "rejected at check: L0110 mismatched types".into(),
                rejected_line: Some("let other = 1;".into()),
            },
        ];
        let mut out = String::new();
        append_tried(&mut out, &tried, &[], base);
        // The broken line is quoted once instead of three times, with attempt count.
        assert_eq!(out.matches("c != \".\"").count(), 1, "{out}");
        assert!(out.contains("let e = 5;"), "expected latest diff:\n{out}");
        assert!(
            out.contains(&format!("{outcome} (3 attempts)")),
            "expected attempt count:\n{out}"
        );
        // A different rejection outcome stays separate.
        assert!(out.contains("L0110 mismatched types"), "{out}");
        assert!(!out.contains("L0110 mismatched types ("), "{out}");

        // End-to-end check through rejected_source_line: 1-based line extracts trimmed text.
        let v = rejected("L0113", 2, "cannot apply");
        assert_eq!(
            rejected_source_line("let x = 1;\n    let y = c != \".\";\n", &v).as_deref(),
            Some("let y = c != \".\";")
        );
    }

    #[test]
    fn species_context_includes_worst_cases_and_specialist_inspiration_before_the_request() {
        use crate::species::SpeciesArchive;

        let min_nugget = region_nugget(Objective::Minimize);
        let handle = SpeciesArchive::new_handle(4);
        let sp_a = "    if rem < 15 { true } else { false }\n";
        let sp_b = "    while step < 4 { step += 1; }\n    step > 2\n";
        let mut va = scored(2, 2, 100.0, None);
        va.hash = candidate_hash(sp_a);
        va.status = Status::Proven;
        let mut vb = scored(2, 2, 110.0, None);
        vb.hash = candidate_hash(sp_b);
        vb.status = Status::Proven;

        handle.borrow_mut().observe(
            sp_a,
            &va,
            &[("01-bursts".into(), 30.0), ("03-mixed".into(), 70.0)],
            "seed",
        );
        handle.borrow_mut().observe(
            sp_b,
            &vb,
            &[("01-bursts".into(), 80.0), ("03-mixed".into(), 30.0)],
            "local",
        );

        let mut proposer =
            MockModelProposer::new(vec!["hybrid_1\n".into(), "hybrid_2\n".into()], "")
                .with_species(Some(handle));
        let recent = [(sp_a, &va), (sp_b, &vb)];
        let fb = Feedback {
            best: Some((sp_a, 100.0)),
            last: Some((sp_b, &vb)),
            recent: &recent,
            best_verdict: Some(&va),
        };
        proposer.next(&min_nugget, &fb).unwrap();
        let p0 = &proposer.prompts[0].user;
        assert!(
            p0.contains("Highest-cost cases on the current lines: 03-mixed=70, 01-bursts=30."),
            "{p0}"
        );
        assert!(
            p0.contains(
                "Alternative proven species (score 110; beats the current lines on case `03-mixed`: 30 vs 70):"
            ),
            "{p0}"
        );
        assert!(p0.contains("while step < 4"), "{p0}");
        assert!(
            p0.ends_with("Reply with the complete new lines that replace them.\n"),
            "request must remain at the very end:\n{p0}"
        );
    }
}
