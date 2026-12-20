// Caption bookkeeping shared by the speech-to-text providers: open a line, update its live text,
// finish it (which starts the translation) or drop it.
//
// Early translation: a sentence that keeps growing past EARLY_AFTER without ending is translated as
// it stands, at most every EARLY_EVERY, so long unbroken speech shows Chinese before the speaker
// pauses. Each translation of a line is a numbered request. As in LiveCaptions-Translator's
// TranslationTaskQueue (SakiRinn, Apache-2.0, see THIRD_PARTY_NOTICES.md), a request that completes
// cancels the older ones still running, and an older request never overwrites a newer one. The final
// translation, started when the sentence ends, cancels the early ones and takes over the line once
// its text has caught up with theirs.
//
// Long lines: a speaker who never pauses gives the recognizer no sentence end, and one line grows
// for minutes (1,028 words in one session). Once a line is long enough it is cut here at its last
// sentence end: the part before is finished and translated as its own line, and the rest goes on
// in a new line. The provider keeps sending the whole text under the id it opened.
// OWNVOICE_DEBUG=1 appends each translation, and each sentence end, to captions-debug.log in the
// config folder, with times.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};

use crate::archive;
use crate::batch;
use crate::idle;
use crate::llm;
use crate::session::{Segment, Session};
use crate::settings;

/// A sentence still growing after this long is translated before it ends.
pub const EARLY_AFTER: Duration = Duration::from_secs(4);
/// At most one early translation of a line this often.
pub const EARLY_EVERY: Duration = Duration::from_secs(2);
/// Shorter interim text is not worth an early translation.
const EARLY_MIN_CHARS: usize = 20;
/// A line still growing is cut at its last sentence end once it is this long (about 45 English words).
const SPLIT_CHARS: usize = 260;
/// With no sentence end in sight it is cut at a comma, or between words, at this length.
const SPLIT_HARD_CHARS: usize = 520;
/// Neither part of a cut is shorter than this.
const SPLIT_MIN_CHARS: usize = 40;

pub enum Failure {
    /// Retrying will not help (a rejected key, an unknown model): tell the user and stop.
    Fatal(String),
    /// A dropped connection or a timeout: try again.
    Retry(String),
}

/// Lines still being spoken or translated.
#[derive(Default)]
pub struct Lines(Mutex<HashMap<u64, Line>>, Mutex<HashMap<u64, Cut>>);

/// A provider's line that was cut: the text it sends under its id starts with `taken`, already
/// finished in earlier lines; what follows belongs to line `line`.
struct Cut {
    line: u64,
    taken: String,
}

/// Where `text` (a line still growing) should be cut: the byte offset its second part starts at.
fn split_at(text: &str) -> Option<usize> {
    let n = text.chars().count();
    if n < SPLIT_CHARS {
        return None;
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    // The offset after position `i` (and the spaces that follow), if both parts are long enough.
    let after = |i: usize| {
        let mut j = i + 1;
        while j < n && chars[j].1.is_whitespace() {
            j += 1;
        }
        (i + 1 >= SPLIT_MIN_CHARS && n - j >= SPLIT_MIN_CHARS).then(|| chars[j].0)
    };
    let spaced = |i: usize| i + 1 < n && chars[i + 1].1.is_whitespace();
    let last = |ends: &dyn Fn(usize, char) -> bool| (0..n).rev().filter(|&i| ends(i, chars[i].1)).find_map(after);
    let sentence = |i: usize, c: char| matches!(c, '。' | '？' | '！') || (matches!(c, '.' | '?' | '!') && spaced(i));
    if let Some(at) = last(&sentence) {
        return Some(at);
    }
    if n < SPLIT_HARD_CHARS {
        return None;
    }
    let comma = |i: usize, c: char| matches!(c, '，' | '、' | '；') || (matches!(c, ',' | ';') && spaced(i));
    last(&comma).or_else(|| last(&|_, c: char| c.is_whitespace())).or_else(|| Some(chars[n / 2].0))
}

/// The part of a provider's `text` that follows `taken`. A recognizer may revise what it sent
/// before; then the same number of characters is skipped, up to the next word.
fn after_taken<'a>(text: &'a str, taken: &str) -> &'a str {
    if let Some(rest) = text.strip_prefix(taken) {
        return rest.trim_start();
    }
    let skip = taken.chars().count();
    let Some((at, _)) = text.char_indices().nth(skip) else { return "" };
    let rest = &text[at..];
    let mid_word = text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()) && rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if mid_word { rest.find(char::is_whitespace).map_or("", |i| &rest[i..]).trim_start() } else { rest.trim_start() }
}

/// The lines a provider's one line becomes when it arrives a word at a time (for replaying a
/// saved transcript in tests).
#[cfg(test)]
pub(crate) fn cut_as_spoken(text: &str) -> Vec<String> {
    let (mut lines, mut taken, mut grown) = (Vec::new(), String::new(), String::new());
    for word in text.split_whitespace() {
        if !grown.is_empty() {
            grown.push(' ');
        }
        grown.push_str(word);
        let rest = after_taken(&grown, &taken);
        if let Some(at) = split_at(rest) {
            lines.push(rest[..at].trim_end().to_string());
            taken = grown[..grown.len() - rest.len() + at].to_string();
        }
    }
    let rest = after_taken(&grown, &taken);
    if !rest.is_empty() {
        lines.push(rest.to_string());
    }
    lines
}

/// The line a provider's id stands for now, and the part of `text` that belongs to it.
fn current<'a>(app: &AppHandle, id: u64, text: &'a str) -> (u64, &'a str) {
    let state = app.state::<Lines>();
    let Ok(cuts) = state.1.lock() else { return (id, text) };
    match cuts.get(&id) {
        Some(c) => (c.line, after_taken(text, &c.taken)),
        None => (id, text),
    }
}

/// Forget that provider line `id` was cut; the line its id stood for.
fn uncut(app: &AppHandle, id: u64) -> u64 {
    app.state::<Lines>().1.lock().ok().and_then(|mut c| c.remove(&id)).map_or(id, |c| c.line)
}

struct Line {
    opened: Instant,
    early_at: Option<Instant>,
    early_text: String,
    /// The last request number given out.
    seq: u64,
    /// The request whose Chinese is on screen, and its length in characters.
    shown_seq: u64,
    shown_len: usize,
    running: Vec<(u64, Arc<AtomicBool>)>,
    finished: bool,
}

impl Line {
    fn new(now: Instant) -> Self {
        Line { opened: now, early_at: None, early_text: String::new(), seq: 0, shown_seq: 0, shown_len: 0, running: Vec::new(), finished: false }
    }

    fn wants_early(&self, text: &str, now: Instant) -> bool {
        !self.finished
            && now.duration_since(self.opened) >= EARLY_AFTER
            && self.early_at.is_none_or(|t| now.duration_since(t) >= EARLY_EVERY)
            && text != self.early_text
            && text.chars().count() >= EARLY_MIN_CHARS
    }

    /// Number a new request. The final one cancels every early one.
    fn start(&mut self, text: &str, early: bool, now: Instant) -> (u64, Arc<AtomicBool>) {
        if early {
            self.early_at = Some(now);
            self.early_text = text.to_string();
        } else {
            self.finished = true;
            self.cancel_below(u64::MAX);
        }
        self.seq += 1;
        let stop = Arc::new(AtomicBool::new(false));
        self.running.push((self.seq, stop.clone()));
        (self.seq, stop)
    }

    fn cancel_below(&mut self, seq: u64) {
        self.running.retain(|(s, stop)| {
            if *s < seq {
                stop.store(true, Ordering::SeqCst);
            }
            *s >= seq
        });
    }

    /// Whether request `seq`'s Chinese (`len` characters, complete or still streaming) goes on
    /// screen. A request still streaming waits until it is as long as the text it would replace.
    fn accept(&mut self, seq: u64, len: usize, complete: bool) -> bool {
        if seq < self.shown_seq || (!complete && seq != self.shown_seq && len < self.shown_len) {
            return false;
        }
        self.shown_seq = seq;
        self.shown_len = len;
        if complete {
            self.cancel_below(seq);
        }
        true
    }

    /// Request `seq` ended; true when nothing more will happen to the line.
    fn done(&mut self, seq: u64) -> bool {
        self.running.retain(|(s, _)| *s != seq);
        self.finished && self.running.is_empty()
    }
}

pub fn status(app: &AppHandle, msg: impl Into<String>) {
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.set_status(app, msg);
    }
}

pub fn open(app: &AppHandle) -> u64 {
    let id = {
        let state = app.state::<Mutex<Session>>();
        let Ok(mut s) = state.lock() else { return 0 };
        let id = s.next_segment_id();
        s.upsert_segment(app, Segment { id, en: "…".into(), ..Default::default() });
        id
    };
    if let Ok(mut lines) = app.state::<Lines>().0.lock() {
        lines.insert(id, Line::new(Instant::now()));
    }
    archive::open_line(app, id);
    idle::touch(app);
    id
}

/// The sentence so far (gray). Translated early when it keeps growing, and cut when it is long.
pub fn interim(app: &AppHandle, id: u64, text: &str) {
    let (line, rest) = current(app, id, text);
    if let Some(at) = split_at(rest) {
        let head = rest[..at].trim_end();
        finish_line(app, line, head);
        let next = open(app);
        debug_log(app, &format!("line {line} cut after {} characters; line {next} goes on", head.chars().count()));
        let taken = text[..text.len() - rest.len() + at].to_string();
        if let Ok(mut cuts) = app.state::<Lines>().1.lock() {
            cuts.insert(id, Cut { line: next, taken });
        }
        return interim_line(app, next, rest[at..].trim_start());
    }
    interim_line(app, line, rest);
}

fn interim_line(app: &AppHandle, id: u64, text: &str) {
    idle::touch(app);
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.set_en(app, id, text, false);
    }
    let now = Instant::now();
    let req = {
        let state = app.state::<Lines>();
        let Ok(mut lines) = state.0.lock() else { return };
        let line = lines.entry(id).or_insert_with(|| Line::new(now));
        line.wants_early(text, now).then(|| line.start(text, true, now))
    };
    if let Some((seq, stop)) = req {
        spawn_translate(app.clone(), id, text.to_string(), seq, stop, true);
    }
}

/// Final text for a line; empty text drops the line. Non-empty text is translated.
pub fn finish(app: &AppHandle, id: u64, text: &str) {
    let (line, rest) = current(app, id, text);
    uncut(app, id);
    finish_line(app, line, rest);
}

fn finish_line(app: &AppHandle, id: u64, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return drop_line(app, id);
    }
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.set_en(app, id, text, true);
    }
    archive::set_en(app, id, text);
    batch::line_finished(app, id, text);
    idle::touch(app);
    debug_log(app, &format!("line {id} ended: {text}"));
    let now = Instant::now();
    let (req, opened) = {
        let state = app.state::<Lines>();
        let Ok(mut lines) = state.0.lock() else { return };
        let line = lines.entry(id).or_insert_with(|| Line::new(now));
        let opened = line.opened;
        (line.start(text, false, now), opened)
    };
    crate::speakers::label_later(app, id, opened, now);
    spawn_translate(app.clone(), id, text.to_string(), req.0, req.1, false);
}

/// Who said line `id` (speakers.rs): shown on the line, kept in the transcript and the summary.
pub fn set_speaker(app: &AppHandle, id: u64, who: usize, name: &str) {
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.set_speaker(app, id, who, name);
    }
    archive::set_speaker(app, id, name);
    batch::set_speaker(app, id, name);
}

/// Speaker `who`, until now `old`, is called `name` from here on.
pub fn rename_speaker(app: &AppHandle, who: usize, old: &str, name: &str) {
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.rename_speaker(who, name);
    }
    archive::rename_speaker(app, old, name);
    batch::rename_speaker(app, old, name);
}

pub fn drop_line(app: &AppHandle, id: u64) {
    let id = uncut(app, id);
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.remove_segment(app, id);
    }
    archive::drop_line(app, id);
    forget(app, id);
}

/// Show an error in place of a line's text, without translating it.
pub fn fail(app: &AppHandle, id: u64, msg: &str) {
    let id = uncut(app, id);
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.upsert_segment(app, Segment { id, en: format!("〔{msg}〕"), is_final: true, ..Default::default() });
    }
    forget(app, id);
}

fn forget(app: &AppHandle, id: u64) {
    if let Some(mut line) = app.state::<Lines>().0.lock().ok().and_then(|mut l| l.remove(&id)) {
        line.cancel_below(u64::MAX);
    }
}

fn spawn_translate(app: AppHandle, id: u64, en: String, seq: u64, stop: Arc<AtomicBool>, early: bool) {
    tauri::async_runtime::spawn(async move {
        let res = llm::translate(&app, id, &en, early, &stop, |zh| {
            show(&app, id, seq, &stop, zh, early, false);
        })
        .await;
        let (zh, shown) = match res {
            Ok(zh) => {
                let shown = show(&app, id, seq, &stop, &zh, early, true);
                (zh, shown)
            }
            Err(e) if !early => {
                let zh = format!("〔{e}〕");
                let shown = show(&app, id, seq, &stop, &zh, false, true);
                (zh, shown)
            }
            Err(e) => (e, false), // the final translation will come
        };
        let kind = if early { "early" } else { "final" };
        let outcome = if shown { "shown" } else if stop.load(Ordering::SeqCst) { "cancelled" } else { "not shown" };
        debug_log(&app, &format!("line {id} {kind} #{seq} {outcome}: {en} => {zh}"));
        if let Ok(mut lines) = app.state::<Lines>().0.lock() {
            if lines.get_mut(&id).is_some_and(|l| l.done(seq)) {
                lines.remove(&id);
            }
        }
    });
}

/// Put request `seq`'s Chinese under the line if it should be there; true if it was.
fn show(app: &AppHandle, id: u64, seq: u64, stop: &AtomicBool, zh: &str, early: bool, complete: bool) -> bool {
    if stop.load(Ordering::SeqCst) || (early && !reads_as_subtitle(zh)) {
        return false;
    }
    let state = app.state::<Lines>();
    let Ok(mut lines) = state.0.lock() else { return false };
    if !lines.get_mut(&id).is_some_and(|l| l.accept(seq, zh.chars().count(), complete)) {
        return false;
    }
    if let Ok(mut s) = app.state::<Mutex<Session>>().lock() {
        s.set_zh(app, id, zh);
    }
    if complete && !early {
        archive::set_zh(app, id, zh);
        batch::line_translated(app, id, zh);
    }
    true
}

/// An early translation is a guess at half a sentence; one that came back as notes or untranslated
/// (more Latin-script words than Chinese characters, more than a couple of Japanese kana or Korean
/// hangul, or several lines) is not shown, and the final one will come.
pub(crate) fn reads_as_subtitle(zh: &str) -> bool {
    let han = zh.chars().filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c)).count();
    let words = zh.split(|c: char| !c.is_alphabetic() || !c.is_ascii() && !is_latin(c)).filter(|w| !w.is_empty()).count();
    let kana_hangul = zh.chars().filter(|c| matches!(*c as u32, 0x3040..=0x30ff | 0xac00..=0xd7af)).count();
    !zh.trim().contains('\n') && han > 0 && han >= words && kana_hangul <= 2
}

/// A letter of a Latin script beyond ASCII (é, ü, ñ): part of a word, not a separator.
fn is_latin(c: char) -> bool {
    matches!(c as u32, 0xc0..=0x24f)
}

fn debug_log(app: &AppHandle, line: &str) {
    use std::io::Write as _;
    if std::env::var_os("OWNVOICE_DEBUG").is_none_or(|v| v != "1") {
        return;
    }
    let Ok(dir) = settings::config_dir(app) else { return };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("captions-debug.log")) {
        let _ = writeln!(f, "{} {line}", chrono::Local::now().format("%H:%M:%S%.3f"));
    }
}

/// "en-US" -> "en": the ISO 639-1 code most transcription APIs take. Empty stays empty (auto).
pub fn iso639(bcp47: &str) -> String {
    bcp47.split(['-', '_']).next().unwrap_or("").trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: &str = "so the plan for the next quarter is to move";

    #[test]
    fn a_long_line_is_cut_at_its_last_sentence_end() {
        let short = "So the plan for the next quarter is to move. And then we will see what happens after that.";
        assert_eq!(split_at(short), None, "not long enough to cut");
        let one = "the weights are a mathematical object and it is stateless and it does not change ";
        let long = format!("{}. So that is the model itself. And then within a conversation there is the text that prompts it and says you are a", one.repeat(3).trim_end());
        let at = split_at(&long).expect("long enough, and it has sentence ends");
        assert!(long[..at].trim_end().ends_with("So that is the model itself."), "cut after the last sentence that leaves a long enough rest");
        assert!(long[at..].starts_with("And then within a conversation"));
        assert_eq!(split_at(&one.repeat(4)), None, "no sentence end: it waits");
        let comma = format!("{}, {}", one.repeat(4).trim_end(), one.repeat(3));
        let at = split_at(&comma).expect("very long: cut at a comma");
        assert!(comma[..at].trim_end().ends_with(','));
        let at = split_at(&one.repeat(7)).expect("very long, no punctuation: cut between words");
        assert!(one.repeat(7)[..at].ends_with(' '));
        let zh = "這是一句沒有空格的中文句子。".repeat(20);
        let at = split_at(&zh).expect("Chinese sentence ends count without a space after them");
        assert!(zh[..at].ends_with('。') && zh.is_char_boundary(at));
        assert_eq!(split_at("version 3.5 of the model costs 1.25 dollars and "), None);
    }

    #[test]
    fn the_rest_of_a_cut_line_follows_what_was_taken() {
        assert_eq!(after_taken("One sentence. And the next", "One sentence."), "And the next");
        assert_eq!(after_taken("One sentence.", "One sentence."), "");
        // The recognizer revised the part already finished: the same length is skipped, to a word.
        assert_eq!(after_taken("One sentense, and the next one", "One sentence."), "and the next one");
        assert_eq!(after_taken("One sentences and the next", "One sentence."), "and the next");
        assert_eq!(after_taken("Short", "One sentence."), "");
    }

    #[test]
    fn early_translation_waits_then_throttles() {
        let t0 = Instant::now();
        let mut l = Line::new(t0);
        assert!(!l.wants_early(LONG, t0 + Duration::from_secs(3)), "not before 4 s");
        assert!(!l.wants_early("so the plan", t0 + EARLY_AFTER), "too short to be worth it");
        assert!(l.wants_early(LONG, t0 + EARLY_AFTER));
        l.start(LONG, true, t0 + EARLY_AFTER);
        let longer = "so the plan for the next quarter is to move the whole deployment";
        assert!(!l.wants_early(longer, t0 + EARLY_AFTER + Duration::from_secs(1)), "at most every 2 s");
        assert!(!l.wants_early(LONG, t0 + EARLY_AFTER + EARLY_EVERY), "same text again");
        assert!(l.wants_early(longer, t0 + EARLY_AFTER + EARLY_EVERY));
        l.start(longer, false, t0 + EARLY_AFTER + EARLY_EVERY);
        assert!(!l.wants_early(&format!("{longer} now"), t0 + Duration::from_secs(60)), "never after the sentence ended");
    }

    #[test]
    fn a_finished_request_cancels_older_ones_and_older_never_overwrite_newer() {
        let t0 = Instant::now();
        let mut l = Line::new(t0);
        let (a, stop_a) = l.start("first part of it", true, t0);
        let (b, stop_b) = l.start("first part of it and more", true, t0);
        // b finishes first: a is cancelled and can no longer show.
        assert!(l.accept(b, 12, true));
        assert!(stop_a.load(Ordering::SeqCst));
        assert!(!stop_b.load(Ordering::SeqCst));
        assert!(!l.accept(a, 30, true));
    }

    #[test]
    fn the_final_translation_replaces_the_early_one_once_it_catches_up() {
        let t0 = Instant::now();
        let mut l = Line::new(t0);
        let (e, stop_e) = l.start("an early part of the sentence", true, t0);
        assert!(l.accept(e, 10, false));
        assert!(l.accept(e, 20, true));
        let (f, _) = l.start("an early part of the sentence, finished.", false, t0);
        assert!(stop_e.load(Ordering::SeqCst), "the final request cancels early ones");
        assert!(!l.accept(f, 5, false), "keeps the fuller early text while the final one starts");
        assert!(l.accept(f, 21, false));
        assert!(l.accept(f, 22, false));
        assert!(!l.accept(e, 25, true));
        assert!(l.done(f));
    }

    #[test]
    fn notes_instead_of_a_translation_are_not_shown_early() {
        assert!(reads_as_subtitle("遷移到新叢集，然後在每個團隊都簽核之後"));
        assert!(reads_as_subtitle("把 Kubernetes 叢集升級"));
        assert!(!reads_as_subtitle("to the new cluster and then retire the old build servers once every"));
        assert!(!reads_as_subtitle("遷移到新的叢集\n\nWait, I must output only the translation."));
        assert!(!reads_as_subtitle(""));
        // Left in the meeting's language: not a subtitle yet.
        assert!(!reads_as_subtitle("図書館は来年三月までに移行します"));
        assert!(!reads_as_subtitle("도서관은 내년 삼월까지"));
        assert!(!reads_as_subtitle("die Bibliothek wird bis März umziehen"));
        assert!(reads_as_subtitle("圖書館將在明年三月前搬遷"));
    }

    #[test]
    fn a_short_final_translation_still_lands_when_complete() {
        let t0 = Instant::now();
        let mut l = Line::new(t0);
        let (e, _) = l.start("an early part of the sentence", true, t0);
        assert!(l.accept(e, 30, true));
        let (f, _) = l.start("done.", false, t0);
        assert!(!l.accept(f, 3, false));
        assert!(l.accept(f, 3, true));
    }
}
