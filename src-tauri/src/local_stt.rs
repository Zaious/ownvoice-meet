// Speech recognition on this computer, free and offline, with sherpa-onnx: NVIDIA Parakeet TDT 0.6B
// v3 for English and other European languages, NVIDIA's Japanese Parakeet for Japanese, SenseVoice
// for Chinese, Korean and Cantonese. The energy segmenter (vad.rs,
// as for chunked cloud recognition) cuts sentences; a gray "…" shows while someone talks and the
// words arrive when the sentence ends (about 0.5 to 1 s later on a desktop CPU).
//
// Checked against Gemini Live on the user's 47-minute roundtable (2026-11-24): Parakeet read about as
// well, sometimes catching words Gemini dropped; English-only models turned a Mandarin turn into
// noise, hence SenseVoice for Chinese. With the language on automatic, SenseVoice names each
// sentence's language first: Chinese and Korean keep its text, Japanese goes to the Japanese model
// when it was downloaded (SenseVoice's text otherwise), anything else goes to Parakeet.
//
// Japanese, measured on 2026-12-20 (350 sentences, 51 min, ReazonSpeech TV speech and FLEURS read
// speech, one thread of an i5-12400): character errors 7.7% with the Japanese Parakeet, 12.8% with
// SenseVoice (21.5% against 9.8% on the TV speech alone); Haas-ja through speech.cpp read 4.6% but
// needs a second ggml runtime and twice the CPU.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::AppHandle;
use tokio::sync::mpsc;

use crate::audio::chunk_len;
use crate::captions;
use crate::models::{self, ModelFile, LOCAL_STT, LOCAL_STT_JA};
use crate::usage;
use crate::vad::{Segmenter, VadEvent};

pub const RATE: u32 = 16_000;
pub const CATALOG_ID: &str = "sherpa-local";
const SILENCE_AFTER: Duration = Duration::from_millis(250);

/// Languages Parakeet v3 was trained on (ISO 639-1).
const PARAKEET: [&str; 25] = ["bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk"];

/// Which model hears a sentence.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Route {
    Parakeet,
    SenseVoice,
    Japanese,
    /// SenseVoice names the language, then each sentence goes to the model that knows it.
    Auto,
}

fn route(language: &str) -> Route {
    match captions::iso639(language).as_str() {
        "" => Route::Auto,
        "ja" => Route::Japanese,
        l if PARAKEET.contains(&l) => Route::Parakeet,
        _ => Route::SenseVoice,
    }
}

/// The files this language needs: Japanese has its own model and needs nothing else.
pub fn files(language: &str) -> &'static [ModelFile] {
    if route(language) == Route::Japanese { &LOCAL_STT_JA } else { &LOCAL_STT }
}

struct Engines {
    route: Route,
    parakeet: Option<sherpa_onnx::OfflineRecognizer>,
    sense: Option<sherpa_onnx::OfflineRecognizer>,
    japanese: Option<sherpa_onnx::OfflineRecognizer>,
}

/// Loaded once and kept while listening, so a pause for quiet does not reload a gigabyte.
static LOADED: Mutex<Option<Arc<Engines>>> = Mutex::new(None);

fn load(app: &AppHandle, route: Route) -> Result<Arc<Engines>, String> {
    // On automatic, Japanese uses its own model only if it was downloaded.
    let japanese_wanted = route == Route::Japanese || (route == Route::Auto && models::ready(app, &LOCAL_STT_JA));
    if let Some(e) = LOADED.lock().ok().and_then(|l| l.clone()).filter(|e| e.route == route && e.japanese.is_some() == japanese_wanted) {
        return Ok(e);
    }
    let e = Arc::new(build(&models::dir(app)?, route, japanese_wanted)?);
    if let Ok(mut l) = LOADED.lock() {
        *l = Some(e.clone());
    }
    Ok(e)
}

/// The recognizers a route needs, from the models folder.
fn build(dir: &std::path::Path, route: Route, japanese_wanted: bool) -> Result<Engines, String> {
    let file = |f: &ModelFile| Ok::<String, String>(dir.join(f.name).to_string_lossy().into_owned());
    let path = |i: usize| file(&LOCAL_STT[i]);
    let parakeet = if matches!(route, Route::Parakeet | Route::Auto) {
        let mut c = sherpa_onnx::OfflineRecognizerConfig::default();
        c.model_config.transducer = sherpa_onnx::OfflineTransducerModelConfig { encoder: Some(path(0)?), decoder: Some(path(1)?), joiner: Some(path(2)?) };
        c.model_config.tokens = Some(path(3)?);
        c.model_config.model_type = Some("nemo_transducer".into());
        // One thread: with more, onnxruntime's idle threads spin and burn a core for nothing.
        c.model_config.num_threads = 1;
        Some(sherpa_onnx::OfflineRecognizer::create(&c).ok_or("Parakeet 模型載入失敗")?)
    } else {
        None
    };
    let sense = if matches!(route, Route::SenseVoice | Route::Auto) {
        let mut c = sherpa_onnx::OfflineRecognizerConfig::default();
        c.model_config.sense_voice = sherpa_onnx::OfflineSenseVoiceModelConfig { model: Some(path(4)?), language: Some("auto".into()), use_itn: true };
        c.model_config.tokens = Some(path(5)?);
        c.model_config.num_threads = 1;
        Some(sherpa_onnx::OfflineRecognizer::create(&c).ok_or("SenseVoice 模型載入失敗")?)
    } else {
        None
    };
    let japanese = if japanese_wanted {
        let mut c = sherpa_onnx::OfflineRecognizerConfig::default();
        c.model_config.nemo_ctc = sherpa_onnx::OfflineNemoEncDecCtcModelConfig { model: Some(file(&LOCAL_STT_JA[0])?) };
        c.model_config.tokens = Some(file(&LOCAL_STT_JA[1])?);
        c.model_config.num_threads = 1;
        Some(sherpa_onnx::OfflineRecognizer::create(&c).ok_or("日文辨識模型載入失敗")?)
    } else {
        None
    };
    Ok(Engines { route, parakeet, sense, japanese })
}

/// Listening ended: give the memory back.
pub fn unload() {
    if let Ok(mut l) = LOADED.lock() {
        *l = None;
    }
}

fn decode(r: &sherpa_onnx::OfflineRecognizer, samples: &[f32]) -> (String, String) {
    let s = r.create_stream();
    s.accept_waveform(RATE as i32, samples);
    r.decode(&s);
    s.get_result().map(|res| (res.text.trim().to_string(), res.lang.trim_matches(|c| c == '<' || c == '>' || c == '|').to_string())).unwrap_or_default()
}

/// The words of one sentence.
fn recognize(e: &Engines, utt: &[i16]) -> String {
    let samples: Vec<f32> = utt.iter().map(|&s| s as f32 / 32768.0).collect();
    let chinese = |t: &str| crate::zh::to_taiwan(t);
    match (e.route, &e.parakeet, &e.sense) {
        (Route::Parakeet, Some(p), _) => decode(p, &samples).0,
        (Route::SenseVoice, _, Some(s)) => chinese(&decode(s, &samples).0),
        (Route::Japanese, _, _) => e.japanese.as_ref().map(|j| decode(j, &samples).0).unwrap_or_default(),
        (Route::Auto, Some(p), Some(s)) => {
            let (text, lang) = decode(s, &samples);
            match lang.as_str() {
                "zh" | "yue" => chinese(&text),
                "ja" => e.japanese.as_ref().map(|j| decode(j, &samples).0).unwrap_or(text),
                // Parakeet v3 does not know Korean.
                "ko" => text,
                _ => decode(p, &samples).0,
            }
        }
        _ => String::new(),
    }
}

pub async fn run(app: AppHandle, language: String, mut audio: mpsc::Receiver<Vec<i16>>) {
    let route = route(&language);
    captions::status(&app, "載入本機辨識模型…");
    let load_app = app.clone();
    let loaded = tauri::async_runtime::spawn_blocking(move || load(&load_app, route)).await.map_err(|e| e.to_string()).and_then(|r| r);
    let engines = match loaded {
        Ok(e) => e,
        Err(e) => {
            captions::status(&app, format!("本機辨識沒有啟動：{e}"));
            return;
        }
    };
    captions::status(&app, "聆聽中（本機辨識，不上傳）");

    // One sentence at a time, in order, on its own thread (a sentence takes ~0.1-1 s of CPU).
    let (jobs, queue) = std::sync::mpsc::channel::<(u64, Vec<i16>)>();
    let worker_app = app.clone();
    let worker = std::thread::spawn(move || {
        for (id, utt) in queue {
            let secs = utt.len() as f64 / RATE as f64;
            let text = recognize(&engines, &utt);
            usage::add_audio(&worker_app, CATALOG_ID, secs);
            captions::finish(&worker_app, id, &text);
        }
    });

    let mut seg = Segmenter::new(RATE);
    let mut current: Option<u64> = None;
    let mut last_audio = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let silence = vec![0i16; chunk_len(RATE)];
    loop {
        let events = tokio::select! {
            chunk = audio.recv() => match chunk {
                Some(c) => { last_audio = Instant::now(); seg.push(&c) }
                None => break,
            },
            // Loopback delivers nothing while nothing plays: feed silence so a sentence can end.
            _ = tick.tick() => {
                if last_audio.elapsed() > SILENCE_AFTER && seg.in_speech() { seg.push(&silence) } else { continue }
            }
        };
        for ev in events {
            match ev {
                VadEvent::Start(_) => current = Some(captions::open(&app)),
                VadEvent::Audio(_) => {}
                VadEvent::End(utt) => {
                    if let Some(id) = current.take() {
                        let _ = jobs.send((id, utt));
                    }
                }
                VadEvent::Discard => {
                    if let Some(id) = current.take() {
                        captions::drop_line(&app, id);
                    }
                }
            }
        }
    }
    if let Some(id) = current.take() {
        captions::drop_line(&app, id);
    }
    drop(jobs);
    let _ = tauri::async_runtime::spawn_blocking(move || worker.join()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_language_goes_to_the_model_that_knows_it() {
        assert_eq!(route("en-US"), Route::Parakeet);
        assert_eq!(route("de-DE"), Route::Parakeet);
        assert_eq!(route("zh-TW"), Route::SenseVoice);
        assert_eq!(route("ko-KR"), Route::SenseVoice);
        assert_eq!(route("ja-JP"), Route::Japanese);
        assert_eq!(route(""), Route::Auto);
    }

    // Real models, from a folder laid out like the app's models folder (parakeet-v3/, sensevoice/,
    // parakeet-ja/), and 16 kHz mono WAV files, say in Japanese, English and Chinese:
    //   OWNVOICE_STT_MODELS=<dir> OWNVOICE_STT_WAVS="ja.wav;en.wav;zh.wav" cargo test --lib -- --ignored --nocapture local_stt_live
    #[test]
    #[ignore]
    fn local_stt_live() {
        let dir = std::env::var("OWNVOICE_STT_MODELS").expect("OWNVOICE_STT_MODELS");
        let wavs = std::env::var("OWNVOICE_STT_WAVS").expect("OWNVOICE_STT_WAVS");
        let dir = std::path::Path::new(&dir);
        let japanese = build(dir, Route::Japanese, true).unwrap();
        let auto = build(dir, Route::Auto, true).unwrap();
        let auto_without = build(dir, Route::Auto, false).unwrap();
        for w in wavs.split(';') {
            let wave = sherpa_onnx::Wave::read(w).expect(w);
            assert_eq!(wave.sample_rate(), RATE as i32);
            let utt: Vec<i16> = wave.samples().iter().map(|&s| (s * 32767.0) as i16).collect();
            println!("{w}");
            let t = Instant::now();
            println!("  ja:   {} ({:.2} s)", recognize(&japanese, &utt), t.elapsed().as_secs_f64());
            let t = Instant::now();
            println!("  auto: {} ({:.2} s)", recognize(&auto, &utt), t.elapsed().as_secs_f64());
            println!("  auto without the Japanese model: {}", recognize(&auto_without, &utt));
        }
    }

    #[test]
    fn japanese_downloads_only_its_own_model() {
        assert_eq!(files("ja-JP").len(), LOCAL_STT_JA.len());
        assert!(files("ja-JP").iter().all(|f| f.name.starts_with("parakeet-ja/")));
        assert_eq!(files("en-US").len(), LOCAL_STT.len());
        assert_eq!(files("").len(), LOCAL_STT.len());
    }
}
