// Language models for caption translation and replies, over two wire formats:
//   anthropic      Claude Messages API with streaming. No official Rust SDK, so plain HTTP:
//                  x-api-key + anthropic-version headers; `content_block_delta`/`text_delta`
//                  events carry text, `message_start` / `message_delta` carry usage.
//   openai-compat  Chat Completions with streaming: OpenAI, Gemini's OpenAI-compatible endpoint,
//                  and local servers (vLLM, Ollama). `choices[0].delta.content` carries text; with
//                  stream_options.include_usage the last chunk carries usage.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::catalog;
use crate::prompts;
use crate::session::{Reply, Session};
use crate::settings::{self, Settings};
use crate::usage::{self, Tally};
use crate::zh;

const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
const OPENAI_URL: &str = "https://api.openai.com/v1/chat/completions";
const GEMINI_COMPAT_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";

pub struct Http(pub reqwest::Client);

/// Where and how to send a request: resolved from settings and the catalog.
pub struct Target {
    pub catalog_id: String,
    pub transport: &'static str,
    pub url: String,
    pub key: Option<String>,
    pub model: String,
    pub effort: String,
    /// The most the model may write in one answer, thinking included (Claude's API asks for it).
    pub max_tokens: u32,
}

/// Plenty for a caption line, a reply or a summary.
pub const MAX_TOKENS: u32 = 4000;

pub fn target(s: &Settings) -> Result<Target, String> {
    let m = catalog::find(&s.llm_id).ok_or_else(|| format!("unknown model {}", s.llm_id))?;
    if !m.available {
        return Err(format!("{} is not available yet", m.label));
    }
    let effort = if s.llm_effort == "auto" || s.llm_effort.is_empty() { m.min_effort.to_string() } else { s.llm_effort.clone() };
    let (url, model, key) = match m.provider {
        "local" => {
            if s.local_llm_model.trim().is_empty() {
                return Err("本機模型：請在設定填模型名稱".into());
            }
            let base = s.local_llm_url.trim_end_matches('/');
            (format!("{base}/chat/completions"), s.local_llm_model.trim().to_string(), settings::get_key("local"))
        }
        // The ChatGPT plan: the token is fetched (and refreshed) for each request in stream_until.
        // Qwen3 on this computer (local_llm.rs): no address, no key.
        "llama" => (String::new(), m.id.to_string(), None),
        "chatgpt" => {
            if crate::chatgpt::load().is_none() {
                return Err("還沒連上 ChatGPT：請到設定的「翻」按 Continue with ChatGPT".into());
            }
            (crate::chatgpt::URL.to_string(), m.api_model.to_string(), None)
        }
        p => {
            let key = settings::get_key(p).ok_or_else(|| format!("沒有設定 {} 的 API key（請到設定填寫）", settings::display_name(p)))?;
            let url = match p {
                "anthropic" => ANTHROPIC_URL,
                "gemini" => GEMINI_COMPAT_URL,
                _ => OPENAI_URL,
            };
            (url.to_string(), m.api_model.to_string(), Some(key))
        }
    };
    Ok(Target { catalog_id: m.id.to_string(), transport: m.transport, url, key, model, effort, max_tokens: MAX_TOKENS })
}

/// A target with a given key, for live checks in other modules (chatgpt.rs).
#[cfg(test)]
pub(crate) fn tests_target(id: &str, key: &str) -> Target {
    tests::target_for(id, key)
}

/// Stream one completion; `on_delta` gets each piece of text as it arrives. Returns token usage.
pub async fn stream(client: &reqwest::Client, t: &Target, system: Vec<Value>, user: String, on_delta: impl FnMut(&str)) -> Result<Tally, String> {
    stream_until(client, t, system, user, false, on_delta, || false).await
}

/// `stream` for work that can wait (the live summary, 補對照): on the local model it gives way to
/// caption lines and replies. A cloud model answers requests side by side, so it changes nothing there.
pub async fn stream_background(client: &reqwest::Client, t: &Target, system: Vec<Value>, user: String, on_delta: impl FnMut(&str)) -> Result<Tally, String> {
    stream_until(client, t, system, user, true, on_delta, || false).await
}

/// `stream`, ending early (with the usage known so far) once `stop` returns true.
async fn stream_until(client: &reqwest::Client, t: &Target, system: Vec<Value>, user: String, background: bool, mut on_delta: impl FnMut(&str), stop: impl Fn() -> bool) -> Result<Tally, String> {
    if t.transport == "llama" {
        let blocks = system.iter().filter_map(|b| b["text"].as_str().map(str::to_owned)).collect();
        return crate::local_llm::stream(blocks, user, background, on_delta, stop).await;
    }
    let anthropic = t.transport == "anthropic";
    let plan = t.transport == "chatgpt";
    let req = if plan {
        // Sign in with ChatGPT: the Responses API, the system blocks as its instructions.
        let token = crate::chatgpt::access(client).await?;
        let instructions = system.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n\n");
        client
            .post(&t.url)
            .bearer_auth(token)
            .header("accept", "text/event-stream")
            .json(&crate::chatgpt::request_body(&t.model, &t.effort, &instructions, &user))
    } else if anthropic {
        let mut body = json!({
            "model": t.model,
            "max_tokens": t.max_tokens,
            "stream": true,
            "system": system,
            "messages": [{ "role": "user", "content": user }],
        });
        if !t.effort.is_empty() {
            body["output_config"] = json!({ "effort": t.effort });
        }
        client
            .post(&t.url)
            .header("x-api-key", t.key.as_deref().unwrap_or_default())
            .header("anthropic-version", "2023-06-01")
            .json(&body)
    } else {
        // Chat Completions has no cache_control: the system blocks become one system message.
        // OpenAI and Gemini cache long identical prefixes on their own.
        let system_text = system.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n\n");
        let mut body = json!({
            "model": t.model,
            "stream": true,
            "stream_options": { "include_usage": true },
            "messages": [
                { "role": "system", "content": system_text },
                { "role": "user", "content": user }
            ],
        });
        if !t.effort.is_empty() {
            body["reasoning_effort"] = json!(t.effort);
        }
        let mut r = client.post(&t.url).json(&body);
        if let Some(k) = t.key.as_deref().filter(|k| !k.is_empty()) {
            r = r.bearer_auth(k);
        }
        r
    };
    let resp = req.send().await.map_err(|e| format!("network: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        if plan {
            return Err(crate::chatgpt::friendly_error(status.as_u16(), &text));
        }
        return Err(format!("{status}: {}", error_message(&text).chars().take(300).collect::<String>()));
    }
    let mut usage = Tally::default();
    let mut bytes = resp.bytes_stream();
    // Bytes, not text: a Chinese character can be split across two network chunks.
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = bytes.next().await {
        if stop() {
            break; // dropping the stream closes the request
        }
        buf.extend_from_slice(&chunk.map_err(|e| format!("stream: {e}"))?);
        while let Some(end) = buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&buf[..end]).trim_end_matches('\r').to_string();
            buf.drain(..=end);
            let Some(data) = line.strip_prefix("data:").map(str::trim_start) else { continue };
            if data == "[DONE]" {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
            if plan {
                if crate::chatgpt::event(&ev, &mut usage, &mut on_delta)? {
                    return Ok(usage);
                }
            } else if anthropic {
                anthropic_event(&ev, &mut usage, &mut on_delta)?;
            } else {
                openai_event(&ev, &mut usage, &mut on_delta)?;
            }
        }
    }
    Ok(usage)
}

fn anthropic_event(ev: &Value, usage: &mut Tally, on_delta: &mut impl FnMut(&str)) -> Result<(), String> {
    match ev["type"].as_str() {
        Some("message_start") => {
            let u = &ev["message"]["usage"];
            usage.input = u["input_tokens"].as_u64().unwrap_or(0);
            usage.cached = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
            usage.cache_write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        }
        Some("content_block_delta") if ev["delta"]["type"] == "text_delta" => {
            if let Some(t) = ev["delta"]["text"].as_str() {
                on_delta(t);
            }
        }
        Some("message_delta") => {
            if let Some(o) = ev["usage"]["output_tokens"].as_u64() {
                usage.output = o;
            }
            if ev["delta"]["stop_reason"] == "refusal" {
                on_delta(" [declined]");
            }
        }
        Some("error") => return Err(ev["error"]["message"].as_str().unwrap_or("stream error").to_string()),
        _ => {}
    }
    Ok(())
}

fn openai_event(ev: &Value, usage: &mut Tally, on_delta: &mut impl FnMut(&str)) -> Result<(), String> {
    if let Some(err) = ev.get("error") {
        return Err(err["message"].as_str().unwrap_or("stream error").to_string());
    }
    if let Some(t) = ev["choices"][0]["delta"]["content"].as_str() {
        on_delta(t);
    }
    let u = &ev["usage"];
    if u.is_object() {
        let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
        let cached = u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
        usage.input = prompt.saturating_sub(cached);
        usage.cached = cached;
        usage.output = u["completion_tokens"].as_u64().unwrap_or(0);
    }
    Ok(())
}

/// The readable part of an error body: {"error":{"message"}} (OpenAI, Anthropic) or a list of
/// those (Gemini), else the raw text.
fn error_message(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let e = if v.is_array() { &v[0]["error"] } else { &v["error"] };
    e["message"].as_str().map(str::to_owned).unwrap_or_else(|| text.to_string())
}

fn gather(app: &AppHandle, before: Option<u64>) -> (Settings, Vec<String>, String) {
    let s = settings::load(app);
    let (ctx, script) = app
        .state::<Mutex<Session>>()
        .lock()
        .map(|sess| (sess.context(s.context_lines, before), sess.script.clone()))
        .unwrap_or_default();
    (s, ctx, script)
}

/// Translate caption `id`'s English (captions.rs decides when and what to show). `show` gets the
/// Chinese so far as it streams; once `stop` is set the request ends early. `early` marks a
/// sentence still being spoken, counted apart in usage. Returns the whole Chinese, or the error to
/// show in its place.
pub async fn translate(app: &AppHandle, id: u64, en: &str, early: bool, stop: &AtomicBool, mut show: impl FnMut(&str)) -> Result<String, String> {
    let (s, mut ctx, script) = gather(app, Some(id));
    let t = target(&s)?;
    if t.transport == "llama" {
        // On a CPU every context line is computed again for each caption line.
        ctx.drain(..ctx.len().saturating_sub(crate::local_llm::CONTEXT_LINES));
    }
    let system = prompts::system_blocks(prompts::LISTEN_SYSTEM, &prompts::parse_glossary(&s.glossary), &script);
    let client = app.state::<Http>().0.clone();
    let mut zh = String::new();
    let res = stream_until(&client, &t, system, prompts::listen_user(&ctx, en, early), false, |d| {
        zh.push_str(d);
        show(&zh::subtitle(&zh));
    }, || stop.load(Ordering::SeqCst))
    .await;
    let mut out = match res {
        Ok(u) => {
            usage::add_tokens(app, &t.catalog_id, Tally { early: u64::from(early), ..u });
            zh::subtitle(&zh)
        }
        Err(e) => return Err(format!("翻譯失敗：{e}")),
    };
    // A model now and then gives the English back untranslated, or puts notes to itself above the
    // translation (the small local model: 2 or 3 lines in 30 of the roundtable clip; Claude Haiku
    // 5.5: 7 lines in 132 of a two-hour talk): ask once more, plainly, for the final translation.
    // (A short line, a name or "OK", may rightly hold no Chinese.)
    if (t.transport == "llama" || en.split_whitespace().count() >= 8) && !early && !stop.load(Ordering::SeqCst) && !crate::captions::reads_as_subtitle(&out) {
        let again = format!("{}\n\nOutput only Traditional Chinese (繁體中文). Do not repeat the English.", prompts::listen_user(&ctx, en, false));
        let system = prompts::system_blocks(prompts::LISTEN_SYSTEM, &prompts::parse_glossary(&s.glossary), &script);
        let mut retry = String::new();
        if let Ok(u) = stream_until(&client, &t, system, again, false, |d| retry.push_str(d), || stop.load(Ordering::SeqCst)).await {
            usage::add_tokens(app, &t.catalog_id, u);
            let retry = zh::subtitle(&retry);
            if crate::captions::reads_as_subtitle(&retry) {
                show(&retry);
                out = retry;
            }
        }
    }
    Ok(out)
}

/// Turn typed Chinese into English to read aloud; the reply window follows the `reply` events.
pub fn spawn_reply(app: AppHandle, id: u64, zh: String) {
    tauri::async_runtime::spawn(async move {
        let emit = |en: &str, done: bool| {
            let r = Reply { id, zh: zh.clone(), en: en.to_string(), done };
            if let Ok(mut sess) = app.state::<Mutex<Session>>().lock() {
                if sess.reply.as_ref().is_some_and(|cur| cur.id != id) {
                    return; // a newer reply replaced this one
                }
                sess.reply = Some(r.clone());
            }
            let _ = app.emit("reply", r);
        };
        let (s, ctx, script) = gather(&app, None);
        let t = match target(&s) {
            Ok(t) => t,
            Err(e) => return emit(&format!("[{e}]"), true),
        };
        let instructions = prompts::reply_system(&prompts::language_name(&s.speak_language));
        let system = prompts::system_blocks(&instructions, &prompts::parse_glossary(&s.glossary), &script);
        let client = app.state::<Http>().0.clone();
        let mut en = String::new();
        let res = stream(&client, &t, system, prompts::reply_user(&ctx, &zh), |d| {
            en.push_str(d);
            emit(&en, false);
        })
        .await;
        match res {
            Ok(u) => {
                usage::add_tokens(&app, &t.catalog_id, u);
                emit(&en, true);
                if let Ok(mut sess) = app.state::<Mutex<Session>>().lock() {
                    let after = sess.segments.last().map_or(0, |x| x.id);
                    sess.my_lines.push((after, en.clone()));
                }
            }
            Err(e) => emit(&format!("[Failed: {e}]"), true),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn target_for(id: &str, key: &str) -> Target {
        let s = Settings { llm_id: id.into(), ..Settings::default() };
        let m = catalog::find(id).unwrap();
        let url = match m.provider {
            "anthropic" => ANTHROPIC_URL,
            "gemini" => GEMINI_COMPAT_URL,
            _ => OPENAI_URL,
        };
        Target { catalog_id: id.into(), transport: m.transport, url: url.into(), key: Some(key.into()), model: m.api_model.into(), effort: if s.llm_effort == "auto" { m.min_effort.into() } else { s.llm_effort }, max_tokens: MAX_TOKENS }
    }

    #[test]
    fn parses_openai_stream_usage_with_cache() {
        let mut u = Tally::default();
        let mut text = String::new();
        openai_event(&json!({"choices":[{"delta":{"content":"你好"}}]}), &mut u, &mut |d: &str| text.push_str(d)).unwrap();
        openai_event(&json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":1000}}}), &mut u, &mut |_: &str| {}).unwrap();
        assert_eq!(text, "你好");
        assert_eq!((u.input, u.cached, u.output), (200, 1000, 30));
    }

    #[test]
    fn reads_error_bodies_from_each_provider() {
        assert_eq!(error_message(r#"{"error":{"message":"bad key"}}"#), "bad key");
        assert_eq!(error_message(r#"[{"error":{"message":"API key not valid"}}]"#), "API key not valid");
        assert_eq!(error_message("plain"), "plain");
    }

    // Real API calls, one per provider whose key is in the environment (or .env.local):
    //   cargo test --lib -- --ignored --nocapture live_models
    #[tokio::test]
    #[ignore]
    async fn live_models_translate_and_reply() {
        let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../.env.local"));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::new();
        let script = "# Q&A\nQ: How do I contribute?\nThere are no outside contributors yet.\n> 目前還沒有外部貢獻者。";
        let mut ran = 0;
        for m in catalog::MODELS.iter().filter(|m| m.kind == catalog::Kind::Llm && m.available && m.provider != "local") {
            let var = match m.provider { "anthropic" => "ANTHROPIC_API_KEY", "openai" => "OPENAI_API_KEY", _ => "GEMINI_API_KEY" };
            let Ok(key) = std::env::var(var) else { println!("{:<22} skipped ({var} not set)", m.id); continue };
            if key.is_empty() { println!("{:<22} skipped ({var} empty)", m.id); continue }
            let t = target_for(m.id, &key);
            let mut zh = String::new();
            let t0 = std::time::Instant::now();
            let mut first = None;
            let r = stream(&client, &t, prompts::system_blocks(prompts::LISTEN_SYSTEM, &[], script),
                prompts::listen_user(&[], "Could you share your screen and walk us through the timeline?", false),
                |d| { first.get_or_insert(t0.elapsed()); zh.push_str(d); }).await;
            match r {
                Ok(u) => {
                    ran += 1;
                    let cost = catalog::cost(m, 0.0, u.input + u.cache_write, u.cached, u.output);
                    println!("{:<22} first {:>4}ms total {:>4}ms in {} cached {} out {} ${cost:.6} | {zh}",
                        m.id, first.map_or(0, |d| d.as_millis()), t0.elapsed().as_millis(), u.input, u.cached, u.output);
                    assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "{}: Chinese expected", m.id);
                }
                // One account may not have every model (a workspace limit, say): report and go on.
                Err(e) => println!("{:<22} ERROR {}", m.id, e.chars().take(160).collect::<String>()),
            }
        }
        println!("ran {ran} models");
        assert!(ran > 0, "no model could be reached");
    }

    // The app's own path through the ChatGPT plan (sign in first with the chatgpt_probe test):
    //   cargo test --lib -- --ignored --nocapture live_chatgpt_plan
    #[tokio::test]
    #[ignore]
    async fn live_chatgpt_plan() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let s = Settings { llm_id: "chatgpt-luna".into(), ..Settings::default() };
        let t = target(&s).expect("signed in to ChatGPT");
        let system = prompts::system_blocks(prompts::LISTEN_SYSTEM, &[], "");
        let mut zh = String::new();
        let t0 = std::time::Instant::now();
        let u = stream(&reqwest::Client::new(), &t, system, prompts::listen_user(&[], "Can we set up a follow-up meeting on Thursday afternoon?", false), |d| zh.push_str(d))
            .await
            .expect("plan request");
        println!("{}ms in {} cached {} out {} | {zh}", t0.elapsed().as_millis(), u.input, u.cached, u.output);
        assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "Chinese expected: {zh}");
        assert!(u.output > 0, "usage read from response.completed");
    }

    // A reply in another spoken language, with Claude Haiku 5.5:
    //   cargo test --lib -- --ignored --nocapture live_reply_in
    #[tokio::test]
    #[ignore]
    async fn live_reply_in_japanese_and_german() {
        let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../.env.local"));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let Some(key) = std::env::var("ANTHROPIC_API_KEY").ok().filter(|k| !k.is_empty()) else {
            println!("ANTHROPIC_API_KEY not set; skipped");
            return;
        };
        let t = target_for("claude-haiku-5-5", &key);
        let ctx = vec!["残っている問題は、助成金が終わった後、誰が保存費用を払うのかということです。".to_string()];
        for (code, check) in [("ja", (|s: &str| s.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c))) as fn(&str) -> bool), ("de", |s: &str| s.split_whitespace().count() > 3 && !s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)))] {
            let system = prompts::system_blocks(&prompts::reply_system(&prompts::language_name(code)), &[], "");
            let mut out = String::new();
            stream(&reqwest::Client::new(), &t, system, prompts::reply_user(&ctx, "我們打算向大學申請經費，明年再討論"), |d| out.push_str(d)).await.expect("reply");
            println!("{code}: {out}");
            assert!(check(&out), "{code}: not in that language: {out}");
        }
    }

    #[tokio::test]
    #[ignore]
    async fn claude_bad_key_gives_a_readable_error() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let t = target_for("claude-haiku-5-5", "sk-ant-invalid");
        let err = stream(&reqwest::Client::new(), &t, vec![], "hi".into(), |_| {}).await.expect_err("must fail");
        println!("error: {err}");
        assert!(err.starts_with("401"), "status first: {err}");
    }
}

#[cfg(test)]
mod compat_tests {
    use super::*;

    // cargo test --lib -- --ignored --nocapture compat_bad
    #[tokio::test]
    #[ignore]
    async fn compat_bad_keys_are_readable() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::new();
        for (id, url) in [("gpt-6-luna", OPENAI_URL), ("gemini-3.5-flash-lite", GEMINI_COMPAT_URL)] {
            let m = catalog::find(id).unwrap();
            let t = Target { catalog_id: id.into(), transport: m.transport, url: url.into(), key: Some("invalid-key".into()), model: m.api_model.into(), effort: m.min_effort.into(), max_tokens: MAX_TOKENS };
            let err = stream(&client, &t, vec![], "hi".into(), |_| {}).await.expect_err("must fail");
            println!("{id}: {err}");
            assert!(err.starts_with("401") || err.starts_with("400") || err.starts_with("403"), "{id}: status first: {err}");
            assert!(!err.contains("<html"), "{id}: readable message");
        }
    }
}

#[cfg(test)]
mod script_probe {
    use super::*;
    use super::tests::target_for;

    // A saved session's English, cut as captions.rs cuts it now and translated again (no speech
    // recognition). OWNVOICE_REPLAY is a JSON list of [seconds, english, chinese] and
    // OWNVOICE_REPLAY_OUT the file the new lines go to:
    //   cargo test --lib -- --ignored --nocapture replay_saved_lines
    #[tokio::test]
    #[ignore]
    async fn replay_saved_lines() {
        let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../.env.local"));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::new();
        let key = std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY");
        let t = target_for("claude-haiku-5-5", &key);
        let saved: Vec<(f64, String, String)> = serde_json::from_str(&std::fs::read_to_string(std::env::var("OWNVOICE_REPLAY").expect("OWNVOICE_REPLAY")).unwrap()).unwrap();
        let mut lines: Vec<(f64, String)> = Vec::new();
        for (at, en, _) in &saved {
            lines.extend(crate::captions::cut_as_spoken(en).into_iter().map(|l| (*at, l)));
        }
        let words: Vec<usize> = lines.iter().map(|(_, l)| l.split_whitespace().count()).collect();
        println!("{} saved lines -> {} lines; longest {} words", saved.len(), lines.len(), words.iter().max().unwrap());
        let jobs = (0..lines.len()).map(|i| {
            let (client, t, lines) = (&client, &t, &lines);
            async move {
                let ctx: Vec<String> = lines[i.saturating_sub(12)..i].iter().map(|(_, l)| format!("Them: {l}")).collect();
                let en = &lines[i].1;
                let system = || prompts::system_blocks(prompts::LISTEN_SYSTEM, &[], "");
                let mut raw = String::new();
                let mut used = stream(client, t, system(), prompts::listen_user(&ctx, en, false), |d| raw.push_str(d)).await.expect("translation");
                let first_ok = crate::captions::reads_as_subtitle(&zh::subtitle(&raw));
                let mut out = zh::subtitle(&raw);
                let mut retried = false;
                if !first_ok && en.split_whitespace().count() >= 8 {
                    retried = true;
                    let again = format!("{}\n\nOutput only Traditional Chinese (繁體中文). Do not repeat the English.", prompts::listen_user(&ctx, en, false));
                    let mut retry = String::new();
                    let u = stream(client, t, system(), again, |d| retry.push_str(d)).await.expect("retry");
                    used = Tally { input: used.input + u.input, cached: used.cached + u.cached, cache_write: used.cache_write + u.cache_write, output: used.output + u.output, ..used };
                    let retry = zh::subtitle(&retry);
                    if crate::captions::reads_as_subtitle(&retry) {
                        out = retry;
                    }
                }
                (i, raw, out, first_ok, retried, used)
            }
        });
        let mut done: Vec<_> = futures_util::stream::iter(jobs).buffer_unordered(8).collect().await;
        done.sort_by_key(|d| d.0);
        let m = catalog::MODELS.iter().find(|m| m.id == "claude-haiku-5-5").unwrap();
        let (mut cost, mut bad_first, mut bad_end, mut retries, mut put_right) = (0.0, 0, 0, 0, 0);
        let mut rows = Vec::new();
        for (i, raw, out, first_ok, retried, u) in &done {
            cost += catalog::cost(m, 0.0, u.input + u.cache_write, u.cached, u.output);
            bad_first += usize::from(!first_ok);
            retries += usize::from(*retried);
            let ok = crate::captions::reads_as_subtitle(out);
            bad_end += usize::from(!ok);
            put_right += usize::from(&zh::subtitle(raw) != raw);
            rows.push(serde_json::json!({"at": lines[*i].0, "en": lines[*i].1, "zh": out, "raw": raw, "first_ok": first_ok, "retried": retried, "ok": ok}));
        }
        std::fs::write(std::env::var("OWNVOICE_REPLAY_OUT").expect("OWNVOICE_REPLAY_OUT"), serde_json::to_string_pretty(&rows).unwrap()).unwrap();
        println!("not a subtitle at first: {bad_first}; asked again: {retries}; still not a subtitle: {bad_end}; lines whose script or punctuation was put right: {put_right}; cost ${cost:.4}");
    }
    // Does the caption prompt keep to Traditional Chinese on long unfinished lines?
    //   cargo test --lib -- --ignored --nocapture script_probe
    #[tokio::test]
    #[ignore]
    async fn script_probe() {
        let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../.env.local"));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::new();
        let key = std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY");
        let t = target_for("claude-haiku-5-5", &key);
        let text = "read off some of the fixes that occurred in the sub. I don't normally do, but like I said, there's nothing else to talk about in this video, so to make this not only be two minutes long, let's read off some of the patch fixes. So, fix the crash when a Pokémon aura was broken by someone carrying no tools, such as another mod's automated block breaker. That has been fixed. Fixed the fossil revival research crashing on its catch a wild Pokémon objective, which relied on a fossil Pokémon specification that did not exist. Fixed a";
        const SIMPLIFIED: &str = "这们说为么个会让时开发现补宝认实问题过还没对后体东动机种样门间将应网页视频话讲读写际响复谈坏块组赖规务击类";
        for early in [true, false] {
            let mut bad_runs = 0;
            for _ in 0..10 {
                let mut zh = String::new();
                stream(&client, &t, prompts::system_blocks(prompts::LISTEN_SYSTEM, &[], ""), prompts::listen_user(&[], text, early), |d| zh.push_str(d)).await.unwrap();
                let n = zh.chars().filter(|c| SIMPLIFIED.contains(*c)).count();
                let fixed = crate::zh::to_taiwan(&zh);
                let left = fixed.chars().filter(|c| SIMPLIFIED.contains(*c)).count();
                if n == 0 { assert_eq!(fixed, zh, "Traditional output must not be touched"); }
                println!("  after safety net: simplified_chars={left}");
                if n > 0 { bad_runs += 1; }
                println!("early={early} simplified_chars={n} | {}", zh.chars().take(40).collect::<String>());
            }
            println!("early={early}: {bad_runs}/10 runs had Simplified characters");
        }
    }
}
