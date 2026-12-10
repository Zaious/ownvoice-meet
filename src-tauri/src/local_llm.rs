// Translation on this computer, free and offline: Qwen3 1.7B (Apache-2.0, Q4_K_M GGUF) run by
// llama.cpp. One thread owns the model and its context; requests are answered streamed, and an early
// translation that is no longer wanted stops mid-way, or is skipped if it has not started.
//
// Two kinds of request share the model. Caption lines and replies come first: one runs to the end
// on sequence 0, which keeps the part of the prompt that matches the previous one (the system prompt
// and the script are computed once). Background work (the live summary, 補對照) runs on sequence 1 a
// little at a time, a chunk of its prompt or one token of its answer per step, and between two steps
// every caption line waiting is answered first. Before this, a summary (1575 tokens in, 152 out)
// held the model for about a minute on a busy i5-12400 while the captions waited behind it, and then
// came all at once (issue #1).
//
// Measured with the user's roundtable sentences (2026-11-24, CPU only, 4 threads of an i5-12400):
// about 1.9 s per caption line, the meaning mostly right with an occasional slip; Opus-MT, a
// dedicated translation model, looped on spoken fragments ("呃,呃,呃…") and was dropped. Qwen3
// thinks before it answers unless told not to: the prompt opens an empty think block itself.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;
use tokio::sync::mpsc;

use crate::usage::Tally;

/// Room for a caption line or reply: prompt and answer, on sequence 0.
const FRONT_CTX: usize = 4096;
/// Room for background work, on sequence 1.
const BACK_CTX: usize = 3072;
/// Both sequences share one cache of this many positions.
const N_CTX: u32 = (FRONT_CTX + BACK_CTX) as u32;
/// Room kept for the answer.
const MAX_NEW: usize = 400;
/// Background prompts are computed this many tokens at a time, so a caption line waits at most one
/// chunk.
const CHUNK: usize = 128;
/// Caption lines given to the local model as context. Each line's context differs from the last
/// one's, so it is computed again every time: twelve lines (the setting's default) cost about 300
/// tokens per caption line on a CPU.
pub const CONTEXT_LINES: usize = 4;

const FRONT: i32 = 0;
const BACK: i32 = 1;

/// The model file, set at start from the models folder (models.rs).
static MODEL_PATH: OnceLock<PathBuf> = OnceLock::new();
static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
/// The worker's queue while the model is loaded.
static WORKER: Mutex<Option<std_mpsc::Sender<Job>>> = Mutex::new(None);

pub fn set_model_path(path: PathBuf) {
    let _ = MODEL_PATH.set(path);
}

struct Job {
    /// The system blocks in order; the later ones (the script) are left out when the prompt is too long.
    system: Vec<String>,
    user: String,
    background: bool,
    out: mpsc::UnboundedSender<Result<String, String>>,
    stop: Arc<AtomicBool>,
    usage: Arc<Mutex<Tally>>,
}

impl Job {
    fn wanted(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && !self.out.is_closed()
    }
}

/// Qwen3's chat format, with the thinking turned off by an empty think block.
fn prompt(system: &str, user: &str) -> String {
    format!("<|im_start|>system\n{system}<|im_end|>\n<|im_start|>user\n{user}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n")
}

fn threads() -> i32 {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    (n / 2).clamp(2, 4) as i32
}

/// Which request runs next: every caption line waiting before another step of background work.
struct Queues<J> {
    front: VecDeque<J>,
    back: VecDeque<J>,
}

impl<J> Default for Queues<J> {
    fn default() -> Self {
        Queues { front: VecDeque::new(), back: VecDeque::new() }
    }
}

impl<J> Queues<J> {
    fn push(&mut self, job: J, background: bool) {
        if background { self.back.push_back(job) } else { self.front.push_back(job) }
    }
}

/// One request being answered.
struct Run {
    job: Job,
    seq: i32,
    tokens: Vec<LlamaToken>,
    /// The first prompt token not yet computed.
    next: usize,
    /// Sampled, sent, not yet computed: the answer goes on from it.
    pending: Option<LlamaToken>,
    pos: i32,
    bytes: Vec<u8>,
    produced: u64,
    failed: bool,
    sampler: LlamaSampler,
}

/// The prompt's tokens, leaving out later system blocks until it fits with room for the answer.
fn tokenize(model: &LlamaModel, job: &Job, room: usize) -> Option<Vec<LlamaToken>> {
    let vocab = model.vocab();
    let mut keep = job.system.len();
    loop {
        let text = prompt(&job.system[..keep].join("\n\n"), &job.user);
        let t = vocab.tokenize(text.as_bytes(), false, true);
        if t.len() + MAX_NEW <= room {
            return Some(t);
        }
        if keep <= 1 {
            return None;
        }
        keep -= 1;
    }
}

impl Run {
    /// Start a request: `cached` is what sequence 0 holds (caption lines), None for sequence 1.
    fn start(ctx: &mut LlamaContext<'_>, model: &LlamaModel, job: Job, cached: Option<&mut Vec<LlamaToken>>) -> Option<Run> {
        let (seq, room) = if job.background { (BACK, BACK_CTX) } else { (FRONT, FRONT_CTX) };
        let Some(tokens) = tokenize(model, &job, room) else {
            let _ = job.out.send(Err("這段內容太長，本機翻譯放不下".into()));
            return None;
        };
        // Keep the part of sequence 0 that matches this prompt (at least one token is computed, for
        // its logits), drop the rest, the previous answer included. Sequence 1 starts empty.
        let next = match cached {
            Some(c) => {
                let common = c.iter().zip(&tokens).take_while(|(a, b)| a == b).count().min(tokens.len() - 1);
                *c = tokens.clone();
                common
            }
            None => 0,
        };
        if ctx.clear_kv_cache_seq(Some(seq as u32), Some(next as u32), None).is_err() {
            let _ = ctx.clear_kv_cache_seq(Some(seq as u32), None, None);
        }
        let pos = tokens.len() as i32;
        Some(Run { job, seq, tokens, next, pending: None, pos, bytes: Vec::new(), produced: 0, failed: false, sampler: LlamaSampler::greedy() })
    }

    /// One step: a chunk of the prompt (all of it for a caption line), or the next token of the
    /// answer. False when the request is over. Between two steps no logits are left waiting, so
    /// another request may use the context.
    fn step(&mut self, ctx: &mut LlamaContext<'_>, model: &LlamaModel) -> bool {
        if !self.job.wanted() {
            return false;
        }
        let end = if self.seq == BACK { (self.next + CHUNK).min(self.tokens.len()) } else { self.tokens.len() };
        let mut batch = LlamaBatch::new(end.saturating_sub(self.next).max(1), 1);
        if self.next < self.tokens.len() {
            for i in self.next..end {
                let _ = batch.add(self.tokens[i], i as i32, &[self.seq], i + 1 == self.tokens.len());
            }
            self.next = end;
            if let Err(e) = ctx.decode(&mut batch) {
                return self.fail(e.to_string());
            }
            if self.next < self.tokens.len() {
                return true;
            }
        } else if let Some(token) = self.pending.take() {
            let _ = batch.add(token, self.pos, &[self.seq], true);
            self.pos += 1;
            if let Err(e) = ctx.decode(&mut batch) {
                return self.fail(e.to_string());
            }
        } else {
            return false;
        }
        let token = self.sampler.sample(ctx, batch.n_tokens() - 1);
        self.sampler.accept(token);
        let vocab = model.vocab();
        if vocab.is_eog(token) || self.produced as usize >= MAX_NEW {
            return false;
        }
        self.produced += 1;
        self.bytes.extend(vocab.token_to_piece(token, false, None));
        // A Chinese character can come in two tokens: send only whole characters.
        let valid = match std::str::from_utf8(&self.bytes) {
            Ok(s) => s.len(),
            Err(e) => e.valid_up_to(),
        };
        if valid > 0 {
            let piece = String::from_utf8_lossy(&self.bytes[..valid]).into_owned();
            self.bytes.drain(..valid);
            let _ = self.job.out.send(Ok(piece));
        }
        self.pending = Some(token);
        true
    }

    fn fail(&mut self, e: String) -> bool {
        self.failed = true;
        let _ = self.job.out.send(Err(format!("本機翻譯失敗：{e}")));
        false
    }

    fn finish(self) {
        if let Ok(mut u) = self.job.usage.lock() {
            u.input = self.tokens.len() as u64;
            u.output = self.produced;
        }
    }
}

fn worker(rx: std_mpsc::Receiver<Job>, ready: std_mpsc::Sender<Result<(), String>>) {
    let backend = match BACKEND.get_or_init(|| LlamaBackend::init().map_err(|e| e.to_string())) {
        Ok(b) => b,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return;
        }
    };
    let Some(path) = MODEL_PATH.get() else {
        let _ = ready.send(Err("本機翻譯的模型位置還沒設定".into()));
        return;
    };
    let model = match LlamaModel::load_from_file(backend, path, &LlamaModelParams::default()) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.send(Err(format!("本機翻譯模型載入失敗：{e}")));
            return;
        }
    };
    let params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(N_CTX))
        .with_n_batch(N_CTX)
        .with_n_seq_max(2)
        .with_kv_unified(true)
        .with_n_threads(threads())
        .with_n_threads_batch(threads());
    let mut ctx = match model.new_context(backend, params) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(format!("本機翻譯模型載入失敗：{e}")));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    // The prompt sequence 0 holds.
    let mut cached: Vec<LlamaToken> = Vec::new();
    let mut queues = Queues::default();
    let mut back: Option<Run> = None;
    loop {
        if queues.front.is_empty() && queues.back.is_empty() && back.is_none() {
            match rx.recv() {
                Ok(job) => {
                    let b = job.background;
                    queues.push(job, b);
                }
                Err(_) => break, // unloaded, nothing left to do
            }
        }
        while let Ok(job) = rx.try_recv() {
            let b = job.background;
            queues.push(job, b);
        }
        if let Some(job) = queues.front.pop_front() {
            // A caption line overtaken while it waited is not computed at all.
            if !job.wanted() {
                continue;
            }
            if let Some(mut run) = Run::start(&mut ctx, &model, job, Some(&mut cached)) {
                while run.step(&mut ctx, &model) {}
                if run.failed {
                    cached.clear();
                    let _ = ctx.clear_kv_cache_seq(Some(FRONT as u32), None, None);
                } else if run.next < run.tokens.len() {
                    // Stopped before its prompt was computed: sequence 0 holds only the start of it.
                    cached.truncate(run.next);
                }
                run.finish();
            }
            continue;
        }
        if back.is_none() {
            if let Some(job) = queues.back.pop_front() {
                if job.wanted() {
                    back = Run::start(&mut ctx, &model, job, None);
                }
            }
        }
        if let Some(run) = back.as_mut() {
            if !run.step(&mut ctx, &model) {
                if let Some(run) = back.take() {
                    if run.failed {
                        let _ = ctx.clear_kv_cache_seq(Some(BACK as u32), None, None);
                    }
                    run.finish();
                }
            }
        }
    }
}

/// The worker's queue, loading the model the first time (a second or two).
fn queue() -> Result<std_mpsc::Sender<Job>, String> {
    let mut w = WORKER.lock().map_err(|_| "本機翻譯狀態異常")?;
    if let Some(tx) = w.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = std_mpsc::channel::<Job>();
    let (ready_tx, ready_rx) = std_mpsc::channel();
    std::thread::spawn(move || worker(rx, ready_tx));
    ready_rx.recv().map_err(|_| "本機翻譯沒有啟動".to_string())??;
    *w = Some(tx.clone());
    Ok(tx)
}

/// Lets the model go (listening stopped): the worker ends after the requests already queued.
pub fn unload() {
    if let Ok(mut w) = WORKER.lock() {
        *w = None;
    }
}

/// One answer, streamed into `on_delta`; `stop` ends it early (an early translation overtaken), or
/// before it starts if it is still waiting. `background` work gives way to caption lines.
pub async fn stream(system: Vec<String>, user: String, background: bool, mut on_delta: impl FnMut(&str), stop: impl Fn() -> bool) -> Result<Tally, String> {
    let tx = tokio::task::spawn_blocking(queue).await.map_err(|e| e.to_string())??;
    let (out, mut rx) = mpsc::unbounded_channel();
    let halt = Arc::new(AtomicBool::new(false));
    let usage = Arc::new(Mutex::new(Tally::default()));
    tx.send(Job { system, user, background, out, stop: halt.clone(), usage: usage.clone() }).map_err(|_| "本機翻譯已停止".to_string())?;
    loop {
        // Look at `stop` while waiting too, so a request overtaken in the queue is skipped.
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(piece)) => on_delta(&piece?),
            Ok(None) => break,
            Err(_) => {}
        }
        if stop() {
            halt.store(true, Ordering::Relaxed);
            break;
        }
    }
    let u = usage.lock().map(|u| u.clone()).unwrap_or_default();
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_turns_thinking_off() {
        let p = prompt("S", "U");
        assert!(p.starts_with("<|im_start|>system\nS<|im_end|>"));
        assert!(p.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));
    }

    // The model through this module, with the app's caption prompt (model file in the models
    // folder given by OWNVOICE_LLM_MODEL):
    //   OWNVOICE_LLM_MODEL=<path to Qwen3-1.7B-Q4_K_M.gguf> cargo test --lib -- --ignored --nocapture local_llm_live
    #[tokio::test]
    #[ignore]
    async fn local_llm_live() {
        let Some(path) = std::env::var_os("OWNVOICE_LLM_MODEL") else {
            println!("OWNVOICE_LLM_MODEL not set; skipped");
            return;
        };
        set_model_path(PathBuf::from(path));
        for en in ["Students were saying that in essence we do not want our teachers to become cyborgs.", "Uh previous my main point. Uh then uh so", "Revenue grew eleven percent, mostly from the new enterprise contracts.", "Can we set up a follow-up meeting on Thursday afternoon?"] {
            let t0 = std::time::Instant::now();
            let mut zh = String::new();
            let mut first = None;
            let u = stream(vec![crate::prompts::LISTEN_SYSTEM.to_string()], crate::prompts::listen_user(&[], en, false), false, |d| {
                first.get_or_insert(t0.elapsed());
                zh.push_str(d);
            }, || false)
            .await
            .expect("local translation");
            println!("{:>5}ms first {:>4}ms in {} out {} | {en} → {zh}", t0.elapsed().as_millis(), first.map_or(0, |d| d.as_millis()), u.input, u.output);
            assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "Chinese expected: {zh}");
            assert!(!zh.contains("<think>"), "thinking left on");
        }
    }

    #[test]
    fn caption_lines_go_before_background_work() {
        let mut q = Queues::default();
        q.push("summary", true);
        q.push("line 1", false);
        q.push("line 2", false);
        assert_eq!(q.front.pop_front(), Some("line 1"));
        assert_eq!(q.front.pop_front(), Some("line 2"));
        assert_eq!(q.back.pop_front(), Some("summary"));
    }

    // Caption lines while a live summary is being written, with real transcript lines
    // (OWNVOICE_LLM_TRANSCRIPT: a transcript.md the app saved): how long each line waits.
    //   OWNVOICE_LLM_MODEL=… OWNVOICE_LLM_TRANSCRIPT=… cargo test --lib -- --ignored --nocapture local_llm_load
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn local_llm_load() {
        let (Some(path), Some(tx)) = (std::env::var_os("OWNVOICE_LLM_MODEL"), std::env::var_os("OWNVOICE_LLM_TRANSCRIPT")) else {
            println!("OWNVOICE_LLM_MODEL / OWNVOICE_LLM_TRANSCRIPT not set; skipped");
            return;
        };
        set_model_path(PathBuf::from(path));
        let text = std::fs::read_to_string(tx).expect("transcript");
        let rows: Vec<&str> = text.lines().collect();
        // (English, Chinese) pairs: a "[hh:mm:ss] English" row, then a "　Chinese" row.
        let mut pairs = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            if r.starts_with('[') {
                let en = r.split_once("] ").map_or(*r, |(_, e)| e).to_string();
                let zh = rows.get(i + 1).filter(|z| z.starts_with('　')).map(|z| z.trim().to_string()).unwrap_or_default();
                pairs.push((en, zh));
            }
        }
        let n = pairs.len();
        let caption = |i: usize| {
            let ctx: Vec<String> = pairs[i.saturating_sub(CONTEXT_LINES)..i].iter().map(|(e, _)| format!("Them: {e}")).collect();
            (crate::prompts::LISTEN_SYSTEM.to_string(), crate::prompts::listen_user(&ctx, &pairs[i].0, false))
        };
        let t0 = std::time::Instant::now();
        // Warm up: load the model.
        let (s, u) = caption(1);
        stream(vec![s], u, false, |_| {}, || false).await.expect("warm-up");
        println!("model loaded and first line in {} ms", t0.elapsed().as_millis());
        let batch: Vec<String> = pairs.iter().map(|(e, z)| format!("[00:00] {e}\n  （{z}）")).collect();
        let summary_user = crate::prompts::summary_user("", &batch.join("\n"));
        let t1 = std::time::Instant::now();
        let summary = tokio::spawn(async move {
            let mut out = String::new();
            // OWNVOICE_LLM_SUMMARY_FRONT=1 queues the summary like a caption line, as before issue #1.
            let background = std::env::var_os("OWNVOICE_LLM_SUMMARY_FRONT").is_none();
            let u = stream(vec![crate::prompts::SUMMARY_SYSTEM.to_string()], summary_user, background, |d| out.push_str(d), || false).await;
            (t1.elapsed(), u, out)
        });
        // A caption line every 3 s while the summary runs.
        let mut waits = Vec::new();
        for i in (n - 8)..n {
            tokio::time::sleep(Duration::from_millis(3000)).await;
            let (s, u) = caption(i);
            let t = std::time::Instant::now();
            let mut first = None;
            let mut zh = String::new();
            stream(vec![s], u, false, |d| {
                first.get_or_insert(t.elapsed());
                zh.push_str(d);
            }, || false)
            .await
            .expect("caption");
            let first = first.unwrap_or_default();
            println!("line {i} at {:>5} ms: first {:>5} ms, whole {:>5} ms | {zh}", t1.elapsed().as_millis(), first.as_millis(), t.elapsed().as_millis());
            assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "Chinese expected: {zh}");
            waits.push(t.elapsed());
        }
        let (took, u, out) = summary.await.expect("summary task");
        let u = u.expect("summary");
        println!("summary: {} ms, in {} out {}\n{out}", took.as_millis(), u.input, u.output);
        assert!(out.contains("- "), "bullet points expected");
        waits.sort();
        println!("caption lines during the summary: median {} ms, slowest {} ms", waits[waits.len() / 2].as_millis(), waits[waits.len() - 1].as_millis());
    }
}
